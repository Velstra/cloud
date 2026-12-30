# Development tests

Run commands from the Cloud repository root. Source tests, browser contract
tests and actual guest-boot tests are separate gates.

Which platform workflows these tests cover, and which are not tested at all,
is recorded in the [acceptance matrix](acceptance/matrix.md).

## Model and workspace

The model tests need only Rust:

```sh
cargo test -p velstra-cloud-model --locked
```

The full workspace also needs `protoc`, `etcd` and the Fabric controller binary.
Check out [Fabric](https://github.com/Velstra/fabric) beside this checkout as
`../fabric`, at the revision pinned in `ci/fabric.rev` — the one CI tests
against — then build its host-only controller:

```sh
ci/checkout-fabric.sh            # or: ci/checkout-fabric.sh <sha|branch|tag>
cargo build -p velstra-controller --manifest-path ../fabric/Cargo.toml --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Formatting uses nightly rustfmt because this repository enables nightly-only
import grouping:

```sh
rustup toolchain install nightly --component rustfmt
cargo +nightly fmt --all -- --check
```

Do not set `VELSTRA_ETCD_OPTIONAL` or `VELSTRA_FABRIC_OPTIONAL` in a qualification
run. They allow missing fixtures locally, not evidence that those cases passed.

Some suites of the node agent make taps, network namespaces and block devices. As
an ordinary user these cases skip, and a skipped case prints `ok`. CI runs them
with `ci/test-as-root.sh SUITE...`, where a case that cannot run is a failure. The
Fabric cases also run without root:

```sh
unshare -Urn env VELSTRA_NETNS_REQUIRED=1 VELSTRA_FABRIC_REQUIRED=1 \
  cargo test -p velstra-cloud-nodeagent --test fabric_datapath --locked
```

## API contract checks

```sh
cargo test -p velstra-cloud-fabric --test fabric_proto --locked -- --nocapture
cargo test -p velstra-cloud-api --test contract_routes --locked
cargo test -p velstra-cloud-api --test openapi --locked
```

The recorded protobuf digest always runs; comparing a sibling Fabric copy
requires that checkout. CI sets `VELSTRA_FABRIC_REQUIRED=1`, which turns a
missing checkout into a failure instead of a skip. Pull requests are tested
against the pinned Fabric revision; the nightly `fabric-main` job compares
against Fabric's main and is not a merge gate. The OpenAPI test compares
generated output with [openapi.json](openapi.json); do not hand-edit the
generated contract.

## Browser tests

Install Node.js and Chromium/Chrome; set `CHROMIUM` if the browser is not found.
These use disposable API fixtures, not real hypervisors or production nodes:

```sh
bash velstra-cloud-console/tests/console/run.sh
npm ci --prefix velstra-cloud-console-react
npm run lint --prefix velstra-cloud-console-react
npm run build --prefix velstra-cloud-console-react
npm run test:browser --prefix velstra-cloud-console-react
```

For interactive frontend work, see the
[React console README](../velstra-cloud-console-react/README.md).

## Real guests and Nix checks

Guest tests need writable `/dev/kvm`, QEMU, Cloud Hypervisor v54.2 or later and guest fixtures:
`/tmp/vq/alpine.raw`, `/tmp/vq/boot/vmlinuz-virt` and
`/tmp/vq/boot/initramfs-virt`. `VELSTRA_TEST_IMAGE` and `VELSTRA_TEST_BOOT` select
other prepared fixture paths. The exact download/preparation sequence is in
the `guests` job of [CI](../.github/workflows/ci.yml).

```sh
cargo test -p velstra-cloud-nodeagent --locked \
  --test qemu_boots_a_guest --test cloud_hypervisor_boots_a_guest -- --nocapture
```

Two checks hold the disks and the packaged hypervisors together:

```sh
nix build .#checks.x86_64-linux.hypervisor -L  # needs nothing, on every pull request
nix build .#checks.x86_64-linux.disks -L       # needs KVM, with the other VM checks
```

`disks` runs the tests that an ordinary machine skips, because they need root,
systemd and a volume group: what a conversion may see, when it ends, and guests
of the packaged Cloud Hypervisor with raw and qcow2 images on local storage, a
directory and LVM. QEMU and Ceph are not in it. `guests_use_every_pool` covers
both when it is run as root on a machine that has them; a cluster is given as
`VELSTRA_TEST_CEPH=<volume pool>,<image pool>`.

### Before a release: every hypervisor on every kind of storage

No check covers QEMU on LVM or Ceph, so this is run by hand. It takes a machine,
or a privileged container with its own systemd, that has `/dev/kvm`, QEMU,
Cloud Hypervisor with `ch-remote` and `openssl` on the `PATH`, LVM with `dm_snapshot`, and a Ceph client. All of
it as root, on storage that holds nothing else:

```sh
# A volume group in a file.
truncate -s 6G /var/tmp/pv.img
vgcreate velstratest "$(losetup -f --show /var/tmp/pv.img)"
# Two pools in a test cluster, reached as client.admin.
for pool in vtvol vtimg; do
  ceph osd pool create $pool 8 && ceph osd pool application enable $pool rbd
done
# A guest that says what is on its disks: a kernel, and busybox with one script.
mkdir -p guest/root/{bin,proc,sys,dev}
cp /boot/vmlinuz-"$(uname -r)" guest/vmlinuz   # with virtio_blk and virtio_pci built in
cp "$(command -v busybox)" guest/root/bin/     # statically linked
cat > guest/root/init <<'INIT'
#!/bin/busybox sh
/bin/busybox --install -s /bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
while :; do
  for d in vda vdb vdc; do
    [ -b /dev/$d ] && echo "DISK $d $(head -c 519 /dev/$d | tail -c 7)"
  done
  sleep 1
done
INIT
chmod +x guest/root/init
(cd guest/root && find . | cpio -o -H newc | gzip -1) > guest/initrd.gz

export VELSTRA_TEST_GUEST=$PWD/guest VELSTRA_TEST_VG=velstratest VELSTRA_TEST_CEPH=vtvol,vtimg
cargo test -p velstra-cloud-nodeagent --locked --test guests_use_every_pool \
  --test pools_finish_what_they_start --test a_disk_is_only_itself \
  --test lvm_volumes --test guests_that_do_not_answer --test guests_that_fail_at_once \
  --test cloud_hypervisor_sockets \
  --test qemu_moves_a_guest_with_volumes -- --nocapture --test-threads=1
cargo test -p velstra-cloud-e2e --locked \
  --test a_hypervisor_gives_a_volume_back -- --nocapture
```

`guests_use_every_pool` prints one `ok:` line for each case, and 14 of them are a
pass: QEMU and Cloud Hypervisor, raw and qcow2, on local storage, a directory
and LVM, and QEMU on Ceph. A line that begins with `skipped` is not one. Once for
each QEMU a release supports; `PATH` decides which. Remove the volume group, the
loop device and the two pools afterwards.

`qemu_moves_a_guest_with_volumes` moves a guest from one QEMU to another on the same
machine, with volumes in a directory. It needs `/dev/vhost-vsock` as well.
It and `qemu_limits_a_volume` are skipped on a machine that has guests already.

`a_hypervisor_gives_a_volume_back` prints two `ok:` lines for each hypervisor: a volume goes to the next
guest only when the first one's hypervisor has closed it, taken off the list or deleted.
It is skipped on a machine that has guests already, so do not run it on a node in use.

A missing hypervisor/guest may produce a visible skip locally. Such a skip is
not a guest-boot pass. `--no-build` evaluates definitions only; choose actual
VM checks from [flake.nix](../flake.nix) to execute them. The complete CI lane
definitions remain authoritative; a model or browser pass alone does not
certify a deployed cell.
