# shellcheck shell=bash
# What first-member.sh and reconcile.sh both do to a control plane. Sourced.
#
# One copy, because the two have to leave a machine in the same state: the
# reconciler takes over the member the other script made.

# load_inventory FILE: check it, and set what the functions below read.
load_inventory() {
  inventory=${1:-}
  [[ -n "$inventory" ]] || { echo "usage: $0 INVENTORY.json" >&2; exit 2; }
  [[ -s "$inventory" ]] || { echo "inventory does not exist: $inventory" >&2; exit 2; }
  local tool
  for tool in jq ssh openssl python3; do
    command -v "$tool" >/dev/null || { echo "missing tool: $tool" >&2; exit 1; }
  done
  jq -e '
    def address: type == "string" and
      (test("^[0-9]{1,3}([.][0-9]{1,3}){3}$") or test("^[0-9A-Fa-f:]*:[0-9A-Fa-f:.]*$"));
    def range: type == "string" and (sub("/[0-9]{1,3}$"; "") | address);
    (.cell | type == "string" and length > 0) and
    (.region | type == "string" and length > 0) and
    (all(.controlPlanes[];
      (.name | type == "string" and test("^[a-z0-9][a-z0-9-]*$")) and
      (.address | address) and
      (.sshAddress | address or (type == "string" and test("^[A-Za-z0-9._-]+$"))))) and
    (.etcd.allowFrom // [] | type == "array" and all(.[]; range)) and
    ([.controlPlanes[].name] | length == (unique | length)) and
    ([.controlPlanes[].address] | length == (unique | length))
  ' "$inventory" >/dev/null || { echo "invalid or duplicate control-plane inventory. Each address has to be an IPv4 or IPv6 address, because etcd listens on no name" >&2; exit 1; }

  ssh_user=${VELSTRA_DEPLOY_SSH_USER:-$(jq -r '.ssh.user // "root"' "$inventory")}
  local ssh_key=${VELSTRA_DEPLOY_SSH_KEY:-$(jq -r '.ssh.privateKey // empty' "$inventory")}
  [[ -n "$ssh_key" && -s "$ssh_key" ]] || {
    echo "set ssh.privateKey or VELSTRA_DEPLOY_SSH_KEY to a readable private key" >&2
    exit 1
  }
  ssh_opts=(-F /dev/null -o BatchMode=yes -o StrictHostKeyChecking=accept-new -o ConnectTimeout=10 -o ServerAliveInterval=10 -o ServerAliveCountMax=3 -i "$ssh_key")
  if [[ -n "${VELSTRA_DEPLOY_KNOWN_HOSTS:-}" ]]; then
    ssh_opts+=(-o StrictHostKeyChecking=yes -o "UserKnownHostsFile=$VELSTRA_DEPLOY_KNOWN_HOSTS")
  fi
  root=
  [[ "$ssh_user" == root ]] || root='sudo '

  leader=$(jq -r '.controlPlanes[0].name' "$inventory")
  leader_host=$(url_host "$leader")
  api_ca_path=$(jq -r '.api.caPath // "/etc/velstra/api-ca.pem"' "$inventory")
  [[ "$api_ca_path" =~ ^/[A-Za-z0-9_./-]+$ ]] || { echo "invalid api.caPath" >&2; exit 1; }
  etcd_scheme=$(jq -r '.etcd.scheme // "https"' "$inventory")
  etcdctl="${root}env ETCDCTL_API=3"
  case "$etcd_scheme" in
    https)
      etcd_ca=$(jq -er '.etcd.ca' "$inventory")
      [[ -s "$etcd_ca" ]] || { echo "missing etcd CA: $etcd_ca" >&2; exit 1; }
      etcdctl+=' ETCDCTL_CACERT=/etc/velstra/etcd/ca.pem ETCDCTL_CERT=/etc/velstra/etcd/cert.pem ETCDCTL_KEY=/etc/velstra/etcd/key.pem'
      ;;
    http)
      jq -e '.etcd.allowPlaintext == true' "$inventory" >/dev/null || {
        echo "plaintext etcd requires etcd.allowPlaintext=true; production defaults to mTLS" >&2
        exit 1
      }
      ;;
    *) echo "etcd.scheme must be https or http" >&2; exit 1 ;;
  esac
}

