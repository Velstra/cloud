#!/bin/sh
# Start the Fabric controller from /etc/velstra/fabric-controller.env.
#
# It has three doors, and in a cell with separate networks they are on different
# ones: the agents' (every hypervisor), the admin and orchestrator API (whoever
# may change networks) and Raft (the other controllers). Fabric's own defaults
# open two of them on every address, in plaintext. Here each is on loopback until
# it is given an address, and an address off loopback needs mutual TLS.
set -eu

# EX_CONFIG. The unit does not restart on it: waiting does not fix a setting.
refuse() { echo "fabric-controller: $1" >&2; exit 78; }

controller=${VELSTRA_FABRIC_CONTROLLER_BINARY:-/usr/local/libexec/velstra-fabric-controller}
state=${STATE_DIRECTORY:-/var/lib/velstra-fabric-controller}
agents=${VELSTRA_FABRIC_CONTROLLER_LISTEN:-127.0.0.1:50051}
admin=${VELSTRA_FABRIC_CONTROLLER_ADMIN_LISTEN:-127.0.0.1:50052}
raft=${VELSTRA_FABRIC_CONTROLLER_RAFT_LISTEN:-127.0.0.1:50053}
cert=${VELSTRA_FABRIC_CONTROLLER_CERT:-}
key=${VELSTRA_FABRIC_CONTROLLER_KEY:-}
ca=${VELSTRA_FABRIC_CONTROLLER_CLIENT_CA:-}
admins=${VELSTRA_FABRIC_CONTROLLER_ADMIN_CNS:-}
id=${VELSTRA_FABRIC_CONTROLLER_ID:-}
peers=${VELSTRA_FABRIC_CONTROLLER_PEERS:-}
raft_cns=${VELSTRA_FABRIC_CONTROLLER_RAFT_CNS:-}
raft_name=${VELSTRA_FABRIC_CONTROLLER_RAFT_TLS_NAME:-}
bootstrap=${VELSTRA_FABRIC_CONTROLLER_BOOTSTRAP:-}

case "$controller" in
  /*) ;;
  *) refuse 'VELSTRA_FABRIC_CONTROLLER_BINARY must be an absolute path' ;;
esac
[ -x "$controller" ] || refuse "the Fabric controller is not installed at $controller"

# is_loopback ADDRESS:PORT. The controller takes literal addresses only, so a
# name is refused here, where the message can say which setting it was.
is_loopback() {
  case "$1" in
    127.*:*[0-9] | '[::1]':*[0-9]) return 0 ;;
    '['*:*']':*[0-9]) return 1 ;;
    *[!0-9.:]* | *:*:*) refuse "$1 is not an address and a port" ;;
    *.*.*.*:*[0-9]) return 1 ;;
    *) refuse "$1 is not an address and a port" ;;
  esac
}

exposed=
is_loopback "$agents" || exposed=$agents
is_loopback "$admin" || exposed=$admin
if [ -n "$id" ]; then is_loopback "$raft" || exposed=$raft; fi

if [ -n "$cert$key$ca" ]; then
  [ -n "$cert" ] && [ -n "$key" ] && [ -n "$ca" ] ||
    refuse 'set all of VELSTRA_FABRIC_CONTROLLER_CERT, _KEY and _CLIENT_CA, or none'
  # With client certificates, a write to the whole fabric needs a name on this
  # list. Empty, the controller starts and refuses every network the cell makes.
  [ -n "$admins" ] ||
    refuse 'VELSTRA_FABRIC_CONTROLLER_ADMIN_CNS must name the certificate Velstra Cloud connects with'
elif [ -n "$exposed" ]; then
  refuse "$exposed is not loopback and needs VELSTRA_FABRIC_CONTROLLER_CERT, _KEY and _CLIENT_CA"
fi

# each FLAG LIST: `FLAG value` for every item of a comma-separated list, added to
# `list`. The items hold no spaces: names and addresses.
list=
each() {
  case "$2" in
    *[!A-Za-z0-9.,:=_@\[\]-]*) refuse "'$2' has a character that belongs in no name or address" ;;
  esac
  rest=$2,
  while [ -n "$rest" ]; do
    item=${rest%%,*}
    rest=${rest#*,}
    [ -z "$item" ] || list="$list $1 $item"
  done
}
each --admin-cn "$admins"

set -- serve --listen "$agents" --admin-listen "$admin"
[ -z "$cert" ] || set -- "$@" --tls-cert "$cert" --tls-key "$key" --client-ca "$ca"
if [ -z "$id" ]; then
  [ -z "$peers$raft_cns$raft_name$bootstrap" ] ||
    refuse 'a controller cluster needs VELSTRA_FABRIC_CONTROLLER_ID'
  set -- "$@" --topology "$state/topology.toml"
else
  [ -n "$peers" ] || refuse 'VELSTRA_FABRIC_CONTROLLER_PEERS must list every controller, this one included'
  # The hypervisors hold certificates of the same CA. Without this list any one
  # of them could speak Raft and rewrite the network of the whole cell.
  [ -z "$cert" ] || [ -n "$raft_cns" ] ||
    refuse 'VELSTRA_FABRIC_CONTROLLER_RAFT_CNS must name the certificates of the controllers'
  each --peer "$peers"
  each --raft-peer-cn "$raft_cns"
  set -- "$@" --node-id "$id" --raft-listen "$raft" --raft-dir "$state/raft"
  [ -z "$raft_name" ] || set -- "$@" --raft-tls-domain "$raft_name"
  case "$bootstrap" in
    '' | 0 | false) ;;
    1 | true) set -- "$@" --bootstrap ;;
    *) refuse 'VELSTRA_FABRIC_CONTROLLER_BOOTSTRAP is 1 or not set' ;;
  esac
fi

# A controller of Fabric 0.7 also keeps the configurations set with `admin set`,
# elsewhere by default, where the unit does not let it write. One of 0.6 does not
# know the option.
if "$controller" serve --help 2>/dev/null | grep -q -- '--state-dir'; then
  set -- "$@" --state-dir "$state"
fi

# Split on purpose: `each` let nothing through that the shell would expand.
set -f
# shellcheck disable=SC2086
exec "$controller" "$@" $list
