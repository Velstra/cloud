# Acceptance matrix

What has been verified about the platform as a whole, what has not, and where
the evidence is. The data is [matrix.toml](matrix.toml); this page explains it
and summarises it. The topology the `lab` and `hardware` rows refer to is the
[reference topology](reference-topology.md).

Each repository has its own tests, and they are extensive. They do not show
that Cloud, Sentinel, Fabric and wren work *together* for an administrator or
a tenant. This matrix makes that gap visible row by row instead of implying it
is closed. A row that says `not-tested` is a finding, not an omission.

## Fields

| Field | Meaning |
|---|---|
| `id` | Stable, kebab-case. Referenced from issues and pull requests. |
| `category` | One of the workflow groups below. |
| `workflow` | What an administrator or tenant does, or what happens to them, in one sentence. |
| `actor` | `tenant` or `admin`. |
| `kind` | `positive` (it works) or `negative` (what must be refused or must not happen is refused or does not happen). |
| `environment` | Where the test runs: `unit`, `integration` (in-process, may start etcd or a Fabric controller), `nix-sandbox`, `nix-vm`, `lab` (the reference topology) or `hardware`. |
| `components` | Which of `cloud`, `sentinel`, `fabric` and `wren` the row exercises. |
| `test_path` | A Cloud path, `path/to/file.rs::test_name` or `flake.nix#checks.x86_64-linux.<name>`; or `<repo>: <test>` for another repository; or `none`. |
| `evidence` | A public CI run URL, `not-tested`, or `lab (private)`. |
| `last_verified_shas` | `repo=<full sha>` for every repository the evidence ran at; `[]` when `not-tested`. |
| `hardware` | `"#3"` for rows that need real hardware. Issue #3 owns that evidence. |
| `related` | Optional pointers to component tests in other repositories that cover part of the row. They are not evidence for the row. |
| `notes` | Why a row is not tested, or what its test fakes. Required for `not-tested`. |

## Evidence rules

- **A public CI run URL** only when that run executed the named test and passed,
  with `last_verified_shas` naming the exact commits. A test that skipped in
  that run is `not-tested`, with the reason in `notes`.
- **`not-tested`** when there is no test, the test never runs in CI, or it skips
  there. Say which in `notes`.
- **`lab (private)`** for a run on the reference topology in a private lab, with
  the commits it ran at. The lab itself stays out of this repository: no host
  names, addresses, provider or tenant details, here or in a linked page.

## Adding or updating a row

1. Add a `[[row]]` to `matrix.toml`, or update `evidence` and
   `last_verified_shas` after a run.
2. Add its line to the table below.
3. `cargo test -p velstra-cloud-e2e --test acceptance_matrix` checks:
   - every field is present;
   - every Cloud `test_path` exists, down to the test function;
   - `not-tested` rows are explicit;
   - every category below has a row;
   - this table and the TOML name the same rows;
   - nothing that looks like an address is in the files.

## Summary

| Category | Rows | Evidence in CI | Not tested | Negative rows |
|---|---|---|---|---|
| vm | 6 | 5 | 1 | 1 |
| network | 5 | 4 | 1 | 0 |
| volume | 4 | 2 | 2 | 1 |
| snapshot | 4 | 3 | 1 | 1 |
| backup-restore | 4 | 2 | 2 | 1 |
| cold-migration | 3 | 2 | 1 | 1 |
| live-migration | 3 | 2 | 1 | 1 |
| rollout | 5 | 4 | 1 | 1 |
| delete | 3 | 3 | 0 | 2 |
| api-through-sentinel | 3 | 0 | 3 | 1 |
| bgp-convergence | 3 | 0 | 3 | 0 |
| tenant-isolation | 7 | 5 | 2 | 6 |
| interrupted-connections | 8 | 5 | 3 | 1 |
| **all** | **58** | **37** | **21** | **17** |

No row that needs Sentinel or wren has evidence yet. The Cloud and Fabric rows
with evidence run against a Fabric controller in Cloud's own CI, not against the
Fabric datapath on a compute node.

## Rows

