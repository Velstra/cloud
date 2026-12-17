#!/usr/bin/env bash
# Check out Velstra Fabric beside this repository as ../fabric, at a revision
# somebody chose, and record which one it was.
#
#   ci/checkout-fabric.sh          the revision pinned in ci/fabric.rev
#   ci/checkout-fabric.sh <ref>    an explicit override: a full commit SHA, a
#                                  branch or a tag (for example `main`, or the
#                                  branch of a Fabric pull request that a Cloud
#                                  change is coupled to)
#
# The tests that compare against Fabric look for `<cloud>/../fabric`, so that is
# where this writes. It never touches a directory that already exists: on a
# developer's machine ../fabric is somebody's working tree.
#
# Writes the resolved SHA to $GITHUB_OUTPUT (`sha`) and a line naming both
# repositories' revisions to $GITHUB_STEP_SUMMARY when those are set, so a run
# says exactly which pair it tested.
set -euo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
dest=${FABRIC_DIR:-"$repo_root/../fabric"}
url=${FABRIC_URL:-https://github.com/Velstra/fabric.git}

pinned=$(grep -Ev '^[[:space:]]*(#|$)' "$repo_root/ci/fabric.rev" || true)
if ! [[ $pinned =~ ^[0-9a-f]{40}$ ]]; then
  echo "ci/fabric.rev must hold exactly one full 40-character commit SHA; found: '$pinned'" >&2
  exit 1
fi

override=${1:-}
if [[ -z $override ]]; then
  mode=pinned
  want=$pinned
else
  mode=override
  want=$override
  # A ref, not an option and not a shell fragment.
  if [[ $want == -* ]] || ! [[ $want =~ ^[A-Za-z0-9._/-]+$ ]]; then
    echo "not a Fabric ref this script will fetch: '$want'" >&2
    exit 1
  fi
fi

if [[ -e $dest ]]; then
  echo "$dest already exists; this makes a fresh checkout and will not overwrite one" >&2
  exit 1
fi

git init -q "$dest"
git -C "$dest" remote add origin "$url"
# GitHub serves a commit by its full SHA as well as by a branch or tag name, so
# one shallow fetch covers every form of `want`.
git -C "$dest" fetch -q --depth 1 origin "$want"
git -C "$dest" checkout -q --detach FETCH_HEAD
got=$(git -C "$dest" rev-parse HEAD)

if [[ $mode == pinned && $got != "$pinned" ]]; then
  echo "asked for $pinned and got $got" >&2
  exit 1
fi

cloud=${CLOUD_SHA:-$(git -C "$repo_root" rev-parse HEAD)}
if [[ $mode == pinned ]]; then
  how="pinned in ci/fabric.rev"
else
  how="override \`$want\`; the pin is $pinned"
fi
echo "cloud $cloud, fabric $got ($how)"

if [[ -n ${GITHUB_OUTPUT:-} ]]; then
  echo "sha=$got" >>"$GITHUB_OUTPUT"
fi
if [[ -n ${GITHUB_STEP_SUMMARY:-} ]]; then
  {
    echo "### Revisions tested together"
    echo
    echo "| repository | commit | how chosen |"
    echo "|---|---|---|"
    echo "| cloud | \`$cloud\` | this run |"
    echo "| fabric | \`$got\` | $how |"
  } >>"$GITHUB_STEP_SUMMARY"
fi
