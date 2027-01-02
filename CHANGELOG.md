# Changelog

All notable changes to Velstra Cloud are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/), and from `0.1.0` the project
follows [Semantic Versioning](https://semver.org/).

**A released version is not the version apt compares.** A `.deb` built from any
commit calls itself `<version>+<timestamp>.<revision>`, because a package whose
version never moves is a package a cell cannot be upgraded with — `apt install
./new.deb` answers "already the newest version" and does nothing. The timestamp
leads because only it is monotonic; the revision says exactly which build this
is. A tag makes that revision a real one instead of `dirty`.

## [Unreleased]

**Coming from 0.1.0, stop and start every guest once.** Images are verified again by
themselves. LVM volumes and backups of 0.1.0 are not taken over.

### Changed

- **A guest runs on at most one node, also while it is moved live.** Each node acts on
  what the other one has reported. While it is open where the guest is, it is started
  nowhere. A live migration stays until both nodes agree, also one that is deleted, and
  `Moved` says which node it waits for. See *A live migration that does not end* in
  `docs/operations.md`. *Upgrading:* finish or delete live migrations first, drain no
  node until the upgrade is complete, and upgrade all node agents before the API and the
  controllers. After it, compare on every node the guests that run there with the
  instances; the same section says how.
- **A node asks for a guest by name before it starts it,** and starts it only while it
  still holds it. While that cannot be asked, the guest waits and its condition says so.
  The same holds for a volume, its attachment and the guest it is for. *Upgrading:*
  nothing to do.
- **A pool asks for a volume, a snapshot or a backup by name before it changes its
  storage,** and deletes, makes, grows or copies only for the object it was told about.
  While that cannot be asked, everything stays as it is. A finished backup is not written
  again, and a directory pool replaces no volume or snapshot that is there. Nothing is
  made before a controller has put its finalizer on the object; one that waits for that
  for longer than 15 seconds says `NotHeldYet`. *Upgrading:* nothing to do. The controllers
  put the finalizer on what is there already.
- **A migration is not changed after it was created.** Delete it and create a new one. One
  migration of a guest is open at a time, in whatever project it is stored. One that
  cannot be read holds back only the guest it is of or, if it does not say which, those
  of its project.
- **A guest moves between two nodes that reach the same state directory.** Each agent with
  `--shared-state` reports the name it finds in that directory, and the two have to be the
  same. So a node where the storage is not mounted is refused, with `RootDiskOutOfReach`.
  The destination does not need the image any more, and makes no disk for a guest that
  arrives. *Upgrading:* such a guest can be moved again once the agents of both nodes are
  upgraded.
- **A guest leaves its node only once the destination has found its root disk.** The
  destination writes the move down beside the disk, and the source reads it there. A
  machine image must not contain `instances/.state-id`, as with `/etc/machine-id`.
  *Upgrading:* upgrade the node agents of both nodes first. An older one writes nothing
  down, and the guest stays where it is.
- **A share without hard links** can hold the state directory of several nodes.
- **Two controllers may have the same name.** Each start adds something random to it in the
  lease, so one of them leads, whatever the machines are called. A controller that is
  stopped gives the lease back; after one that ended without that, the next one leads once
  the lease has run out, 15 seconds by default. The controller does not need the program
  `hostname` any more.
- **Post-copy migration is refused.** The mode stays known, and a console does not offer
  it.
- **Under QEMU a guest is moved live with the volumes attached to it.** Each one arrives in
  the same slot of the guest, with the same settings and its limits. Volumes are attached
  and detached before the guest is sent or after it has arrived. *Upgrading:* the agents of
  both nodes have to be of this version. Until then a live migration of such a guest waits,
  and names the volume; `Reboot` takes it along as well.
- **A guest is moved only to a node that reaches all of its volumes,** in every mode, by a
  drain too. A pool with a `spec.node` is on that node alone. The refusal is
  `VolumeOutOfReach` and names the volume and the pool. A node opens no volume of a pool
  that only another one reaches. *Upgrading:* the node agents ask for this once they and
  the controllers are of this version.
- **A guest is placed only on a node that reaches all of its volumes.** Where none does or
  has room, it waits, and `NoValidHost` and `:explainPlacement` name the volume and the
  pool (`VolumeOutOfReach`). While an attachment, a volume or a pool cannot be read that
  would say where, it waits with `VolumesUnreadable` and the name of that object. A guest
  with a volume that only its lost node reaches is not recovered to another one: it is
  started there once the node is back, and `:explainRecovery` says so.
- **A move with `Reboot` asks the destination before it stops the guest.** The destination
  says in the condition `TakesTheGuest` whether it has the memory and can set up the
  guest's ports. Until it says yes the guest stays the source's: it runs on, or is started
  again there, and `Moved` has the reason `AskingDestination`. A guest that does not run
  can be moved this way too, and one that is wanted stopped arrives stopped. `Live` needs
  a guest that runs. *Upgrading:* a source with this version waits for a destination that
  has it too. Upgrade the destination, or delete the migration.
- **A move with `Reboot` is given up when its destination stops answering** before it has
  taken the guest. The source starts the guest again from its own disk, and the migration
  and `:explainMaintenance` say `GivenUp` with the reason for a day. *Upgrading:* nothing
  to do.
- **A guest is handed over only together with its root disk.** Both nodes say that they
  share their storage, or the source has a disk transfer to the destination and the mode is
  `Reboot`. An agent that is told neither lets the guest run on, or starts it again, also
  when the setting is lost in the middle of a move. The move with `Reboot` then ends with
  `RootDiskIsNotShared`, which names the node and both settings; one with `Live` ends after
  its `timeoutS`. A node that shares its storage copies nothing, whatever transfers it has.
  A guest that boots from a volume needs neither. *Upgrading:* nodes that share the
  directory of their guests without `VELSTRA_SHARED_STATE=1` are refused; set it on each of
  them.
- **A guest gets a root disk from its image once.** From then on its condition `RootDisk` is
  true. A node that is given such a guest and does not find the disk makes no other: the
  guest stays down, `HostActions` says so, and it starts as soon as the disk is there. That
  is also so for one whose disk was removed from its node, and for one that a move has
  brought from a node agent without this condition. *Upgrading:* update the agents of all nodes before
  guests are moved between them. See *When a guest is without its root disk* in
  `docs/operating.md`.
- **A guest starts only from its own root disk.** Each disk has an id, in `root.id` beside
  `root.raw`, and the condition `RootDisk` of the guest says which one is its own. A move
  that copies the disk gives the copy a new one, and the guest gets it in the same write
  that lets it go. A node that finds another file in the place of the disk leaves it as it
  is and keeps the guest down until an operator decides; `HostActions` and
  `status.oldDisks` name it. It stays there when the guest is deleted. A move that copies
  the disk of the guest to that node replaces an older copy of the same disk, and renames any
  other file to `set-aside.*`, which `status.oldDisks` names until it is gone. See *When a
  root disk is not known to be the guest's* in
  `docs/operating.md`. *Upgrading:* disks that are there get their id from the first pass
  of the new agent. Update the agents of all nodes and let each finish a pass before guests
  are moved. An older agent neither writes nor checks ids: it starts a guest from the
  `root.raw` it finds, and a guest that comes from it may stay down until an operator says
  which disk is its own. Its moves set nothing aside. To copy a `root.raw` by hand, copy
  `root.id` after it.
- **A deleted guest goes once its node has deleted its disk.** Until then it stays, its node
  tries again, and the condition `Released` says what is left and why, with the reason
  `DiskNotDeleted` or `NotTakenDown`. The alert `stuck` names it after 15 minutes. If the node
  or its storage is gone for good, an operator of the cell ends the wait with
  `velstra delete instances <name> --force`, which for a silent node needs the confirmation
  that the machine is off. The same holds for a port of such a node. See *When a deleted
  guest does not go* in `docs/operating.md`. *Upgrading:* upgrade the node agents. Guests that
  are being deleted need nothing.
- **A root disk that is not there counts as deleted only if its node has deleted it.**
  Otherwise the deleted guest stays with `DiskNotDeleted`, which says that the storage is not
  mounted or that somebody has removed the disk by hand. Once the storage is mounted, the node
  deletes the disk and the guest goes. In the other case an operator of the cell deletes it
  with `--force`, whose answer names in `mayBeLeftOn` the nodes to look on. *Upgrading:*
  upgrade the node agents.
- **A guest whose storage does not answer does not stop its node agent.** Starting, growing
  and deleting it are given up on and tried again with the next passes, and its
  condition says why. *Upgrading:* nothing to do.
- **A guest is recovered only if its root disk can be reached from elsewhere:** it boots from
  a volume, or the lost node has said that it shares the directory of its guests. Any other
  stays assigned to its node and is started there once that is back, and `:explainRecovery`
  says `RootDiskOutOfReach`. *Upgrading:* on shared storage, recovery needs
  `VELSTRA_SHARED_STATE=1` on every node that has it mounted
  (`velstra.cloud.node.sharedState` on NixOS). Set it before a node is lost. *Identifiers
  and shared storage* in `docs/setup-guide.md` says how to check it.
- **A node that nobody hears leaves a guest running whose root disk only it has,** also with
  `onNodeLoss: restart`. Recovery starts such a guest nowhere else, so stopping it would be
  an outage for nothing. The node does so only if the cell has taken its report that it does
  not share the directory of its guests, and if it has read, while it was heard, that the
  disk was made, that the guest is its own and that it is not being moved. In any other case
  it stops the guest after `fenceAfterS` as before. *Upgrading:* upgrade the node agents
  before the API and the controllers, as for live migrations, and confirm no node as
  switched off until the controllers are upgraded as well. Before you restore the store from a
  snapshot, switch off every machine you cannot reach. See *Upgrade the agents first* and
  *Restore after loss* in `docs/operations.md`.
- **Finished migrations are deleted after seven days.** Open ones stay. The record of a
  `Reboot` between nodes with disks of their own stays until the node says that nothing is
  left of the disk the guest does not use any more. *Upgrading:* the first pass of the new
  controller deletes older records; export them before if you need them. Those of a
  `Reboot`, also deleted ones, wait for node agents with this version, so upgrade the
  agents first.
- **A finished migration does not keep its guest from being deleted.** The record stays for
  its seven days, also without the guest. A migration that is not finished keeps the guest
  as before, also one that is being deleted. Once the guest is deleted, its nodes delete what
  the migration has copied and leave any other `root.raw`, which `status.oldDisks` names. A
  new guest of the same name on the old source gets a disk of its own. *Upgrading:* nothing
  to do.
- **Emptying a node goes on when a destination refuses a guest.** The migration is deleted
  after ten minutes, if nothing has been sent, and the guest is offered to the other nodes.
  One that you created yourself stays.
- **A node accounts for the root disk that a move with `Reboot` leaves on it.** That is the
  old one of a guest that has left, or the copy of a move that was deleted on the way. The
  node deletes it when the guest needs it no more, lists it in `status.oldDisks` until
  then, and the alert `old-disk-left` names the node. A guest that moves back to a node
  keeps the disk it brings. A node deletes such a disk only if it is written down beside it
  that the move has copied it. *Upgrading:* a receiver that filters alerts by the name of
  the rule needs the new one. The old disks of guests that were moved before the upgrade
  are named and stay; `docs/operating.md` says how to remove them.
- **A move with `Reboot` asks the guest to stop until it does.** It is asked every 30
  seconds and taken down after `timeoutS`. A guest with a disk out of place stays where it
  is.
- **`setup` and the node agent say when nftables is missing, or too old** for a node that is
  the gateway for its guests. Such a node needs one that knows `icmpv6 taddr`, as the one of
  Debian 13 does. `setup` writes nothing then.
- **Nodes that share their state directory are updated independently of each other.** Each
  notes its update in a directory of its own, `updates/<node>/`. *Upgrading:* with
  `--shared-state`, an update that failed or was interrupted under the earlier agent is
  started once more if it is still wanted.
- **A guest whose live migration fails in its last step is started again** from its disk
  on the node it was on.
- **The label `velstra.io/fenced-heartbeat` means that the machine is off, and nothing
  else.** Every place that asks for it names the node and says what is confirmed. See
  *Recover after host loss* in `docs/operations.md`. *Upgrading:* set it only for a machine
  that is switched off or without power, not for one that cannot be reached.
- **A recovered guest takes its ports and volumes along,** also on a cell with Fabric, once
  the lost node is confirmed off. That node takes neither back when it returns, and no
  open migration gives the guest back to it. The guest can be moved back later.
- **A port is created together with its security groups.**
- **A new port is set up once its rules are in force.** On a node with Fabric 0.7 a new tap
  is down until Fabric's agent says that it is filtered. A guest that arrives by a live
  migration gets a port through which nothing passes until then. If the agent does not
  answer, the port stays closed and says so. A new guest starts under QEMU without waiting,
  and under Cloud Hypervisor once the port is open. A live migration waits 60 seconds before
  it sends anything, and then ends with the guest where it was: `Moved` names the node and
  the port, with the reason `PortNotFiltered`. The packaged services turn this on if the
  agent can say it; with an agent of 0.6 nothing changes. *Upgrading:* on such a node,
  interfaces whose names begin with `vt` belong to guests. Rename others that do, such as
  `vti0`.
- **The port of a guest that is moved live follows as soon as the guest runs on the
  destination,** also with Fabric. When a move fails, the guest has its port on the source,
  also if it had arrived for a moment and the destination was restarted.
- **Recovery begins when the machine is confirmed off,** or when its quiet time is over if
  it was confirmed before that.
- **Recovery waits for every migration that names the guest.** `:explainRecovery` goes by
  the same rule. Its new reasons are `MayRunAtTheDestination`, `MigrationNotSettled`,
  `MigrationUnreadable` and `DiskOutOfPlace`. A guest with a disk out of place is recovered
  once its `spec.desiredState` is `Stopped`.
- **A guest that goes down with a disk open at the wrong place stays down.** Its node starts
  it again once its `spec.desiredState` has been `Stopped`; until then `DisksInPlace` stays
  `False` and the alert `disk-out-of-place` names the place. See *When a disk is open at the
  wrong place* in `docs/operating.md`. *Upgrading:* before a node is restarted, look for the
  alert.
- **A node that is not heard from ends the guests that can run on another node:** those
  with `onNodeLoss: restart` and those that are being moved. A guest with `leave` runs on.
  The guests are killed at `spec.fenceAfterS` after the last heartbeat, whatever the node is
  waiting for and also after a restart of its agent. `status.onNodeLoss` says what a node
  goes by. *Upgrading:* this needs cgroup v2 and Linux 5.14 or later. On other machines the
  agent ends guests only in its ordinary pass.
- **A node that was away reads whose its guests are before it starts any.** The condition
  `GuestsKnown` says when it cannot tell, and the critical alert `node-ownership-unknown`
  names the guests. A guest that is in doubt for longer than `spec.fenceAfterS` is stopped if
  it can be running elsewhere.
- **A node that gets nothing done is not ready, and says with what.** After five minutes
  `Ready` is `False` with the reason `PassIsStuck`, and it is given no new guests. It goes on
  being heard, and its guests run on.
- **A node says when it could not end a guest at its deadline,** in the condition
  `GuestsCanBeEnded`.
- **A hypervisor that does not answer is a state of its own.** Nothing is ended, given up or
  started because of it before its time is over. A disk that does not answer holds up only
  its own guest.
- **A guest gets a disk only once its node can sync it.** A write of an earlier guest that
  failed on that node is logged there and does not reach the next guest, which begins with
  what is stored. That includes the volumes of a guest that arrives by live migration.
- **Cancelling a live migration under Cloud Hypervisor stops the transfer,** and the guest
  runs on where it was.
- **A receiver that waits for a guest is ended at once** when its migration is given up,
  also under Cloud Hypervisor. One that ends by itself again and again is made anew after a
  growing pause.
- **A migration says when a hypervisor at its destination does not answer:** on which node,
  and what to do. Such a hypervisor is not ended, because a guest may be in it, and the guest
  stays where it is. The migration can be deleted.
- **`:explainMaintenance` names the guests that are on their way** under `moving`, and what
  one that does not go on waits for.
- **A name that is given again starts with nothing.** Answers to an idempotency key,
  lines in the audit and console sessions belong to one account, and `subjectUid`
  says which. When an account or a project is deleted, nobody gets its name before
  its roles, its ways in and the images shared with it are taken away; if something
  is left, the create says what. A role or a share that arrives while its account or
  project is being deleted goes with it or is refused. *Upgrading:* a create that was
  sent before the upgrade and is repeated after it with the same key is made a second
  time, unless it names its object. Look once through `sharedWith` of your images for projects that no
  longer exist, and take them out; by itself that happens for projects deleted from now
  on. A name in `--cell-admin` and in `projects` of a pool still stands for whoever has
  it.
- **Images are fetched from public addresses, or from servers you allow.** That
  holds for the controller, the nodes and the pools, and for redirects.
  `VELSTRA_IMAGE_SERVERS` names the servers inside your network. The cell takes
  images of up to 100 GiB (`VELSTRA_LARGEST_IMAGE_GIB`), and nodes and pools keep
  5 GiB free beside them (`VELSTRA_IMAGE_RESERVE_GIB`). See *Say where images may
  come from* in `docs/operating.md`. *Upgrading:* if images are on a server
  without a public address, set `VELSTRA_IMAGE_SERVERS` first, on every control
  plane, node and pool; with the NixOS modules it is `imageServers` of each. Proxy
  settings of a machine are not used for images.
- **No image comes from an address of the cell.** That is a node, the machine that
  fetches, what it connects to itself, and every range in
  `VELSTRA_RESERVED_NETWORKS`. The API refuses an image whose URL names an address
  that images are not fetched from. *Upgrading:* if a machine of the cell serves
  images at a public address, name it in `VELSTRA_IMAGE_SERVERS`.
- **Every image names in `sourceUrl` where its bytes are.** A capture writes that
  down by itself. *Upgrading:* an image that names a guest only is not `Ready` any
  more. Give it the `sourceUrl` of the file with its bytes, which the guests made
  from it need for a move or a new root disk, or capture the guest again for new ones.
- **The controller verifies several images at once.** Two of one project and eight
  of the cell, so a slow server holds up its own project first. An image whose turn
  has not come, or that is being read, says `Verifying`. *Upgrading:* nothing to do.
- **Nodes and pools fetch images beside their other work.** A slow server holds up
  only what needs its image, which says `FetchingImage`. An image has 30 minutes to
  arrive and a second more for each MiB. *Upgrading:* nothing to do.
- **An image comes from a source that sends at least 256 KiB a second.** The
  controller, nodes and pools end a download that stays below that for a minute,
  say so, and try again later. The first byte has to come within a minute,
  redirects included. *Upgrading:* on a slower line, put the images on a
  server inside your network and name it in `VELSTRA_IMAGE_SERVERS`.
- **Nodes and pools use an image only once the controller has verified it.** A
  guest that names one before then waits, and says so. *Upgrading:* nothing to do
  for images that are `Ready`.
- **The store of a cell on NixOS is etcd 3.7, whatever release NixOS brings.** It
  moves to the next series in a step of its own. *Upgrading:* a cell that already has
  data in etcd 3.5 goes from 3.5 to 3.6 to 3.7, and never directly. Read
  `docs/upgrading.md` before you update it. Debian nodes keep the etcd 3.5 of their
  distribution; with several control planes, run 3.5.37 (`docs/install.md`).
- **A new hypervisor does not serve guest consoles in plaintext.** When its API
  is on another machine, `setup` and the installer now write
  `VELSTRA_CONSOLE_LISTEN=127.0.0.1:8447`. Its consoles open from the API once
  `VELSTRA_CONSOLE_LISTEN` names an address other machines reach and
  `VELSTRA_CONSOLE_TLS_CERT` and `VELSTRA_CONSOLE_TLS_KEY` are set. *Upgrading:*
  machines that already have a seed keep the console they have. Serving it
  without a certificate is deprecated.
- `reconcile.sh` checks API readiness on the port `VELSTRA_LISTEN` gives, and no
  longer only on 8443. It also refuses an etcd certificate that does not name the
  member's `address`, restarts pool agents that run on a control plane, and
  writes a member's private key straight to its place instead of by way of
  `/tmp`. *Upgrading:* nothing to do. The script now needs `lib.sh` beside it, so
  copy the whole `deploy/control-plane` directory.
- `reconcile.sh` restarts etcd only on the members whose settings, certificate or CA
  changed since their etcd started, and on one that does not answer. A run that changes
  nothing restarts none. *Upgrading:* the first run restarts every member once.
- The deploy scripts for control planes take IPv6 addresses as well, and refuse a DNS
  name as a member's `address` right away: etcd listens only on addresses, so such a
  member never started.
- **The NixOS images and modules are based on NixOS 26.11**, with QEMU 11.1.2. Debian
  nodes keep the QEMU of their distribution. Cloud Hypervisor stays at v54.2.
- **A live move is refused when the other hypervisor cannot take the guest over.** A
  QEMU guest needs a node that has its machine type. A Cloud Hypervisor guest goes to
  the same release or at most two releases ahead, never back. The reason names both
  sides. *Upgrading:* a guest that was started by an earlier node agent has to be
  stopped and started once before it can be moved live.
- **New and grown volumes on LVM without a thin pool are zeroed.** That is done
  before a guest can see the space, and the volume says `Preparing` or `Growing`
  with a percentage meanwhile. A disk that can zero by itself is done quickly;
  any other is written once, measured at 300 to 400 MiB/s on a virtual disk.
  Other volumes of the pool go on. A pool agent turns zeroing on in a thin pool
  that has it off. Volumes that exist are left as they are. *Upgrading:* the
  machine of an LVM pool needs `blkdiscard` (`util-linux`).
- **Velstra Cloud is tested with Fabric 0.7.1.** The packaged services keep the state of
  Fabric's programs apart from what machines may share: the agent's last configuration in
  `/var/lib/velstra-fabric-agent`, on NixOS in `fabric-agent` below the node's state
  directory, and the controller's in `/var/lib/velstra-fabric-controller`. *Upgrading:*
  replace Fabric's controllers before its agents, and the agents on nodes without guests.
  The NixOS modules and the node image bring the agent of 0.7, so there the controllers
  come before the first node.
  See *Upgrade Fabric from 0.6 to 0.7* in `docs/setup-guide.md`.
- **A node is known to Fabric as soon as its agent runs,** not only once it gets its first
  port. So Fabric's agent has a configuration when the first guest arrives.
- **A deleted router stays until Fabric has taken its routing away.** Until then the record
  has `deletedAt`, and in a cell that is started without its Fabric the condition `Routed`
  says `CleanupUnavailable`. *Upgrading:* a router that is deleted before the new
  controller has seen it can stay in Fabric. Create a router of the same name and delete
  it, or remove its IP-VRF by hand.
- **A deleted floating IP or load balancer stays until Fabric's leader has let go of it.**
  A routed address is taken off its port first.
- **A routed address is bound to the port its record names, and to no other.** When
  `spec.port`, `spec.address` or `spec.delivery` changes, the controller takes the address
  off in Fabric before it binds it again. It relies on its own record only if that is of
  this very request, and it binds the address again after a port was made anew. The
  condition `Allocated` names the port. *Upgrading:* the first pass of the new controller
  binds each routed address once more, one after the other, which interrupts the traffic of
  that address for a moment.
- **A floating IP keeps its subnet once it has an address.** The API refuses to change
  `spec.subnet` then, and the consoles show it read-only. Create a new floating IP for an
  address of another subnet.
- A backup records its format in `status.format`.
- A resource name may no longer contain a segment that is `.` or `..`.
- Contributions now use the Developer Certificate of Origin (DCO) instead of
  a CLA: sign off each commit with `git commit -s`. A `DCO` check verifies
  sign-offs on pull requests.

### Added

- **Moving guests between NixOS nodes is set in the module:** `sharedState`, and
  `migrationPeers` or `migrationInterfaces` for who may reach ports 4900 to 4950. All are
  off by default. See `docs/local-disk-migration.md`.
- **A QEMU guest keeps its machine type.** The scheduler gives a new guest the newest
  one that every node has, in `spec.machineType`. It stays over restarts and
  upgrades, and an operator can raise it. `status.hypervisor` says on a node which
  release and machine types it has, and on a guest what it runs with.
- **The scripts for control planes limit who reaches etcd.** `first-member.sh` and
  `reconcile.sh` let only the control planes of the inventory reach ports 2379 and
  2380, with an nftables table of their own that etcd loads before it starts.
  *Upgrading:* the next run of `reconcile.sh` sets it on a cell that exists. If another
  machine uses etcd, for example to monitor it, name its address in `etcd.allowFrom`
  first (`docs/control-plane-membership.md`).
- **Ranges no guest may have.** `VELSTRA_RESERVED_NETWORKS` names them, for the API and
  for every node agent. A subnet that overlaps one is refused, and no node sets up a new
  network or gives a new guest an address there. Empty by default. In the
  NixOS modules it is `reservedNetworks`, and ranges in `node.env` count beside it.
- **A script for the first etcd member with mutual TLS.**
  `deploy/control-plane/first-member.sh INVENTORY` converts the single etcd that
  the Debian package installs into the member `reconcile.sh` grows a cluster
  from, and keeps its data. It takes a snapshot first and puts the old
  configuration back when etcd does not start with the new one. Until now this
  step was described nowhere.
- **A unit for the Fabric controller on Debian.**
  `velstra-fabric-controller.service` runs a controller that is installed at
  `/usr/local/libexec/velstra-fabric-controller` on a control plane that has
  `/etc/velstra/fabric-controller.env`. The agents, the admin API and Raft each
  get their own address. All of them are on loopback until set, and an address
  off loopback is refused without mutual TLS. *Upgrading:* nothing starts by
  itself. A unit of your own with this name stays the one in use: the package
  neither restarts nor stops one in `/etc/systemd/system`, and copies one from
  `/lib/systemd/system` there before it installs its own.
- **Choose what a control plane advertises.** `VELSTRA_ADVERTISE_ADDRESSES`
  in the seed, or `quickstart --advertise`, lists the names and addresses that
  go into the certificate and the join tokens, best first. Nothing is added to
  the list. Without it, a machine that listens on named addresses advertises
  those, and one that listens everywhere advertises all of them as before.
  Setup warns when an existing certificate does not carry an advertised name.
  It never replaces the certificate, because joined machines trust that one.
  *Upgrading:* nothing changes until the setting is used. The appliance still
  rewrites `VELSTRA_ADVERTISE` on every boot, so put a choice of your own in the
  new key.
- The setup and quickstart questions about who may reach the console have a
  third answer: only the addresses you name.
- **The API listens on several addresses.** `VELSTRA_LISTEN` takes a list
  separated by commas, `--listen` can be repeated, and `listen` in the NixOS
  module takes a list. A control plane can name its management and its cluster
  address and leave every other network alone. Loopback is always added, on the
  first address's port, because the agents and health checks on the machine use
  it. An address the machine does not hold yet, such as a shared one on a
  standby, is waited for with a warning. *Upgrading:* one address works as
  before. A cell that named a single address other than loopback now also
  answers on `127.0.0.1`. If another process has that port, the API warns and
  carries on.
- `VELSTRA_CONTROLLER_METRICS` in the seed sets the address the controller
  serves its metrics on, or `off`. Only a flag could before, and neither
  installation passes one. The default stays `127.0.0.1:9310`.
- **A node says how it was installed.** `status.installed` on every node:
  the sealed image with A/B slots, the Debian package, or the NixOS module —
  with the operating system, the build it runs, and the slot in use. Read by
  the node from its own filesystem and partition table, never from a label,
  because the kind decides what an upgrade may hand the machine and a guess
  would be a slot written onto a disk that has none. The image now carries
  its build stamp in `/etc/velstra-release`, the same string the package
  calls itself. On the nodes board as *Installed* and *Build*; the first
  piece of the upgrade path in `docs/upgrading.md`.
- **Releases, and the cell as its machines' channel.** A `Release` names a
  channel — a GitHub release's download directory, or a directory copied onto
  the control plane — and the cell reads its `SHA256SUMS`, learns which build
  it holds, fetches every file onto its own disk and verifies each against its
  digest before the release is `Ready`. A channel with two builds in it, or
  none, is refused by name. Nodes fetch a release's files from their own cell,
  so a cell with no route out is upgraded from a directory somebody carried in.
- **Rollouts.** `Rollout` moves the cell's machines to a release one at a
  time: cordoned, drained if asked, told what to run, waited for, put back —
  the control plane last, because the controller runs there. A machine that
  does not come back stops the rollout by name and leaves the rest as they
  were; one the cell cannot update is refused by name and the rest go on;
  paused finishes the machine in flight and starts no other. Every step is on
  the rollout's status, per machine. The node's half is `spec.wanted` and the
  `Updating` condition: fetch, verify, apply — the image into the inactive
  slot and a reboot, or `apt-get install` and the package's own restarts —
  and report `installed` again on the way back.
- **Upgrade from the nodes board.** Pick machines, press *Upgrade*, choose
  the release, and a rollout is made and shown. Releases and rollouts have
  boards of their own under Hardware.
- **An install medium cut for one machine.** *Install medium…* on a node's
  page answers a one-time link to the release's installer ISO with that node's
  join file appended after the ISO's last byte; the installer reads it off the
  medium's own tail and offers the token by name. One download, one stick,
  nothing typed — and the ISO's bytes are untouched.
- **`RESYNC` on watches.** Every watch stream the server ends now ends with
  `{"type":"RESYNC"}` (gRPC: `EVENT_TYPE_RESYNC`). This tells the client to
  list again and watch from the revision that list reports. A filtered watch
  from a revision older than the API's cached history is answered with
  `RESYNC` alone. Reads served from that cache answer `UNAVAILABLE` (503)
  once it has lost the store for 30 seconds.

- **An alert for each object that cannot be read.** `object-unreadable` names
  the kind, the project and the object, and the gauge `objects_unreadable`
  counts them by type. See *When an object cannot be read* in
  `docs/operating.md`. *Upgrading:* a receiver that filters by rule name needs
  the new one.

### Fixed

- **What expires is released before it is forgotten.** An expired snapshot or backup of a
  schedule stays until its pool has removed the bytes, and the default port of a guest that
  is gone stays until its node has taken it down. A copy that a volume is made from does
  not expire, and the schedule says so. *Upgrading:* look once in your pools and backup
  targets for files of scheduled copies that no longer exist, and remove them.
- A volume is not made from a snapshot that is being deleted.
- **A volume has one guest at a time, also in `spec.volumes`.** The API refuses a volume
  that another guest has, lists or boots from, with `FAILED_PRECONDITION`, when a guest is
  created or changed. If two guests list one volume already, one of them gets it.
  The volume names its attachment in the label `volume.velstra.io/held-by`, which only the
  cell writes. A guest that waits for a volume runs without it, says so in the condition
  `VolumesAttached`, and gets the volume as soon as it is free.
  *Upgrading:* a volume that already has two attachments stays with both guests, and the
  new alert `volume-attached-twice` names them. Stop one of the guests and take the volume
  off its list. Upgrade the node agents as well: `VolumesAttached` is theirs, and with
  Cloud Hypervisor only the new agent waits until the volume is closed.
- **A volume is free only once its node has closed it.** That holds when it is taken off a
  guest's `spec.volumes` and when the guest is deleted: the attachment stays until the node
  that has the guest has closed the volume, and no other guest gets the volume before.
  A volume that is put back on the list meanwhile is detached first and then attached anew.
  If the node is lost, the attachment goes with the guest to another node, or goes once the
  guest is gone and the node is confirmed off (`velstra.io/fenced-heartbeat`).
- **A volume has the limits of its attachment for as long as it is open (QEMU).** The
  node compares what QEMU says a disk may take with the limits of the volume and the
  ceiling of its pool, and sets them again where they differ. That holds for an attached
  volume and for one a guest boots from, for limits that were changed, and after a
  restart of the agent or the guest. Limits QEMU refuses are named in `HostActions` of
  the attachment. Cloud Hypervisor takes limits only when a volume is attached.
  *Upgrading:* volumes that are open get their limits on the first pass of the new agent,
  while the guest runs. A guest whose volume or pool has a limit can become slower then.
  Check `spec.limits` of the volumes and `spec.volumeCeiling` of the pools before you
  upgrade a node.
- **Nodes that share their state directory keep each other's images.** A node removes an
  image as one the cell no longer has only when it had reported it before. *Upgrading:* an
  agent of the earlier version beside it still removes images of the others, until it is
  upgraded as well. They are fetched again when a guest needs them.
- **The services on NixOS find every program they run.** So a QEMU guest with a port
  starts there, a cell can update an appliance (`sgdisk`), a root disk can be copied to
  another node (`ssh`, `rsync`), and a controller goes by the name of its machine.
  `nix/programs.json` lists the programs, and a check looks for each of them. The Debian
  package suggests `lvm2`, `rsync`, `openssh-client` and `frr`.
- **A Ceph cluster is deployed on Debian nodes only.** The docs say so, the installer of
  the appliance does not offer one for its spare disks any more, and
  `VELSTRA_BOOTSTRAP_CEPH_OSDS` is refused on NixOS.
- **`VELSTRA_SHARED_STATE` means what it says.** `1` and `true` turn it on, `0`, `false` and
  an empty value leave it off, and the node agent does not start with anything else.
  *Upgrading:* a seed with another value, such as `yes`, has to say `1`.
  `setup` refuses such a value too, before it writes anything.
- **An `update_mask` that names a label changes that label.** What follows `meta.labels.` is
  its name as it is written, with the dots it has. No other spelling of it is touched.
- The last port of `--migration-port-last` is used for guests that arrive, too: 4950.
- **A node with Cloud Hypervisor has a firmware to boot guests with.** The NixOS module
  brings it, and `docs/install.md` says where Debian gets it. Without one the node reports
  `GuestsCanStart=False`, and `setup` writes nothing. *Upgrading:* put it on every Debian
  node with Cloud Hypervisor that is not told to boot guests with a kernel.
- A volume that a running QEMU guest could not get is closed again, and attaching it
  works as soon as it is free.
- etcd and the API can be named with an IPv6 address over TLS, as in
  `https://[fd00::11]:2379`. The services and the node agent did not connect to one.
- **A guest gets the devices it asks for in `spec.devices`.** The agent of its node
  reads the device classes of its own guests, from the API or the store, and gives
  each guest a device that no other guest on the machine holds. A device is free again
  when the hypervisor of its guest has ended, and not while that does not answer. A
  machine that runs Cloud Hypervisor gives guests no devices: such a guest does not
  start there and says so. We have not tried a real device yet. *Upgrading:* upgrade
  the control planes before the nodes. A guest whose device class could not be read
  starts by itself then.
- For a device, a port or an interface that is taken, a guest that waits says
  that it is taken, and not by whom. Operators find that in the status of the node or in
  the log of its agent. *Upgrading:* nothing to do.
- **What a project reads names its own objects, and no machine.** Conditions keep their
  `status` and `reason`, and the sentence says why in words that a project can use:
  `NoValidHost` says what the machines of the cell lack for the guest. An image has no
  `cachedOn` and `fetchingOn` for a project, a backup no `agent`, and `:explainRecovery`
  no `node`. Nor is a project told `status.at` of a volume, `spec.at` of an attachment,
  `status.tapDevice` of a port, and `status.vmmPid` and `status.devices` of an instance,
  whose `spec.devices` says which classes it asks for and how many of each. A refused
  delete names the objects the caller may read and counts the others. Both consoles
  leave the columns about machines out for a project. Operators and agents read
  everything as before. *Upgrading:* a script that reads one of these with an account of
  a project needs one of a cell operator; `reason` is what to branch on, not the
  sentence. A project that sends `spec.at` of an attachment over REST gets a 403,
  whatever is in it; leave it out.
- The labels `velstra.io/fenced-from` and `velstra.io/handed-over` name machines, and a
  project neither reads them nor narrows a list by them. *Upgrading:* nothing to do.
- Of an image that a capture wrote, a project reads the file: `spec.sourceUrl` and
  `status.verifiedSourceUrl` say `file:///` and its name. Sent back like that they change
  nothing. Operators and agents read the whole path. *Upgrading:* nothing to do.
- `?node=` on a list or a watch, and `node` over gRPC, are for node agents and operators.
  A project gets `INVALID_ARGUMENT`. *Upgrading:* a script that narrows by it with an
  account of a project leaves it out.
- A project reads and changes its attachments over gRPC as over REST. `node` and `at` are
  empty there. It may name all of `spec` or `*` in `update_mask`, for every kind.
  *Upgrading:* nothing to do.
- **A field that names an object by its id takes nothing but an id.** That holds for
  `spec.devices` of an instance, `spec.monitors` and `spec.osds[].node` of a Ceph
  cluster, and `spec.node` wherever there is one. *Upgrading:* a guest whose
  `spec.devices` has `device-classes/gpu` does not start; write `gpu`.
- All stores and all Fabric controllers that a setting names count as addresses that the
  machine connects to. One whose name does not resolve any more counts for where it was.
  While one never has since the controller started, no image is read from a public
  address, and the controller's log says which name it is. *Upgrading:* take servers out
  of `VELSTRA_STORE`, `VELSTRA_FABRIC` and `VELSTRA_FABRIC_CONTROL` that no longer exist.
- **A volume is released when the hypervisor says that the guest has let it go.** While
  it does not answer, or answers with an error, the volume stays with its node, the
  attachment says so in `HostActions`, and the node asks again. A guest that has ended
  has nothing open.
- **A backup schedule counts and expires its own copies only.** They are those of its
  volume that carry its uid in the new `spec.scheduleUid`, and not those with its name.
  *Upgrading:* copies made before carry no uid. The youngest still says when the next one
  is due, but no schedule deletes them any more, so the target needs room for them beside
  the new ones. The `Ready` condition of a schedule says how many there are. Delete them
  when you no longer need them.
- **The alert `guest-network-refused` names each guest whose node does not set up its
  network, with the reason and the command to move it.** `velstra explain` takes `--mode`
  for the question `migration`. *Upgrading:* a receiver that filters by rule name needs the
  new one.
- **A subnet no longer takes the range of a network its node uses.** On a node that is
  its guests' first hop, a new segment is not set up when its range overlaps an address
  or a directly connected route of the node, or holds an address the node has to reach
  itself: the API, the store, other nodes, a fabric controller, a resolver, a Ceph
  monitor. The port says so with `AddressRangeOnNode`. Nodes report all of these in
  `status.hostNetworks`; placement, migrations and evacuations pass over such a node with
  `SubnetOverlapsNodeNetwork`, and a subnet that overlaps one carries
  `RangeIsFree=False`. On a fabric no guest gets an address its node has to reach.
  Networks with a `hostBridge` are unaffected. *Upgrading:* segments and guests that run
  stay as they are, and the ports of such a segment report the overlap. Move those guests
  to another subnet before the machine is restarted: after a restart the network is not
  set up again. An upgrade that restarts the machine is one. How to find the subnets
  before is in `docs/operating.md`.
- **Every address a project asks for is judged the same way**: that of a port, a balancer's
  `spec.vip` and a public one, on a first hop and on a fabric. A node carries none that is
  its own, one of its routers or one it has to reach, and none outside the subnet that is
  named; it announces addresses of `external` networks only. The API takes a chosen
  address when its subnet can be read and has it, and when it is
  free. A subnet's `cidr` changes only when it still holds every
  address given out in it, and not to a range that a first-hop node is on itself. A
  balancer in a public range needs `policy.floatingIps`.
  *Upgrading:* an address that is not in its subnet stops being carried with the new
  agent, and the balancer or public address says so with reason `AddressNotAllowed`.
  What only the node can tell is in its log. Create a subnet before anything that
  chooses an address in it.
- **A balancer leads to guests only.** The address of each member is judged like that of
  any guest: when it is named, when it is programmed, and on the node with every pass.
  The node asks and serves a member through the bridge or the wire of its guest, so
  `status.answering` of a port is about that guest. A member that may not have its
  address is left out and named in the condition of the balancer, and the others go on;
  with none left the reason is `MembersNotAllowed`. *Upgrading:* a port on a network with a `hostBridge` is no
  longer a member anywhere, and a new one is refused.
- A node reports in `status.reachedAt` where the others reach it for migrations and
  through a fabric's tunnels, and every node keeps those addresses free of guests.
- `RangeIsFree` counts the nodes that are on a network in that range, and no longer those
  that only need a single address there.
- A port without a network on its node has `Ready=False` with the node's reason, such as
  `AddressRangeInUse`, wherever it is read. The API reported it as programmed.
- A subnet is read when a node or its network cannot be.
- **A range counts on the node a guest is being moved to.** Placement, a migration and an
  evacuation no longer send two overlapping subnets to one first-hop node while the
  first guest is on its way, and the receiving node looks once more. A guest that is
  moved to a first-hop node has its segment there before it arrives.
- Guests on a network with a `hostBridge` no longer keep a node from taking a guest whose
  subnet has the same range. No segment is set up for such a network.
- **Deleting a user takes everything of theirs along.** That is the password, the
  sessions, the tokens of a service account and the roles in projects and folders. What
  may be left makes the delete an error, and sending it again finishes it.
- **A password, a session and a token belong to one user, not to a name.** A user made
  later under the same name starts without them. *Upgrading:* tokens of service accounts
  and sessions made before this version are refused. Mint new tokens
  (`POST /api/v1/users/{id}/tokens`), and sign in again. Passwords stay good.
- **The token of an agent is good for one node or one pool.** It does not speak for
  another machine that has the same name, or gets it later, and a node's agent does not
  report on volumes, nor a pool's on guests. *Upgrading:* nothing to do. A pool agent
  that was given the token of a node needs one of its own
  (`POST /api/v1/pools/{id}:issueCredential`). A token from before this version counts if
  it is no more than ten seconds older than its node or pool, so the clocks of several
  API servers may differ by that much. An agent that is refused after the upgrade needs a
  new token the same way.
- **An agent that uses the API is told what its node or pool needs.** That is itself,
  what is assigned to it, and the networks, security groups, balancers, addresses and
  images of that. Of an older network that has the number of one of these it is told the
  number and when it was made. Of the other nodes it is told their roles and at which
  addresses they are reached; where a Ceph cluster names the node, also what they report
  of Ceph and their disks. All else is refused. An object that cannot be read and does
  not say what it needs is logged by the API, and what it may need is told. The tables
  are in `docs/rest-contract.md`. *Upgrading:* upgrade the API and the agents. A script that
  reads the cell with the token of an agent needs an account of its own. An agent that
  reads the store directly is not affected.
- **A Ceph cluster keeps one of its running monitors when the list changes.** Only a
  node with a monitor can add another, so `spec.monitors` with new names only is
  refused while a monitor runs. *Upgrading:* add the new monitors first, and take the
  old ones out when the new ones run.
- **Every kind of object has one place.** `nodes`, `pools`, `users`, `roles` and
  the other kinds of the cell are named without a project, and instances,
  volumes and the other kinds of a project always with one. Any other name is
  refused for every verb. The table is in `docs/rest-contract.md`. An object
  stored under another name is not served and not taken for deleted, and the log
  names it. `docs/operating.md` says how to remove one.
- `audit`, `usage`, `operations` and `console-sessions` are written by the
  platform only.
- A console session does not hold up the delete of its project. It goes by
  itself.
- A console stream asks at the moment it opens whether the person may still read
  the guest, or operate it if the console is one to type into.
- **A document sent to the API has named fields everywhere.** `spec`, `meta`,
  `meta.labels` and a reported `status` have to be objects, and so does every
  part of a spec that has fields, inside a list too. Anything else is refused
  with the place it sits, on a create and on a change.
- **Every field of an object in a project has a writer.** What a project writes is
  on a list for each kind, and everything else is written by the cell: quota,
  policy, folder and home cell of a project, number, `external` and `announce` of a
  network, the ceiling of a port, place and limits of an attached disk, state,
  replacement and origin of an image, the pool of a copy. The value is judged, so
  clearing a field is a change, and sending one back as it was read is none. The
  table is in `docs/rest-contract.md`, *Who writes a field*. *Upgrading:* leave
  `vni` out when a member of a project makes a network.
- **A network has a number of its own and keeps it.** One that is taken is refused,
  for an operator too, and two networks made at the same time get two. A network
  that is stored with the number of an older one is not put on the fabric, says so
  in `Mirrored` with the reason `NumberTaken`, and takes nothing away when it is
  deleted. *Upgrading:* make such a network again without a `vni`.
- A MAC address chosen for a port has to be free on its network and stays with the
  port.
- **What an object names is of its own project.** That holds for every field that
  names another object: ports, networks, subnets, security groups, volumes,
  copies, guests and the members of a balancer. An image may also be the cell's or
  one that is shared, and the network of a floating IP or a balancer the cell's if
  it is external. It is asked on every create and change, for an operator too, and
  again before a controller or a pool acts. An object that is stored with another
  name is left alone by them and says so in the condition `References`. What the
  fabric has for it is taken off: a floating IP, a load balancer, and of a router
  the networks of others. The table
  is in `docs/rest-contract.md`, *What a field may name*. *Upgrading:* a copy is
  restored into the project it was taken in, also by an operator.
- The affinity and anti-affinity groups of guests, and the members of a security
  group, are counted within one project.
- A pool with volumes, snapshots or backups in it cannot be deleted. *Upgrading:*
  delete them before the pool, also in scripts.
- **A node checks what it opens and wires.** It opens a volume only at the place its
  pool named after it, for an attachment, for the disk a guest boots from and for a
  guest that arrives. A disk that is open elsewhere stays open, is said in
  `DisksInPlace` on the guest and the node, raises the alert `disk-out-of-place`, and
  keeps the guest from being moved. A port on a network whose number is an older
  network's gets no wire on the fabric and says `NumberTaken`. A capture of another
  project's guest is refused. What names something of another project is given
  nothing by a node: no wire, no start, no place for a guest that arrives. A balancer
  leads to no port without a wire, and to nobody while it names something of another
  project. A migration moves a guest of its own project only.
  `docs/operating.md` says what to do. *Upgrading:* a running guest loses the wire of a
  port whose network is not of its own project, a network of the cell included, or
  whose number belongs to an older network.
- An old subnet under a network's number is taken off the fabric also when the
  network has more than one subnet, and `Mirrored` says so while it stays.
- Hardware added to a guest, and a size by hand, need the project's leave also
  when the guest is there already.
- A Cloud Hypervisor guest that boots from a volume can be moved live. The node it went
  to asked for a root disk of its own.
- **A volume can be taken from a running Cloud Hypervisor guest.** It counts as open
  until the guest has let it go and the file is closed, on every kind of pool.
- **A guest that has its root disk starts without its image.** The node fetched
  the image again when its cached copy was gone, and the guest stayed down until
  that worked. An image is only needed to make a root disk. A guest that has
  none yet still waits for it, and says so in `HostActions`.
- **A volume on LVM may have a `-` in its name or its project's.** It was made
  and then never found again, so it stayed `Provisioning`. A logical volume is
  now named with `+` for each `/`, which reads back for every name.
- **A pool in an LVM thin pool makes volumes.** `lvcreate` refused an option that
  only a new thin pool takes. The node image brings LVM's tools for its pool
  agent.
- **A volume in a directory pool is as large as asked for.** One made from an
  image or a backup that is not a whole number of GiB kept the size of that when
  the request was the next whole GiB. *Upgrading:* a volume that was made so gets
  its full size when it is next grown.
- **Emptying a node sends no guest to a machine that is out of service.** One in an
  open maintenance window, one that is not ready, one that has gone quiet and one
  that is being emptied itself are left out, as in placement. `:explainMaintenance`
  names the reason for each. *Upgrading:* nothing to do. If no other machine is
  left, the guests stay until one is.
- **A guest that was moved before is moved again when its node is emptied.** The
  finished migration kept it where it was. The next one gets a name of its own,
  `<guest>-off-<node>-2`. *Upgrading:* a node that is still marked for emptying
  gives up the guests that stayed on it.
- **A node's memory is given out once.** Every guest of a node that is being
  emptied is counted where it is sent, so they spread over the machines that have
  room, the largest first, and what fits nowhere stays until something does. A
  guest on its way, and one that was placed a moment ago, count for placement, for
  a migration and for `:explainCapacity` too. A node that is to receive a running
  guest and has not the memory says so in the migration's `HostActions` condition
  and waits. *Upgrading:* nothing to do. A migration that never finished holds its
  room at the destination until it is deleted.
- **`:explainMaintenance` knows which nodes hold an image.** It took an image's
  name for its digest and said of every guest without a boot volume that no node
  had its image. The log line about a guest that stays on a node being emptied now
  points there.
- **A maintenance window can be declared while another one cannot be read.** The
  API answered 500 to every new window until that one was gone.
- **A guest that starts or stops does not cut its neighbours off from their
  gateway.** On a node that is its guests' first hop a bridge now has a MAC of its
  own. It used to have the lowest one of its guests' wires, and when that changed
  the others lost their gateway for up to half a minute. *Upgrading:* a bridge that
  exists keeps its behaviour until it is made anew, after a restart of the machine or
  once no guest is on it. To change that at once, give it the MAC it has as its own:
  `ip link set dev BRIDGE address $(cat /sys/class/net/BRIDGE/address)`. Its guests
  notice nothing of that. Do not give it another one: they would lose their gateway
  for the same half a minute.
- **An LVM volume can be attached to a running QEMU guest.** It was opened with
  the driver for regular files, which refuses a block device.
- **A QEMU guest starts from a volume with a short name.** The volume's name
  was given to QEMU as both the drive's id and its node name, which it refuses
  when they are the same: every volume name of up to 31 characters.
- **QEMU guests can be moved between machines that share their state
  directory.** The sockets of a guest were made beside its disk, so on shared
  storage every machine saw the sockets of all the others. Each reported their
  guests as failed ones of its own, and the destination of a migration asked the
  source's monitor for its receiver: the migration stayed at `PreparingReceiver`.
  The five sockets are now in `/run/velstra-guests`, readable by root alone, or
  where `--sockets-dir` says.
- **A Cloud Hypervisor guest is reached by its own machine only.** Its sockets
  and the address of a receiver are where QEMU's are, on the machine that runs
  it. A guest that arrived by migration can be moved on, and is stopped when it
  is told to.
- **A guest whose hypervisor does not answer is given three minutes.** Until then
  the node reports it as failed and leaves it running, because a busy hypervisor
  answers late. After that it is ended and the guest is started again, never two
  at once. A guest that is deleted or stopped has ended before the node goes on,
  also when it arrived by migration.
- **A guest whose hypervisor fails says why.** The instance is `Failed` and gives
  the cause in plain words, on QEMU and on Cloud Hypervisor, also when the
  hypervisor ended before anything could speak to it: the CPU model, a disk,
  memory, a device, or that the operator sees the details. Those are in the log
  of the node agent: the hypervisor's own words, with the instance's name. A
  migration says the same of a receiver. The next attempt is made at once, and
  when it fails again 10 seconds later, then after twice as long each time, up to
  5 minutes. Stopping the guest and starting it again does not wait. On the node,
  `systemctl --failed` lists such a guest until it is started, stopped or deleted.
- **A volume has its full size before it has its name,** in a directory pool and in
  Ceph. An agent that ends while it makes one starts it anew.
- **Creates and changes sent in parallel are no longer refused for each other's
  sake.** Every create and every change is checked against what the cell holds,
  and of several checked at the same moment all but one got 409 `ABORTED`, "the
  object has moved on", although nobody had touched the object. The API now
  repeats the whole check, quota included, and answers with its result. A 409 is
  still the answer when the object itself has changed or the name is taken.
  *Upgrading:* nothing to do; clients that retry on this 409 keep working.
- **Stopping an agent no longer waits for a backup or an image.** On SIGTERM a
  node or pool agent finishes what takes seconds and ends within ten, where a
  long copy held it until systemd killed it after 90. A copy that was broken off
  is made again after the start. The units now signal only the agent, not the
  export it runs, so a planned stop is no longer recorded on the backup as
  `CopyFailed`. *Upgrading:* the stop during this one upgrade still behaves the
  old way.
- `quickstart` and `setup` offer the machine's own addresses on the port the API
  answers on, when `VELSTRA_LISTEN` names one address and also listens on all.
  `quickstart --advertise ""` takes an earlier list back.
- The API no longer writes a console's one-time ticket to its log when the node's
  console cannot be reached. The contract now shows both parameters a console
  stream needs, `session` and `ticket`.
- **A migration address that is loopback on its own node is refused.** Debian
  resolves a machine's own name to `127.0.1.1`, so a receiver told to listen on
  that name waited where no other node could reach it. *Upgrading:* where
  `VELSTRA_MIGRATION_ADDRESS` is a name, check that it resolves to the node's
  real address on the node itself.
- A name in `VELSTRA_LISTEN` with several addresses is served on the first one
  the machine holds. `[::]` also takes IPv4 whatever `net.ipv6.bindv6only` says.
- **A second `setup` takes nothing away that it was not asked about, and gives
  nobody access back.** On a control plane of a grown cell it replaced the store
  list with `127.0.0.1:2379`, and the API did not start. It keeps the list now
  and says so. With `setup --config`, removing `VELSTRA_SSH_KEY`,
  `VELSTRA_CONSOLE_LOGIN` or `VELSTRA_PASSTHROUGH` from the file revokes it, and
  the names of all other keys kept from the old seed are printed. An unknown key
  that looks like a secret is refused by name, since every account can read the
  seed. A seed whose mode was made stricter keeps that mode. *Upgrading:* an
  answers file that relied on the old seed for one of the three access keys has
  to state it.
- **One etcd member down no longer fails writes.** The API spread its requests
  over all members of the store and went on giving a stopped one its share, so
  with one of three down and a healthy quorum about half of all writes answered
  `500`. Every process now uses one member and moves to the next when that one
  stops answering. A write is sent again only when it is certain that nobody
  received it. One whose answer was lost is reported, because it may have been
  made: that is what remains for the requests in flight when a member dies or
  the leader stops. A member that goes silent, as behind a pulled cable, is left
  after 1.5 seconds and given up after three, instead of after 25. The state
  store being unreachable is now `503 UNAVAILABLE` and no longer
  `500 INTERNAL`, and the message says whether the change may have been made.
  `/readyz` answers within two seconds when the store does not. *Upgrading:*
  nothing to do; a client that treated this `500` specially should look for the
  `503`.
- **An answer during an outage of the state store says what was made.** A create
  whose object is stored and whose operation is not says that the object exists
  now, and for a node or a pool where to get its credential. A create with an
  `Idempotency-Key` that was cut off there is finished by the next attempt with
  the key, two minutes later, and makes no second object; it needs the rights
  that the create needs. That holds for a name the platform picked; one with an
  `id` of its own answers `AlreadyExists`. "Was not carried out" is said only when
  nothing was written, and otherwise the answer names what was, and what may have
  been because the store did not answer. When the store fails while a key is being
  claimed, the answer is the store's error. The lookup of the caller's token answers
  `503` like everything else. *Upgrading:* nothing to do.
- **Ending sessions reports what the store could not do.** A password change, a
  sign-out, a revoked token and the delete of a user, a node or a pool answer
  with an error when a session or a credential may be left, and say how to remove
  it. *Upgrading:* a client that deletes one of these can get `503` or `500`
  although the object is gone; the message says so. The delete of a user can be
  sent again.
- A guest that is refused because its name is taken no longer leaves a port
  behind.
- An API that listens on a name takes the address other machines reach when the
  name also stands for loopback, as a Debian machine's own name does, and logs a
  warning when loopback is all there is. *Upgrading:* a cell with a name in
  `VELSTRA_LISTEN` may listen on another address of that name; `ss -tlnp` shows
  which.
- **etcd can read the certificates the control-plane reconciler installs.**
  They are in `/etc/velstra/etcd`, and the Debian package ships `/etc/velstra`
  closed to everyone but root, so etcd failed with `permission denied`. The
  reconciler now lets the `etcd` group pass through the directory (0710).
  *Upgrading:* run the reconciler again, or
  `chgrp etcd /etc/velstra && chmod 0710 /etc/velstra`.
- The Debian node agent starts on a machine where `modprobe vhost_vsock`
  fails: a kernel with it built in, a container, or a control plane that runs
  no guests. A guest that needs the device still fails by name.
- **The guest console's address can be set on every platform.**
  `VELSTRA_CONSOLE_LISTEN` and `VELSTRA_CONSOLE_ADVERTISE` were read by the
  Debian unit only; the node agent now reads both itself, so they work on the
  appliance too. When the API is on the same machine and neither is set, the
  console listens on loopback instead of every address. Serving it without TLS
  on an address other machines reach logs a warning that names the address and
  the settings to change. *Upgrading:* a node whose API is on another machine
  still listens on every address, and one without a console certificate still
  serves plaintext, now with the warning. A control plane that a second control
  plane reaches for its guests' consoles has to set `VELSTRA_CONSOLE_LISTEN`,
  since loopback was never an address the other one could use.
- **Setup keeps the settings it does not ask about.** `ensure-tls`, which runs
  on every boot of the appliance, and a second `setup` or `quickstart` wrote
  back only the keys they had a field for. The migration address, the
  certificates of the console, the store and the fabric, and any other line
  an operator had added were gone afterwards. Every such key now stays. New
  answers still replace the keys they answer, and setup names each key that is
  no longer in the seed. A second `quickstart` also keeps the store, fabric and
  pool a cell has been given since. *Upgrading:* a key lost to an earlier run
  has to be added once more. To drop a key setup does not ask about, delete its
  line.
- **`systemctl stop` is a hand-over, not a crash.** The controller, the node
  agent and the pool agent acted only on Ctrl-C, so SIGTERM killed them where
  they stood. A leading controller kept its lease, and the cell had no
  controller until the lease ran out. It now gives the lease back first.
- **Cloud Hypervisor transfers over the network are encrypted on both ends,
  or refused.** The receiver was never given its certificates, so with
  `VELSTRA_MIGRATION_TLS_DIR` set every transfer failed, and without it a
  guest's memory crossed the network in the clear. Both ends now use TLS over
  TCP and refuse a transfer without certificates, as QEMU already did.
  *Upgrading:* a node on Cloud Hypervisor with `VELSTRA_MIGRATION_ADDRESS` and
  no `VELSTRA_MIGRATION_TLS_DIR` no longer receives guests until it has
  certificates; upgrade both nodes before moving a guest between them. The
  statically linked v53.0 release binary is stopped by its own seccomp filter
  when it sends over TLS; a build linked against glibc is not.
- **A QEMU receiver listens on the migration address only.** It was started
  with `tcp:0:<port>`, every address of the machine, while its peers were told
  `VELSTRA_MIGRATION_ADDRESS`. It now binds that address. *Upgrading:* the
  address has to be one this machine holds, or a name that resolves to one. A
  node that names an address translated to it from elsewhere must name its own
  instead, or arriving guests are refused with QEMU's bind error.
- **What an object that cannot be read may need is kept.** An object can be stored
  in a shape the running version does not understand. It now counts as present for
  everything it may hold: the wire of a guest, an address, a volume, an image, a
  network on the fabric, a place on a node, a project's quota and usage. Only what
  depends on it waits. See *When an object cannot be read* in `docs/operating.md`.
- **What an object that cannot be read names, or may name, is not deleted.** Between
  two such objects only what is written there counts, so neither keeps the other for
  good. An operator of the cell can delete one with `?force=true`, or
  `velstra delete --force`; the audit log names who did it. A maintenance window that
  cannot be read closes the node it names to new guests, for the API's capacity
  report as well, and `:explainMaintenance` lists it in `unreadableWindows`.
- **One object that cannot be read holds up only what depends on it.** Disks, device
  classes, addresses and networks of others go on, and a node agent judges each port
  on its own. *Upgrading:* nodes that filter their guests' traffic themselves keep a
  record of what is in force in `/run/velstra-first-hop/`. If an object cannot be
  read at the first start of the new agent, before there is a record, that node
  leaves its whole filter table as it is until everything on it could be read once.
- **Nodes are told who is in a security group.** The members of a group come with it,
  wherever they run. If a port cannot be read, the groups it may be in are named as
  unreadable to the nodes. *Upgrading:* guests in such groups can reach each other
  across nodes once the API is upgraded, which is what the rules say.
- **A record that cannot be read changes nothing for running guests.** When a read of
  the cell fails or is incomplete, a node agent leaves in force what is in force, also
  right after it was restarted. A new guest whose rules cannot be read starts closed,
  or waits. After three failures in a row the node says so in the new condition
  `CellRead`, because a rule removed in the meantime is still in force there. A pool
  agent that cannot read its pool, the images or the backups waits. See *When a node
  cannot read the cell* in `docs/operating.md`. *Upgrading:* nothing to configure;
  upgrade the API and the agents.
- **Every heartbeat the cell accepted counts for `spec.fenceAfterS`,** also when the
  agent cannot read one of its lists.
- **A list says what it had to leave out.** Lists name the objects that cannot be read
  in `unreadable`, and node agents treat those as they last knew them.
- **An agent that reads the store directly serves load balancers.**
- **Node agents read complete lists.** A list is followed to its last page, however
  many objects it has. An error on any page fails the whole read, and so does a list
  whose pages do not belong together or that never ends. The console's pickers for
  projects, nodes, roles and releases show every entry. *Upgrading:* nothing to
  configure; upgrade the agents as well as the API.
- **A console does not depend on how many others were opened.** A node looks up the
  one session a ticket names, and is given only sessions for its own guests that can
  still be opened. Sessions nobody attached to are removed ten minutes after their
  ticket has expired; those that were used are kept for a day as a record.
- **An object counts as absent only when the API says so,** by the status and the
  code of its answer.
- **Retention keeps the current version of an image** also when two versions were
  published in the same millisecond.
- **An image captured from a guest becomes ready.** Its bytes are on a backup
  target, and the check of new images only read `http(s)` sources, so every
  captured image was refused. It is ready now when a capture in the image's own
  project wrote those bytes. One whose capture has been deleted since has to be
  captured again.
- **One address, one holder, under concurrency.** Two writers that counted a
  subnet's free addresses before either wrote could both hand out the same
  one: two address-controller replicas on two ports, a port and a floating IP,
  a load balancer's VIP, or an address pinned through the API while a
  controller allocated it. The compare-and-swap on each object never saw the
  other object. Every writer that gives out or pins an address now commits
  against the subnet's allocation watermark, read before it counts; the one
  that commits second loses, counts again, and takes the next address — or,
  through the API, is answered `ABORTED` and told on retry who holds it.
  Admission in the store takes several watermarks in one transaction, so the
  API's pin commits against the cell's admission watermark and the subnet's
  together. Changing a pinned address or moving it to another subnet takes the
  same turn; an edit that leaves the address alone does not.
- Require heartbeat-scoped external fencing confirmation before recovering
  guests, force-stop guests during self-fencing, and preserve unknown guests
  during recovery from a restored store.
- A controller that becomes the alert leader, or starts as one, announces
  every alert still active instead of only new transitions. Before, an alert
  already active when a standby took over was never sent, and what the old
  leader had not delivered was lost with it. Re-sent messages carry
  `"replay": true`. Every webhook message now has a stable `fingerprint` for
  deduplication, because delivery is at least once. A controller that stops
  leading drops its retry queue.
- Alert delivery no longer runs inside the alert pass. A webhook that hung
  with a full retry queue used to hold one pass for over an hour, and with it
  fresh alerts, the mail, the heartbeat and the drift gauges. Each target now
  has its own worker, with an ordered queue bounded at 512, exponential
  backoff (5 s up to 5 min) and its own acknowledgement, so a transition the
  webhook took is not re-sent because the mail failed, and the reverse. The
  heartbeat runs on its own one-minute timer. `alerts_undelivered` is now
  labelled by `target`. A lease lost and regained between two passes now
  also counts as a change of leader.
- Serialize API admission with atomic store transactions so concurrent quota
  and exclusive-volume checks cannot both succeed. Keep deleting attachments
  exclusive until their finalizers finish.
- Persist update attempts across reboot and rollback, prevent overlapping
  updates, preserve operator maintenance, and pin rollout targets.
- Retry failed release-channel reads and restore missing local artefacts.
- Write credentials and snapshots with private permissions from creation,
  recover interrupted quickstart enrollment, and keep curl secrets off argv.
- Wire the documented NixOS API TLS options and update rustls to 0.23.45.
- Expire controller leadership on a hard deadline, timed from when the last
  successful renewal was sent: a slow or stalled store call no longer keeps a
  leader acting after a challenger may take the lease over, and a renewal
  acknowledged after that deadline is not believed. The controller refuses a
  `--lease-seconds` outside 3..=3600.
- Keep the watch caches consistent with the store. A cache now starts its
  watch at the exact revision its list was read at, so writes made during
  startup or a re-list are no longer replayed over newer state. It decodes
  watched objects through the same checks as every other read, including
  revision and cell placement. A node's filtered watch honours
  `fromRevision` instead of silently starting from now. When a cache has to
  list again, its subscribers are told to resync instead of being fed past
  the gap. The API's cache and the controllers' cache now share one
  implementation.


- **A rebooted control plane kept its cell.** On the sealed image the store
  wrote to etcd's default `/var/lib/etcd`, which is the volatile root: every
  object in the cell lived in RAM, and the first reboot of the control plane
  emptied it — the nodes were gone from the list, and so was everything
  else, while the bootstrap password under the state directory survived and
  signed the operator into what looked like a cell with no nodes. The store
  now lives at `/var/lib/velstra/etcd` on the data partition, every unit that
  reads the seed or writes the state is ordered after that mount, and the
  image check reboots the machine and finds its objects still there.
- **Approving a machine is one write.** The approval and who approved it
  were two writes, and a machine polling for its credential between them
  was approved with nobody recorded — and refused, in words that sent the
  operator back to press *Approve* again. That was the error on the
  installer's screen the moment after *Let it in*. The approver is now
  stamped in the same revision as the flag, so there is no between.
- The OpenAPI document placed `enrollments` under a project; they are the
  cell's, and are served at `/api/v1/enrollments`.

### Security

- **Images must be self-contained, and are what their record says.** An image
  is raw or qcow2, as `spec.format` states it. A qcow2 that names a second file,
  is encrypted, or needs a feature this platform does not know is refused, with
  the reason on the image's `Ready` condition and on what was made from it. The
  format of every disk is stated wherever one is opened or converted, and a
  conversion runs with its two files and limits on memory and output, ends when
  it makes no progress for half an hour, and ends with the agent that asked for
  it. The short `qemu-img` calls beside it are given up on after a minute. A
  volume it did not finish is made again. An image may hold a disk of up to
  4 TiB.
- **A `file://` image is what a capture wrote**: a file below a backup target
  that is named after its digest. Anything
  else needs an `http(s)` source. A capture makes such an image, or a cell
  operator.
- **What was verified is what is used.** An image whose source, digest, size or
  format changes is not `Ready` from that write on, and neither a node nor a
  pool fetches it before it was verified again.

  `--import-image` takes `--format`, and assumes raw. Volumes on LVM and Ceph
  are always opened as raw, whatever they are called.
- **The options of both hypervisors are written in one place.** Names, paths
  and addresses are quoted for QEMU. Cloud Hypervisor is given only what needs
  no quoting. A guest's files have absolute paths without `..`, and a guest is
  sent to `tcp:<host>:<port>` or to a local socket.
- **Cloud Hypervisor v54.2 is shipped and is the minimum.** v55.0 is not
  supported; a release after it is. The node image and the NixOS module have
  v54.2. The node agent starts no guest with an older release, with v55.0,
  or one that does not name its version, and says so as `GuestsCanStart=False`;
  guests that are already running are left alone. New guests are placed on other
  nodes, and none is moved to this one.
  On Debian the hypervisor is not part of the package: install v54.2 at
  `/usr/bin/cloud-hypervisor` first (`docs/install.md`), because the package
  refuses to upgrade a machine whose guests it could not start afterwards.
- **What a guest gets from its node is a short list.** An address, the metadata
  service and names on `169.254.169.254`, and where the node is its first hop, a ping
  of its gateway and the balancers of its segment. The machine answers a guest nothing
  else, on any of its addresses and with any datapath. See *What a guest reaches of
  its node* in `docs/rest-contract.md`.
- **A subnet or a balancer address that no machine can hold is refused:** loopback,
  multicast, unspecified and broadcast addresses. *Upgrading:* one that is stored
  already can be read and deleted. Guests on such a subnet do not start on a node that
  is their first hop.
- **A MAC, an address and a prefix are read strictly and written one way.** The API
  refuses a port whose `mac` or `address` is not one, and a prefix length that is not
  digits. A member of a group is one address, also when it is written with the length
  of its subnet. A guest with a port whose MAC cannot be read does not start.

A node that is the first hop for its guests (`VELSTRA_LOCAL_NETWORK=1`) judges what they
send and receive:

- **Guests are forwarded to the network of the default route and what lies behind
  it,** and not to the machines of the cell or to another network the node is on.
  `VELSTRA_GUEST_DENY_NETWORKS` closes more, `VELSTRA_GUEST_ALLOW_NETWORKS` opens a
  network the node is on, and `VELSTRA_GUEST_API=1` opens the API.
- **A guest starts once its rules are in force.** The node needs `nft` and
  `nf_conntrack_bridge` for that. Without them guests with rules wait, and the node
  says so in its condition `GuestsFiltered` and with the alert `node-cannot-filter`. No
  guest is placed on or moved to a node that would not start it. Each port has its own
  rules: one whose rules `nft` refuses is shut, and the others get theirs. In the same
  way a segment that cannot be set up is closed, and the others work. One that works
  already goes on as it is while `ip` refuses to set it up again, and the node says so.
- **Both ends are asked.** Between two guests, on one segment as well, and between a
  guest and a balancer, the egress rules of the one and the ingress rules of the other
  have to allow a connection.
- **A direction with a rule is closed for everybody the rule does not name,** also
  while a group it admits has no members, and a port that names a group that does not
  exist is closed in both directions. The local load balancer goes by the same answer
  and by the rules its members have at that moment.
- **A guest sends from its own MAC and addresses only.** It sends no answers of a
  router or a DHCP server. IPv6 privacy addresses work for what a guest begins, and
  stay the guest's while it uses them.
- **A tap whose port does not exist is closed.**

This was tested with packets between network namespaces and in the Nix checks.

*Upgrading:* before you begin, check on every node that is a first hop that `nft` is
installed and that `modprobe nf_conntrack_bridge` works. After the upgrade a node
without `nft` takes no guest, and one without the module none with rules: it drops out
of placement, and its free room out of the capacity of the cell.

Upgrade the API first and the nodes after it. The rules above hold for the
guests of a node from the first pass of its new agent; until then a running guest stays
as it is. So look first whether yours depend on something else:

- a service on the node, on a machine of the cell that is known to the node (the API,
  the store, and every node that reports where its console answers), or on another
  network the node is on. Set `VELSTRA_GUEST_ALLOW_NETWORKS` for a network they need;
- a virtual IP, bridged containers or another MAC than the port's. There is no setting
  for these yet;
- a DHCP server or router advertisements of a guest's own, for its neighbours;
- an address set inside a guest whose port has none. Give the port that address;
- neighbours, for a guest with rules on a node without `nf_conntrack_bridge`: it
  exchanges nothing with them until the module is loaded;
- a node with a plain tap and without `VELSTRA_LOCAL_NETWORK` that forwards for its
  guests by routes or rules of your own. What enters by a tap is not forwarded there;
- a neighbour or a balancer, where one of the two has rules that do not say so;
- a rule from a group that has no ports in it, or a group that does not exist.

Then name what guests must not reach on the network of the default route in
`VELSTRA_GUEST_DENY_NETWORKS`: it is open to them, a NAS or a switch on it included.
Other machines see the node's address as the source of what a guest sends, so whatever
trusts a node by its address, an NFS export for example, trusts its guests. Every node
with guests needs `nft`, whatever its datapath; the package and the NixOS module bring
it. A rule, subnet or port stored with an address or prefix length like `+8` has to be
written again. The ports of live migration (4900 to 4950) and of etcd belong only
between the machines of the cell: the Debian package brings no firewall, and the Nix
image opens 8443, 8447 and 22 to every network. Drain a node before you downgrade it.

- **Tenants on one node no longer route into each other.** On a node that is
  its guests' first hop (`--local-network`), every subnet is a bridge with its
  gateway on the host and forwarding on, and the firewall's `forward` chain
  accepted anything no port had a rule about — so a guest that set a route to
  another project's range was forwarded there, and masqueraded on the way.
  The node agent now drops every packet routed from one of its bridges to
  another, ahead of the established-connection accept, so flows that are
  already open are cut too. The one way across is a routed floating IP held by
  a guest on the node; that traffic is still judged by the target port's
  ingress rules, and it is no longer masqueraded to the target segment's
  gateway. **Upgrade note:** this adds a drop rule on live nodes. Anything that
  relied on reaching another network's private addresses through the node —
  across projects or between two networks of one project — stops working on
  the first pass of the new agent, and needs a routed floating IP instead.
- **A guest can no longer ask DHCP for its neighbour's lease.** On a node that
  is its guests' first hop the DHCP responder listens on the shared bridge, so
  it learned the segment but not the tap, and identified the guest by the MAC
  written inside the request — which the guest chooses. A guest naming a
  neighbour's MAC was answered with that neighbour's address, hostname and
  options. The node's anti-spoofing table now drops a DHCP request whose
  client MAC is not the MAC of the port behind the tap it arrived on, so the
  promised (tap, MAC) identity holds on a shared bridge too.
- **Two projects on one range no longer share a first-hop node.** Nothing
  keeps two projects from both choosing `10.0.0.0/24`, and on a fabric nothing
  should. But on a node that is its guests' first hop each subnet is a bridge
  holding its gateway and a route for its range, so the second project's
  subnet claimed the same gateway and route as the first. Which guest a packet
  reached was then up to the kernel, and the metadata service stopped answering
  either guest on the shared address. The node agent now builds one segment
  per range: the one already up keeps it. A port arriving on an overlapping
  subnet gets no segment, reports `Ready=False` with reason
  `AddressRangeInUse`, and is left out of DHCP and metadata. The scheduler,
  `:explainPlacement`, migrations, `:explainMigration` and evacuations reject
  such a node with `SubnetOverlapsOnNode`. Cells with a fabric are unaffected.
  **Upgrade note:** a node that already carries two overlapping subnets keeps
  both as they are; the ports of the later one report `AddressRangeInUse` and
  the agent logs a warning. Move one of those guests to another node.

## [0.1.0] — 2026-09-10

### Added

- **Retryable creates.** `Idempotency-Key` on every create: the second attempt
  is answered with the first attempt's operation and target, having made
  nothing new. The request is fingerprinted, so a key reused for a *different*
  create is refused rather than answered with somebody else's object; a claim
  is written before the work, so two attempts arriving together cannot both do
  it. Keys are remembered for a day and swept. A create that lets the platform
  pick the name had no handle at all: the request that timed out may have
  landed, and the only way to find out was to look — the race the retry was
  trying to avoid.
- **An image has a life stage.** In service, deprecated, retired, with a
  replacement named. A family resolves past a deprecated image while a pinned
  digest keeps working; a retired one is refused for anything new and does not
  touch what is already running. Publishing a newer image deprecates the one it
  supersedes and points forward. The refusal names where to go.
- **What a guest is using.** CPU time, resident memory, bytes and packets
  across its wires, and — from the VMM's own monitor — what its disks have
  moved. Counters for a monitoring system, one CPU rate for a person, computed
  over the interval rather than since boot. Reported on a five-minute cadence
  of its own: every counter moves on every pass, and a reading per resync would
  be a status write per guest per pass.
- **Network traffic on the bill.** Each hourly usage reading carries the bytes
  that crossed the project's wires during it, and `:explainUsage` sums them.
  The node carries each guest's totals across a tap that was remade, so a
  restart or a migration no longer loses everything since the last reading.
- **Four more quota dimensions** — snapshots, backups and the gibibytes they
  hold. `:explainUsage` now bills every dimension the platform counts,
  including load-balancer and device hours.
- **Load-balancer health checking.** The node opens a two-second connection to
  exactly the ports a balancer names and reports what answered; the controller
  programs the members that did. Failing open, because a check that shuts
  everything down in doubt is worse than no check.
- **Agent credentials can be rotated.** Listing and revoking a machine's
  credentials, an optional end date, and a purpose to tell three apart.
  Issuing still never revokes, so rotation has no gap.
- **Alert severity, suppression, retry and a dead-man beat.** Every rule
  carries a severity, in one table that is also what the gauge iterates. A
  machine inside a declared maintenance window does not page. A refused
  delivery is kept and tried again. Once a minute the leader posts a heartbeat
  — alert on its *absence*, because every rule here fires only when something
  is wrong and a controller that is down produces the same stream a healthy
  cell does.
- **Labels can be set from the console**, and an object's page shows its
  history: what was accepted, by whom, and what was refused, in the words the
  person read.
- **A command-line client**, `velstra`, built from the same description of the
  platform the console and the OpenAPI document are.
- **A load balancer that balances on a cell with no fabric.** Until now a
  `LoadBalancer` was programmed into the Velstra fabric and nowhere else: on the
  local-bridge datapath it took an address, said nothing and forwarded nothing,
  while being in the model, on the console, in the contract and in the API. Each
  node now holds the balancer's address on its own bridge and splices
  connections to the members it carries, reporting what it serves in
  `status.balancers` — from which the controller says `Served`, naming the
  nodes, or `NoDataPlane` when nothing is.

  It **passes TLS through** rather than terminating it: the guest presents the
  certificate and this platform never holds a tenant's private key, which it has
  nowhere safe to keep — it refuses `encryptionKey` for that reason and would be
  contradicting itself. It balances only across members on the node holding the
  address, because without a fabric there is no path to a guest on another
  machine, and it is round robin. All three are said out loud rather than left
  to be discovered.
- **Router advertisements** on a cell whose datapath is the local bridge: one
  prefix per IPv6 segment, on-link and autonomous, plus an answer to a router
  solicitation. It is the only mechanism that configures a guest with no IPv4
  address, because every other route into a guest's configuration goes through
  a metadata service on a v4 link-local. On a fabric cell the node says nothing:
  a router claiming a link it does not route is worse than no router.
- **DNS.** A resolver on every node, authoritative for the cell's guests and
  forwarding for everything else, with its own `velstra.internal` namespace.
- **The package is installed in CI**, on the Ubuntu runner it targets: the
  binaries run, the units are installed and none is enabled, installing a
  second time does what an upgrade does, and removing it takes the binaries
  away. Everything the package check proved before was proved by *inspecting*
  the file.

### Fixed

- **A node never said what carried its guests' traffic.** `status.datapath` now
  reports it — `tap`, `local-network`, `fabric` or `fake` — and a bare `tap`
  raises `node-wires-nowhere`, naming the setting that fixes it. `tap` is the
  default when a seed names no datapath, and it gives a guest a wire with
  nothing at the other end: an address, a gateway that answers nothing, and no
  way off its own machine. Correct on a node whose fabric carries the segment,
  a silent dead end on one without — and nothing anywhere said which a node
  was. Found on a live cell, where it was the whole reason guests could not
  reach the internet.

- **A dual-stack guest's second family had no default route.** The netplan gave
  the default route to the first NIC only — right while every guest had one
  family, and silently wrong the moment one had two: a v4 default and a v6
  default are different route tables and cannot race. A guest with a v6 address
  and no way off its own link could reach its neighbour and nothing else.

- **A volume from an image worked on one storage backend of three.** The node
  files images under their digest; the directory pool looked for the resource
  name with its slashes flattened, LVM treated the name as a path, and Ceph
  needed an image somebody had imported by hand. The pool now resolves the name
  once, from the object's digest, and Ceph brings an image into the cluster
  from the local cache when it has never seen it.
- **An image could not be edited at all.** A patch was judged as if it were a
  whole spec, so every save came back "an image says which bytes it is".
- **A refused guest left a wire behind**: the retirement check ran after the
  default port was minted.
- **A deleted pool kept a working credential for ever.** The branch that
  forgets an agent's token named only nodes.
- **A deleted project's usage readings were kept for ever.** Pruning ran inside
  the project's own reconcile, and a project that no longer exists is never
  reconciled. A sweep now collects the ones whose deletion nobody saw.
- **A guest's root disk did not count against the storage quota** at the door,
  though the project's own status always said it did. The device limit was
  reported and never enforced.
- **The boot test filled the disk.** Its scratch directory was removed only on
  success, so every failing run left two hundred megabytes behind — enough of
  them to fill a fourteen-gigabyte `/tmp`, after which nothing on the machine
  could build.
- **The node's image cache grew for ever.** It now forgets images the cell no
  longer has and nothing here needs, after thirty days; a broken download is
  moved aside so a retry has somewhere to land.

### Security

- **The console stream can be encrypted, and says when it is not.** The API's
  own port has spoken TLS from the start; the hop behind it — API to node —
  went in the clear across whatever network a cell's machines share, carrying a
  serial line including whatever an operator types into it. A node given
  `--console-tls-cert`/`--console-tls-key` now serves it over TLS and reports
  `status.consoleTls`, which is what makes the API connect with `wss://`
  (trusting `--console-ca`). And when it is *not* encrypted the platform says
  so: a column on the Nodes board, a line on the console screen before anybody
  types, and a warning in the API's log on every attach. The silence was the
  problem — a cleartext console looks exactly like an encrypted one. Where the
  certificate comes from is still the operator's: a control-plane machine
  already holds a pair that fits, and nothing in this platform issues one to a
  node that does not.

- Sign-in has a throttle with a growing wait, sessions and refusals are
  audited, and every change carries its author.
