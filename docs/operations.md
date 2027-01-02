# Recover and maintain the infrastructure

This runbook covers control-plane state, host loss and storage. For ordinary VM placement and maintenance decisions, use the [operator guide](operating.md).

## Back up the store

The etcd store contains resource specifications, observed state, identities and policies. Volume data and release artifacts have separate lifecycles. Configure `VELSTRA_STORE_BACKUP_DIR` on durable storage outside the control-plane machine. Keep the directory private and verify that snapshots continue arriving. The Debian default is `/var/lib/velstra/store-backups`.

The API writes one snapshot an hour as `etcd-<ms>.snap` and keeps the newest 24. A snapshot in progress is named `etcd-<ms>.partial`. An attempt that makes no progress for 60 seconds, or runs past 15 minutes, is abandoned and its partial file removed. The next hour tries again. Partial files left by a crashed or killed process are removed once they are older than 32 minutes. A stuck backup does not delay session cleanup or store compaction, which run on their own schedule. Look for the `the store could not be snapshotted` and `did not finish in time` warnings in the API's log.

Check one snapshot before relying on it. Supply the path of a **completed** snapshot:

```sh
etcdutl snapshot status "$SNAPSHOT" --write-out=table
```

## Rehearse a restore without touching the cell

Choose a fresh directory and free loopback ports on a rehearsal machine. The following creates a separate etcd member. Leave the live store and its data directory untouched.

```sh
work=$(mktemp -d)
etcdutl snapshot restore "$SNAPSHOT" --name rehearsal \
  --data-dir "$work/store" \
  --initial-cluster rehearsal=http://127.0.0.1:23800 \
  --initial-advertise-peer-urls http://127.0.0.1:23800
etcd --name rehearsal --data-dir "$work/store" \
  --listen-client-urls http://127.0.0.1:23790 \
  --advertise-client-urls http://127.0.0.1:23790 \
  --listen-peer-urls http://127.0.0.1:23800 \
  --initial-advertise-peer-urls http://127.0.0.1:23800 \
  --initial-cluster rehearsal=http://127.0.0.1:23800
```

In a separate shell, run `etcdctl --endpoints=http://127.0.0.1:23790 endpoint health`. Inspect the keys for a known resource and compare the snapshot timestamp with the recovery objective. Stop the rehearsal process with Ctrl+C and protect the temporary directory as a copy of the cell.

## Restore after loss

1. Stop the API, controller, node and pool agents before reintroducing a restored inventory. Managed guest processes may continue running independently.
   **Switch off every machine you cannot reach, and keep it off, before you restore the store.** Its agent goes by what it was told last, and the snapshot is older than that. It may leave a guest running that recovery starts on another node from the restored records.
2. Retain the original data directory. Restore a known snapshot into a fresh directory using the deployment's actual etcd identity, ownership and membership. Debian and appliance paths differ.
3. Start the store and verify endpoint health before reconnecting API and controller replicas.
4. Compare restored instance and pool records with the actual hosts and disks. Reconcile missing or newer objects deliberately, then restart the agents. Existing guests absent from the snapshot need operator reconciliation.
5. Sign in again and verify a read and reconciliation on the recovered cell. Watches relist; session and console tickets need to be reissued.

## Recover after host loss

**At most one node may run a guest, and both sides measure the silence from the same heartbeat.** The cell counts from the last heartbeat it has stored in `status.lastHeartbeat`. The node counts from just before it sent the last heartbeat the cell has accepted, by a clock that nobody sets: the time of day can be put forward or back on the node without moving its deadline. A node that can still report therefore keeps its guests, even if it cannot read anything else, and is not recovered from. A node whose heartbeats are not accepted for `spec.fenceAfterS` stops the guests that can be started on another node, for whatever reason they are refused, including an API that answers but has lost its store. These are the guests whose `onNodeLoss` is `restart` and those that are being moved, as far as this node knows. All others go on running: nobody starts them elsewhere. So does a guest with `restart` whose root disk only this node has, because recovery refuses it (`RootDiskOutOfReach`). The node relies on that only if the cell has taken its report that it does not share the directory of its guests, and if it has read, while it was heard, that the disk was made, that the guest is its own and that no migration is open. If it is not sure of one of these, it stops the guest. A guest that is still on its way to such a node by live migration is refused, and goes on running where it is. Recovery waits for 60 seconds longer than the deadline. A guest that was given to another node in the meantime is stopped on the first one as soon as that node can read it again, and every migration that may be about it.

