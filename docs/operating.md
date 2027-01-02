# Diagnose and operate a cell

Use the cell operator identity for placement, capacity and host maintenance questions. Tenant users can read the state of their own instances subject to their project permissions. [Connect the CLI](cli.md) before trying the examples.

<a id="1-ask-before-you-act"></a>

## VM placement

The [development cell](quickstart.md) seeds a VM called `too-big` in project `p1`. It asks for 64 vCPUs and 262144 MiB. Neither default host can satisfy it.

```sh
velstra --project p1 explain instances too-big placement
velstra --project p1 get instances too-big --json | jq '.status.conditions'
```

The first command evaluates the current inventory. When no host fits, `placed` is null and `rejected` contains a host, reason and detail for each refusal. The second reads the scheduler’s last recorded decision. A `Ready=False` condition with reason `NoValidHost` means the scheduler has evaluated the request. If the cluster was just started, allow a reconciliation pass.

A guest is placed only on a node that reaches all of its volumes. `VolumeOutOfReach` names the volume, its pool and the node that has the pool. Bring that node back or make room on it, or take the volume off the guest. A guest with volumes in pools of two different nodes starts nowhere. `VolumesUnreadable` on a guest names an attachment, a volume or a pool that cannot be read. The guest is placed once that object can be read or is gone.

One run of the default cell returned this placement report after `web-1` started. The free counts reflect the inventory at query time.

```json
{
  "placed": null,
  "rejected": [
    {"node": "node-a", "why": "InsufficientVcpus", "detail": "30 free, 64 wanted"},
    {"node": "node-b", "why": "InsufficientVcpus", "detail": "16 free, 64 wanted"}
  ]
}
```

| What you see | Check next |
| --- | --- |
| Node has insufficient free memory | Look for a **single** host with enough headroom. Free memory summed across hosts cannot fit a larger VM. |
| Node is draining or inside maintenance | Read the window and decide whether to wait or use a different host. |
| A required device class or affinity rule excludes every host | Compare the instance request to host inventory and existing group membership. |
| Request rejected at admission | Inspect project quota and permissions. Such a request may never reach the scheduler. |

## When a guest's hypervisor fails

The instance is `Failed`, and `HostActions` on it names the cause in plain words:
the CPU model, a disk, memory or a device. What the hypervisor said itself can
name paths, pools and users of the node, so it is only in the node agent's log,
once for each attempt, with the instance's name:

```sh
journalctl -u velstra-cloud-nodeagent | grep 'hypervisor of a guest failed'
```

The agent tries again at once, then after 10 seconds, and then after twice as long
each time, up to 5 minutes. Stop and start the instance to try again without
waiting.

## Before maintenance

```sh
velstra explain nodes node-a maintenance
velstra --project p1 explain instances web-1 migration
velstra explain projects p1 quota
```

The maintenance report lists affected guests. The migration report lists potential destinations with reasons. The quota report distinguishes project limits from physical capacity. A VM that owns a PCI device may need a maintenance outage.

Create a **Maintenance window** for a particular node, start time and duration. A window with `drain=false` blocks new placements while existing guests continue. With `drain=true`, check the migration report and wait for guests to move before touching the host. A guest whose destination goes on refusing it is offered to another node after ten minutes; the maintenance report says what each one waits for.

## When a host disappears

A missed heartbeat is insufficient evidence that a guest stopped. Check the recovery report, and switch the machine off before you authorize a restart elsewhere.

```sh
velstra --project p1 explain instances web-1 recovery
```

A guest with `onNodeLoss: restart` is recovered only if it boots from a volume or if the lost
node said that it shares the directory of its guests, with `VELSTRA_SHARED_STATE=1`.
`RootDiskOutOfReach` says that it did not: the guest is started there once the node is back.
If the machine is not off but only cut off, such a guest goes on running on it.

[Recovery after host loss and store restore](operations.md) · [Cold migration of local disks](local-disk-migration.md)

## When a node cannot read the cell

A node agent asks the cell what should be on its machine. While an answer does
not come, or does not come whole, it changes nothing about what is there: guests
run on, and their addresses, security-group rules, balancers and public
addresses stay as they were last known, also when the agent itself is restarted.

That includes what has been taken away since. **A security-group rule you
removed stays in force on a node for as long as that node cannot read the
security groups.** So the node says so, from the third failure in a row on:

```bash
velstra get nodes hv1 --json | jq '.status.conditions[] | select(.kind == "CellRead")'
```

