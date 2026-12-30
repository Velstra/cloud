#!/usr/bin/env bash
# What fabric-controller-start.sh passes on, and what it refuses.
# Usage: fabric-controller-start.test.sh PATH_TO_SCRIPT
set -euo pipefail

script=$1
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
# controller OPTION...: install one that knows these beside those of every version.
controller() {
  cat >"$dir/controller" <<FAKE
#!/bin/sh
case "\$*" in *--help*) echo "$*"; exit ;; esac
printf '%s\n' "\$@" > "$dir/argv"
FAKE
  chmod +x "$dir/controller"
}
controller

# run NAME=VALUE...: the script with only these settings.
run() {
  rm -f "$dir/argv"
  local setting settings=()
  for setting in "$@"; do settings+=("VELSTRA_FABRIC_CONTROLLER_$setting"); done
  env -i PATH="$PATH" STATE_DIRECTORY=/state \
    VELSTRA_FABRIC_CONTROLLER_BINARY="$dir/controller" "${settings[@]}" \
    sh "$script" >"$dir/out" 2>&1
}
fail() { echo "FAILED: $1" >&2; cat "$dir/out" >&2; [[ ! -e "$dir/argv" ]] || paste -sd' ' "$dir/argv" >&2; exit 1; }
# starts NAME 'the whole command line' SETTING...
starts() {
  local name=$1 want=$2
  shift 2
  run "$@" || fail "$name"
  [[ "$(paste -sd' ' "$dir/argv")" == "$want" ]] || fail "$name: wanted $want"
}
# refuses NAME 'part of the message' SETTING...
refuses() {
  local name=$1 want=$2 rc=0
  shift 2
  run "$@" || rc=$?
  [[ $rc == 78 && ! -e "$dir/argv" ]] || fail "$name: exit $rc"
  grep -qF -- "$want" "$dir/out" || fail "$name: does not say '$want'"
}

tls=(CERT=/f/c.pem KEY=/f/c.key CLIENT_CA=/f/ca.pem ADMIN_CNS=cloud)
tls_args='--tls-cert /f/c.pem --tls-key /f/c.key --client-ca /f/ca.pem'
cluster=(ID=2 'PEERS=1=10.0.10.11:50053,2=10.0.10.12:50053')

starts "nothing set stays on loopback" \
  'serve --listen 127.0.0.1:50051 --admin-listen 127.0.0.1:50052 --topology /state/topology.toml'
starts "each door on its own network" \
  "serve --listen 10.0.20.11:50051 --admin-listen 10.0.10.11:50052 $tls_args --topology /state/topology.toml --admin-cn cloud" \
  LISTEN=10.0.20.11:50051 ADMIN_LISTEN=10.0.10.11:50052 "${tls[@]}"
starts "IPv6, and several administrators" \
  "serve --listen [2001:db8::1]:50051 --admin-listen [::1]:50052 $tls_args --topology /state/topology.toml --admin-cn cloud --admin-cn ops" \
  'LISTEN=[2001:db8::1]:50051' 'ADMIN_LISTEN=[::1]:50052' "${tls[@]}" ADMIN_CNS=cloud,ops
starts "a member of a cluster" \
  "serve --listen 127.0.0.1:50051 --admin-listen 127.0.0.1:50052 $tls_args --node-id 2 --raft-listen 10.0.10.12:50053 --raft-dir /state/raft --admin-cn cloud --peer 1=10.0.10.11:50053 --peer 2=10.0.10.12:50053 --raft-peer-cn c1 --raft-peer-cn c2" \
  RAFT_LISTEN=10.0.10.12:50053 "${tls[@]}" "${cluster[@]}" RAFT_CNS=c1,c2
starts "the member that founds it" \
  "serve --listen 127.0.0.1:50051 --admin-listen 127.0.0.1:50052 $tls_args --node-id 2 --raft-listen 127.0.0.1:50053 --raft-dir /state/raft --raft-tls-domain fabric --bootstrap --admin-cn cloud --peer 1=10.0.10.11:50053 --peer 2=10.0.10.12:50053 --raft-peer-cn c1" \
  "${tls[@]}" "${cluster[@]}" RAFT_CNS=c1 RAFT_TLS_NAME=fabric BOOTSTRAP=1

controller --state-dir
starts "one that keeps more keeps it in the same place" \
  'serve --listen 127.0.0.1:50051 --admin-listen 127.0.0.1:50052 --topology /state/topology.toml --state-dir /state'
starts "also as a member of a cluster" \
  "serve --listen 127.0.0.1:50051 --admin-listen 127.0.0.1:50052 $tls_args --node-id 2 --raft-listen 127.0.0.1:50053 --raft-dir /state/raft --state-dir /state --admin-cn cloud --peer 1=10.0.10.11:50053 --peer 2=10.0.10.12:50053 --raft-peer-cn c1" \
  "${tls[@]}" "${cluster[@]}" RAFT_CNS=c1

for door in LISTEN ADMIN_LISTEN; do
  for address in 10.0.0.1:1 0.0.0.0:1 '[::]:1' '[2001:db8::1]:1'; do
    refuses "plaintext $door on $address" 'is not loopback and needs' "$door=$address"
  done
done
refuses "plaintext Raft" 'is not loopback and needs' RAFT_LISTEN=10.0.0.1:1 "${cluster[@]}"
refuses "TLS without a client CA" 'or none' LISTEN=10.0.0.1:1 CERT=/c KEY=/k
refuses "half a TLS identity on loopback" 'or none' CERT=/c
refuses "nobody who may write" 'ADMIN_CNS' LISTEN=10.0.0.1:1 CERT=/c KEY=/k CLIENT_CA=/a
refuses "Raft open to every certificate" 'RAFT_CNS' "${tls[@]}" "${cluster[@]}"
refuses "a cluster without its members" 'PEERS' "${tls[@]}" ID=1
refuses "members without an id" '_ID' PEERS=1=10.0.0.1:1
refuses "a name where an address belongs" 'not an address' LISTEN=localhost:50051
refuses "an address without a port" 'not an address' LISTEN=127.0.0.1
refuses "an unbracketed IPv6 address" 'not an address' LISTEN=2001:db8::1:50051
refuses "a list with something else in it" 'belongs in no name' "${tls[@]}" 'ADMIN_CNS=cloud *'
refuses "a relative path" 'absolute path' BINARY=controller
refuses "no controller installed" 'not installed' BINARY=/nowhere/controller
echo "fabric-controller-start: all cases hold"
