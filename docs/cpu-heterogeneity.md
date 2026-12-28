# Plan migrations across CPU generations

A live migration must preserve the CPU the guest saw at boot. Two x86-64 nodes can offer different instruction sets, and adding a new node does not widen the CPU contract of a running VM.

## Inspect the cell

Use a cell operator token. With `VELSTRA_API` and `VELSTRA_TOKEN` set as in the [quickstart](quickstart.md):

```sh
curl -fsS -H "Authorization: Bearer $VELSTRA_TOKEN" \
  "$VELSTRA_API/api/v1/nodes:explainCpu" \
  | jq '{domains, unreported, advice, pendingAdoption}'
```

| Field | Operator decision |
| --- | --- |
| `domains` | Identify hosts that present compatible CPUs and whether they can apply a baseline |
| `unreported` | Obtain a recent agent inventory before planning a migration |
| `advice` | Inspect missing CPU capabilities and proposed groupings |
| `pendingAdoption` | Identify running guests that will see the new baseline on their next start |

## Check a specific move

```sh
velstra --project p1 explain instances web-1 migration
```

A destination must meet more than CPU requirements: hypervisor capabilities, storage, devices and capacity also matter. Ask about the intended mode. The HTTP method accepts `?mode=Live` or `?mode=Reboot` to compare their decisions.

## Machine type and hypervisor release

A live move also needs a hypervisor at the other end that can take the running guest over. A guest that is moved with `Reboot` starts anew and needs none of this.

| Hypervisor | A running guest can be received by |
| --- | --- |
| QEMU | A node whose QEMU has the guest's machine type, older or newer |
| Cloud Hypervisor | A node with the same release or one at most two releases later, never an earlier one |

The scheduler gives a new QEMU guest the newest `pc-i440fx` machine type that every node has, and writes it to `spec.machineType`. One that an operator makes on a node by name gets the same, and a guest that runs without one keeps the type it runs with. The guest keeps it over restarts and upgrades, also when QEMU marks the type as deprecated: a node lists those in `deprecatedMachineTypes`, and no guest gets one anew. What a running guest really has is in `status.hypervisor`; a guest without it has to be stopped and started once before it can be moved live. A guest is not moved live from one kind of hypervisor to the other.

```sh
velstra get nodes node-a --json | jq '{vmm: .status.vmm, hypervisor: .status.hypervisor}'
velstra --project p1 get instances web-1 --json | jq '{machineType: .spec.machineType, hypervisor: .status.hypervisor}'
```

After a live move under Cloud Hypervisor the guest's console log starts anew on the destination. What it had written before is not in it any more.

### While a cell is updated

Update one node after the other: move its guests away, update it, take guests back.

- **QEMU:** begin with the node that has the oldest release. New guests get a machine type that every node has, so the oldest node decides which. A guest with an older machine type can go both ways.
- **Cloud Hypervisor:** guests cannot go back to a node with the older release, so begin with a node that has none.

Live moves between two different QEMU releases follow the rule above, but they are not among our tests yet. Try one with a guest that may fail, and use `Live` for it: while the memory is being sent the guest runs where it was, and stays there when the transfer fails. Or move with `Reboot`: the guest is stopped, starts anew on the other node and depends on neither release.

Once all nodes have the new QEMU, an operator can raise the machine type of a guest; it takes effect at its next start:

```sh
velstra --project p1 patch instances web-1 --set machineType=pc-i440fx-11.1
```

A guest that starts on a node without its machine type, for example after a move with `Reboot`, gets the newest one of that node.

## Choose a baseline

On a QEMU node, an operator can declare a compatible x86-64 baseline, for example `x86-64-v2`. The API checks whether the host can present it. Cloud Hypervisor exposes the host CPU and does not support this QEMU baselining path. Leave its hosts in compatible groups or consider a planned reboot migration.

A baseline change applies as guests next start. It does not restart a running VM. Check the pending-adoption list before decommissioning hosts that a guest still needs. A colder migration has different storage requirements. [Local disk migration](local-disk-migration.md)

## Read a refusal before changing a baseline

| Observation | Consequence |
| --- | --- |
| A host lacks flags required by the requested level | Its baseline change is rejected. Inspect the missing flags before grouping it with newer hosts. |
| Host-passthrough CPUs differ on hosts that cannot mask them | A common marketing model or x86-64 level is insufficient. Check the guest's recorded CPU against the target. |
| A running guest has an older recorded baseline | Keep at least one suitable destination, or plan its restart before decommissioning the old domain. |
| Guest and target have different CPU architectures | CPU baselining cannot translate between architectures. |

For an operator-approved QEMU baseline change, inspect the current value first. The following is an example for a host verified to support that level:

```sh
velstra get nodes node-c --json | jq '{configured: .spec.cpuBaseline, cpu: .status.cpu}'
velstra patch nodes node-c --set cpuBaseline=x86-64-v2
```

After applying it, query `nodes:explainCpu` again and review `pendingAdoption`. Only schedule guest restarts when the resulting CPU meets workload requirements.
