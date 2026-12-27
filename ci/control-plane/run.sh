#!/usr/bin/env bash
# Grow a cell with the deploy scripts, and ask at every step who reaches etcd.
#
#   ci/control-plane/run.sh BIN_DIR [4|6]
#
# BIN_DIR holds velstra-cloud-api, -controller and -nodeagent. The machines are
# privileged containers with systemd: three control planes, two that join and
# leave again, and one that is not in the inventory. With 6 the inventory has
# IPv6 addresses. Takes about twenty minutes.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
deploy=$here/../../deploy/control-plane
bin=$(cd "$1" && pwd)
family=${2:-4}
name=velstra-members
net4=10.97.1 net6=fd97:1:
image=velstra-control-plane:test
work=$(mktemp -d)
members=(cp1 cp2 cp3 cp4 cp5)
outsider=out

number() { case $1 in out) echo 9 ;; *) echo "${1#cp}" ;; esac; }
address() { # MACHINE [FAMILY]
  if [ "${2:-$family}" = 6 ]; then echo "$net6:1$(number "$1")"; else echo "$net4.1$(number "$1")"; fi
}
in_url() { case $1 in *:*) echo "[$1]" ;; *) echo "$1" ;; esac; }
on() { local machine=$1; shift; docker exec -i "$name-$machine" "$@"; }

down() {
  local machine
  touch "$work/stop"
  for machine in "${members[@]}" "$outsider"; do docker rm -f "$name-$machine" >/dev/null 2>&1 || true; done
  docker network rm "$name" >/dev/null 2>&1 || true
}
trap 'down; rm -rf "$work"' EXIT

failed=0
check() { # TEXT COMMAND...
  local text=$1
  shift
  if "$@" >"$work/said" 2>&1; then echo "ok    $text"; else
    echo "FAIL  $text"
    tail -n 15 "$work/said" | sed 's/^/      /'
    failed=1
  fi
}
not() { ! "$@"; }
instead_of() { # MACHINE PROGRAM SCRIPT : until as_before
  on "$1" sh -c 'mv "$1" "$1.real" && printf "#!/bin/sh\n%s\n" "$2" >"$1" && chmod 755 "$1"' - "$2" "$3"
}
as_before() { on "$1" mv "$2.real" "$2"; }

