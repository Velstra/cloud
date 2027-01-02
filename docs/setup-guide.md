# Set up a cell

A cell has one shared control-plane store. Compute nodes report what their hypervisors observe. Pool agents report the storage they manage. An object visible in the console is ready for work once its agent has reported.

## Bring the first node online

Follow [Installation](install.md) and sign in as an operator. Check these things before adding more hosts:

| Check | Passing result |
| --- | --- |
| API and controller use the same region, cell and etcd endpoints | The controller observes resources created through the API |
| The compute role is configured and its agent is running | Node shows its current capacity and heartbeat |
| The pool object's ID matches its pool agent configuration | Pool reports backend health and capacity |
| Networking mode and the subnet's gateway suit the deployment | A test guest receives metadata and can reach its intended gateway |

With the CLI configured for your cell:

```sh
velstra get nodes
velstra get pools
velstra get projects
```

## Add a compute node and storage

Use [Join a node](joining.md) for registration. A remote compute agent uses its own node credential. An independently authenticated pool agent needs the credential for its pool.

| Pool type | What to set | What to check |
| --- | --- | --- |
| Directory | Absolute directory and owning node | The agent can allocate a test volume on that host |
| LVM | Volume group, optional thin pool, owning node | The agent reports available capacity |
| Ceph | Velstra pool ID, RBD pool and image pool, keyring and cluster config, and the cluster's networks in `VELSTRA_RESERVED_NETWORKS` | The separate Ceph pool agent reports a healthy backend |

### Volumes on LVM

A volume is one logical volume, named `velstra+` and the volume's name with `+` for each `/`.

A new or grown volume begins empty. Without a thin pool its space is cleared first:

- A disk that can do this by itself, as many SSDs can, is done quickly. Any other is written in full: 100 GiB take between five and six minutes at 300 MiB/s.
- The volume says `Preparing` or `Growing` with a percentage meanwhile, and other volumes go on. At most four are cleared at once.
- A pool agent that restarts begins again with the volumes that were not done.

A volume cannot grow while it has snapshots, unless it is in a thin pool. A thin pool clears its blocks itself when they are first used. The pool agent turns that on (`lvchange --zero y`) if it is off, and notes it in its log.

### Identifiers and shared storage

The Velstra pool identifier used by `spec.pool` can differ from the RBD pool name. A remote guest using shared storage needs access to the same bytes on the destination host.

If the directory of the guests, `/var/lib/velstra/instances`, is storage that several nodes have mounted, such as NFS or CephFS, say so on each of them: `VELSTRA_SHARED_STATE=1` in the node's seed, or `velstra.cloud.node.sharedState = true` on NixOS. Without it a guest is not handed over in a move, and a guest with `onNodeLoss: restart` is not recovered from a lost node unless it boots from a volume. Set it while the node is up: a lost node cannot say it any more. Check with:

```sh
velstra get nodes --json | jq -r '.[] | "\(.meta.name) \(.status.sharedState)"'
```

