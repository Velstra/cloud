#!/usr/bin/env bash
# Reconcile a production Velstra control-plane quorum from a declarative inventory.
set -euo pipefail

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$here/lib.sh"
load_inventory "${1:-}"

controls=$(jq -er '.controlPlanes | length' "$inventory")
if (( controls < 3 || controls % 2 == 0 )); then
  echo "controlPlanes must contain the complete odd quorum of at least three members" >&2
  exit 1
fi
store_endpoints=$(jq -r --arg scheme "$etcd_scheme" '[.controlPlanes[] | $scheme + "://" + .address + ":2379"] | join(",")' "$inventory")
cluster=$(jq -r --arg scheme "$etcd_scheme" '[.controlPlanes[] | .name + "=" + $scheme + "://" + .address + ":2380"] | join(",")' "$inventory")

declare -A added_members=()
rollback_added_members() {
  local name id
  set +e
  trap '' HUP INT TERM PIPE
  for name in "${!added_members[@]}"; do
    id=${added_members[$name]}
    echo "rolling back etcd member $name ($id)" >&2
    remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member remove '$id'" >/dev/null 2>&1 || true
    remote "$name" "${root}systemctl stop etcd" >/dev/null 2>&1 || true
  done
}
trap 'rc=$?; if (( rc != 0 )); then rollback_added_members; fi' EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

echo "== preflight =="
while IFS= read -r node; do
  preflight "$node"
done < <(jq -r '.controlPlanes[].name' "$inventory")

if [[ "$etcd_scheme" == https ]]; then
  echo "== install etcd mTLS identities =="
  while IFS= read -r node; do
    install_etcd_identity "$node"
  done < <(jq -r '.controlPlanes[].name' "$inventory")
fi