**The guests are killed at the deadline, not asked.** The agent does that apart from everything else it does, with what it has in memory, and at the latest at the deadline itself. It does not wait for storage that hangs, for the store, for systemd or for a hypervisor that does not answer. A guest whose start was held up until after the deadline is not started, or killed within half a second. An ordinary stop still gives a guest its time.

**A node says so if it could not end a guest at its deadline.** Its condition `GuestsCanBeEnded` is then `False` with the guest and the reason, and the log has the same line as an error. With `NotFound`, move or restart the guest. With `CannotBeKilled`, the kernel of the node has no `cgroup.kill`, which Linux has from 5.14 on: move the guests away and boot a newer kernel.

**A node whose agent is not running stops nothing.** Its guests run on, and nobody watches the deadline. Before you stop the agent for longer than `spec.fenceAfterS`, or work on a node in a way that may take that long, move its guests away or stop them, and declare a maintenance window. Never confirm the fencing of such a node while the machine is on.

**Killed is not the same as written to the end.** A process that waits for its storage ends only once that storage answers, and no signal changes that. The log says so for a guest that is still there after ten seconds. What such a guest had begun to write can still arrive then. And if the agent has died, no guest is ended at all. That is why they are started elsewhere only after you have confirmed that the machine is off.

A node is not silent because it is busy or because something else does not answer: it goes on sending heartbeats while it copies an image or makes a disk, and while no Fabric controller can be reached, at least one in every quarter of `spec.fenceAfterS`. It looks at the disks of its own guests, at all of them together for no longer than five seconds, and one that does not answer holds up only its own guest, which says so.

**A node that is heard and gets nothing done is not ready.** If it has not got any further for five minutes, or no pass has come to its work for as long because the machine, its datapath or the cell could not be read, its condition `Ready` is `False` with the reason `PassIsStuck` and says with what. It is given no new guests, and the alert `stuck` follows if that lasts. A slow copy that still grows does not count. Its guests run on: none is ended, started elsewhere or moved away for it, also when many nodes are in this state at once. The node is ready again as soon as it goes on. If it does not, restart its agent: that does not touch the guests.

**A node that comes back has to read before it starts anything.** A node that was silent for `spec.fenceAfterS` or longer (60 seconds if it is 0), or whose fencing was confirmed, may have lost guests to another node without knowing. This also holds if its agent was restarted in between. Its next heartbeat alone is therefore not enough: it first has to read its guests and migrations completely, after that heartbeat was accepted. While it cannot, it has the condition `GuestsKnown=False` with the reason `OwnershipUnknown`, which names the guests, the alert `node-ownership-unknown` is raised, and the node starts nothing. If only one guest or its migration cannot be read, only that guest is in doubt. Should it end by itself in that time, its state is `Unknown` and names the migration. A migration that does not say which guest it is about counts against every guest of its project on the node. Every further silence or confirmation puts all guests in doubt again.

**A guest that is still in doubt after `spec.fenceAfterS` is stopped if it can be running on another node**: if its `onNodeLoss` is `restart` and its root disk is not known to be only here, or if it was being moved. The guest and the alert say why. The node starts it again as soon as it can read that the guest is still its own. All other guests go on running and are only reported. With `fenceAfterS` 0 no guest is stopped. The catch: if the node was silent and then cannot read its guests for a long time, for example because the API answers and its store does not, it also stops guests that were never given away, because running twice is worse than being down. If the agents of many nodes were silent for longer than the deadline, by an outage of the network or an update that takes too long, and the cell cannot be read after it, this happens on all of those nodes at once.

