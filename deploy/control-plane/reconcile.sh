#!/usr/bin/env bash
# Reconcile a production Velstra control-plane quorum from a declarative inventory.
set -euo pipefail

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
inventory=${1:-}
[[ -n "$inventory" ]] || { echo "usage: $0 INVENTORY.json" >&2; exit 2; }
[[ -s "$inventory" ]] || { echo "inventory does not exist: $inventory" >&2; exit 2; }

for tool in jq ssh scp openssl; do
  command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 1; }
done

controls=$(jq -er '.controlPlanes | length' "$inventory")
if (( controls < 3 || controls % 2 == 0 )); then
  echo "controlPlanes must contain the complete odd quorum of at least three members" >&2
  exit 1
fi
jq -e '
  (.cell | type == "string" and length > 0) and
  (.region | type == "string" and length > 0) and
  (all(.controlPlanes[];
    (.name | type == "string" and test("^[a-z0-9][a-z0-9-]*$")) and
    (.address | type == "string" and test("^[A-Za-z0-9._-]+$")) and
    (.sshAddress | type == "string" and test("^[A-Za-z0-9._-]+$")))) and
  ([.controlPlanes[].name] | length == (unique | length)) and
  ([.controlPlanes[].address] | length == (unique | length))
' "$inventory" >/dev/null || { echo "invalid or duplicate control-plane inventory" >&2; exit 1; }

ssh_user=${VELSTRA_DEPLOY_SSH_USER:-$(jq -r '.ssh.user // "root"' "$inventory")}
ssh_key=${VELSTRA_DEPLOY_SSH_KEY:-$(jq -r '.ssh.privateKey // empty' "$inventory")}
[[ -n "$ssh_key" && -s "$ssh_key" ]] || {
  echo "set ssh.privateKey or VELSTRA_DEPLOY_SSH_KEY to a readable private key" >&2
  exit 1
}
ssh_opts=(-F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o ServerAliveInterval=10 -o ServerAliveCountMax=3 -i "$ssh_key")
if [[ -n "${VELSTRA_DEPLOY_KNOWN_HOSTS:-}" ]]; then
  ssh_opts+=(-o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$VELSTRA_DEPLOY_KNOWN_HOSTS")
fi

field() {
  jq -er --arg name "$1" --arg field "$2" \
    '.controlPlanes[] | select(.name == $name) | .[$field]' "$inventory"
}
remote() {
  local host
  host=$(field "$1" sshAddress)
  shift
  ssh -n "${ssh_opts[@]}" "$ssh_user@$host" "set -e; $*"
}
remote_stdin() {
  local host
  host=$(field "$1" sshAddress)
  shift
  ssh "${ssh_opts[@]}" "$ssh_user@$host" "set -e; $*"
}
copy_to() {
  local host=$1 source=$2 target=$3
  host=$(field "$host" sshAddress)
  scp "${ssh_opts[@]}" "$source" "$ssh_user@$host:$target"
}
as_root() {
  if [[ "$ssh_user" == root ]]; then printf '%s' ''; else printf '%s' 'sudo '; fi
}
root=$(as_root)

leader=$(jq -r '.controlPlanes[0].name' "$inventory")
leader_address=$(field "$leader" address)
api_ca_path=$(jq -r '.api.caPath // "/etc/velstra/api-ca.pem"' "$inventory")
[[ "$api_ca_path" =~ ^/[A-Za-z0-9_./-]+$ ]] || { echo "invalid api.caPath" >&2; exit 1; }
etcd_scheme=$(jq -r '.etcd.scheme // "https"' "$inventory")
case "$etcd_scheme" in
  https) ;;
  http)
    jq -e '.etcd.allowPlaintext == true' "$inventory" >/dev/null || {
      echo "plaintext etcd requires etcd.allowPlaintext=true; production defaults to mTLS" >&2
      exit 1
    }
    ;;
  *) echo "etcd.scheme must be https or http" >&2; exit 1 ;;
esac
store_endpoints=$(jq -r --arg scheme "$etcd_scheme" '[.controlPlanes[] | $scheme + "://" + .address + ":2379"] | join(",")' "$inventory")
cluster=$(jq -r --arg scheme "$etcd_scheme" '[.controlPlanes[] | .name + "=" + $scheme + "://" + .address + ":2380"] | join(",")' "$inventory")
etcdctl="${root}env ETCDCTL_API=3"
if [[ "$etcd_scheme" == https ]]; then
  etcd_ca=$(jq -er '.etcd.ca' "$inventory")
  [[ -s "$etcd_ca" ]] || { echo "missing etcd CA: $etcd_ca" >&2; exit 1; }
  etcdctl+=' ETCDCTL_CACERT=/etc/velstra/etcd/ca.pem ETCDCTL_CERT=/etc/velstra/etcd/cert.pem ETCDCTL_KEY=/etc/velstra/etcd/key.pem'