reaches() { # FROM TO PORT [FAMILY]
  on "$1" timeout 3 bash -c "</dev/tcp/$(address "$2" "${4:-$family}")/$3" 2>/dev/null
}
udp_reaches() { # FROM TO PORT FAMILY
  local got
  on "$2" timeout 6 python3 -c '
import socket, sys
s = socket.socket(socket.AF_INET6 if ":" in sys.argv[1] else socket.AF_INET, socket.SOCK_DGRAM)
s.bind((sys.argv[1], int(sys.argv[2]))); s.settimeout(5); print(s.recv(9).decode())
' "$(address "$2" "$4")" "$3" >"$work/udp" 2>&1 &
  sleep 1
  on "$1" bash -c "echo hello >/dev/udp/$(address "$2" "$4")/$3"
  wait $! || true
  got=$(cat "$work/udp")
  [ "$got" = hello ] || { echo "$2 got: $got"; return 1; }
}
etcd_open_to() { # FROM TO...
  local from=$1 to port
  shift
  for to in "$@"; do for port in 2379 2380; do
    reaches "$from" "$to" $port || { echo "$from does not reach $to:$port"; return 1; }
  done; done
}
etcd_shut_to() { # FROM TO... : on both families, whatever etcd listens on
  local from=$1 to port listener
  shift
  for to in "$@"; do for port in 2379 2380; do
    if reaches "$from" "$to" $port; then echo "$from reaches $to:$port"; return 1; fi
  done; done
  # The other family has no etcd behind it. Something of its own listens there,
  # or this would pass without a filter.
  for to in "$@"; do
    listener=$(address "$to" "$((10 - family))")
    on "$to" sh -c "ip addr | grep -q '$listener' && (timeout 8 python3 -c '
import socket
s = socket.socket(socket.AF_INET6 if \":\" in \"$listener\" else socket.AF_INET)
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind((\"$listener\", 2379)); s.listen(); s.settimeout(6)
s.accept()' >/dev/null 2>&1 &)"
    sleep 1
    if reaches "$from" "$to" 2379 "$((10 - family))"; then echo "$from reaches $to on the other family"; return 1; fi
  done
}

etcdctl() { # COMMAND... : on cp1, asking cp1
  on cp1 env ETCDCTL_CACERT=/etc/velstra/etcd/ca.pem ETCDCTL_CERT=/etc/velstra/etcd/cert.pem \
    ETCDCTL_KEY=/etc/velstra/etcd/key.pem etcdctl --endpoints="https://$(in_url "$(address cp1)"):2379" "$@"
}
member_names() { etcdctl member list -w json | jq -r '[.members[].name] | sort | join(" ")'; }
members_are() { local now; now=$(member_names); [ "$now" = "$*" ] || { echo "members are: $now"; return 1; }; }
all_healthy() { etcdctl endpoint health --cluster; }
etcd_processes() { # MACHINE...
  local machine
  for machine in "$@"; do echo "$machine $(on "$machine" systemctl show -p MainPID --value etcd)"; done
}
soon() { local _; for _ in $(seq 40); do "$@" && return; sleep 1; done; return 1; }

inventory() { # FILE MACHINE...
  local file=$1
  shift
  for machine in "$@"; do
    jq -n --arg name "$machine" --arg address "$(address "$machine")" --arg pki "$work/pki" \
      '{name: $name, address: $address, sshAddress: $address,
        etcdCertificate: "\($pki)/\($name).pem", etcdPrivateKey: "\($pki)/\($name).key"}'
  done | jq -s --arg pki "$work/pki" --arg url "https://$(in_url "$(address cp1)"):8443" '{
    cell: "cell-1", region: "eu-central", ssh: {user: "root", privateKey: "\($pki)/deploy"},
    etcd: {scheme: "https", ca: "\($pki)/ca.pem"},
    api: {caPath: "/etc/velstra/api-ca.pem", nodeRegistration:
      {url: $url, ca: "\($pki)/ca.pem", adminTokenFile: "\($pki)/token", agentUrl: $url}},
    controlPlanes: .}' >"$work/$file"
}
reconcile() { bash "$deploy/reconcile.sh" "$work/$1"; }

certify() { # MACHINE [ONE MORE ADDRESS]
  printf '%s\n' "subjectAltName=IP:$(address "$1" 4),IP:$(address "$1" 6),IP:127.0.0.1,DNS:localhost${2:+,IP:$2}" \
    extendedKeyUsage=serverAuth,clientAuth authorityKeyIdentifier=keyid subjectKeyIdentifier=hash >"$1.ext"
  openssl x509 -req -in "$1.csr" -CA ca.pem -CAkey ca.key -CAcreateserial -days 2 \
    -extfile "$1.ext" -out "$1.pem" 2>/dev/null
}
certificates() {
  local machine
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 -subj /CN=ca \
    -addext keyUsage=critical,keyCertSign,cRLSign -keyout ca.key -out ca.pem 2>/dev/null
  for machine in "${members[@]}"; do
    openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=$machine" \
      -keyout "$machine.key" -out "$machine.csr" 2>/dev/null
    certify "$machine"
  done
  ssh-keygen -q -t ed25519 -N '' -f deploy
}

machine() { # MACHINE
  docker run -d --privileged --cgroupns private --tmpfs /run --tmpfs /tmp --name "$name-$1" --hostname "$1" \
    --network "$name" --ip "$(address "$1" 4)" --ip6 "$(address "$1" 6)" \
    -v "$bin:/bin-under-test:ro" -v "$work/pki:/pki:ro" "$image" >/dev/null
}
provision() { # MACHINE : what the hardware provisioner leaves behind
  on "$1" bash -s -- "$1" "$(in_url "$(address "$1")")" <<'IN'
set -e
install -m 0755 /bin-under-test/velstra-cloud-* /usr/bin/
install -d -m 0700 /root/.ssh /etc/velstra /etc/velstra/tls /var/lib/velstra
install -m 0600 /pki/deploy.pub /root/.ssh/authorized_keys
install -m 0644 /pki/ca.pem /etc/velstra/api-ca.pem
install -m 0644 "/pki/$1.pem" /etc/velstra/tls/cert.pem
install -m 0600 "/pki/$1.key" /etc/velstra/tls/key.pem
cat >/etc/velstra/node.env <<SEED
VELSTRA_ROLES=control-plane
VELSTRA_REGION=eu-central
VELSTRA_CELL=cell-1
VELSTRA_NODE=$1
VELSTRA_STORE=http://127.0.0.1:2379
VELSTRA_LISTEN=[::]:8443
VELSTRA_API_URL=https://$2:8443
VELSTRA_API_CA=/etc/velstra/api-ca.pem
VELSTRA_TLS_CERT=/etc/velstra/tls/cert.pem
VELSTRA_TLS_KEY=/etc/velstra/tls/key.pem
VELSTRA_BOOTSTRAP_ADMIN=admin
VELSTRA_BOOTSTRAP_PASSWORD=only-for-this-test
SEED
# A rule of the machine's own. Nothing here may change it.
nft add table inet of-the-operator
nft 'add chain inet of-the-operator input { type filter hook input priority 0; policy accept; }'
nft add rule inet of-the-operator input tcp dport 7777 drop
IN
}
operators_table() { on "$1" nft list table inet of-the-operator; }
session() {
  local url
  url="https://$(in_url "$(address cp1)"):8443/api/v1/sessions"
  for _ in $(seq 60); do
    if curl -gfsS --cacert "$work/pki/ca.pem" -H 'Content-Type: application/json' \
      -d '{"username":"admin","password":"only-for-this-test"}' "$url" 2>/dev/null |
      jq -er .token >"$work/pki/token"; then chmod 600 "$work/pki/token"; return; fi
    sleep 1
  done
  echo "the first API did not come up" >&2
  return 1
}

docker build -q -t "$image" "$here" >/dev/null
mkdir "$work/pki"
(cd "$work/pki" && certificates)
docker network create --ipv6 --subnet "$net4.0/24" --subnet "$net6:/64" "$name" >/dev/null
for m in "${members[@]}" "$outsider"; do machine "$m"; done
sleep 4
for m in "${members[@]}"; do provision "$m"; done
for m in "${members[@]}"; do ssh-keyscan -t ed25519 "$(address "$m")" 2>/dev/null; done >"$work/known"
export VELSTRA_DEPLOY_KNOWN_HOSTS=$work/known
before=$(operators_table cp2)

inventory three cp1 cp2 cp3
inventory five cp1 cp2 cp3 cp4 cp5
on cp1 systemctl start etcd velstra-cloud-api velstra-cloud-controller
session

echo "== three control planes =="
check "first-member.sh" bash "$deploy/first-member.sh" "$work/three"
check "the other machine does not reach etcd on the first member" etcd_shut_to "$outsider" cp1
check "reconcile.sh grows the cell to three" reconcile three
check "the members are the three" members_are cp1 cp2 cp3
for m in cp1 cp2 cp3; do check "$m reaches etcd on all of them" etcd_open_to "$m" cp1 cp2 cp3; done
check "a machine outside the inventory does not" etcd_shut_to "$outsider" cp1 cp2 cp3
check "a machine that is to join later does not either" etcd_shut_to cp4 cp1 cp2 cp3
check "it does reach the API" reaches "$outsider" cp1 8443
check "and ssh" reaches "$outsider" cp1 22
for f in 4 6; do
  check "ping goes through on IPv$f" on "$outsider" ping -c 1 -W 3 "$(address cp1 $f)"
  check "and UDP, to the same port numbers too" udp_reaches "$outsider" cp1 2379 $f
done

echo "== which members are restarted =="
all=$(etcd_processes cp1 cp2 cp3)
check "a run that changes nothing goes through" reconcile three
check "and restarts none" test "$all" = "$(etcd_processes cp1 cp2 cp3)"

others=$(etcd_processes cp1 cp3) && one=$(etcd_processes cp2)
(cd "$work/pki" && certify cp2)
check "a run with a new certificate for cp2 goes through" reconcile three
check "and restarts cp2" not test "$one" = "$(etcd_processes cp2)"
check "and no other" test "$others" = "$(etcd_processes cp1 cp3)"

one=$(etcd_processes cp2)
on cp2 sh -c 'echo ETCD_LOG_LEVEL=debug >>/etc/default/etcd; systemctl restart etcd'
soon all_healthy >/dev/null 2>&1 || true
check "a run after somebody has changed the settings of cp2 goes through" reconcile three
check "and its etcd runs without the change" not on cp2 sh -c "tr '\\0' '\\n' </proc/\$(systemctl show -p MainPID --value etcd)/environ | grep LOG_LEVEL"
check "and no other was restarted" test "$others" = "$(etcd_processes cp1 cp3)"

others=$(etcd_processes cp1 cp2) && one=$(etcd_processes cp3)
(cd "$work/pki" && certify cp3)
# shellcheck disable=SC2016
instead_of cp3 /usr/bin/systemctl 'case "$*" in "restart etcd") touch /run/held; sleep 8; exit 1 ;; esac; exec /usr/bin/systemctl.real "$@"'
bash "$deploy/reconcile.sh" "$work/three" >/dev/null 2>&1 &
killed=$!
check "a run is killed when it has written the files of cp3" soon on cp3 test -e /run/held
kill -9 "$killed"
wait "$killed" 2>/dev/null || true
sleep 9
as_before cp3 /usr/bin/systemctl
check "and before it has restarted its etcd" test "$one" = "$(etcd_processes cp3)"
check "the next run goes through" reconcile three
check "and restarts cp3" not test "$one" = "$(etcd_processes cp3)"
check "and no other" test "$others" = "$(etcd_processes cp1 cp2)"

one=$(etcd_processes cp3)
on cp3 systemctl kill -s STOP etcd
check "a run with a member that does not answer goes through" reconcile three
check "and restarts that one" not test "$one" = "$(etcd_processes cp3)"
check "and no other" test "$others" = "$(etcd_processes cp1 cp2)"

python3 "$here/writer.py" "$work/pki/ca.pem" "$work/pki/token" "$work/stop" \
  "$(address cp1)" "$(address cp2)" "$(address cp3)" >"$work/writes" 2>&1 &
writer=$!

echo "== a control plane that is out of reach =="
rules() { for m in cp1 cp2 cp3; do on "$m" nft list ruleset 2>/dev/null | grep -v 'counter packets'; done; }
was=$(rules)
docker pause "$name-cp5" >/dev/null
check "reconcile.sh stops" not reconcile five
docker unpause "$name-cp5" >/dev/null
check "and has changed no member" members_are cp1 cp2 cp3
check "and no rule" test "$was" = "$(rules)"

echo "== one that fails half-way =="
instead_of cp3 /usr/sbin/nft 'echo no >&2; exit 1'
check "reconcile.sh stops" not reconcile five
check "and has changed no member" members_are cp1 cp2 cp3
check "all members are healthy" all_healthy
as_before cp3 /usr/sbin/nft
check "and every rule is what it was" test "$was" = "$(rules)"

echo "== one that fails after one that was killed =="
on cp3 sh -c 'nft delete table inet velstra-etcd-ports; rm -f /etc/velstra/etcd-ports.nft'
# shellcheck disable=SC2016  # these scripts expand on the machine
instead_of cp3 /usr/sbin/nft '/usr/sbin/nft.real "$@" || exit; case "$1" in -f) sleep 8 ;; esac'
bash "$deploy/reconcile.sh" "$work/three" >/dev/null 2>&1 &
killed=$!
check "the first one sets the rules on cp3" soon on cp3 nft.real list table inet velstra-etcd-ports
kill -9 "$killed"
wait "$killed" 2>/dev/null || true
sleep 9
as_before cp3 /usr/sbin/nft
# shellcheck disable=SC2016
instead_of cp3 /usr/sbin/nft '[ "$1" != -c ] || exit 1; exec /usr/sbin/nft.real "$@"'
check "the second one stops" not reconcile three
as_before cp3 /usr/sbin/nft
check "and cp3 is limited as it was before that one" etcd_shut_to "$outsider" cp3
check "also after its etcd was restarted" sh -c "docker exec '$name-cp3' systemctl restart etcd && docker exec '$name-cp3' nft list table inet velstra-etcd-ports"
soon all_healthy >/dev/null 2>&1 || true
check "one that is left alone goes through" reconcile three

echo "== no answer about the members =="
was=$(rules)
jq --arg outsider "$(address "$outsider")" '.etcd.allowFrom = [$outsider]' "$work/three" >"$work/three-and-other"
instead_of cp1 /usr/bin/etcdctl 'case "$*" in *"endpoint health"*) exit 1 ;; esac; exec /usr/bin/etcdctl.real "$@"'
check "reconcile.sh stops" not reconcile three-and-other
as_before cp1 /usr/bin/etcdctl
check "and has changed no rule" test "$was" = "$(rules)"

echo "== one that comes from an address nobody named =="
other=$([ "$family" = 6 ] && echo "$net6:77" || echo "$net4.77")
if [ "$family" = 6 ]; then on cp4 ip addr add "$other/64" dev eth0 nodad; else on cp4 ip addr add "$other/24" dev eth0; fi
on cp4 ip "-$family" route replace "$(address cp2)" dev eth0 src "$other"
check "reconcile.sh stops" not reconcile five
check "and names the address" sh -c "bash '$deploy/reconcile.sh' '$work/five' 2>&1 | grep -E '^cp4 reaches cp[0-9] from $other,.* etcd.allowFrom'"
jq --arg other "$other" '.etcd.allowFrom = [$other]' "$work/five" >"$work/five-and-other"
check "with the address in the inventory, it asks for the certificate" \
  sh -c "bash '$deploy/reconcile.sh' '$work/five-and-other' 2>&1 | grep -E '^cp4 reaches cp[0-9] from $other,.* certificate'"
check "and has changed no member" members_are cp1 cp2 cp3
(cd "$work/pki" && certify cp4 "$other")
check "with the address there as well it goes on" reconcile five-and-other
check "the members are the five" members_are cp1 cp2 cp3 cp4 cp5
check "and all of them are healthy" all_healthy
check "cp2 has turned cp4 away at no time" sh -c "! docker exec '$name-cp2' journalctl -u etcd -o cat | grep 'rejected connection' | grep -F '$other'"
on cp4 ip "-$family" route del "$(address cp2)" dev eth0
on cp4 ip addr del "$other/$([ "$family" = 6 ] && echo 64 || echo 24)" dev eth0

echo "== five control planes =="
check "a run without that address" reconcile five
for m in "${members[@]}"; do check "$m reaches etcd on all of them" etcd_open_to "$m" "${members[@]}"; done
check "a machine outside the inventory does not" etcd_shut_to "$outsider" "${members[@]}"

echo "== back to three =="
for m in cp4 cp5; do
  id=$(etcdctl member list | awk -F', ' -v name="$m" '$3 == name { print $1 }')
  check "$m leaves" etcdctl member remove "$id"
  on "$m" systemctl disable --now etcd velstra-cloud-api velstra-cloud-controller velstra-cloud-nodeagent >/dev/null 2>&1
  soon all_healthy >/dev/null 2>&1 || true
done
check "reconcile.sh with three" reconcile three
check "the members are the three" members_are cp1 cp2 cp3
check "those that left reach etcd no more" etcd_shut_to cp4 cp1 cp2 cp3

touch "$work/stop"
check "the cell took writes all the time, and lost none" wait "$writer"
sed 's/^/      /' "$work/writes"
rm "$work/stop"

echo "== restarts =="
docker restart -t 20 "$name-cp2" >/dev/null
check "cp2 is a member again after a boot" soon all_healthy
check "the rules are there again" etcd_shut_to "$outsider" cp2
check "they were there before etcd was" on cp2 sh -c 'systemctl show etcd -p ExecStartPre | grep -q etcd-ports'
on cp3 systemctl restart nftables
check "they are there after nftables was restarted" etcd_shut_to "$outsider" cp3
on cp3 systemctl reload nftables
check "and after it was reloaded" etcd_shut_to "$outsider" cp3
on cp3 systemctl stop nftables
check "and after it was stopped" etcd_shut_to "$outsider" cp3
check "the machine's own rules are untouched" test "$before" = "$(operators_table cp1)"

echo "== the way out =="
way_out=$(sed -n 's/^\(sudo sh -c .*velstra-etcd-ports.*\)$/\1/p' "$here/../../docs/control-plane-membership.md" | head -1)
check "the handbook has the command" test -n "$way_out"
on cp2 sh -c "${way_out#sudo }" || true
check "after it, everybody reaches etcd" etcd_open_to "$outsider" cp2
on cp2 systemctl restart etcd
check "also after a restart" soon etcd_open_to "$outsider" cp2
soon all_healthy >/dev/null 2>&1 || true
check "the next run of reconcile.sh limits it again" reconcile three
check "and it does" etcd_shut_to "$outsider" cp2

if [ "$failed" != 0 ]; then echo "something above does not hold"; exit 1; fi
echo "all of it holds"