The node keeps what it needs for this in `/run/velstra-guests/guests-<node>.json`, on the machine itself and not on storage it shares: its last accepted heartbeat, its deadline, whether the cell knows that it does not share the directory of its guests and, as it last read it, which guests can be started elsewhere and which have their root disk only here. A guest that is missing there counts as one that can be started elsewhere. The file names its cell and its node, and one that names others is not used. It is gone after a reboot, as are the guests. So a restarted agent counts from the last heartbeat and not from its own start. If that is longer ago than `spec.fenceAfterS`, it tries for 15 seconds to be heard before it stops guests, but never later than 30 seconds after the deadline: from then on recovery may be about to act. An agent restart without such a silence changes nothing.

**If the whole store is down for longer than `spec.fenceAfterS`, every node stops its guests with `onNodeLoss: restart`, except those whose root disk only it has.** A node cannot tell this from being the only one that is cut off, and in that case its guests may be started elsewhere. The others run on. The ended ones start again by themselves, once, as soon as the nodes are heard. So set `spec.fenceAfterS` longer than a failover of the storage below the store usually takes, and set `restart` only for guests that you would rather have stopped than running without the cell. The first start of an agent of this version does not have this file yet and writes it with the first complete read, so upgrade agents while the cell answers: without the file and without the cell a node knows no deadline.

**The label `velstra.io/fenced-heartbeat` has one meaning: the machine is switched off or its power is cut, and it is not only unreachable. If it still runs, a guest can run twice and damage its disk.** It is your word, and the cell cannot check it. That a node cannot be reached, or should have ended its guests by now, is no reason to set it. The deadline on the node is a second barrier for the case that the label is wrong, and it does not hold if the agent has died. Nor does it end a guest that the node leaves running: that one keeps its root disk and its volumes open for as long as the machine is on, also a guest with `onNodeLoss: restart` whose root disk only this node has. After a wrong confirmation such a volume can be given to another guest while the first one still writes to it. If the label is wrong, the guest can run twice until the node has read who holds it. Look for `OwnershipUnknown` when a node comes back:

```sh
velstra get nodes node-a --json | jq '.status.conditions[] | select(.kind == "GuestsKnown")'
```

A node may still be running guests after its management path fails. Cordon it, switch the machine off, and make sure in a way that does not depend on the node that it is off, for example with its management controller or at the power supply. Keep it off. Read the node’s last reported heartbeat **after** that and use the recovery procedure for that same host and heartbeat:

```sh
velstra get nodes node-a --json | jq '.status.lastHeartbeat'
velstra --project p1 explain instances web-1 recovery
```

Only then may a cell operator record the millisecond heartbeat as string label `velstra.io/fenced-heartbeat` on that node. A newer heartbeat invalidates the confirmation. Recovery also requires a configured fence deadline, elapsed margin, an instance with restart-on-loss policy and accessible storage. Investigate `FenceNotConfirmed` before proceeding. It begins as soon as the confirmation is there and the node has been silent for `spec.fenceAfterS` and 60 seconds more. A guest that was being moved waits for its migration as well. A guest with a volume that only the lost node reaches is not recovered (`VolumeOutOfReach`): it is started there once the node is back. The same holds for a guest without a boot volume if the lost node has not said with `VELSTRA_SHARED_STATE=1` that it shares the directory of its guests (`RootDiskOutOfReach`).

**If you cannot switch the machine off from afar, do not confirm anything.** Its guests stay down, or run on where nobody sees them, until somebody has been at the machine or its power supply. Nothing else in the cell waits for that.

**`onNodeLoss` can still be set to `restart` after the node was lost.** Recovery goes by the instance as it is now. The node goes by the policy it had read before and does not end such a guest at its deadline, so nothing but the switched-off machine keeps the guest from running twice. `status.onNodeLoss` of the instance is the policy its node goes by. A guest whose root disk only its node has goes on running there with either policy.

## A live migration that does not end

At any moment at most one node may run a guest. During a live migration two hypervisors have a copy of it, so both nodes have to say what they see before anything is started or removed:

- The source lets go of the guest only after the destination has reported that it runs there.
- If the guest is gone from the source and the destination has not reported it, it is started nowhere. The instance is `Unknown` and names the node that has to answer.
- A deleted migration stays until both nodes agree, or until the source has said that it sent nothing and only a hypervisor that does not answer is left on the destination. Deleting it cancels the transfer if it is still possible; a guest that has already arrived stays on the destination.