fi

declare -A added_members=()
rollback_added_members() {
  local name id
  for name in "${!added_members[@]}"; do
    id=${added_members[$name]}
    echo "rolling back etcd member $name ($id)" >&2
    remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 member remove '$id'" >/dev/null 2>&1 || true
    remote "$name" "${root}systemctl stop etcd" >/dev/null 2>&1 || true
  done
}
trap 'rc=$?; if (( rc != 0 )); then rollback_added_members; fi' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

echo "== preflight =="
while IFS= read -r node; do
  # Membership changes must not precede package installation. A missing API
  # unit used to admit healthy voters and only fail when replicas were rolled,
  # leaving a quorum whose new nodes could not serve requests or register.
  remote "$node" "id etcd >/dev/null && command -v etcdctl >/dev/null && command -v curl >/dev/null && test -s $api_ca_path && test -s /etc/velstra/node.env && grep -Eq '^VELSTRA_ROLES=.*control-plane' /etc/velstra/node.env && command -v velstra-cloud-api >/dev/null && command -v velstra-cloud-controller >/dev/null && command -v velstra-cloud-nodeagent >/dev/null && systemctl cat velstra-cloud-api.service velstra-cloud-controller.service velstra-cloud-nodeagent.service >/dev/null"
done < <(jq -r '.controlPlanes[].name' "$inventory")

if [[ "$etcd_scheme" == https ]]; then
  echo "== install etcd mTLS identities =="
  while IFS=$'\t' read -r node node_cert node_key; do
    [[ -s "$node_cert" ]] || { echo "missing etcd certificate for $node: $node_cert" >&2; exit 1; }
    [[ -s "$node_key" ]] || { echo "missing etcd private key for $node: $node_key" >&2; exit 1; }
    openssl verify -purpose sslserver -CAfile "$etcd_ca" "$node_cert" >/dev/null
    openssl verify -purpose sslclient -CAfile "$etcd_ca" "$node_cert" >/dev/null
    cert_pub=$(openssl x509 -in "$node_cert" -pubkey -noout | openssl pkey -pubin -outform der | sha256sum | cut -d' ' -f1)
    key_pub=$(openssl pkey -in "$node_key" -pubout -outform der | sha256sum | cut -d' ' -f1)
    [[ "$cert_pub" == "$key_pub" ]] || { echo "etcd certificate and key do not match for $node" >&2; exit 1; }
    copy_to "$node" "$etcd_ca" /tmp/velstra-etcd-ca.pem
    copy_to "$node" "$node_cert" /tmp/velstra-etcd-cert.pem
    copy_to "$node" "$node_key" /tmp/velstra-etcd-key.pem
    # The package ships /etc/velstra as 0700 root, and etcd runs as its own user:
    # with that alone it is refused its own certificates. The group may pass
    # through the directory and cannot list it; every credential in it has its
    # own mode as well.
    remote "$node" "${root}chgrp etcd /etc/velstra; ${root}chmod 0710 /etc/velstra; ${root}install -d -o etcd -g etcd -m 0700 /etc/velstra/etcd; ${root}install -o etcd -g etcd -m 0644 /tmp/velstra-etcd-ca.pem /etc/velstra/etcd/ca.pem; ${root}install -o etcd -g etcd -m 0644 /tmp/velstra-etcd-cert.pem /etc/velstra/etcd/cert.pem; ${root}install -o etcd -g etcd -m 0600 /tmp/velstra-etcd-key.pem /etc/velstra/etcd/key.pem; rm -f /tmp/velstra-etcd-{ca,cert,key}.pem"
  done < <(jq -r '.controlPlanes[] | [.name,.etcdCertificate,.etcdPrivateKey] | @tsv' "$inventory")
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
remote "$leader" "${root}mkdir -p /var/lib/velstra/store-backups; snap=/tmp/pre-control-plane-join-\$(date +%s%N).db; $etcdctl etcdctl --endpoints=$etcd_scheme://$leader_address:2379 snapshot save \"\$snap\" >/dev/null; ${root}mv \"\$snap\" /var/lib/velstra/store-backups/"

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
  cat >"$env_file" <<EOF