| `CellRead` | Meaning |
|---|---|
| absent, or `True` | The node reads everything it asks for. |
| `False`, `ReadsFailing` | A collection has not answered three times in a row. The message names it and the error. Look at the API and at the way to it. |
| `False`, `ObjectsUnreadable` | The cell answers, and these objects are in a shape the API or the agent does not understand, as after a restore from a newer version. Upgrade the older side, or delete the object and make it again. |
| `False`, `PortsHeld` | The node reads everything, and a guest on it names a port that does not exist. The port keeps the rules it had; the message names it. Make the port again, or take it off the guest. |

What is new waits, or starts with less: a new guest whose security groups cannot
be read starts with nothing allowed in, and gets its rules once they can be; on
a node that filters its guests' traffic itself it does not start until then. A
new guest from an image that cannot be looked up waits for the image. The agent's
log has every failed read, with how often in a row.

## When a node cannot filter

A node whose guests' traffic it cannot judge starts no guest that needs it to, and
says so:

```bash
velstra get nodes hv1 --json | jq '.status.conditions[] | select(.kind == "GuestsFiltered")'
```

| `GuestsFiltered` | Meaning |
|---|---|
| absent, or `True` | What guests may do here is in force. |
| `False`, `NotGuarded` | The table that says what guests get from this node is not in force. No guest starts, and none is placed here. Usually `nft` is missing or refuses the table; the message has its answer. |
| `False`, `NotWritten` | The rules or the translation could not be written, forwarding could not be turned on, or `ip` or `nft` is missing. Guests whose rules are not in force do not start, and none is placed here. |
| `False`, `PortsShut` | `nft` refused the rules of single ports, or their segment cannot be set up, for example because its gateway is an address no machine can hold. The message names the ports and the reason; they are shut, and their guests do not start. The node takes guests like any other. |
| `False`, `SegmentsHeld` | `ip` refused to set up a segment again that works already. Its guests keep what they have, under their current rules; a new port on it is shut, and another gateway or balancer address waits. The message names the segment and what `ip` said. It is tried again with every pass, and the node takes guests like any other. |
| `False`, `ModuleMissing` | The kernel has no `nf_conntrack_bridge`. Guests with security-group rules do not start, and none of them is placed here. The module is part of the distribution's kernel package; a container or a cut-down kernel may lack it. |

Guests that run are not stopped. Everything starts by itself once the cause is gone.
The alert `node-cannot-filter` fires for each such node, with the node's message.

Placement, a migration, an evacuation and the recovery of a silent node's guests pass
over the node, and its capacity is not counted as free where it takes nobody. The
explain verbs name it with `CannotFilter` and `DestinationCannotFilter`. A guest that
is on the node already waits there: move it by hand, or repair the node.

## When the destination of a move stops answering

A guest that moves with `Reboot` is off while its disk is copied. When its destination has
not reported for some minutes and the source does, the move is given up, and the source
starts the guest again from its own disk. That is done only while the guest has not been
handed over; after that it is a guest of a silent node like every other.

```bash
velstra --project p1 get migrations db-1-off-hv1 --json | jq '.status.conditions'
velstra explain nodes hv1 maintenance
```

Both give the reason `GivenUp`, for a day at least. A new migration can be created at once.
When the destination comes back it starts nothing of that move and deletes its copy of the
disk.

## When a move ends because the root disk cannot follow

A guest is handed over only together with its root disk. If the reason of the move is
`RootDiskIsNotShared`, the named node is not told that it shares its storage, and the source
has no disk transfer to the destination. That is also so for nodes that do share it and do
not say so, and for a node that lost the setting while the move was under way. The guest
stays on the source and is started there again if it was down.

- If both nodes mount the same directory for their guests, set `VELSTRA_SHARED_STATE=1` on
  each of them.
- If each has disks of its own, set `VELSTRA_DISK_TRANSFER_CONFIG` on the source, with the
  destination among its peers, and use `Reboot`. See
  [local disk migration](local-disk-migration.md).

Restart the agent after that, and create the migration again. A guest that boots from a
volume needs neither of the two.

## When a guest is without its root disk

A guest gets one root disk, made from its image when a node takes it for the first time.
Its condition `RootDisk` is true from then on, on whatever node it is. If the disk is not
there, the guest stays down, and `HostActions` on it says that its root disk is not on this
node. No new disk is made, because it would hold nothing of what the guest has written. This
holds on nodes whose agents know the condition, so update the agents of all nodes before
guests are moved between them.

