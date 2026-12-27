# Control-plane membership

[reconcile.sh](../deploy/control-plane/reconcile.sh) is the deployment step for adding or replacing
Velstra control planes. The hardware provisioner installs the Velstra package,
writes `/etc/velstra/node.env` with the `control-plane` role and valid TLS
material, then runs the reconciler from an administration host.
The current runner targets Debian/Ubuntu systemd installations using
`/etc/default/etcd` and the `etcd` service account. NixOS service configuration
is declarative and requires a separate deployment integration.

```sh
cp deploy/control-plane/inventory.example.json /secure/velstra-cell.json
$EDITOR /secure/velstra-cell.json
export VELSTRA_DEPLOY_KNOWN_HOSTS=/secure/velstra-known-hosts
deploy/control-plane/reconcile.sh /secure/velstra-cell.json
```

The inventory is the complete desired etcd voting set. It must contain an odd
number of at least three control planes. The first entry is an existing healthy
member used to coordinate admission; [the first member](#the-first-member) says
how to make one. `address` is the private IPv4 or IPv6 address used by etcd and
Cloud, written without brackets. It cannot be a DNS name, because etcd listens
only on addresses. `sshAddress` is the address or DNS name the deployment runner
uses.
Keep the real inventory outside the repository because it names infrastructure
and references a private key. `VELSTRA_DEPLOY_SSH_KEY` and
`VELSTRA_DEPLOY_SSH_USER` override the SSH fields for a secret manager or CI.

etcd uses mutual TLS by default. The inventory supplies one CA and a distinct
certificate/key pair for each member; the certificates need both server and
client usage and an IP SAN matching `address`. The reconciler verifies each
chain and key pair before touching membership. The files go to
`/etc/velstra/etcd`, owned by `etcd`. So that the `etcd` user can reach them, the
reconciler gives `/etc/velstra` the group `etcd` and mode 0710; package upgrades
keep that. An isolated development lab can
set `"etcd": {"scheme":"http","allowPlaintext":true}` explicitly. There is
no implicit plaintext fallback.

## The first member

The Debian package leaves one etcd on `http://127.0.0.1:2379`, without TLS and
with a peer address of `localhost`. No other machine can join that.
[first-member.sh](../deploy/control-plane/first-member.sh) turns it into the
member the reconciler starts from. Set up the first control plane as usual, for
example with `velstra-cloud-node quickstart`, write the inventory with that
machine first, and run it once:

```sh
deploy/control-plane/first-member.sh /secure/velstra-cell.json
deploy/control-plane/reconcile.sh /secure/velstra-cell.json
```

It works on the first entry only and keeps the data of the cell:

1. checks the machine and its etcd certificate as the reconciler does;
2. saves a snapshot to `/var/lib/velstra/store-backups`;
3. limits the etcd ports to the control planes of the inventory, records the peer
   address `https://<address>:2380` in the store, writes
   `/etc/default/etcd` with mutual TLS, and restarts etcd;
4. sets `VELSTRA_STORE` and the store's certificate paths in the seed, and
   restarts the API, then the controller, then pool agents that run there;
5. checks that etcd answers with the certificate and refuses a client without
   one.

The API is away for some seconds. If etcd does not start with the new settings,
the script puts the old ones back and stops. If it is cut off between steps 3
and 4, the API stays down: run it again. It leaves a
cluster of several members alone, and a second run on a single one only repeats
steps 4 and 5. The previous `/etc/default/etcd` stays beside it as
`etcd.before-tls`.

`velstra-cloud-node setup` and `quickstart` keep these settings when they run
again.

## Who may reach etcd

Both scripts limit ports 2379 and 2380 on every control plane to the control
planes of the inventory and the machine itself. The rules are an nftables table of
their own, `inet velstra-etcd-ports`, for IPv4 and IPv6. No other rule of the
machine is changed, and what drops a packet elsewhere still drops it. etcd loads the
table before it opens its ports, at boot and at every start. It is loaded again when
`nftables.service` is started, reloaded or stopped. After `nft flush ruleset` by
hand, restart etcd or run the reconciler.

To let another machine in, for example one that monitors etcd, name its address or
range in the inventory and run the reconciler:

```json
"etcd": {"scheme": "https", "ca": "/secure/etcd-ca.pem", "allowFrom": ["10.20.0.5"]}
```

A control plane with several addresses may reach the others from one that is not its
`address`. The reconciler finds that before it changes anything, and names the
address. Give the machine a route that uses its `address`, or add the other one to
`etcd.allowFrom` and to the machine's etcd certificate: etcd takes a member only from
an address in its certificate.

A new control plane is let in on all the others before it becomes a member. If one of
them cannot be reached, or does not take the rules, or a member stops answering, the
run puts back the rules it replaced and adds nobody. Run it again when the machine is
back. A run that is killed leaves rules that let in every control plane of its
inventory, and the next run finishes the work. A control plane that you retired is
kept out from the next run without it in the inventory.

If the rules keep out somebody who has to get in, this removes them on one machine,
until the next run of a script. SSH is not affected by them:

```sh
sudo sh -c 'nft delete table inet velstra-etcd-ports; rm -f /etc/velstra/etcd-ports.nft'
```

On NixOS, the bundled etcd listens on loopback only.

## When a member is down

Every API replica, controller and pool agent uses one member of `VELSTRA_STORE`
and moves to the next when that one stops answering. With one of three members
stopped, reads and writes go on. What was in flight at that moment waits for the
next member: the longest write in our tests took 9 seconds, on a busy
machine and with the leader cut off. Changes also wait for each other, for up to
15 seconds when many are made at once, so give a client 30. A request may also
answer `503` with the note that the change may have been made, because etcd
itself does not know while it elects a leader. A member that goes silent without
closing its connections is left after 1.5 seconds.

`ci/store-outage/run.sh` repeats that test with three etcd members and two APIs
in containers. It fails if a write is lost or made twice, if an answer is not
true, if one API does not go on writing before, during and after the cut, if a
write that meets the outage takes more than 15 seconds, or any other more than
35. It also fails if the member was in reach during the cut.

Without a majority every request answers `503`, and so does `/readyz`.

## What the reconciler does

Every run:

1. verifies every target already has a control-plane seed, Cloud binaries and service units, and required tools before changing membership;
2. refuses an inventory that silently omits a running etcd member;
3. limits the etcd ports to the control planes of the inventory, on all of them;
4. saves an etcd snapshot before changing membership;
5. admits missing members as non-voting learners, waits for catch-up, promotes them idempotently and writes the same complete cluster
   manifest to every control plane;
6. removes any member admitted by this run if its etcd or API startup fails;
7. publishes all client endpoints into every control-plane seed and rolls API
   and controller replicas one at a time;
8. requires every etcd endpoint and every API/controller replica to be ready;
9. registers each control plane as an unschedulable Cloud node, installs only
   that node's agent credential, and waits for a fresh heartbeat.

Set `api.nodeRegistration` in the inventory to perform step 9. Its `url`
addresses one reachable control-plane API during deployment, and `agentUrl`
is the HA API address that node agents use afterwards. Both must be HTTPS and
covered by the CA named in `ca`. `adminTokenFile` is an owner-only local file
containing a short-lived cloud-admin session token. The runner never passes
this token to a node. Existing node credentials and any additional compute or
storage roles are preserved on repeated runs. The runner adds a missing
control-plane role and updates an existing agent to `agentUrl` after verifying
that endpoint's TLS readiness. A missing node object with an existing local
credential stops the deployment for inspection. Without registration settings,
the reconciler requires every control plane to already have a running,
credentialed agent and fails rather than claiming a complete cluster while
nodes are absent.

Existing members are never removed merely because the inventory changed. For a
planned replacement, add the new member and converge first. Remove the retired
member in a separate maintenance operation after workloads and leadership have
moved; this keeps a typo in deployment input from shrinking quorum.

The reconciler does not create or copy API private keys. Certificate issuance
and secret delivery belong to the hardware provisioner or secret manager and
must complete before admission. This also means a failed certificate delivery
cannot leave a new voting member whose API will never start.
API readiness uses certificate verification against `api.caPath` from the
inventory (default `/etc/velstra/api-ca.pem` on each target). Deliver that CA
before admission; the API certificate must cover the target's `address` and
`localhost`. The check runs on the target, over loopback, on the port that
`VELSTRA_LISTEN` in its seed gives.

The provisioner must leave a joining member's `/var/lib/etcd/default` empty.
Debian may start a standalone etcd during package installation; stop it and
back up/verify its database before preparing the joining node. The reconciler
refuses an existing data directory on a node absent from the current membership,
and never erases it. etcd identities are owned by the `etcd` service account;
the deployment runner uses root for client-key access.

A run restarts etcd on the members whose settings, certificate or CA changed since
their etcd started, and on one that does not answer. The others go on running. While
members are restarted, a request can take 7 seconds and end with `503`, and a write
with that answer may have been made.

A new etcd program, or a changed command line in the unit, is not compared: restart
etcd by hand for it, one member after the other, each once
`etcdctl endpoint health` is good for all of them.

Set `VELSTRA_DEPLOY_KNOWN_HOSTS` to a deployment-specific SSH known-hosts file.
Populate it using fingerprints verified through the provisioner's trusted
console. This enables strict host-key checking; without this setting, the
runner accepts previously unseen host keys and only rejects changed keys.