[Storage operations](operations.md#ceph-pools-for-the-cell)

## Change a machine's settings later

The seed is `/etc/velstra/node.env` on Debian and `/var/lib/velstra/node.env` on the appliance. Edit it and restart the services that read it, or run `velstra-cloud-node setup` again. A second run replaces the keys it asks about and keeps every other line, such as migration, console, store and fabric certificates. It prints the name of each key its answers removed. Comments are not kept.

## Keep management, cluster and storage traffic apart

A control plane on several networks should answer only where it is needed. Each setting below names this machine's own address on the network that carries the traffic. The addresses are examples: `203.0.113.0/24` for operators, `10.0.10.0/24` for the cell's machines, `10.0.20.0/24` for storage and migration.

| Setting | Example | What it decides |
| --- | --- | --- |
| `VELSTRA_LISTEN` | `203.0.113.11:443,10.0.10.11:8443` | Where the API and the console page answer. Loopback is always added, on the first address's port. A name works too, but Debian gives a machine's own name as `127.0.1.1`, which no other machine reaches: state the address. |
| `VELSTRA_ADVERTISE_ADDRESSES` | `cell-1.example.net:443,10.0.10.11` | The names and addresses in the certificate and in join tokens. Without it, the listening addresses. |
| `VELSTRA_CONSOLE_LISTEN` | `10.0.10.21:8447` | Where a hypervisor serves guest consoles to the API. Set `VELSTRA_CONSOLE_TLS_CERT` and `VELSTRA_CONSOLE_TLS_KEY` as well. |
| `VELSTRA_CONTROLLER_METRICS` | `10.0.10.11:9310` | Where the controller's metrics are served. |
| `VELSTRA_MIGRATION_ADDRESS` | `10.0.20.11` | Where a hypervisor receives guests. Requires `VELSTRA_MIGRATION_TLS_DIR`. |

After a restart, check with `ss -tlnp` that nothing listens on the networks you left out. An address the machine does not hold yet, such as the shared address of a standby, is accepted with a warning in the API's log. A mistyped address looks the same, so read that log once.

A guest console carries whatever is typed into it, often a password. On a new hypervisor whose API is on another machine, setup keeps it on loopback, and the API reports that the node serves no console, until you give it an address and a certificate. A machine that was set up earlier without a certificate still serves its consoles in plaintext and logs a warning at every start. That is deprecated: give it a certificate, or set `VELSTRA_CONSOLE_LISTEN=127.0.0.1:8447`. The API verifies the certificate against `VELSTRA_CONSOLE_CA`, so issue it for the address the node advertises. `VELSTRA_CONSOLE_ADVERTISE` states that address when it is not the listening one. The appliance's firewall opens ports 8443 and 8447; another port needs a rule of its own.

Set `VELSTRA_ADVERTISE_ADDRESSES` before the first certificate is made, or pass `--advertise` to `quickstart`. An entry is `host`, `host:port` or `[ipv6]:port`. Without a port it gets the one the API listens on. A certificate that already exists is kept, and `ensure-tls` and `quickstart` name any advertised address it does not cover. To change it, issue a new pair, put it in the `tls` directory, and give every joined machine the new certificate as its `VELSTRA_API_CA`.

## Connect tenant networking

For a small single-host evaluation, the local gateway option (`VELSTRA_LOCAL_NETWORK=1`) makes the machine the gateway of its guests. Each subnet is a segment of its own, and security groups are enforced. For tenant networks spanning hosts, configure Fabric.

With the local gateway, guests also reach the network the machine's default route leads through, with the machine's address as their source. They do not reach the other networks the machine is on, or the machines of the cell. List what else they must not reach in `VELSTRA_GUEST_DENY_NETWORKS`. [What a guest reaches of its node](rest-contract.md#what-a-guest-reaches-of-its-node)

Ranges that no guest may have, such as a management network or a company's networks behind the router, go into `VELSTRA_RESERVED_NETWORKS` on every machine of the cell. So do the networks of a Ceph cluster, time servers, a DHCP server behind a relay, and the machines of operators and monitoring, unless the nodes are on those networks. [Keep ranges from guests](operating.md#keep-ranges-from-guests)

| Setting | Consumer | Purpose |
| --- | --- | --- |
| `VELSTRA_FABRIC` | Orchestrator client | Create and reconcile networks, ports and routes |
| `VELSTRA_FABRIC_CONTROL` | Fabric agent | Receive configuration for this host |

Use the endpoint and TLS identity that belong to each service. Swapping endpoints can yield an `unimplemented` response even when both are reachable. Verify registration in Fabric and connectivity between disposable tenant endpoints that should be able to communicate. [Fabric documentation](https://velstra.github.io/fabric/)

## Keep the cell's ports among its machines

| Port | Who has to reach it |
| --- | --- |
| 8443 | The API: people, nodes and other cells |
| 8447 | Guest consoles: the machines the API runs on |
| 4900 to 4950 | Live migration: the nodes of the cell, and nobody else |
| 2379, 2380 | etcd: the control planes, and nobody else |

The Debian package brings no firewall: close the cell's internal ports to everybody else yourself. Only the etcd ports are [limited by the scripts](control-plane-membership.md#who-may-reach-etcd) that set up several control planes. The Nix image opens 8443, 8447 and 22 to every network the machine is on, and the ports for live migration only to [the nodes it is told of](local-disk-migration.md#configure-shared-storage-live-migration-separately). Neither needs a rule against the machine's own guests, which the node agent keeps away by itself.

## Multiple cells or control-plane replicas

A second cell has its own store and placement domain. Configure the API's cell routing for access to multiple cells from a common entry point. Several replicas of one cell instead share its store and durable release files. [Replication and recovery](operations.md#replicated-control-planes-and-release-storage)

[CLI](cli.md) · [Deployment models and PCI](deployment-and-devices.md)

## Wire Fabric to a real host

Example values for a host with a routable VTEP at `192.0.2.27` and a verified underlay interface. Replace every address and interface with inventory values before applying.

```ini
VELSTRA_FABRIC=https://fabric.example.net:50052
VELSTRA_FABRIC_CONTROL=https://fabric.example.net:50051
VELSTRA_FABRIC_VTEP=192.0.2.27
VELSTRA_FABRIC_UNDERLAY=ens5
VELSTRA_FABRIC_CA=/etc/velstra/fabric/ca.pem
VELSTRA_FABRIC_CERT=/etc/velstra/fabric/orchestrator.pem
VELSTRA_FABRIC_KEY=/etc/velstra/fabric/orchestrator.key
VELSTRA_FABRIC_AGENT_CA=/etc/velstra/fabric/ca.pem
VELSTRA_FABRIC_AGENT_CERT=/etc/velstra/fabric/node.pem
VELSTRA_FABRIC_AGENT_KEY=/etc/velstra/fabric/node.key
```

The Cloud orchestrator identity needs authorization for the resources it programs, including security groups. Give the dataplane agent its own node-scoped identity matching `VELSTRA_NODE`. Its underlay attachment handles traffic arriving from remote hosts. A controller cluster accepts comma-separated endpoints of the same scheme in each service list. For SRv6, each host needs its own routable locator (`VELSTRA_FABRIC_SRV6_LOCATOR`).

On Debian, point `VELSTRA_FABRIC_AGENT_BINARY` at the actual Fabric executable, or install it at `/usr/local/libexec/velstra-fabric-agent`. Cloud installs its own CLI as `/usr/bin/velstra`. A host running only local gateway networking needs a route from the LAN to the guest subnet for direct inbound reachability.

The agent of Fabric 0.7 keeps its last configuration and applies it at its next start, before a controller answers. On Debian it is in `/var/lib/velstra-fabric-agent`, on NixOS in `fabric-agent` below the node's state directory. Do not share it between machines. Stopping that agent leaves its filters in place.

With that agent, a new port stays down until its filters are in force. The packaged services pass the agent `--query-socket` and `--guest-prefix`, and tell the node agent where the socket is. If the agent does not answer, also right after a reboot, the port stays closed, and `Ready` of the port says why. A new guest starts all the same under QEMU, and its port is opened as soon as the agent answers. Cloud Hypervisor opens the ports of a guest as soon as it starts, so there that guest waits; the others on the node do not. A live migration to this node waits 60 seconds before anything is sent; then it ends, and the guest runs on where it was. Only root can use the socket. All interfaces whose names begin with `vt` are guests' ports to the agent, and it closes those that no configuration names. Give your own interfaces other names.

To take Fabric off a node, keep to this order. The last step takes the filters away, so no guest may be left on the node by then.

Fabric cannot be taken off a machine that is also a control plane while the cell has Fabric: Cloud's controller reads `VELSTRA_FABRIC` from the same file. Do not follow these steps there.

1. Put the node into maintenance and wait until no guest is on it. Keep it there until the end.
2. Remove the settings that begin with `VELSTRA_FABRIC` from its `node.env`, or the next boot starts the agent again with the configuration it kept. Then restart `velstra-cloud-nodeagent`, so that it stops using Fabric.
3. Stop Fabric's agent and take its filters out of the kernel:

   ```sh
   sudo systemctl stop velstra-fabric-agent
   sudo /usr/local/libexec/velstra-fabric-agent release-datapath
   ```

   That is the path on Debian. On NixOS the agent is in the Nix store: `systemctl status --full velstra-fabric-agent` shows its path, `/nix/store/…/bin/velstra`, as long as it runs, so note it before you stop it. The `velstra` on the `PATH` there is the Cloud CLI.

In a cell that keeps Fabric, a node without it is not on the tenant networks, so do not let it take guests again.

An agent refuses the configuration of another cluster, for example after the controllers were set up anew. To let it follow them, stop it, make it forget the old one and start it again. Name the directory: without the option the command looks in `/var/lib/velstra` and finds nothing there. Guests' ports stay closed until the new configuration names them.

```sh
sudo systemctl stop velstra-fabric-agent
sudo /usr/local/libexec/velstra-fabric-agent forget-configuration --state-dir /var/lib/velstra-fabric-agent
sudo systemctl start velstra-fabric-agent
```

On NixOS the directory is `/var/lib/velstra/fabric-agent`, unless the node has another state directory, and the agent has the path that `systemctl status` shows.

### Run the Fabric controller on a Debian control plane

The package brings `velstra-fabric-controller.service`; the controller itself comes from Fabric. Install it at `/usr/local/libexec/velstra-fabric-controller`, or name another absolute path in `VELSTRA_FABRIC_CONTROLLER_BINARY`. Then write its settings, starting from the packaged example:

```sh
sudo install -m 0755 velstra-controller /usr/local/libexec/velstra-fabric-controller
sudo cp /usr/share/velstra-cloud/fabric-controller.env.example /etc/velstra/fabric-controller.env
sudoedit /etc/velstra/fabric-controller.env
sudo systemctl enable --now velstra-fabric-controller
```

| Setting | Who connects | Default |
| --- | --- | --- |
| `VELSTRA_FABRIC_CONTROLLER_LISTEN` | Fabric agents on the hypervisors | `127.0.0.1:50051` |
| `VELSTRA_FABRIC_CONTROLLER_ADMIN_LISTEN` | Velstra Cloud's API, controller and node agents | `127.0.0.1:50052` |
| `VELSTRA_FABRIC_CONTROLLER_RAFT_LISTEN` | The other Fabric controllers | `127.0.0.1:50053` |

Each takes one IP address and port, so each can be on its own network. An address other than loopback needs the server certificate, its key and a client CA; without them the unit fails with the reason in its journal and is not restarted. `VELSTRA_FABRIC_CONTROLLER_ADMIN_CNS` lists the common names that may change the whole fabric. Put the certificate from `VELSTRA_FABRIC_CERT` there, and no hypervisor's.

For a cluster, give each controller its own `VELSTRA_FABRIC_CONTROLLER_ID` and the same `VELSTRA_FABRIC_CONTROLLER_PEERS` and `VELSTRA_FABRIC_CONTROLLER_RAFT_CNS`. Set `VELSTRA_FABRIC_CONTROLLER_BOOTSTRAP=1` on one of them for the first start and remove it afterwards. Only the leader takes changes, so list every controller in `VELSTRA_FABRIC` and `VELSTRA_FABRIC_CONTROL`.

After every start, check that it holds all of its addresses. A controller that could not take one, because another process has it or the machine does not hold it yet, can still be shown as active:

```sh
sudo ss -ltnp | grep velstra
```

The three addresses must be in the list. If one is missing, the reason is in `journalctl -u velstra-fabric-controller`.

The state is in `/var/lib/velstra-fabric-controller`. Back it up, and do not put it on storage that the machines share.

### Upgrade Fabric from 0.6 to 0.7

Velstra Cloud is tested with Fabric 0.7.1. During the upgrade it works with controllers of 0.6 as well. Read Fabric's [Upgrade from 0.6](https://github.com/Velstra/fabric/blob/v0.7.1/docs/agent.md#upgrade-from-06) first: it says which network cards and interfaces need a setting.

1. Replace the controllers, one after the other, those that do not lead first. Restart `velstra-fabric-controller` after each and wait until its `admin list` shows the nodes and a leader.
2. Then replace the agents, one node at a time. Put the node into maintenance and wait until no guest is on it, install the new executable, restart `velstra-fabric-agent`, and take the node back into service.
3. Add new nodes with the agent of 0.7 only.

On NixOS and on the appliance the agent is part of the node's system. Replace the controllers before you update the first node, and update each node while no guest is on it.

An upgrade of the Cloud package restarts the agent and the packaged controller service too. On a node that still has the agent of 0.6, do it while no guest is there.

## Route requests across cells

For a NixOS control plane, add peer API endpoints under the cell names used in project placement:

```nix
velstra.cloud.controlPlane.cells = {
  "cell-2" = "https://cell-2.example.net:8443";
};
```

Every node belongs to one cell. A single host cannot drain a guest to another node in that cell. Place backup targets on an independent machine or storage system when protection against host loss matters.
