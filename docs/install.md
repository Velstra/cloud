# Install Velstra Cloud

Choose the installation that matches the machine you have. Use the [development cell](quickstart.md) for evaluation without guest hardware.

| Target | Install | Persistent state |
| --- | --- | --- |
| Debian 13 / amd64 host | Cloud Debian package | Host files and etcd |
| Dedicated x86-64 node | Velstra installer ISO and sealed image | Data partition and cell store |
| Existing NixOS deployment | Control-plane, node and pool modules | As declared in the modules |
| Containerized control plane | API and controller OCI images | Shared etcd and release storage |

## Boot real guests on Debian

Use a dedicated Debian 13 host with hardware virtualization enabled and a matching package from the [release](https://github.com/Velstra/cloud/releases). Install QEMU **before** the quickstart so the wizard can select it. Run the following from the directory containing the downloaded package:

```sh
sudo apt install etcd-server qemu-system-x86 qemu-utils
sudo apt install ./velstra-cloud_*.deb
sudo velstra-cloud-node quickstart
```

The wizard provisions a single cell, creates its node and local pool, and starts its units. Record the console URL it prints and sign in with the administrator you created. The URL scheme depends on the TLS configuration. The development launcher's plain HTTP URL belongs only to that local example.

```sh
systemctl is-active velstra-cloud-api velstra-cloud-controller
systemctl status velstra-cloud-nodeagent --no-pager
```

In **Nodes**, verify that the host reports capacity. In **Pools**, verify that the pool reports its backend before creating a volume. For provisioning only the seed, run `velstra-cloud-node setup`; that command leaves startup to the operator.

A node with guests needs nftables. If the node is the gateway for its guests (`VELSTRA_LOCAL_NETWORK=1`), its `nft` has to know `icmpv6 taddr`. The one of Debian 13 does, and the one of Debian 12 does not. `setup` asks the installed one and writes nothing if it is missing or too old; the node agent asks when it starts and says so in its log.

### Several control planes on Debian

With several control planes, run etcd 3.5.37 from upstream beside the package, and let only the control planes reach ports 2379 and 2380. Install it on one control plane after the other, and wait until all members are healthy before the next:

```sh
version=v3.5.37
curl -fsSLO "https://github.com/etcd-io/etcd/releases/download/$version/etcd-$version-linux-amd64.tar.gz"
sha256sum --check --strict <<SUMS
0efac60d0d5546b1745a52856fd7d3317b1485a2b5f4abbed0f45a2d39cd8974  etcd-$version-linux-amd64.tar.gz
SUMS
tar -xzf "etcd-$version-linux-amd64.tar.gz"
sudo install -m 0755 "etcd-$version-linux-amd64"/{etcd,etcdctl,etcdutl} /usr/local/bin/
sudo mkdir -p /etc/systemd/system/etcd.service.d
sudo tee /etc/systemd/system/etcd.service.d/release.conf >/dev/null <<'UNIT'
[Service]
ExecStart=
ExecStart=/usr/local/bin/etcd $DAEMON_ARGS
UNIT
sudo systemctl daemon-reload
sudo systemctl restart etcd
```

The data and the settings stay where they are. From then on Debian does not update this etcd: follow [its releases](https://github.com/etcd-io/etcd/releases) yourself. To return to the package, remove `release.conf` and the three programs, reload systemd and restart etcd.

### Use Cloud Hypervisor on Debian

QEMU is the default. A node with `VELSTRA_VMM=cloud-hypervisor` needs **v54.2 or later, but not v55.0,** at `/usr/bin/cloud-hypervisor`, and `ch-remote` from the same release next to it. The package does not bring either:

```sh
base=https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/v54.2
curl -fsSLO "$base/cloud-hypervisor-static"
curl -fsSLO "$base/ch-remote-static"
sha256sum --check --strict <<'SUMS'
44bf32c0806710d3581b3c10f8f9818018f54b3012c4a1a4409550eadcd73839  cloud-hypervisor-static
e93f4380a790033afd2c12ebcb85eead1b3bb781309d93d8d20b0b4d2706840a  ch-remote-static
SUMS
sudo install -m 0755 cloud-hypervisor-static /usr/bin/cloud-hypervisor
sudo install -m 0755 ch-remote-static /usr/bin/ch-remote
```

With an older release, one that does not name its version, or no firmware, the node starts no guest and accepts no migration. Guests that are already running are left alone. The node reports `GuestsCanStart=False` with the reason, `setup` writes no seed. With a release that is not supported, a package upgrade stops before it changes anything. Putting the right file there is enough; the agent notices without a restart.

It also needs a UEFI firmware to boot guests with, because Cloud Hypervisor has none of its own. Use the one of the same project, at the same path on every node:

```sh
curl -fsSLO https://github.com/cloud-hypervisor/edk2/releases/download/ch-97eeb7b09/CLOUDHV.fd
sha256sum --check --strict <<'SUMS'
dc2fc8f0e43b96712d9fccc52a3a590769606412b3e1bc911d217addd3bef624  CLOUDHV.fd
SUMS
sudo install -D -m 0644 CLOUDHV.fd /usr/share/cloud-hypervisor/CLOUDHV.fd
```

It is a build of EDK II, under the BSD-2-Clause-Patent licence; its source is commit `97eeb7b09` of [cloud-hypervisor/edk2](https://github.com/cloud-hypervisor/edk2). `VELSTRA_CLOUD_HYPERVISOR_FIRMWARE` in the seed names another place. A guest opens the file again whenever it reboots, also after a move, so leave it there while guests run. An image has to be able to boot with UEFI. On NixOS the module brings both the hypervisor and the firmware.

A running guest keeps the hypervisor it was started with. After replacing the binary, stop and start each guest once. A reboot from inside the guest does not change it.

## Install the sealed appliance

1. Check the [release assets](https://github.com/Velstra/cloud/releases) for an installer ISO and its checksums. If the release includes only a Debian package, build the ISO from the Cloud revision you intend to deploy using the commands below. For downloaded media, verify the checksum from your trusted release source.
2. Boot the ISO on the target. Identify the target disk by model and capacity. Installing the image overwrites the selected disk.
3. Select **Start a cell** for the first node, or [join an existing cell](joining.md). Keep the registration material private.
4. After boot, verify that the node appears under the expected name and reports capacity.

To build the media from source:

```sh
nix build .#node-iso --out-link result-iso
nix build .#node-image --out-link result-image
```

## Use an existing control plane

Import the NixOS modules from the same Cloud revision as your package, or load the two OCI images:

```sh
nix build .#api-image --out-link result-api
nix build .#controller-image --out-link result-controller
docker load < result-api
docker load < result-controller
```

Configure both services against the same etcd cell. Supply API TLS credentials or terminate TLS at your ingress. The single-member bundled etcd setup has no quorum redundancy. See [Set up a cell](setup-guide.md) and [replicated control planes](operations.md#replicated-control-planes-and-release-storage).

## Add a guest

Register a cloud image using its publisher’s digest, create a project network and subnet, and create an instance with its image, size, port and SSH key. Compare the requested and observed states in the console. If the instance is running but unreachable, verify the guest port and the cell’s networking mode before retrying installation.

![Create an instance in the console](images/new-instance.png)

## Boot, encryption and service defaults

| Before deployment | What to account for |
| --- | --- |
| Appliance boot chain | The signed UKI carries the dm-verity root hash. Two store slots use boot counting. Secure Boot demonstration keys ship with the image; enroll keys you control for a fleet. |
| Writable data | The appliance root is volatile. Persistent seeds, etcd and service data belong on the writable partition under `/var/lib/velstra`. Optional LUKS2 encryption requires a working unlock procedure after power loss. |
| Remote management | Choose an SSH key or console login during install if needed. Validate access while an independent console is available. |
| API identity | Debian quickstart provisions a self-signed certificate and prints the fingerprint. Verify it through the host console or install a trusted PEM pair using `VELSTRA_TLS_CERT` and `VELSTRA_TLS_KEY`. Both are required for native TLS. |
| RBD-backed guests | Use QEMU built with RBD support. Cloud Hypervisor takes a disk path and cannot open the QEMU RBD backend. |
| Validation | `nix build .#checks.x86_64-linux.node-image-boots` exercises the image and `nix build .#checks.x86_64-linux.guest` boots an actual guest on a KVM-capable runner. |
