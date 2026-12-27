# shellcheck shell=bash
# Who may reach etcd on a control plane: the control planes of the inventory, the
# machine itself, and what `etcd.allowFrom` names. Sourced after lib.sh.
#
# It is one nftables table of its own, so every other rule of the machine stays
# as it is and still counts. etcd loads the table before it opens a port.

ports_file=/etc/velstra/etcd-ports.nft

# Nodes whose new rules nobody has confirmed yet. put_ports_back undoes them.
ports_unconfirmed=()

etcd_sources() { jq -r '.controlPlanes[].address, (.etcd.allowFrom // [])[]' "$inventory"; }

etcd_ports_rules() {
  local source
  # Added first so that there is something to delete: nft applies all of it or
  # nothing, and the ports are never open in between.
  cat <<'EOF_RULES'
add table inet velstra-etcd-ports
delete table inet velstra-etcd-ports
table inet velstra-etcd-ports {
  chain input {
    type filter hook input priority filter; policy accept;
    iif lo accept
EOF_RULES
  while IFS= read -r source; do
    if [[ "$source" == *:* ]]; then echo "    ip6 saddr $source accept"; else echo "    ip saddr $source accept"; fi
  done < <(etcd_sources)
  # Only these two ports: anything else that arrives here is not ours to drop.
  printf '    tcp dport { 2379, 2380 } counter drop\n  }\n}\n'
}

# is_etcd_source ADDRESS: the rules will let it in.
is_etcd_source() {
  local allowed
  mapfile -t allowed < <(etcd_sources)
  python3 -c '
import ipaddress, sys
source = ipaddress.ip_address(sys.argv[1])
sys.exit(not any(source in ipaddress.ip_network(known, strict=False) for known in sys.argv[2:]))
' "$1" "${allowed[@]}"
}

# certificate_names NODE ADDRESS: etcd takes a member only from an address that is
# in the certificate the member shows.
certificate_names() {
  [[ "$etcd_scheme" == https ]] || return 0
  openssl x509 -in "$(field "$1" etcdCertificate)" -noout -checkip "$2" | grep -q 'does match'
}

# check_etcd_source FROM TO ADDRESS: FROM reaches TO from an address that gets in. A
# machine with several may use another than the inventory says.
check_etcd_source() {
  local from=$1 to=$2 address=$3 source
  source=$(remote "$from" "ip -j route get '$address'" | jq -r '.[0].prefsrc // empty') || source=
  [[ -n "$source" ]] || { echo "$from has no route to $to ($address)" >&2; return 1; }
  is_etcd_source "$source" || {
    echo "$from reaches $to from $source, which the inventory does not name. Let $from use its own address, or add this one to etcd.allowFrom and to the etcd certificate of $from" >&2
    return 1
  }
  certificate_names "$from" "$source" || {
    echo "$from reaches $to from $source, which the etcd certificate of $from does not name. Let $from use its own address, or issue the certificate for this one as well" >&2
    return 1
  }
}

# check_etcd_sources: the same for every control plane and all the others.
check_etcd_sources() {
  local from to address
  while IFS= read -r from; do
    while IFS=$'\t' read -r to address; do
      [[ "$from" == "$to" ]] || check_etcd_source "$from" "$to" "$address" || return 1
    done < <(jq -r '.controlPlanes[] | [.name,.address] | @tsv' "$inventory")
  done < <(jq -r '.controlPlanes[].name' "$inventory")
}

# limit_etcd_ports NODE: put the rules there and in force, and keep the ones they
# replace until confirm_etcd_ports.
limit_etcd_ports() {
  local rules
  # A run that was killed leaves its copy. What this one puts back is its own.
  remote "$1" "${root}rm -f $ports_file.before" || return 1
  rules=$(mktemp)
  etcd_ports_rules >"$rules"
  put "$1" "$rules" "$ports_file.new" root 0644 || { rm -f "$rules"; return 1; }
  rm -f "$rules"
  ports_unconfirmed+=("$1")
  remote_stdin "$1" "${root}bash -s -- $ports_file" <<'EOF_LIMIT'
set -euo pipefail
file=$1
/usr/sbin/nft -c -f "$file.new"
if [[ -e "$file" ]]; then
  cp -a "$file" "$file.copy"
  mv "$file.copy" "$file.before"
else
  : >"$file.before"
fi
mv "$file.new" "$file"
/usr/sbin/nft -f "$file"
mkdir -p /etc/systemd/system/etcd.service.d /etc/systemd/system/nftables.service.d
cat >/etc/systemd/system/etcd.service.d/velstra-ports.conf <<UNIT
[Service]
ExecStartPre=+/bin/sh -c 'test ! -e $file || exec /usr/sbin/nft -f $file'
UNIT
# That service empties the whole ruleset when it is started, reloaded or stopped.
cat >/etc/systemd/system/nftables.service.d/velstra-etcd-ports.conf <<UNIT
[Service]
ExecStartPost=-/bin/sh -c 'test ! -e $file || exec /usr/sbin/nft -f $file'
ExecReload=-/bin/sh -c 'test ! -e $file || exec /usr/sbin/nft -f $file'
ExecStopPost=-/bin/sh -c 'test ! -e $file || exec /usr/sbin/nft -f $file'
UNIT
systemctl daemon-reload
EOF_LIMIT
}

confirm_etcd_ports() {
  local node
  for node in "${ports_unconfirmed[@]}"; do
    remote "$node" "${root}rm -f $ports_file.before"
  done
  ports_unconfirmed=()
}

# put_ports_back: for an EXIT trap. What a node had before this run, if that was
# replaced at all.
put_ports_back() {
  local node
  # To the end, also when the terminal is gone.
  set +e
  trap '' HUP INT TERM PIPE
  for node in "${ports_unconfirmed[@]}"; do
    echo "putting the previous etcd port rules of $node back" >&2
    remote_stdin "$node" "${root}bash -s -- $ports_file" <<'EOF_BACK' || echo "could not; run this again once $node is in reach" >&2
file=$1
rm -f "$file.new" "$file.copy"
[[ -e "$file.before" ]] || exit 0
if [[ -s "$file.before" ]]; then
  mv "$file.before" "$file" && /usr/sbin/nft -f "$file"
else
  rm -f "$file" "$file.before"
  /usr/sbin/nft delete table inet velstra-etcd-ports 2>/dev/null || true
fi
EOF_BACK
  done
  ports_unconfirmed=()
}

# healthy_members: the client URLs that answer, as the first member sees them.
healthy_members() {
  remote "$leader" "$etcdctl etcdctl --command-timeout=5s --endpoints=$etcd_scheme://$leader_host:2379 endpoint health --cluster -w json 2>/dev/null || true" |
    jq -r '[.[] | select(.health) | .endpoint] | sort | .[]'
}

# limit_all_etcd_ports: on every control plane of the inventory, the ones that
# join included. No member may lose the others by it.
limit_all_etcd_ports() {
  local node before missing
  check_etcd_sources || return 1
  before=$(healthy_members) && [[ -n "$before" ]] || {
    echo "no etcd member says that it is healthy, so nothing would show that one is cut off" >&2
    return 1
  }
  while IFS= read -r node; do
    limit_etcd_ports "$node" || { echo "could not limit the etcd ports of $node" >&2; return 1; }
  done < <(jq -r '.controlPlanes[].name' "$inventory")
  for _ in $(seq 1 10); do
    missing=$(comm -23 <(printf '%s\n' "$before") <(healthy_members))
    [[ -n "$missing" ]] || { confirm_etcd_ports; return; }
    sleep 1
  done
  echo "with the new etcd port rules these do not answer any more: ${missing//$'\n'/ }" >&2
  return 1
}
