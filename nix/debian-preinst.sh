#!/bin/sh
# Two things have to be settled before dpkg unpacks anything.
#
# 1. Before an upgrade: would the new node agent still start guests here? It
# starts none with a Cloud Hypervisor older than MIN_MAJOR.MIN_MINOR, with
# REFUSED, or with one that does not say what it is. Found out here the old package stays in
# place and keeps working. Found out later, it is after a reboot, with every
# guest of this machine down.
#
# A shell script, because nothing of the new package is unpacked yet. A test in
# velstra-cloud-node holds the numbers to the agent's own.
#
# 2. A unit of an operator's own, under a name this package began to use, is
# kept. See keep_their_unit.
set -e

MIN_MAJOR=54
MIN_MINOR=2
REFUSED=55.0

# Overridden by the test, and by nothing else.
root="${VELSTRA_PREINST_ROOT:-}"
binary="$root/usr/bin/cloud-hypervisor"

value() {
  sed -n "s/^$1=//p" "$seed" | tail -n 1 | tr -d "\"'"
}

refuse_an_unsafe_hypervisor() {
  if [ "$1" != "upgrade" ]; then
    return 0
  fi

  seed="$root/etc/velstra/node.env"
  [ -f "$seed" ] || seed="$root/var/lib/velstra/node.env"
  [ -f "$seed" ] || return 0

  [ "$(value VELSTRA_VMM)" = "cloud-hypervisor" ] || return 0
  # A seed without roles is a hypervisor, which is how the agent reads it too.
  case ",$(value VELSTRA_ROLES)," in
    ,, | *hypervisor*) ;;
    *) return 0 ;;
  esac

  said=$("$binary" --version 2>/dev/null | head -n 1) || said=""
  version=$(printf '%s\n' "$said" |
    sed -nE 's/^cloud-hypervisor v?([0-9]{1,6}\.[0-9]{1,6})(\.[0-9]{1,6})?$/\1/p')
  if [ -n "$version" ] && [ "$version" != "$REFUSED" ]; then
    major=${version%.*}
    minor=${version#*.}
    if [ "$major" -gt "$MIN_MAJOR" ] ||
      { [ "$major" -eq "$MIN_MAJOR" ] && [ "$minor" -ge "$MIN_MINOR" ]; }; then
      return 0
    fi
  fi

  cat >&2 <<MESSAGE
velstra-cloud was not upgraded: this machine runs its guests with
$binary, which says "${said:-nothing}".
The new version starts guests only with Cloud Hypervisor v$MIN_MAJOR.$MIN_MINOR or later, and
not with v$REFUSED. Older ones have known holes between guest and host.

Install a supported release at that path and run the upgrade again. The guests
that are running now are not touched by either step; each of them needs one
stop and start afterwards to leave the old hypervisor.
MESSAGE
  exit 1
}

# dpkg would write over it without a word, because no package owns it. It goes to
# /etc, where it is found before the packaged one and stays what runs.
keep_their_unit() {
  unit=velstra-fabric-controller.service
  theirs="$root/lib/systemd/system/$unit"
  kept="$root/etc/systemd/system/$unit"
  if [ -f "$theirs" ] && [ ! -e "$kept" ] &&
    ! dpkg-query -S "$theirs" "/usr$theirs" >/dev/null 2>&1; then
    cp -p "$theirs" "$kept"
    echo "velstra-cloud: kept your $unit as $kept"
  fi
}

refuse_an_unsafe_hypervisor "$1"
keep_their_unit
