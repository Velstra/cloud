# Reference topology

Version: 1

This is the platform the [acceptance matrix](matrix.md) is written against: the
smallest installation in which every workflow in the matrix has somewhere to
run and every failure it names has somewhere to happen. A row whose
`environment` is `lab` or `hardware` means "on this topology". A row that runs
in CI uses a smaller stand-in, which the row names.

The topology is described by role, never by machine. Addresses, host names and
the provider a lab runs on are deliberately absent: they are not part of what
is being verified, and this repository is public.

## Roles

| Role | Count | Runs | Why this many |
|---|---|---|---|
| Edge member | 2 | Sentinel, with wren for BGP, as an HA pair | One member can fail or be upgraded while the other carries traffic |
| Witness | 1 | The Sentinel HA witness, in a failure domain shared with neither member | Two members alone cannot tell a dead peer from a cut link |
| Control plane | 3 | etcd member, Cloud API, Cloud controller, Fabric controller | Three for an etcd and Raft quorum that survives the loss of one |
| Storage | 3 | Ceph OSD hosts (monitors may share the control-plane machines) | Three replicas; a pool that survives one host |
| Compute | 2 or more | Cloud node agent, Fabric agent, a hypervisor (QEMU/KVM or Cloud Hypervisor) | Two is the minimum for migration and for traffic between nodes |

The single-node shape (control plane, compute and a directory pool on one
machine) is a supported installation of its own, but it is not this topology.
Rows that only need it say so.

## Networks

Named by purpose. A lab may share physical links between them, but a row
about isolation or failover must not depend on that sharing.

- **Upstream**: the edge members' BGP sessions to the provider routers. The
  Cloud API's public address and the cell's floating-IP pool are reachable
  only through here.
- **Management**: control plane, storage and compute nodes reach the API and
  each other. The Cloud API is published to the upstream side through the edge
  pair (as a forwarded or proxied service on the HA address) and is never
  exposed directly.
- **Underlay**: compute to compute and to the edge, carrying the Fabric overlay
  (VXLAN/EVPN or SRv6).
- **Storage**: Ceph public and cluster traffic.
- **Tenant overlay**: per-project networks carried over the underlay, with
  security groups enforced in the Fabric datapath on each compute node.

## Failure domains the matrix interrupts

The `interrupted-connections` and `bgp-convergence` rows interrupt exactly
these. A new failure mode gets a new row, not a silent extension of an old one.

1. One edge member stops (crash, power, or a planned upgrade).
2. The link between the edge members is cut while both stay up; the witness
   decides.
3. One control-plane machine stops: etcd, the API and both controllers lose a
   member and must keep or regain a leader.
4. The API connection of a node agent stalls or drops without a reset.
5. One compute node stops with guests on it.
6. One upstream BGP session drops.

## Versioning

Change the version above when a role, a count, a network or a failure domain
changes. In the same change, update `topology_version` in
[matrix.toml](matrix.toml) and re-check every `lab` and `hardware` row against
the new shape. The lint in `velstra-cloud-e2e/tests/acceptance_matrix.rs` fails
while the two versions disagree.

Hardware evidence for migration and Ceph is tracked in issue #3. Rows that
need real hardware link to it rather than opening a second backlog.