- If the guests are on shared storage, see that it is mounted at the same path on that node.
- If the disk is on another node, copy `root.raw` to the guest's directory under
  `/var/lib/velstra/instances` on the node that has the guest now, and `root.id` after it. Make
  sure first that nothing runs from it any more. Without a `root.id` that fits, the guest stays
  down and its node says what to write there; see the next section.
- If the disk is lost or nothing on it matters, delete the guest and create it again. The new
  one gets a new disk. A guest is not deleted while a migration names it, also one that is
  over: the refusal names them, so delete those first and wait until they are gone. The
  record of a `Reboot` between nodes with disks of their own goes only once the old disk is
  gone, see the next section.

If `HostActions` says that the disk was removed while the guest runs, do not stop or move the
guest. It has the removed file still open, and that is the only copy: save what is on it from
inside the guest first.

The guest starts with one of the next passes, without anything else to do.

## When a root disk is not known to be the guest's

Each root disk has an id, in the file `root.id` beside `root.raw`, and the condition
`RootDisk` of a guest says which one is its own. A guest starts only from that. If its node
finds another `root.raw` in the guest's directory, the guest stays down. `HostActions` on it
names the node, the file and the id it looks for, and the node lists the guest in
`status.oldDisks`. The node does not change or delete the file, also not when the guest is
deleted. After that `status.oldDisks` names it only while there is the record of a migration
with `Reboot` of that guest from or to this node, or once a guest of that name comes to the
node again. This happens

- when a guest comes to a node that still has an old copy of its disk;
- when a new guest has the name of an earlier one that left its disk there, unless a record
  and the file beside the disk both say that a migration took it away: then the node deletes
  the old disk and makes the new guest its own;
- when `root.raw` was copied by hand, or the store was restored from a backup that is older
  than the last move of the guest.