| Row | Category | Kind | Environment | Components | Evidence |
|---|---|---|---|---|---|
| `vm-request-to-running-guest` | vm | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `vm-boots-under-qemu` | vm | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `vm-boots-under-cloud-hypervisor` | vm | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `vm-operator-path-real-guest` | vm | positive | nix-vm | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/49837842162) |
| `vm-unplaceable-says-why` | vm | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `vm-on-reference-topology` | vm | positive | lab | cloud, sentinel, fabric, wren | not tested |
| `network-reaches-fabric` | network | positive | integration | cloud, fabric | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `network-port-rules-reach-fabric` | network | positive | integration | cloud, fabric | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `network-srv6-overlay` | network | positive | integration | cloud, fabric | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `network-floating-ip-follows-port` | network | positive | integration | cloud, fabric | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `network-guest-traffic-between-nodes` | network | positive | lab | cloud, fabric | not tested |
| `volume-provisioned-on-a-pool` | volume | positive | nix-vm | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/49837842162) |
| `volume-single-node` | volume | positive | nix-vm | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/49837842162) |
| `volume-encrypted-refused-in-plaintext` | volume | negative | integration | cloud | not tested |
| `volume-on-ceph` | volume | positive | hardware (#3) | cloud | not tested |
| `snapshot-guard-before-copy` | snapshot | positive | unit | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `snapshot-schedule` | snapshot | positive | unit | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `snapshot-real-bytes` | snapshot | positive | integration | cloud | not tested |
| `snapshot-cross-tenant-refused` | snapshot | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `backup-and-restore-real-bytes` | backup-restore | positive | nix-vm | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/49837842162) |
| `restore-from-nothing-refused` | backup-restore | negative | nix-vm | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/49837842162) |
| `store-backup-restore-rehearsal` | backup-restore | positive | lab | cloud | not tested |
| `backup-restore-on-ceph` | backup-restore | positive | hardware (#3) | cloud | not tested |
| `cold-migration-agents` | cold-migration | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `cold-migration-no-second-copy` | cold-migration | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `cold-migration-two-machines` | cold-migration | positive | hardware (#3) | cloud, fabric | not tested |
| `live-migration-never-in-two-places` | live-migration | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `live-migration-failed-send-stays` | live-migration | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `live-migration-two-machines` | live-migration | positive | hardware (#3) | cloud, fabric | not tested |
| `rollout-plan-on-nodes` | rollout | positive | unit | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `rollout-failed-apply-stops` | rollout | negative | unit | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `maintenance-window-expires` | rollout | positive | nix-vm | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/49837842162) |
| `package-installed-and-upgraded` | rollout | positive | nix-sandbox | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `rollout-on-reference-topology` | rollout | positive | lab | cloud | not tested |
| `delete-stops-the-guest` | delete | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `delete-port-in-use-refused` | delete | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `delete-project-with-machines-refused` | delete | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `api-through-sentinel` | api-through-sentinel | positive | lab | cloud, sentinel | not tested |
| `api-not-reachable-directly` | api-through-sentinel | negative | lab | cloud, sentinel | not tested |
| `api-survives-edge-failover` | api-through-sentinel | positive | lab | cloud, sentinel | not tested |
| `bgp-floating-ips-advertised` | bgp-convergence | positive | lab | cloud, sentinel, wren, fabric | not tested |
| `bgp-converges-after-edge-failover` | bgp-convergence | positive | lab | sentinel, wren, fabric | not tested |
| `bgp-converges-after-session-loss` | bgp-convergence | positive | lab | sentinel, wren | not tested |
| `isolation-read-refused` | tenant-isolation | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `isolation-write-refused` | tenant-isolation | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `isolation-watch-refused` | tenant-isolation | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `isolation-metadata` | tenant-isolation | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `isolation-antispoof` | tenant-isolation | negative | unit | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `isolation-local-datapath` | tenant-isolation | positive | integration | cloud | not tested |
| `isolation-cross-tenant-traffic-dropped` | tenant-isolation | negative | lab | cloud, fabric | not tested |
| `interrupted-stalled-watch` | interrupted-connections | positive | unit | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `interrupted-unreachable-etcd-endpoint` | interrupted-connections | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `interrupted-controller-leader-replaced` | interrupted-connections | positive | unit | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `interrupted-controller-dies-mid-write` | interrupted-connections | negative | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `interrupted-guest-dies` | interrupted-connections | positive | integration | cloud | [CI run](https://github.com/Velstra/cloud/actions/runs/50109729731) |
| `interrupted-fabric-leader-failover` | interrupted-connections | positive | integration | cloud, fabric | not tested |
| `interrupted-control-plane-member-lost` | interrupted-connections | positive | lab | cloud, fabric | not tested |
| `interrupted-compute-node-lost` | interrupted-connections | positive | lab | cloud, fabric | not tested |
