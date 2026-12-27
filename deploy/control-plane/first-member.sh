#!/usr/bin/env bash
# Turn the etcd of a cell's first control plane into the mTLS member that
# reconcile.sh grows the cluster from.
#
# The Debian package leaves a single etcd on http://127.0.0.1:2379. This keeps
# its data: it changes the member's peer address, gives it the certificate from
# the inventory, and points the machine's own services at it. The machine is the
# inventory's first control plane. Safe to repeat, and it puts the old
# configuration back when the new one does not start.
set -euo pipefail

here=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
# shellcheck source=lib.sh
source "$here/lib.sh"
# shellcheck source=etcd-ports.sh
source "$here/etcd-ports.sh"
load_inventory "${1:-}"
[[ "$etcd_scheme" == https ]] || { echo "this sets up mutual TLS; etcd.scheme is $etcd_scheme" >&2; exit 1; }

endpoint="https://$leader_host:2379"
peer="https://$leader_host:2380"
plain=http://127.0.0.1:2379
plainctl="${root}env ETCDCTL_API=3"

# keys ETCDCTL ENDPOINT: how many the store holds, to compare before and after.
keys() {
  remote "$leader" "$1 etcdctl --endpoints=$2 get '' --from-key --keys-only --limit=1 -w json" | jq -r '.count // 0'
}

# Set while etcd has its new address and the services do not know it yet.
unpublished=

echo "== preflight =="
preflight "$leader"

# With the certificate it has now. The inventory's goes there only once it is
# known that this is a cluster of one: another run on a grown cell must not
# change the identity of a member that serves.
if secured=$(remote "$leader" "$etcdctl etcdctl --command-timeout=5s --endpoints=$endpoint member list -w json" 2>/dev/null); then
  # Grown since. Going on would point its seed back at this one member.
  if [[ $(jq '.members | length' <<<"$secured") != 1 ]]; then
    echo "$leader is in a cluster of several members already; reconcile.sh looks after that one"
    exit 0
  fi
  echo "$leader already serves etcd over mutual TLS"
  install_etcd_identity "$leader"
  trap put_ports_back EXIT
  limit_etcd_ports "$leader"
else
  members=$(remote "$leader" "$plainctl etcdctl --command-timeout=5s --endpoints=$plain member list -w json") || {
    echo "$leader answers neither at $endpoint with its certificate nor at $plain; start its etcd first" >&2
    exit 1
  }
  [[ $(jq '.members | length' <<<"$members") == 1 ]] || {
    echo "$leader is part of a cluster of several members already; this only converts a single one" >&2
    exit 1
  }
  member=$(remote "$leader" "$plainctl etcdctl --endpoints=$plain member list" | cut -d, -f1)
  old_peer=$(jq -r '.members[0].peerURLs | join(",")' <<<"$members")
  before=$(keys "$plainctl" "$plain")
  install_etcd_identity "$leader"

  echo "== snapshot before the change =="
  snapshot_store "$leader" "$plain" pre-first-member "$plainctl"

  echo "== move etcd to mutual TLS =="
  settings=$(mktemp)
  changing=
  put_back() {
    local rc=$?
    # To the end, whatever happens to this side of it. A terminal that went away
    # would otherwise stop this at its first message.
    set +e
    trap '' HUP INT TERM PIPE
    rm -f "$settings"
    if [[ -n "$unpublished" ]]; then
      echo "etcd on $leader serves over mutual TLS now, but the control plane may not be pointed at it yet, and then its API is down: run this script again" >&2
    fi
    if [[ -n "$changing" ]]; then
      echo "putting the previous etcd configuration back" >&2
      remote "$leader" "if ${root}test -e $saved; then ${root}mv $saved /etc/default/etcd; else ${root}rm -f /etc/default/etcd; fi; ${root}systemctl restart etcd; for i in \$(seq 1 15); do $plainctl etcdctl --command-timeout=1s --endpoints=$plain member update $member --peer-urls='$old_peer' >/dev/null 2>&1 && exit 0; sleep 1; done; exit 1" >&2 ||
        echo "that did not work either: look at 'journalctl -u etcd' on $leader. The snapshot above is intact" >&2
    fi
    put_ports_back
    exit "$rc"
  }
  trap put_back EXIT
  trap 'exit 129' HUP
  trap 'exit 130' INT
  trap 'exit 143' TERM
  etcd_settings "$leader" "$leader=$peer" >"$settings"
  # A copy that is there already is from before some earlier run, and the only one
  # of its kind: this one goes beside it. Except after a run that was cut off once
  # it had written the new settings, when the copy is what they replaced.
  saved=$(remote "$leader" "saved=/etc/default/etcd.before-tls; if ! ${root}grep -qs '^ETCD_CERT_FILE=/etc/velstra/etcd/' /etc/default/etcd; then if ${root}test -e \$saved; then saved=\$saved-\$(date +%s); fi; if ${root}test -e /etc/default/etcd; then ${root}cp -a /etc/default/etcd \$saved; fi; fi; echo \$saved")
  changing=yes
  # Before etcd has an address that others reach.
  limit_etcd_ports "$leader"
  # Recorded in the store while it still answers in plaintext. Left for later,
  # the member would tell the ones that join to reach it at localhost.
  remote "$leader" "$plainctl etcdctl --endpoints=$plain member update $member --peer-urls='$peer'" >/dev/null
  start_etcd "$leader" "$settings"
  after=$(keys "$etcdctl" "$endpoint")
  # The services are still running, so the store may have grown meanwhile.
  (( after > 0 || before == 0 )) || { echo "the store held $before keys and holds none now" >&2; exit 1; }
  changing='' unpublished=yes
  echo "etcd keeps its $after keys"
fi

confirm_etcd_ports
echo "== point the control plane at it =="
publish_store "$leader" "$endpoint" "$leader=$peer"
unpublished=

echo "== verify =="
remote "$leader" "$etcdctl etcdctl --endpoints=$endpoint endpoint health"
if remote "$leader" "curl -fsS -m 3 $plain/health || ${root}curl -fsS -m 3 --cacert /etc/velstra/etcd/ca.pem $endpoint/health" >/dev/null 2>&1; then
  echo "etcd still answers a client that shows no certificate" >&2
  exit 1
fi
remote "$leader" "systemctl is-active --quiet velstra-cloud-controller"
echo "$leader is a one-member cluster over mutual TLS; add the others with reconcile.sh"
