#!/usr/bin/env bash
# Run test suites of the node agent as root, where every case has to run.
#
#   ci/test-as-root.sh SUITE...
#
# They make taps, network namespaces and device-mapper devices, which the user of a
# CI runner may not. Without root these cases skip, and a skipped case prints `ok`.
# So each suite is built as this user, and only the built test runs as root.
#
# Run it on a machine that is thrown away afterwards, as a CI runner is: a case that
# fails midway can leave taps and routes behind.
set -euo pipefail

for suite in "$@"; do
  # cargo also names the package's own programs, which the test needs.
  bin=$(cargo test -p velstra-cloud-nodeagent --test "$suite" --locked \
    --no-run --message-format=json | jq -r --arg suite "$suite" \
    'select(.reason == "compiler-artifact" and .target.name == $suite
      and (.target.kind | index("test"))) | .executable // empty')
  if [ ! -x "$bin" ]; then
    echo "::error::no single test binary for $suite: $bin"
    exit 1
  fi
  sudo env VELSTRA_NETNS_REQUIRED=1 VELSTRA_BLOCK_REQUIRED=1 VELSTRA_FABRIC_REQUIRED=1 "$bin"
done
