# Control-plane membership

Adds/replaces Debian/Ubuntu systemd control-plane members from a desired
inventory. This is not the NixOS deployment path.

Prepare at least three members, an odd voting set, valid mTLS certificates,
verified SSH host keys and an existing healthy coordinator. On a new cell,
`first-member.sh` makes that coordinator out of the etcd the package installed.
Joining etcd data directories must be empty; the reconciler never erases them.
Both scripts limit the etcd ports to the control planes of the inventory
([who may reach etcd](../../docs/control-plane-membership.md#who-may-reach-etcd)).

From the repository root:

```sh
cp -i deploy/control-plane/inventory.example.json "$HOME/velstra-cell.json"
chmod 600 "$HOME/velstra-cell.json"
"$EDITOR" "$HOME/velstra-cell.json"
export VELSTRA_DEPLOY_KNOWN_HOSTS="$HOME/.ssh/velstra-known-hosts"
deploy/control-plane/first-member.sh "$HOME/velstra-cell.json"   # a new cell, once
deploy/control-plane/reconcile.sh "$HOME/velstra-cell.json"
```

Keep the populated inventory and credentials outside the checkout.
Populate the known-hosts file with independently verified host fingerprints.
Review the [membership runbook](../../docs/control-plane-membership.md) before
running: this changes etcd membership and rolls services.

The reconciler snapshots etcd, admits learners, checks readiness and preserves
existing members. Removal of retired members is a separate maintenance step.
[Example inventory](inventory.example.json) · [Installation](../../docs/install.md)
