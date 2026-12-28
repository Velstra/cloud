# Disks, on a machine as it is shipped: the packaged hypervisors, a real
# systemd, a real volume group.
#
# The crate's own tests of these need root, a system manager, KVM and LVM, and
# say so and pass without them. That is right on a laptop and in the ordinary CI
# job, and means that nothing there runs them. This runs them, and fails when
# one of them was skipped.
{
  pkgs,
  lib,
  velstra-cloud,
  nodeModule,
}:
let
  # The test programs of the same source, with the same lock file.
  tests = velstra-cloud.overrideAttrs (old: {
    pname = "velstra-cloud-disk-tests";
    nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.jq ];
    CARGO_PROFILE_DEV_DEBUG = "0";
    CARGO_PROFILE_TEST_DEBUG = "0";
    buildPhase = ''
      runHook preBuild
      cargo test --offline --locked --no-run -p velstra-cloud-nodeagent --lib \
        --test guests_use_every_pool --test pools_finish_what_they_start \
        --test a_disk_is_only_itself --test lvm_volumes \
        --message-format=json > built.json
      runHook postBuild
    '';
    installPhase = ''
      runHook preInstall
      mkdir -p $out/bin
      jq -r 'select(.executable != null and .profile.test) | "\(.executable) \(.target.name)"' built.json |
        while read -r program name; do
          install -m 0755 "$program" "$out/bin/$name"
        done
      test "$(ls $out/bin | wc -l)" = 5
      runHook postInstall
    '';
    # They are run on a machine and not shipped to one.
    dontCargoInstall = true;
  });

  kernel = pkgs.linuxPackages.kernel;
  modules = pkgs.makeModulesClosure {
    # An output of their own since NixOS 26.11.
    kernel = lib.getOutput "modules" kernel;
    firmware = pkgs.emptyDirectory;
    rootModules = [
      "virtio_pci"
      "virtio_blk"
    ];
  };
  busybox = pkgs.pkgsStatic.busybox;

  # A guest that says, once a second, what is on the second sector of its disks.
  init = pkgs.writeTextFile {
    name = "init";
    executable = true;
    text = ''
      #!${busybox}/bin/sh
      export PATH=${busybox}/bin
      mkdir -p /proc /sys /dev
      mount -t proc proc /proc
      mount -t sysfs sys /sys
      mount -t devtmpfs dev /dev
      mkdir -p /lib
      ln -s ${modules}/lib/modules /lib/modules
      for module in virtio_pci virtio_blk; do modprobe $module; done
      echo "GUEST UP"
      while :; do
        for d in vda vdb; do
          [ -b /dev/$d ] && echo "DISK $d $(head -c 519 /dev/$d | tail -c 7)"
        done
        sleep 1
      done
    '';
  };
  initrd = pkgs.makeInitrd {
    compressor = "gzip";
    contents = [
      {
        object = init;
        symlink = "/init";
      }
    ];
  };
  guest = pkgs.runCommand "velstra-test-guest" { } ''
    mkdir $out
    ln -s ${kernel}/bzImage $out/vmlinuz
    ln -s ${initrd}/initrd $out/initrd.gz
  '';
in
pkgs.testers.runNixOSTest {
  name = "velstra-disks";
  nodes.machine = {
    imports = [
      nodeModule
      ./starts-guests.nix
    ];
    # For its hypervisors: which ones they are is what this is about, so they
    # come from where a node gets them.
    velstra.cloud.node = {
      enable = true;
      package = velstra-cloud;
    };
    # For the thin pool in `lvm_volumes`.
    services.lvm.boot.thin.enable = true;
    virtualisation = {
      memorySize = 4096;
      cores = 4;
      diskSize = 8192;
      emptyDiskImages = [
        {
          size = 6144;
          driveConfig.deviceExtraOpts.serial = "pool";
        }
      ];
    };
  };
  testScript = ''
    def run(name, only=""):
        said = machine.succeed(
            f"cd /root && VELSTRA_TEST_GUEST=${guest} VELSTRA_TEST_VG=vgtest VELSTRA_TEST_PATIENCE=300"
            " VELSTRA_TEST_HYPERVISOR=cloud-hypervisor"
            f" ${tests}/bin/{name} {only} --nocapture 2>&1"
        )
        print(said)
        # What this machine was not given, and nothing else.
        for line in said.splitlines():
            assert "skipped" not in line or "VELSTRA_TEST_CEPH" in line, line
        return said

    machine.wait_for_unit("multi-user.target")
    machine.succeed("test -c /dev/kvm")
    machine.succeed("cloud-hypervisor --version", "qemu-system-x86_64 --version")
    machine.succeed("vgcreate -y vgtest /dev/disk/by-id/virtio-pool")

    with subtest("a conversion has its two files and its limits, and ends with its agent"):
        said = run("velstra_cloud_nodeagent", "disk_image:: --skip nothing_else")
        assert "a_unit_ends_with_its_agent ... ok" in said
        assert "a_confined_conversion_stops_at_its_output_limit ... ok" in said

    with subtest("a logical volume counts only once it is full"):
        run("pools_finish_what_they_start")

    with subtest("a volume begins empty, under a name of its own, and is only itself"):
        run("lvm_volumes")
        run("a_disk_is_only_itself")

    # Not with QEMU, whose guests stand still for minutes in a machine that is
    # itself a guest. The `guest` check starts one of those.
    with subtest("the packaged Cloud Hypervisor starts from every pool, and takes a second disk"):
        said = run("guests_use_every_pool")
        for pool in ("local", "directory", "lvm"):
            for format in ("Raw", "Qcow2"):
                assert f"ok: cloud-hypervisor, {pool}, {format}" in said

    with subtest("nothing is left of it"):
        machine.succeed("! systemctl list-units --all | grep velstra-convert-")
        machine.succeed("! lvs --noheadings vgtest | grep .")
  '';
}
