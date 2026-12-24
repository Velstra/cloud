#!/usr/bin/env bash
# Cut one of three etcd members off the network while two APIs write, for longer
# than TCP takes to give up on a connection, and account for every write.
#
#   ci/store-outage/run.sh BIN_DIR [HOW:WHO...]
#
# BIN_DIR holds velstra-cloud-api, etcd and etcdctl. HOW is `drop` (the member is
# up and its packets vanish) or `unreachable` (its interface is down); WHO is
# `leader` or `follower`. Every round starts with an empty store and takes about
# four minutes.
#
# Containers, because it takes several machines with addresses of their own: on
# one loopback a dead member answers with a reset at once, and what has to be
# shown is what happens when nothing answers.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
bin=$(cd "$1" && pwd)
shift
[ $# -gt 0 ] || set -- drop:leader unreachable:leader
name=velstra-outage
net=10.97.0
writing_s=210 before_cut_s=20 cut_s=160
work=$(mktemp -d)

members() { # SEPARATOR PREFIX-OF-EACH PORT [LEFT-OUT]
  local out="" i
  for i in 1 2 3; do
    [ "$i" = "${4:-}" ] || out="$out$1$(printf '%s' "$2" | sed "s/%/$i/")$net.1$i:$3"
  done
  printf '%s' "${out#"$1"}"
}

down() {
  local c
  for c in e1 e2 e3 a1 a2; do docker rm -f "$name-$c" >/dev/null 2>&1 || true; done
  docker network rm "$name" >/dev/null 2>&1 || true
}
trap 'down; rm -rf "$work"' EXIT

machine() { # NAME ADDRESS COMMAND...
  local c=$1 address=$2
  shift 2
  docker run -d --init --name "$name-$c" --network "$name" --ip "$address" \
    --cap-add NET_ADMIN -v "$bin:/bin-under-test:ro" -v "$here:/check:ro" -v "$work:/work" \
    "$image" "$@" >/dev/null
}

leader() { # [LEFT-OUT]
  docker exec "$name-a1" /bin-under-test/etcdctl \
    --endpoints="$(members , http:// 2379 "${1:-}")" endpoint status -w json |
    python3 -c 'import json, sys
for m in json.load(sys.stdin):
    if m["Status"]["header"]["member_id"] == m["Status"]["leader"]:
        print(m["Endpoint"].split(":")[1][-1])'
}

until_ready() { # CONTAINER URL
  for _ in $(seq 60); do
    docker exec "$name-$1" curl -fs -o /dev/null "$2" && return
    sleep 1
  done
  docker logs "$name-$1" | tail -20
  echo "$1 did not get ready" >&2
  return 1
}

up() {
  local i
  down
  docker network create --subnet "$net.0/24" "$name" >/dev/null
  for i in 1 2 3; do
    machine "e$i" "$net.1$i" /bin-under-test/etcd --name "e$i" --data-dir /data \
      --listen-client-urls http://0.0.0.0:2379 \
      --advertise-client-urls "http://$net.1$i:2379" \
      --listen-peer-urls http://0.0.0.0:2380 \
      --initial-advertise-peer-urls "http://$net.1$i:2380" \
      --initial-cluster "$(members , e%=http:// 2380)" --initial-cluster-state new
  done
  for i in 1 2 3; do until_ready "e$i" http://127.0.0.1:2379/health; done
  for i in 1 2; do
    machine "a$i" "$net.2$i" /bin-under-test/velstra-cloud-api \
      --store "$(members , http:// 2379)" --token-file /work/tokens --cell-admin ops \
      --releases-dir /tmp/releases
  done
  for i in 1 2; do until_ready "a$i" http://127.0.0.1:8443/readyz; done
  docker exec "$name-a1" curl -fs -o /dev/null -H 'Authorization: Bearer outage-check' \
    -H 'Content-Type: application/json' -d '{"id":"p","spec":{}}' \
    http://127.0.0.1:8443/api/v1/projects
}

cut_off() { # HOW MEMBER
  case $1 in
    drop) docker exec "$name-e$2" sh -ec 'tc qdisc add dev eth0 clsact
      for d in ingress egress; do
        tc filter add dev eth0 $d protocol ip matchall action drop
      done' ;;
    unreachable) docker exec "$name-e$2" ip link set eth0 down ;;
    *) echo "unknown cut: $1" >&2; return 1 ;;
  esac
}

back() { # HOW MEMBER
  case $1 in
    drop) docker exec "$name-e$2" tc qdisc del dev eth0 clsact ;;
    unreachable) docker exec "$name-e$2" ip link set eth0 up ;;
  esac
}

look() { # FROM MEMBER
  # Any answer means that the member is in reach, and only curl's own "could not
  # connect" and "timed out" that it is not. Anything else is a fault of the look.
  local at reached=true status=0
  at=$(date +%s.%N)
  docker exec "$name-$1" curl -s -m 2 -o /dev/null "http://$net.1$2:2379/health" || status=$?
  case $status in
    0) ;;
    7 | 28) reached=false ;;
    *) echo "the look at e$2 from $1 failed: $status" >&2; return 1 ;;
  esac
  echo "{\"from\":\"$1\",\"member\":\"$2\",\"at\":$at,\"reached\":$reached}" >>"$work/looks"
}

look_for() { # SECONDS
  local end=$((SECONDS + $1)) i m
  while [ "$SECONDS" -lt "$end" ]; do
    for i in 1 2; do for m in 1 2 3; do look "a$i" "$m"; done; done
    sleep 5
  done
}

round() { # HOW WHO
  local was is victim i began cut healed ended wrong=0 writers=()
  up
  # What an earlier round left must not be taken for this one's.
  for i in looks round.json 1.json 2.json; do : >"$work/$i"; done
  was=$(leader)
  victim=$was
  [ "$2" = leader ] || victim=$((was % 3 + 1))
  began=$(date +%s.%N)
  for i in 1 2; do
    docker exec "$name-a$i" python3 /check/writer.py "a$i" "$writing_s" "/work/$i.json" &
    writers+=($!)
  done
  sleep "$before_cut_s"
  cut=$(date +%s.%N)
  cut_off "$1" "$victim"
  look_for "$cut_s"
  is=$(leader "$victim")
  healed=$(date +%s.%N)
  back "$1" "$victim"
  for i in "${writers[@]}"; do wait "$i" || wrong=1; done
  ended=$(date +%s.%N)
  look a1 "$victim"
  cat >"$work/round.json" <<END
{"round": "$1, $2", "who": "$2", "victim": "$victim",
 "began": $began, "cut": $cut, "healed": $healed, "ended": $ended,
 "leader_was": "$was", "leader_is": "$is", "apis": ["a1", "a2"],
 "looks": [$(paste -sd, "$work/looks")]}
END
  docker exec "$name-a1" python3 /check/audit.py /work/round.json /work/1.json /work/2.json ||
    wrong=1
  for i in 1 2; do
    if docker logs "$name-a$i" 2>&1 | grep -A3 panicked; then wrong=1; fi
  done
  return "$wrong"
}

image=$name:latest
docker build -q ${OUTAGE_BASE_IMAGE:+--build-arg BASE="$OUTAGE_BASE_IMAGE"} -t "$image" "$here" >/dev/null
echo "outage-check ops" >"$work/tokens"
failed=0
for r in "$@"; do
  # In the background, because `-e` does not count on the left of `||`.
  (round "${r%:*}" "${r#*:}") &
  wait $! || { echo "FAILED: $r"; failed=1; }
done
exit "$failed"