Volumes that are attached to the guest are moved with it. Under QEMU the destination opens them before the guest is sent, without the right to write, and each becomes the same device as on the source. If the two do not match, nothing is sent, the guest runs on where it is, and `HostActions` on the instance or on the migration says which volume it is about and why. That is so while a volume is being detached, which ends by itself, and as long as the agent of one of the two nodes is older: update it, or delete that migration and create one with the mode `Reboot` as soon as it is gone. From the moment the guest is sent until both nodes agree where it is, no volume is attached to it or detached from it.

A migration cannot be changed once it is created: both nodes act on what they agreed to when it began. To move a guest somewhere else, delete the migration and create a new one.

The condition `Moved` says what a migration waits for. For a node that is being emptied, `:explainMaintenance` lists the same for each guest under `moving`:

```sh
velstra --project p1 get migrations m1 --json | jq '.status.conditions[] | select(.kind == "Moved")'
```

| Reason | What to do |
|---|---|
| `HandingOver` | Nothing, if the source is up. It ends its copy next. |
| `WaitingForDestination` | Bring the agent on the destination back. It answers from what runs there. A guest that was once recovered from the destination is moved back with `Reboot` only after that answer, and runs on the source until then. |
| `Cancelling` | Bring the agent on the named node back. |
| `DestinationError` | The message says what the destination could not do. If a hypervisor of the guest does not answer there, look at it on that node. Nothing ends it by itself, because a guest may be in it. End it with `systemctl kill --signal=KILL` and the name of its unit if it is only a leftover, and the migration goes on; or delete the migration. The guest stays on the source. |
| `PortNotFiltered` | The destination waits up to 60 seconds for Fabric's agent there to confirm the filter of the named port. The guest is not paused meanwhile. If the condition is `False`, the move has ended and the guest runs on where it was: look at `velstra-fabric-agent` on the named node, then delete the migration and create it again. A node that is being emptied keeps the guest until then. |
| `DestinationTooOld` | Upgrade the agent on the destination, then delete the migration and create it again. |
| `WaitingForController` | Check that the controllers run. The guest was once recovered from the destination, and a controller has to note that nothing old is left there before it may return. |
| `NotMoved` | The guest is on the source. Read `HostActions` on the instance for the reason, delete the migration and create a new one. |