ETCD_NAME=$name
ETCD_DATA_DIR=/var/lib/etcd/default
ETCD_LISTEN_PEER_URLS=$peer
ETCD_INITIAL_ADVERTISE_PEER_URLS=$peer
ETCD_LISTEN_CLIENT_URLS=$etcd_scheme://127.0.0.1:2379,$etcd_scheme://$address:2379
ETCD_ADVERTISE_CLIENT_URLS=$etcd_scheme://$address:2379
ETCD_INITIAL_CLUSTER=$initial_cluster
ETCD_INITIAL_CLUSTER_STATE=existing
ETCD_INITIAL_CLUSTER_TOKEN=velstra-cloud
ETCD_AUTO_COMPACTION_MODE=periodic
ETCD_AUTO_COMPACTION_RETENTION=1h
ETCD_QUOTA_BACKEND_BYTES=8589934592
EOF
  if [[ "$etcd_scheme" == https ]]; then
    cat >>"$env_file" <<'EOF'
ETCD_CERT_FILE=/etc/velstra/etcd/cert.pem
ETCD_KEY_FILE=/etc/velstra/etcd/key.pem
ETCD_TRUSTED_CA_FILE=/etc/velstra/etcd/ca.pem
ETCD_CLIENT_CERT_AUTH=true
ETCD_PEER_CERT_FILE=/etc/velstra/etcd/cert.pem
ETCD_PEER_KEY_FILE=/etc/velstra/etcd/key.pem
ETCD_PEER_TRUSTED_CA_FILE=/etc/velstra/etcd/ca.pem
ETCD_PEER_CLIENT_CERT_AUTH=true
EOF
  fi
  copy_to "$name" "$env_file" /tmp/velstra-etcd.env
  rm -f "$env_file"
  remote "$name" "${root}install -o root -g root -m 0644 /tmp/velstra-etcd.env /etc/default/etcd; rm -f /tmp/velstra-etcd.env; ${root}systemctl enable etcd; timeout 45s ${root}systemctl restart etcd; for i in \$(seq 1 30); do $etcdctl etcdctl --command-timeout=1s --endpoints=$etcd_scheme://$address:2379 endpoint status >/dev/null 2>&1 && exit 0; sleep 1; done; exit 1"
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

echo "== publish all client endpoints and roll control-plane services =="
while IFS= read -r name; do
  remote_stdin "$name" "${root}bash -s" <<REMOTE
set -euo pipefail
seed=/etc/velstra/node.env
sed -i 's|^ETCD_INITIAL_CLUSTER=.*|ETCD_INITIAL_CLUSTER=$cluster|' /etc/default/etcd
tmp=\$(mktemp)
awk '!/^VELSTRA_STORE=/ && !/^VELSTRA_STORE_CA=/ && !/^VELSTRA_STORE_CERT=/ && !/^VELSTRA_STORE_KEY=/' "\$seed" >"\$tmp"
printf '%s\n' 'VELSTRA_STORE=$store_endpoints' >>"\$tmp"
$(if [[ "$etcd_scheme" == https ]]; then cat <<'EOF'
printf '%s\n' 'VELSTRA_STORE_CA=/etc/velstra/etcd/ca.pem' >>"$tmp"
printf '%s\n' 'VELSTRA_STORE_CERT=/etc/velstra/etcd/cert.pem' >>"$tmp"
printf '%s\n' 'VELSTRA_STORE_KEY=/etc/velstra/etcd/key.pem' >>"$tmp"
EOF
fi)
install -o root -g root -m 0644 "\$tmp" "\$seed"
rm -f "\$tmp"
systemctl enable velstra-cloud-api velstra-cloud-controller
systemctl restart velstra-cloud-api
for i in \$(seq 1 30); do curl --cacert $api_ca_path -fsS https://localhost:8443/readyz >/dev/null 2>&1 && break; sleep 1; done
curl --cacert $api_ca_path -fsS https://localhost:8443/readyz >/dev/null
systemctl restart velstra-cloud-controller
REMOTE
done < <(jq -r '.controlPlanes[].name' "$inventory")

# Membership and serving API replicas have converged. A later agent
# registration error is retryable; removing healthy voters here would turn an
# identity problem into a quorum problem and strand a partly registered node.
added_members=()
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
  remote "$name" "curl --cacert $api_ca_path -fsS https://localhost:8443/readyz >/dev/null; systemctl is-active --quiet velstra-cloud-controller"
  echo "$name ($address) is ready"
done < <(jq -r '.controlPlanes[] | [.name,.address] | @tsv' "$inventory")

added_members=()
trap - EXIT INT TERM
echo "control-plane cluster converged"
