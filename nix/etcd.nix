# The etcd a cell keeps its state in: the release series of `ci/etcd.version`,
# which CI tests the store against as well.
#
# Named here and not left to nixpkgs, where `etcd` is whatever is newest. etcd
# upgrades one minor release at a time and does not go back, and all members of
# a cluster have to agree. So a cell moves to the next series when somebody
# decides it, and never because the system under it was updated.
{ pkgs }:
let
  inherit (pkgs) lib;
  series = lib.versions.majorMinor (lib.fileContents ../ci/etcd.version);
in
pkgs."etcd_${lib.replaceStrings [ "." ] [ "_" ] series}"