If the named node will not come back, switch it off and record its heartbeat as described under [Recover after host loss](#recover-after-host-loss). The migration then goes on without its answer: the guest is given to the destination if that node had reported it, and otherwise belongs to the source. If the source had begun to send, a deleted migration then stays until that node is back or the guest was given to another one, so that the node finds out that the guest never left. If the source is the node that was lost and the guest had not arrived, recovery starts it according to its restart-on-loss policy. Do not record a heartbeat for a node that is only unreachable. It may be running the guest.

If the migration object itself is missing, for example after a restore, an instance can be left `Unknown` with a message that says so. Check on both hosts that no hypervisor runs the guest. Then stop the instance and start it again.

**What this does not prevent.** The hypervisors do the last step of a transfer between themselves. If the connection breaks after the destination has resumed the guest and before the source has heard of it, the source's hypervisor resumes its copy on its own. Both copies can then write to the same disk until the source's agent reads the destination's report and ends the copy there, which it logs as an error. The same can happen if a transfer is cancelled in the moment the guest is switched over. Check the guest's filesystems if you find that message.

A completed migration whose `Moved` message says that the guest was started again from its disk did not keep the guest running: it arrived, its hypervisor ended, and it booted on the destination.

### Upgrade the agents first

1. Let every live migration finish or delete it, and start none until the upgrade is complete.
2. **Drain no node until the upgrade is complete.** The controllers create live migrations on their own to empty a node. So set `spec.evacuate` on no node, let no maintenance window with `drain=true` begin, and start no rollout that evacuates. A node that is being emptied while the versions differ stays full: from an upgraded node to one that is not, and between upgraded nodes before the controllers are, nothing is sent.
3. Upgrade the agents on all nodes. A package upgrade restarts the agent and leaves the guests running. An appliance is restarted: move its guests away first with migrations of the mode `Reboot`, which stop the guest here and start it there, or stop them. Such a move works at every step of the upgrade.
4. Upgrade the API and the controllers.

**Confirm no node as switched off from the beginning of step 3 until step 4 is done,** so set no `velstra.io/fenced-heartbeat`. An upgraded agent leaves a guest running whose root disk only its node has. It relies on controllers of the same version, which do not start such a guest elsewhere. If a machine is lost in that time, upgrade the API and all controllers first, and then follow [Recover after host loss](#recover-after-host-loss).

**To go back to an older version, take the agents back first,** and the API and the controllers after them. Confirm no node as switched off while an agent of this version runs beside an older API or controller.

The two nodes of a live migration and the controllers have to be of one version to agree where the guest is. Until step 4 is done, change no migration. Between upgraded agents nothing is sent before the controllers are upgraded; such a migration waits. Delete it and create a new one after the upgrade.

### After the upgrade, compare the guests with their records

On each node list the hypervisors, and compare them with `status.node` of the instances. Each guest should run on that node and on no other.

```sh
systemctl list-units --plain --no-legend 'velstra-vm-*' 'velstra-in-*'
```

A `velstra-in-*` unit holds a guest that arrived by migration. For a guest that runs on a node other than the one in its record:

1. Decide which copy to keep. If only one runs, keep that one. If two run, both have written to the same disk: keep the one in use, usually the copy that arrived last (`velstra-in-*`), save what you need from inside it, and expect to repair its filesystem.
2. Prevent an automatic start: set the instance to stopped. Its agent then ends the copy on the recorded node. The agent on the other node does not touch the copy there.
3. End the remaining copy from inside the guest with a normal shutdown, or with `systemctl stop` on that unit if it does not react. Check on both nodes that no unit of the guest is left.
4. If the disk was written by two copies, check its filesystem before the next start.
5. Start the instance. It boots on the recorded node. Move it from there if it belongs elsewhere.

There is no way to put a running copy on the other node into the record. The guest has to be shut down once.

## Ceph pools for the cell

A pool object represents the Velstra allocation target; the RBD pool stores the bytes. Configure the Ceph pool agent with the correct pool ID, RBD pool, cluster configuration and credentials. The `velstra-cloud-poolagent-ceph` unit is separate from the local pool agent.

```sh
systemctl status velstra-cloud-poolagent-ceph --no-pager
velstra get pools
```

Check the backend condition before offering the pool to a project. If a volume or deletion stalls, restore agent/backend health before intervening in the volume lifecycle. The pool agent owns physical cleanup. [Storage semantics](rest-contract.md#storage)

## Replicated control planes and release storage

The bundled single-member etcd setup cannot tolerate losing its only voter. For a replicated deployment, declare a complete odd voting set and follow the [control-plane reconciliation procedure](https://github.com/Velstra/cloud/blob/main/deploy/control-plane/README.md). Use mutually authenticated etcd connections and verify membership and health on every replica.

Mount the same durable `VELSTRA_RELEASES_DIR` on all API and controller replicas and back it up separately. A restored etcd record can say an artifact is ready while the bytes it references are missing on an individual replica.

One controller acts at a time: the one that holds the lease `leases/controller`. The others stand by, also while they are of another version during an upgrade. A controller that is stopped gives the lease back. After a crash the next one, or the same one started again, waits until the lease has run out: up to about 15 seconds, or what `--lease-seconds` says. Guests go on running meanwhile, and nothing new is placed. This holds for a cell with one controller too.

[Guest networking and security groups](rest-contract.md#security-groups) · [Release rollouts](upgrading.md)

## If etcd reports database space exceeded

Inspect the write rate and available disk space first. Take a verified snapshot, then plan compaction and per-member defragmentation for the affected cluster. Defragment one member at a time, and only while all members are healthy and none is catching up. Defragmentation blocks that member while it runs. Recheck health and disk use before clearing a space alarm. Use the deployment's TLS credentials for all `etcdctl` calls. A production quorum restore must use the intended membership and the same snapshot for each member.

## Move etcd to another release series

A cell on NixOS runs on etcd 3.7, one on Debian on 3.5. Cloud works with 3.5, 3.6 and 3.7, and you only need this for a cell that has data in an older series. Go from one series to the next and leave none out, also with a single member. For the etcd of the NixOS module, see [the steps before an update](upgrading.md#before-you-update-a-nixos-control-plane).

| Step | Every member first has at least |
| --- | --- |
| 3.5 to 3.6 | 3.5.32 |
| 3.6 to 3.7 | 3.6.11 |

Debian 13 ships etcd 3.5.16, which is too old for the first step. Stay on 3.5, or [install 3.5.37](install.md#several-control-planes-on-debian) before you go on.

1. Check that all members are healthy, and save a snapshot from one of them. Keep it with the etcd release it came from: an older series may not start from it; 3.6 does not start from one of 3.7.
2. Replace the etcd program on one member, the leader last. Keep its data directory and its settings, and restart it.
3. Wait until all members are healthy again before you go to the next one. The API and the controllers keep running. Single requests can be refused while a member restarts, and with one member all of them are.
4. After the last member, wait until `etcdcluster` names the new series on every member. Only then begin the next step.

```sh
etcdctl --endpoints="$ALL_MEMBERS" endpoint health
etcdctl --endpoints="$ONE_MEMBER" snapshot save before-the-step.db
curl "$ONE_MEMBER/version"
```

With mutual TLS, give `etcdctl` the credentials of the deployment, and `curl` the same files with `--cacert`, `--cert` and `--key`.

While one member still runs the old series, you can put the old program back on the others. Once all of them run the new one, an older etcd refuses to start on their data. To go back then, announce it first, here from 3.7 to 3.6:

```sh
etcdctl --endpoints="$ALL_MEMBERS" downgrade validate 3.6
etcdctl --endpoints="$ALL_MEMBERS" downgrade enable 3.6
etcdctl --endpoints="$ALL_MEMBERS" endpoint status --write-out=table
```

Once `STORAGE VERSION` is 3.6 for all of them, put back the release you came from, member by member as above. Go back one series at a time, and begin the next one when `DOWNGRADE ENABLED` is `false` again. If an older etcd does not start because nobody announced it, put the newer one back: it goes on with the same data.

## Connect Ceph clients

A cell can deploy a Ceph cluster on nodes that run Debian. A NixOS node or an appliance does not carry one: `cephadm` needs a writable `/etc/systemd/system`. Such a node reports that it has no Ceph tooling, and a cluster that names it waits and says so. It can still use the volumes of a cluster elsewhere.

Put the `public_network` and `cluster_network` of the cluster into `VELSTRA_RESERVED_NETWORKS` on every machine of the cell, unless the nodes are on them. Nodes keep the monitors of their `ceph.conf` free of guests by themselves, but not the OSDs and managers. [Keep ranges from guests](operating.md#keep-ranges-from-guests)

Ensure host-native `librbd` and the QEMU RBD driver support the network cluster's authentication format. A working CLI in a `cephadm` container does not verify that host QEMU can open the volume. Specify compatible Ceph and client versions before admitting workloads. Never reinitialize a disk containing useful data to satisfy OSD selection.

The agent obtains the managed Ceph configuration and client keyring for its configured pools. Restrict access to keyrings. A pool can restrict project access; removing a project stops new placement there while existing volumes remain. When retiring a pool, verify ownership, move dependencies and confirm it is empty before requesting removal.

## Check announcements and guest metadata

Gateway node agents render FRR from operator-managed BGP peer objects. Install FRR on Debian gateways, configure the adjacent router's import/export policy, and inspect the reported session and actual announcement count. [BGP peer contract](rest-contract.md#bgp-peers-announcing-the-cell-to-the-router-in-front-of-it)

Guest metadata is scoped to the guest network. If defaults `vbr+` or `vt+` do not match your guest-facing interfaces, set the NixOS node's `metadataInterfaces` option to the intended bridges or taps. Keep the uplink out of that list. Verify metadata access from a test guest before changing host firewall rules.