members=$(remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member list -w json")
while IFS=$'\t' read -r member_name peer; do
  [[ -n "$peer" ]] || continue
  expected=$(jq -r --arg peer "$peer" --arg scheme "$etcd_scheme" '.controlPlanes[] | select(($scheme + "://" + .address + ":2380") == $peer) | .name' "$inventory")
  if [[ -z "$expected" ]]; then
    echo "running etcd member ${member_name:-<unstarted>} at $peer is absent from inventory; refusing an implicit removal" >&2
    exit 1
  fi
  if [[ -n "$member_name" && "$member_name" != "$expected" ]]; then
    echo "etcd peer $peer is named $member_name, inventory calls it $expected" >&2
    exit 1
  fi
done < <(jq -r '.members[] | [.name, .peerURLs[0]] | @tsv' <<<"$members")

# Package installation may have already initialized a standalone etcd database.
# Never silently reuse or erase that identity when admitting a new member.
while IFS=$'\t' read -r name address; do
  peer="$etcd_scheme://$address:2380"
  if ! jq -e --arg peer "$peer" 'any(.members[]; .peerURLs | index($peer))' <<<"$members" >/dev/null; then
    if ! remote "$name" "${root}test ! -d /var/lib/etcd/default/member"; then
      echo "$name has an existing etcd data directory but is not a member of this cluster; provision a clean data directory after backing up and verifying the old store" >&2
      exit 1
    fi
  fi
done < <(jq -r '.controlPlanes[] | [.name,.address] | @tsv' "$inventory")

echo "== snapshot before membership changes =="
snapshot_store "$leader" "$etcd_scheme://$leader_address:2379" pre-control-plane-join

echo "== reconcile membership and local etcd configuration =="
while IFS=$'\t' read -r name address; do
  peer="$etcd_scheme://$address:2380"
  members=$(remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member list -w json")
  existing_id=$(jq -r --arg peer "$peer" '.members[]? | select(.peerURLs | index($peer)) | .ID // empty' <<<"$members")
  if [[ -z "$existing_id" ]]; then
    # A just-promoted member may need a short period before etcd's strict
    # reconfiguration health gate admits the next learner. A lost response is
    # also possible: inspect membership before every retry to avoid duplicates.
    for attempt in $(seq 1 15); do
      if remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member add '$name' --learner --peer-urls='$peer' -w json" >/dev/null; then break; fi
      members=$(remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member list -w json")
      if jq -e --arg peer "$peer" 'any(.members[]; .peerURLs | index($peer))' <<<"$members" >/dev/null; then break; fi
      (( attempt < 15 )) || { echo "could not admit learner $name" >&2; exit 1; }
      sleep 2
    done
    # JSON represents the uint64 member ID as a decimal number, while
    # `member remove` accepts the hexadecimal spelling printed by the normal
    # member list. Keep that exact spelling so rollback really can remove a
    # half-admitted voter.
    added_members[$name]=$(remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member list | awk -F, -v peer='$peer' '\$4 ~ peer { gsub(/ /, \"\", \$1); print \$1 }'")
    [[ -n "${added_members[$name]}" ]]
  fi

  members_for_start=$(remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member list -w json")
  initial_cluster=$(jq -r --argjson members "$members_for_start" --arg scheme "$etcd_scheme" '
    [.controlPlanes[] | . as $node |
      select(any($members.members[]; .peerURLs | index($scheme + "://" + $node.address + ":2380"))) |
      .name + "=" + $scheme + "://" + .address + ":2380"] | join(",")
  ' "$inventory")
  env_file=$(mktemp)
  etcd_settings "$name" "$initial_cluster" >"$env_file"
  start_etcd "$name" "$env_file"
  rm -f "$env_file"
  # A learner catches up without changing quorum. Promotion can be refused
  # until its Raft log is current; retry only that bounded, idempotent step.
  member_id=$(remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member list | awk -F, -v peer='$peer' '\$4 ~ peer { gsub(/ /, \"\", \$1); print \$1 }'")
  learner=$(remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member list -w json" | jq -r --arg peer "$peer" '.members[] | select(.peerURLs | index($peer)) | .isLearner // false')
  if [[ "$learner" == true ]]; then
    for attempt in $(seq 1 60); do
      if remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member promote '$member_id'"; then break; fi
      (( attempt < 60 )) || { echo "learner $name did not catch up" >&2; exit 1; }
      sleep 1
    done
  fi
done < <(jq -r '.controlPlanes[] | [.name,.address] | @tsv' "$inventory")

# Every member votes and serves. What follows writes them into the seeds, and an
# API that fails to restart is no reason to take voters away again: the seeds
# would go on naming them. Fix that machine and run this again.
added_members=()
echo "== publish all client endpoints and roll control-plane services =="
while IFS= read -r name; do
  publish_store "$name" "$store_endpoints" "$cluster"
done < <(jq -r '.controlPlanes[].name' "$inventory")

if jq -e '.api.nodeRegistration != null' "$inventory" >/dev/null; then
  echo "== register control-plane node agents =="
  python3 "$here/register-nodes.py" "$inventory"
else
  echo "== verify control-plane node agents =="
  while IFS= read -r name; do
    remote "$name" "${root}systemctl is-active --quiet velstra-cloud-nodeagent && (${root}test -s /etc/velstra/node-token || ${root}test -s /var/lib/velstra/node-token)" || {
      echo "$name has no running, credentialed node agent; configure api.nodeRegistration" >&2
      exit 1
    }
  done < <(jq -r '.controlPlanes[].name' "$inventory")
fi

echo "== verify quorum and replicas =="
health_endpoints=$store_endpoints
remote "$leader" "$etcdctl etcdctl --endpoints=$health_endpoints endpoint health"
while IFS=$'\t' read -r name address; do
  api_ready "$name" 1
  remote "$name" "systemctl is-active --quiet velstra-cloud-controller"
  echo "$name ($address) is ready"
done < <(jq -r '.controlPlanes[] | [.name,.address] | @tsv' "$inventory")

trap - EXIT HUP INT TERM
echo "control-plane cluster converged"
