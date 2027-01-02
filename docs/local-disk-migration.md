# Move a guest with a local root disk

Use **Reboot** migration for a guest whose `root.raw` exists only on the source. The destination first says whether it has the memory for the guest and can set up its ports; until then the VM stays the source's and runs on. It does not look at its free disk space, so check that yourself. Then the VM stops, the source copies its closed root disk, and the destination starts the guest after ownership moves. The copy has an id of its own in `root.id` beside it, and the guest starts only from the disk whose id it has; see *When a root disk is not known to be the guest's* in `operating.md`. Guest memory and separately attached data volumes are outside this transfer.

## Configure the transfer peer

Install rsync on both hosts and pin the destination's verified SSH host key. Give the destination account access to the instance directory, with the resulting files readable by its hypervisor. On the source set `VELSTRA_DISK_TRANSFER_CONFIG` to a root-owned JSON file such as:

```json
{
  "identity_file": "/etc/velstra/migration-key",
  "known_hosts_file": "/etc/velstra/migration-known-hosts",
  "peers": {
    "node-b": {
      "host": "node-b.example.net",
      "user": "migration",
      "run_dir": "/var/lib/velstra/instances"
    }
  }
}
```

A node that is told that it shares its storage copies nothing, so leave `VELSTRA_SHARED_STATE` unset there. Without a transfer to the destination the guest is not handed over: it stays on the source, and the migration ends with `RootDiskIsNotShared`.

Match `run_dir` to the destination agent's actual instance directory. Configure a separate reverse peer if migrations must work in both directions.

## Check before moving

With an operator token, request a plan for the intended mode:

```sh
curl -fsS -H "Authorization: Bearer $VELSTRA_TOKEN" \
  "$VELSTRA_API/api/v1/projects/p1/instances/web-1:explainMigration?mode=Reboot" \
  | jq '.destinations'
```

Check the target is listed and allowed. In the instance's **Migrate** menu select **Reboot** and the eligible destination. Verify the new node assignment, running state, network reachability and migration completion before releasing the source.

## Interrupted transfers

The source retains ownership until the copy succeeds. A failed copy leaves the guest stopped on the source with the reported error. Inspect peer access and free space before deciding to retry or cancel. A restarted agent can repeat an unfinished copy from the stopped disk.

If there is another `root.raw` in the guest's directory on the destination, an older copy of the same disk is replaced, and anything else is renamed and kept. See [when a disk was set aside](operating.md#when-a-disk-was-set-aside).

Deleting the migration starts the guest on the source again. What was copied by then is deleted on the destination once the guest runs. A copy of a guest that is stopped stays until the guest was started once, because the copy may be the better one.

If both nodes turn out to keep their guests in one directory, nothing is copied and the migration says so. Delete it, set `VELSTRA_SHARED_STATE=1` on both nodes and ask again.

Once the guest has arrived, the source deletes its old disk, if it has copied it for this move. If it cannot, `status.oldDisks` of the node names the guest and the migration stays. See [the disk of a guest that has moved](operating.md#when-a-node-keeps-the-disk-of-a-guest-that-has-moved).

Live migration of shared-storage guests is a different path. TCP transfers require `VELSTRA_MIGRATION_ADDRESS` and trusted certificates under `VELSTRA_MIGRATION_TLS_DIR` on both nodes. See [migration modes and admission](rest-contract.md#migrations).

## Configure shared-storage live migration separately

When two nodes receive TCP migration traffic, set `VELSTRA_MIGRATION_ADDRESS` to each node's own address on the network chosen for migration and provision `VELSTRA_MIGRATION_TLS_DIR` on both. The directory contains `ca-cert.pem` plus the node’s `server-cert.pem`, `server-key.pem`, `client-cert.pem` and `client-key.pem`. The receiver listens on that address and no other, so it must exist on the node. The server certificate must cover it. QEMU and Cloud Hypervisor read the same directory, and both refuse a TCP transfer without it. Validate guest CPU compatibility, shared disk access and network handover before using **Live**. The rsync configuration above handles only node-local root disk moves in **Reboot** mode.

The transfer is encrypted, and each end proves itself with its certificate. Still keep ports 4900 to 4950 closed to everybody but the nodes of the cell.

Both nodes have to mount the storage that holds the guests at the same path, `/var/lib/velstra/instances`, and say so with `VELSTRA_SHARED_STATE=1` in their seeds. On NixOS the firewall is closed until the module is told who the other nodes are:

```nix
velstra.cloud.node = {
  sharedState = true;                            # `instances` is shared storage
  migrationPeers = [ "10.0.20.12" "10.0.20.13" ]; # the other nodes, or
  migrationInterfaces = [ "migration0" ];         # a network that only nodes are on
};
```

With both lists, a connection has to match both. The address and the certificates stay in `node.env`. Share `instances` and not all of `/var/lib/velstra`: on NixOS that directory also holds the machine's own seed and token.

Test one move with each hypervisor before relying on it.

A guest with additional Directory or LVM pool volumes needs an independent disk/attachment handover; copying the root disk cannot transfer those volumes. Keep the source available until the destination reports a running guest and the migration records completion.