field() {
  jq -er --arg name "$1" --arg field "$2" \
    '.controlPlanes[] | select(.name == $name) | .[$field]' "$inventory"
}
# url_host NODE: its address as a URL has it, which is in brackets for IPv6.
url_host() {
  local address
  address=$(field "$1" address)
  if [[ "$address" == *:* ]]; then echo "[$address]"; else echo "$address"; fi
}
peer_url() { echo "$etcd_scheme://$(url_host "$1"):2380"; }
# member_id PEER_URL: its ID in hexadecimal, as `member remove` and `member
# promote` take it. JSON has the uint64 as a decimal number.
member_id() {
  remote "$leader" "$etcdctl etcdctl --endpoints=$etcd_scheme://$leader_host:2379 member list" |
    awk -F', ' -v peer="$1" '$4 == peer { print $1 }'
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
# put NODE SOURCE TARGET OWNER MODE: a file with its mode from the first byte.
# Not by way of /tmp, where a key was readable by every account on the machine
# until it had been moved.
put() {
  remote_stdin "$1" "${root}install -o $4 -g $4 -m $5 /dev/stdin $3" <"$2"
}

# preflight NODE: everything the later steps use is there. Membership must not
# change before this has passed. A missing API unit used to admit healthy voters
# and only fail when replicas were rolled, leaving a quorum whose new nodes
# could not serve requests or register.
preflight() {
  remote "$1" "id etcd >/dev/null && command -v etcdctl >/dev/null && test -x /usr/sbin/nft && command -v ip >/dev/null && command -v curl >/dev/null && ${root}test -s $api_ca_path && ${root}test -s /etc/velstra/node.env && ${root}grep -Eq '^VELSTRA_ROLES=.*control-plane' /etc/velstra/node.env && command -v velstra-cloud-api >/dev/null && command -v velstra-cloud-controller >/dev/null && command -v velstra-cloud-nodeagent >/dev/null && systemctl cat velstra-cloud-api.service velstra-cloud-controller.service velstra-cloud-nodeagent.service >/dev/null" || {
    echo "$1 is not ready: it needs the packages, a control-plane seed and $api_ca_path" >&2
    return 1
  }
}

# install_etcd_identity NODE: verify its certificate here, then put it there.
install_etcd_identity() {
  local node=$1 cert key address cert_pub key_pub
  cert=$(field "$node" etcdCertificate)
  key=$(field "$node" etcdPrivateKey)
  address=$(field "$node" address)
  [[ -s "$cert" ]] || { echo "missing etcd certificate for $node: $cert" >&2; return 1; }
  [[ -s "$key" ]] || { echo "missing etcd private key for $node: $key" >&2; return 1; }
  openssl verify -purpose sslserver -CAfile "$etcd_ca" "$cert" >/dev/null
  openssl verify -purpose sslclient -CAfile "$etcd_ca" "$cert" >/dev/null
  # Found here, it is one line. Found by etcd, it is a member that never joins.
  openssl x509 -in "$cert" -noout -checkip "$address" | grep -q 'does match' || {
    echo "the etcd certificate for $node does not name $address" >&2
    return 1
  }
  cert_pub=$(openssl x509 -in "$cert" -pubkey -noout | openssl pkey -pubin -outform der | sha256sum | cut -d' ' -f1)
  key_pub=$(openssl pkey -in "$key" -pubout -outform der | sha256sum | cut -d' ' -f1)
  [[ "$cert_pub" == "$key_pub" ]] || { echo "etcd certificate and key do not match for $node" >&2; return 1; }
  # The package ships /etc/velstra as 0700 root, and etcd runs as its own user:
  # with that alone it is refused its own certificates. The group may pass
  # through the directory and cannot list it; every credential in it has its
  # own mode as well.
  remote "$node" "${root}chgrp etcd /etc/velstra; ${root}chmod 0710 /etc/velstra; ${root}install -d -o etcd -g etcd -m 0700 /etc/velstra/etcd"
  put "$node" "$etcd_ca" /etc/velstra/etcd/ca.pem etcd 0644
  put "$node" "$cert" /etc/velstra/etcd/cert.pem etcd 0644
  put "$node" "$key" /etc/velstra/etcd/key.pem etcd 0600
}

# etcd_settings NODE INITIAL_CLUSTER: its /etc/default/etcd, on stdout.
etcd_settings() {
  local name=$1 cluster=$2 host peer
  host=$(url_host "$name")
  peer=$(peer_url "$name")
  cat <<EOF_SETTINGS
ETCD_NAME=$name
ETCD_DATA_DIR=/var/lib/etcd/default
ETCD_LISTEN_PEER_URLS=$peer
ETCD_INITIAL_ADVERTISE_PEER_URLS=$peer
ETCD_LISTEN_CLIENT_URLS=$etcd_scheme://127.0.0.1:2379,$etcd_scheme://$host:2379
ETCD_ADVERTISE_CLIENT_URLS=$etcd_scheme://$host:2379
ETCD_INITIAL_CLUSTER=$cluster
ETCD_INITIAL_CLUSTER_STATE=existing
ETCD_INITIAL_CLUSTER_TOKEN=velstra-cloud
ETCD_AUTO_COMPACTION_MODE=periodic
ETCD_AUTO_COMPACTION_RETENTION=1h
ETCD_QUOTA_BACKEND_BYTES=8589934592
EOF_SETTINGS
  [[ "$etcd_scheme" == https ]] || return 0
  # Not for etcd, which reads the files. It says which ones a process began with.
  echo "VELSTRA_ETCD_IDENTITY=$(cat "$etcd_ca" "$(field "$name" etcdCertificate)" | sha256sum | cut -d' ' -f1)"
  cat <<'EOF_SETTINGS'
ETCD_CERT_FILE=/etc/velstra/etcd/cert.pem
ETCD_KEY_FILE=/etc/velstra/etcd/key.pem
ETCD_TRUSTED_CA_FILE=/etc/velstra/etcd/ca.pem
ETCD_CLIENT_CERT_AUTH=true
ETCD_PEER_CERT_FILE=/etc/velstra/etcd/cert.pem
ETCD_PEER_KEY_FILE=/etc/velstra/etcd/key.pem
ETCD_PEER_TRUSTED_CA_FILE=/etc/velstra/etcd/ca.pem
ETCD_PEER_CLIENT_CERT_AUTH=true
EOF_SETTINGS
}

# etcd_runs_with NODE SETTINGS_FILE: the process that runs there was started with
# exactly these, and it answers. The process is asked and not the files, which are
# newer than it is when a run was killed between writing and restarting. The initial
# cluster does not count: only the first start of a member reads it.
etcd_runs_with() {
  remote_stdin "$1" "${root}bash -s -- '$(base64 -w0 <"$2")'" <<'EOF_RUNS' || return
set -euo pipefail
pid=$(systemctl show -p MainPID --value etcd)
[[ "${pid:-0}" != 0 ]]
relevant() { { grep -E '^(ETCD_|VELSTRA_ETCD_|DAEMON_ARGS=)' || true; } | { grep -v '^ETCD_INITIAL_CLUSTER=' || true; } | sort; }
running=$(tr '\0' '\n' <"/proc/$pid/environ" | relevant)
# What the unit sets itself, and over it the settings, as systemd does it.
wanted=$({ systemctl show -p Environment --value etcd | tr ' ' '\n'; base64 -d <<<"$1"; } |
  awk -F= 'NF { value[$1] = $0 } END { for (name in value) print value[name] }' | relevant)
[[ "$running" == "$wanted" ]]
EOF_RUNS
  etcd_answers "$1" 3
}

# etcd_answers NODE TRIES
etcd_answers() {
  remote "$1" "for i in \$(seq 1 $2); do $etcdctl etcdctl --command-timeout=1s --endpoints='$etcd_scheme://$(url_host "$1"):2379' endpoint status >/dev/null 2>&1 && exit 0; sleep 1; done; exit 1"
}

# start_etcd NODE SETTINGS_FILE: apply them and wait until it answers. One that runs
# with them already is left alone: while a member restarts, requests may fail.
start_etcd() {
  put "$1" "$2" /etc/default/etcd root 0644 || return
  if etcd_runs_with "$1" "$2"; then
    remote "$1" "${root}systemctl enable --quiet etcd"
    echo "etcd on $1 runs with these settings already"
    return
  fi
  echo "restarting etcd on $1"
  remote "$1" "${root}systemctl enable etcd; timeout 45s ${root}systemctl restart etcd" || return
  etcd_answers "$1" 30
}

# snapshot_store NODE ENDPOINT NAME [ETCDCTL]: into the node's store-backups.
snapshot_store() {
  local ctl=${4:-$etcdctl}
  remote "$1" "${root}mkdir -p /var/lib/velstra/store-backups; snap=/var/lib/velstra/store-backups/$3-\$(date +%s%N).db; $ctl etcdctl --endpoints=$2 snapshot save \"\$snap\" >/dev/null; ${root}chmod 0600 \"\$snap\"; echo \"$1:\$snap\""
}

# api_ready NODE TRIES: its own API answers over TLS, on the port the seed gives
# loopback. That is the first address's port unless one of them is loopback or
# every address; the API works it out the same way. As root, because the seed and
# the CA are in a directory that lets nobody else in.
api_ready() {
  remote_stdin "$1" "${root}bash -s -- $api_ca_path $2" <<'EOF_READY'
port=$(awk -F= '
  /^VELSTRA_LISTEN=/ { list = $2 }
  END {
    n = split(list, address, ",")
    for (i = 1; i <= n; i++) {
      gsub(/[ \t"\047]/, "", address[i])
      p = address[i]; sub(/.*:/, "", p)
      if (port == "") port = p
      if (address[i] ~ /^(0\.0\.0\.0|127\.0\.0\.1|localhost|\[::\]|\[::1\]):/) { port = p; break }
    }
    print (port == "" ? "8443" : port)
  }' /etc/velstra/node.env)
for i in $(seq 1 "$2"); do
  curl --cacert "$1" -fsS "https://localhost:$port/readyz" >/dev/null 2>&1 && exit 0
  sleep 1
done
curl --cacert "$1" -fsS "https://localhost:$port/readyz" >/dev/null
EOF_READY
}

# publish_store NODE ENDPOINTS CLUSTER: point its seed and its own etcd settings
# at the cluster, then restart what reads the store, the API first.
publish_store() {
  local tls=()
  [[ "$etcd_scheme" == https ]] && tls=(VELSTRA_STORE_CA=/etc/velstra/etcd/ca.pem VELSTRA_STORE_CERT=/etc/velstra/etcd/cert.pem VELSTRA_STORE_KEY=/etc/velstra/etcd/key.pem)
  remote_stdin "$1" "${root}bash -s -- '$3' 'VELSTRA_STORE=$2' ${tls[*]}" <<'EOF_PUBLISH'
set -euo pipefail
sed -i "s|^ETCD_INITIAL_CLUSTER=.*|ETCD_INITIAL_CLUSTER=$1|" /etc/default/etcd
shift
seed=/etc/velstra/node.env
tmp=$(mktemp /etc/velstra/.node.env.XXXXXX)
trap 'rm -f "$tmp"' EXIT
awk '!/^VELSTRA_STORE=/ && !/^VELSTRA_STORE_CA=/ && !/^VELSTRA_STORE_CERT=/ && !/^VELSTRA_STORE_KEY=/' "$seed" >"$tmp"
printf '%s\n' "$@" >>"$tmp"
chmod --reference="$seed" "$tmp"
mv "$tmp" "$seed"
systemctl enable velstra-cloud-api velstra-cloud-controller
systemctl restart velstra-cloud-api
EOF_PUBLISH
  api_ready "$1" 30
  # A pool agent on a control plane opens the store itself.
  remote "$1" "${root}systemctl restart velstra-cloud-controller; ${root}systemctl try-restart velstra-cloud-poolagent velstra-cloud-poolagent-ceph"
}