A move that copies the disk of the guest to this node puts the copy in the place of
`root.raw`. It replaces only an older copy of the disk of this very guest. Any other file is
[set aside](#when-a-disk-was-set-aside) in the same directory. Move an older copy that you
want to keep out of `/var/lib/velstra/instances`.

An operator decides which file counts. **The node goes by what you write and checks nothing
else.** If you choose an old copy, the guest starts with what was on it then. What it has
written since is not there, and the guest goes on from the old state.

1. Make sure that the guest runs on no other node. On every node that had it:

   ```bash
   systemctl list-units 'velstra-vm-*' 'velstra-in-*'
   ```

   A guest that still runs has the newest data. Do not start another copy of it.
2. Find all files there are. On every node that may have one, in the directory that
   `HostActions` names:

   ```bash
   stat -c '%y %n' root.* set-aside.*
   cat root.id
   ```

3. Find the newest. `root.raw` has the time at which it was last written to, by the guest or
   by the copy of a move. `root.<uid>.copied` says that it was copied here by the migration
   with that `meta.uid`, and `root.<uid>.sent` that it was copied from here. If `root.raw` is
   not newer than `root.<uid>.sent`, the copy on the other node is as new or newer. A copy has
   the time at which it was made, also one by `cp` or `scp` without `-p`, so a late time alone
   does not make a file the newest. If the
   clocks of the nodes differ, or you are not sure, attach each file read-only to a rescue
   guest and look at its logs.
4. Keep the others until the guest runs and you have looked at its data. Move them out of
   `/var/lib/velstra/instances`.
5. If the right file is on another node, copy it to the named directory on the node that has
   the guest now.
6. Write the id from `HostActions` beside it:

   ```bash
   echo '<id>' > root.id
   ```

The guest starts with one of the next passes. If the file there is not the guest's at all,
move it away. A guest that never had a disk then gets its own; another one goes on waiting
for the one it had.

If `HostActions` says this of a guest that runs, do not stop or move the guest before you have
looked. It runs from the file it was started with.

## When a disk was set aside

A move with `Reboot` brings a copy of the root disk to its destination. If there is a
`root.raw` in the guest's directory that is not known to be an older copy of the same disk, it
is renamed first: to `set-aside.<uid>.<n>.raw`, with the `meta.uid` of the migration, and its
id, if it had one, to `set-aside.<uid>.<n>.id`. The move goes on, and the guest starts from its
copy.

The node names the file in `status.oldDisks` as `<guest> (<file>)` for as long as it is there,
and with it the alert `old-disk-left`. That is also so after the guest was moved away or
deleted: no agent deletes the file. The record of the move does not wait for it.

Look at what is on it, for example attached read-only to a rescue guest, then move it out of
`/var/lib/velstra/instances` or delete it. It takes as much space as before, so a destination
has to have room for both.

## When a node keeps the disk of a guest that has moved

The alert `old-disk-left` names a node that has a root disk of a guest that is not its
own, after a migration with `Reboot`: the old one of a guest that has left, or a copy of
one that did not come because the migration was deleted. It also names a node with a file that
is [not known to be the disk of its guest](#when-a-root-disk-is-not-known-to-be-the-guests) or
that was [set aside](#when-a-disk-was-set-aside). To see them all:

```bash
velstra get nodes --json | jq -r '.[] | select(.status.oldDisks // [] | length > 0)
  | "\(.meta.name): \(.status.oldDisks | join(", "))"'
```

The agent tries to delete an old disk with every pass and logs why it cannot; usually the
directory is not writable, or something holds the disk open. A copy waits until its guest
was started again where it is. If the guest cannot be started there because its disk is
gone, the copy is the disk to go on with: do not remove it before you have looked.

A node deletes the disk of a guest that another node has only if it is written down beside
it that the move has copied it: `root.<uid>.sent` where it was copied from and
`root.<uid>.copied` where it was copied to, with the `meta.uid` of the migration. Without
that it names the disk and leaves it, and its log says so. The same holds once the guest is
deleted: what a migration has copied goes, and any other `root.raw` stays until you have
looked at it. There are two reasons for a disk without such a file:

- The directory is storage that several nodes share. Then there is one disk, and it is the
  one the guest runs from. Set `VELSTRA_SHARED_STATE=1` on each of these nodes, restart
  their agents, and remove nothing.
- The guest was moved before the node agents wrote this down. Make sure that the nodes do
  not share the directory and that the guest runs on the other node, then delete what is
  called `root.*` in the guest's directory under `/var/lib/velstra/instances` on the node
  that is named.

The record of the migration stays as long as the disk does. Before a node leaves the cell
for good, look here first: once it is deleted, nothing says any more what is on it.

## When a deleted guest does not go

A deleted guest stays in the cell until its node has ended it, taken its ports down and
deleted its directory with the root disk. If the node cannot do that, it tries again with
every pass. The condition `Released` of the guest then names the node, the directory and the
error, and after 15 minutes the alert `stuck` names the guest with `DeletionBlocked`:

```bash
velstra --project p1 get instances db --json | jq '.status.conditions[] | select(.kind == "Released")'
```

| Reason | What is left |
| --- | --- |
| `TearingDown` | The node is at it. If it stays, look whether the agent of the node runs. |
| `NotTakenDown` | The guest or one of its ports. It may still run. |
| `DiskNotDeleted` | Only its files. The guest has ended and its ports are gone. |

Repair what the message names, usually a directory that is not writable or storage that does
not answer. The guest goes by itself with one of the next passes.

**A disk that is not there is not taken for a deleted one.** If the guest had a root disk and
the node does not find it, `DiskNotDeleted` says so. Either the storage with it is not
mounted: mount it, and the node deletes the disk. Or somebody has removed the disk by hand:
then end the wait by force as below. A node knows which disks it has deleted itself by a file
`.deleted.<guest uid>.<node>` in `/var/lib/velstra/instances`, which it removes once the guest
is gone from the cell.

A `root.raw` that is [not known to be the disk of the
guest](#when-a-root-disk-is-not-known-to-be-the-guests) is left where it is and does not hold
the guest back. The log of the node names it.

**If the storage or the node is gone for good,** an operator of the cell ends the wait:

1. For storage, `Released` has to say `DiskNotDeleted`. For a node that does not answer,
   switch the machine off and record its last heartbeat, as in [Recover after host
   loss](operations.md#recover-after-host-loss). That a node is silent is not enough: the
   guest may still run there.
2. Write down the node and the directory. Afterwards nothing in the cell says any more that
   a disk of this guest is there. If `spec.node` and `status.node` of the guest differ, look
   on both; the answer to the forced delete names them in `mayBeLeftOn`.
3. Delete the guest once more, by force:

   ```bash
   velstra --project p1 delete instances db --force
   ```

   Ports that are being deleted and that a switched-off node still holds go in the same way.
   Its volumes are free as soon as the guest is gone and the node is confirmed to be off.
   The audit log has each as `force-delete`.
4. Destroy the storage or the disks of the machine, or remove the directory before either
   is used again. Once no guest is left on a lost node, the node can be deleted.

   If the storage did not answer and several nodes share it, reboot the node that `Released`
   named before the storage answers again, or give no new guest the name of the deleted one.
   A delete that this node has begun can otherwise still be carried out then, in the directory
   that the new guest has under this name.

A guest that is not being deleted cannot be forced: delete it first, so that its node can
take it away.

## When a subnet overlaps a network of the node

On a node that is its guests' first hop, every subnet is a route in the node's own
routing table. A subnet with the range of a network the node is on itself is therefore
not set up there: its port has `Ready=False` with reason `AddressRangeOnNode`, and
placement passes over the node with `SubnetOverlapsNodeNetwork`. The same holds for a
subnet with an address in it that the node has to reach itself, such as the API, the
store, a resolver or a Ceph monitor, however many routers away. What a node keeps free:

```bash
velstra get nodes hv1 --json | jq '.status.hostNetworks'
```

The alert `guest-network-refused` names each guest it concerns, what its node says and the
two commands to move it: one lists the nodes that take it, the other moves it with a
restart.

```bash
velstra --project p1 explain instances web migration --mode Reboot
velstra --project p1 create migrations web-away --set instance=projects/p1/instances/web \
  --set toNode=hv2 --set mode=Reboot
```

Nothing moves it by itself. Give the subnet a range that no node is on, or run its guests on
the other nodes. For a reserved range no node helps, and the alert names no command. A subnet
that is there already does not get such a range: the API refuses the change. A segment that
had guests before the node got the network keeps working and reports the
same reason. Move its guests away before you restart that machine: after a restart it
would not be set up again. The same goes for one whose bridge you delete. Which subnets
overlap:

```bash
for p in $(velstra get projects --json | jq -r '.[].meta.name | split("/")[1]'); do
  velstra --project "$p" get subnets --json | jq -r '.[] | . as $s
    | .status.conditions[]? | select(.kind == "RangeIsFree")
    | "\($s.meta.name) \($s.spec.cidr) \(.reason)"'
done
```

A node reports its networks from the first pass of an agent that knows about them. Before
an upgrade that restarts the machine, compare the ranges of the subnets with `ip route`
and with the addresses in `/etc/velstra/node.env` on each first-hop node.

### Keep ranges from guests

A management network, storage that is not on the list above, or a company's networks
behind the router are not known to a node. Name them in `/etc/velstra/node.env`, the
same on every machine of the cell, and restart the API and the node agents:

```bash
VELSTRA_RESERVED_NETWORKS=10.20.0.0/16,fd00:20::/32
```

With the NixOS modules it is `reservedNetworks` of `velstra.cloud.controlPlane`,
`velstra.cloud.node` and `velstra.cloud.pool`. Ranges that the machine's `node.env` names
are reserved as well.

The API refuses a subnet that overlaps one, and a node sets up no new segment there. On a
fabric no guest gets an address in it. What runs already goes on until its machine is
restarted.

A node cannot know these by itself. Name each of them that is not on a network the nodes
are on themselves:

- the OSDs and managers of a Ceph cluster: its `public_network` and `cluster_network`.
  A `ceph.conf` names the monitors only;
- time servers and the targets of logs;
- a DHCP server behind a relay;
- the machines from which operators and monitoring reach the nodes.

## When a disk is open at the wrong place

A pool names the place of a volume after the volume, and a node opens a volume at
that place only: to attach it, to boot from it, and to receive a guest that boots
from it. The guest, the volume and the attachment are of one project. Anything else
is not opened, and `HostActions` on the attachment or the guest names the volume.
The place itself is in the node's log.

A node takes a place in another pool too if that carries the full name of the volume,
project included, because only a copy of the same volume has that name. It opens no
volume of a pool that only another node reaches, whatever is at the place: such an
attachment carries the pool and its node in `spec.onlyOn`.

A disk that is open somewhere else already stays open, because taking it from a
running guest can lose data. The alert `disk-out-of-place` fires for its node:

```bash
velstra get nodes hv1 --json | jq '.status.conditions[] | select(.kind == "DisksInPlace")'
```

The message names the guest, the volume and the place. The guest has the same
condition without the place, and its attachment is `Ready=False` with the reason
`WrongPlace`. The guest is not sent to another node until this is settled, with `Reboot`
neither. If its node is lost, it is not recovered before its `spec.desiredState` is
`Stopped`, and `:explainRecovery` says `DiskOutOfPlace`. Find out
whose data is at the place, then stop the guest or detach the volume. The next start
opens the volume's own place or nothing.

A guest that goes down with such a disk, because it crashed, was shut down from inside or its
machine was restarted, is not started again by itself: its volume may not have what it wrote
at the other place. It stays down, both conditions stay `False`, and the one of the node still
names the place. To go on:

1. Write down the place and keep the file there, for example as a copy outside the pool.
   After step 3 only the log of the node names it.
2. Decide which of the two counts. If it is the other one and it is this guest's data, bring
   it to the volume's own place while the guest is down.
3. Release the guest: set `spec.desiredState` to `Stopped`, wait until its `DisksInPlace` is
   `True`, and set it to `Running`. It starts from its volume.

Where the hypervisor does not say which
volume a disk was opened as, the message names the volumes of the guest that are
open nowhere else.

A volume belongs to one guest at a time. The alert `volume-attached-twice` fires for a
volume that already had two attachments before the cell kept to that, and names both
attachments and their guests. Neither loses the volume by itself. Decide which guest keeps
it, stop the other one and take the volume off its `spec.volumes`, or delete its
attachment if that was made by hand. Then check the file system on the volume.

A hypervisor that does not answer says nothing about the disks of its guest. The
condition and the alert stay as they were until it answers or the guest is released.

## When two networks have one number

The number of a network is its segment on the fabric, so it belongs to one network:
the one that was made first. A port on the other gets no wire. It says so in `Ready`
with the reason `NumberTaken`, and its guest does not start. A wire that is there
already is taken out, and the guest runs on without it. Make another network, put a
port there and give it to the guest. A guest whose wire was taken out has to be
stopped and started to get one again.

What the other network left on the fabric under the number is taken away. If the
fabric does not let go of an old subnet, because an address of it is still in use,
`Mirrored` on the network that keeps the number is `False` with the reason
`CleanupFailed`, and the controller's log names the subnet.

A network that cannot be read keeps the number it says: no new wire is made on another
network with that number, and the wires that are there stay. A node that filters by
itself, without the fabric, does not go by the number and wires both.

## When an object cannot be read

An object can be stored in a shape the running version does not understand: after
a restore from a newer version, during an upgrade, or after somebody wrote to the
store by hand. The alert `object-unreadable` names each one, with its kind and
project, and the gauge `objects_unreadable` counts them by `type`.

Such an object counts as present. What it holds is not taken away and not given
to anybody else, and only what depends on it waits. A floating IP or a load balancer
that still says it is on something of another project gets nothing on a node, like one
that can be read:

| Unreadable | What waits |
|---|---|
| Instance | Nothing starts, stops or moves it; a running guest runs on. Its node, devices, capacity, anti-affinity group and quota stay taken. A drain with *evacuate* waits for it, and the rollout names it on the machine's row. Move or stop it by hand. |
| Port, floating IP, load balancer | Its address stays taken. If the address cannot be made out, no new address is given out in its subnet; if the subnet cannot either, in no subnet. A port on a node keeps the rules it has. |
| Security group | Ports in it keep the rules they have. New guests in it do not start on a node that filters itself. |
| Subnet | Its network stays on the fabric as it is. |
| Pool | Open disks keep their limits. New disks from this pool do not open, unless its ceiling can still be made out. |
| Node | Nothing new is placed there. A rollout that includes it stands still, and a Ceph cluster takes no step. |
| Volume, or an instance, that does not say its image | No old image version is removed. |
| Maintenance window | It closes the node it names to new guests, unless it still says that it is over or has not begun. It moves no guest away, also if it says `drain`; `velstra explain nodes <node> maintenance` names it in `unreadableWindows`. |
| Anything that names another object | What it names, or may name in its own project, is not deleted. The refusal says which object cannot be read. Beside another object that cannot be read, a field that is missing holds nothing back. |

Upgrade the side that is older. If the object is damaged, delete it and make it
again; a delete works on an object that cannot be read, and frees what it held.
Check on the node first that nothing of it still runs. If two damaged objects keep
each other, an operator of the cell can delete one of them with
`velstra delete <collection> <name> --force`. That passes over other unreadable
objects only: one that can be read and names it has to be changed or deleted first.
The answer names every object it passed over. The audit log has it as
`force-delete`, names those of the same project and counts the others.

## When an object is stored in the wrong place

Each kind of object lives in the cell or in a project; the table is in the
[REST contract](rest-contract.md). One that is stored under any other name is not
served: the API does not list it, no controller and no node acts on it, and what
belongs to another object with the same id stays. The log of whatever reads it has a
warning `left out a stored object` with its `kind` and `name`. Whoever runs the cell
removes it in the store, under the key `/<cell>/<kind>/<name>`.

## When a migration names a guest of another project

It moves nothing, and says so in `References`. Before you delete it, check that the
guest runs on one node only. If it had arrived already and runs on `toNode`, stop it on
one of the two first: with the migration gone, `fromNode` may start it again.

## Choose the right copy

| Copy | Protects | What to verify |
| --- | --- | --- |
| Volume snapshot | Point-in-time state on its backing pool | Snapshot is ready and the pool survives |
| Backup to another target | Volume data after loss of the source pool | Restore or verify the backup from the target |
| etcd snapshot | Cell objects, users, policies and metadata | Restore into an isolated etcd member and read the inventory |

If a guest remains pending deletion, see [When a deleted guest does not go](#when-a-deleted-guest-does-not-go). If a detached volume remains pending deletion, check the pool agent and its backend. A finalizer can mean disk cleanup is still outstanding. Removing the finalizer bypasses that work.

A volume, snapshot or backup whose `Ready` condition says `NotHeldYet` has not been made, because no controller has put its finalizer on. Check that a controller runs and leads. It is made as soon as the finalizer is on.

[Storage and backups](rest-contract.md#backups) · [CPU compatibility](cpu-heterogeneity.md) · [Release rollouts](upgrading.md)

## Verify a backup after it was written

Set the backup target’s `verifyEveryHours` to enable periodic read-back. Its default, zero, schedules no verification. Inspect the **Read back** result and **Trouble** field after a verification pass. Old backups without an original digest can be restorable but unverifiable. Retention counts copies independently of verification; choose an interval that leaves time to react before older good copies expire.

To change a volume's backing pool, take a backup to a different target, create a volume in the new pool using `spec.sourceBackup`, then test the restored data before switching attachments. Retain the original volume until the owner confirms the new one.

## Say where images may come from

The controller reads an image once and verifies it, two of one project and eight of the cell at a time. An image has 30 minutes, so four projects whose servers are slow can keep the images of the others waiting for that long; those say `Verifying`. Nodes and pools fetch it afterwards from the same source, and use it only as it was verified. All three connect to public addresses only, for a name that leads elsewhere and for every redirect as well. A source that starts with `https` does not go on as `http`. Proxy settings of the machine are not used.

Some addresses are public and still not for images: those of the cell's nodes, of the machine that fetches and of what it connects to itself, and every range in `VELSTRA_RESERVED_NETWORKS`. The API refuses an image whose URL names an address outside these rules. What a name leads to is judged when it is fetched.

If images are on a server inside your network, or on a machine of the cell, name it in `node.env` on every control plane, node and pool, and restart the services there:

```sh
VELSTRA_IMAGE_SERVERS=images.example.internal,10.0.0.5:8080
```

With the NixOS modules it is an option of each of the three:

```nix
velstra.cloud.controlPlane.imageServers = [ "images.example.internal" "10.0.0.5:8080" ];
velstra.cloud.node.imageServers = [ "images.example.internal" "10.0.0.5:8080" ];
velstra.cloud.pool.imageServers = [ "images.example.internal" "10.0.0.5:8080" ];
```

If the machine's `node.env` names servers too, those are used instead, not in addition.

The name has to be the one in the image's URL. Without a port, 80 and 443 are meant. Everybody who may create an image can then have files of that server fetched, so name only servers whose files all projects may read.

| Setting | On | Says |
| --- | --- | --- |
| `VELSTRA_IMAGE_SERVERS` | control planes, nodes, pools | the servers these rules do not hold for |
| `VELSTRA_RESERVED_NETWORKS` | control planes, nodes, pools | [ranges](#keep-ranges-from-guests) that no image comes from either |
| `VELSTRA_LARGEST_IMAGE_GIB` | control planes | the largest image the cell takes, 100 without it |
| `VELSTRA_IMAGE_RESERVE_GIB` | nodes, pools | what stays free on the disk of the images, 5 without it |

Nodes and pools fetch images beside their other work, two at a time for each project. A guest or a volume that waits for one says `FetchingImage`. An image has 30 minutes to arrive, and one second more for each MiB. After a failure the next attempt follows in 30 seconds, and later in up to 5 minutes. An image is used only when all of it has arrived and matches its digest.

The first byte of an image has to come within a minute, with everything before it: the name, the connection and up to five redirects. From then on a source has to send at least 256 KiB a second. The controller, a node and a pool measure that over a minute of waiting for it, and end a download that stays below. The image, or what waits for it, then says that `the source sent less than 256 KiB a second for a minute`, and a later attempt starts from the beginning. Each download counts by itself, so the eight that the controller may read at once need 2 MiB a second together. If the line of the cell is slower than that, put the images on a server inside your network and name it in `VELSTRA_IMAGE_SERVERS`.

If a source cannot be fetched, the image and the guest say only that. Why is in the log of the machine that tried, the leading controller's first.

## Know what an image signature covers

A tenant image may carry an Ed25519 signature over the digest string. Configure trusted image signing keys on the API and node agents, and require signed images on nodes where unsigned guest images must be refused. This policy covers guest images; node release channels have separate verification rules. [Signed images](rest-contract.md#signed-images) · [Node rollouts](upgrading.md)

## Receive alerts

The controller posts each alert transition to `--alert-webhook` (`alerts.webhook` in the NixOS module) as one JSON object, and mails it to `--alert-mail-to` if that is set:

| Field | Meaning |
| --- | --- |
| `kind` | `firing` when a condition appears, `resolved` when it goes, `heartbeat` once a minute from the leader |
| `rule`, `severity`, `subject`, `message` | What is wrong, how urgent it is (`critical` or `warning`), which object, in a sentence |
| `cell`, `at` | The cell, and when the message was sent (milliseconds since the epoch) |
| `fingerprint` | Hex SHA-256 of the cell, rule and subject, joined with vertical bars. It is the same for every message about the same problem |
| `replay` | `true` when the message was sent because a controller became the leader, not because the alert changed |

Delivery is at least once. Only the leader delivers, and a new leader cannot know what its predecessor sent before it stopped. When a controller becomes the leader, or starts as one, it sends `firing` again for every alert that is still active and `resolved` for any it saw go away during the handover, all with `replay: true`. Expect one repeated message per active alert for each failover or restart. Deduplicate on `fingerprint`. A controller that starts as the only leader has seen nothing before its first pass, so an alert that cleared while it was down gets no `resolved`. Expire alerts at the receiver, or run a standby controller.

The webhook and the mail are delivered independently. Each target has its own queue of up to 512 transitions, in order, with one attempt in flight at a time (10 s timeout). A target that refuses or times out is retried after 5 s, then after twice as long on each further failure, up to 5 minutes. A target that works is never held up by one that does not, and is never sent the same transition again because the other target failed. Past 512 waiting transitions, the oldest are dropped and logged. The queues are dropped when the controller stops leading, because the next leader announces the current state. The `alerts_undelivered` gauge, labelled `target` (`webhook` or `mail`), shows what is waiting, and `alert_deliveries_total`, labelled `target` and `outcome`, counts attempts.

Alert on the *absence* of the `heartbeat`. The leader posts it once a minute on its own timer, so a backlog of alerts never delays it. A controller that is down sends nothing, and so does a healthy cell with no alerts.

## Scrape the controller

The controller serves Prometheus metrics on `127.0.0.1:9310`. To scrape it from another machine, set `VELSTRA_CONTROLLER_METRICS` in the seed (`metricsListen` in the NixOS module) to an address on the monitoring or management network and restart the controller. The endpoint is plain HTTP without authentication, so keep it off every other network. `off` disables it. The API's own `/metrics` is separate and requires a bearer token.

## More operator checks

| Task | Read |
| --- | --- |
| Find what changed after a request | [Object history](rest-contract.md#the-records-about-one-object) |
| Understand vCPU overcommit and hard memory limits | [Capacity rules](rest-contract.md#sharing-a-processor-and-never-sharing-memory) |
| Keep replicas on different hosts | [Affinity and anti-affinity](rest-contract.md#keeping-guests-apart-and-keeping-them-together) |
| Diagnose floating and guest public addresses | [Address pools](rest-contract.md#public-address-pools-and-who-sees-machines) |
