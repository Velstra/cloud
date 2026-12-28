# A guest under Cloud Hypervisor on a node as the module ships it.
{
  pkgs,
  velstra-cloud,
  controlPlaneNode,
  nodeModule,
  publishZeroImage,
  testImageServer,
  diskWithImages,
}:
let
  # A disk that UEFI firmware boots by itself, as it does a cloud image: one EFI
  # partition, and on it a kernel with its command line. It has no root to go on
  # with, and its banner on the console is all that is asked of it.
  image =
    pkgs.runCommand "velstra-uefi-guest"
      {
        nativeBuildInputs = with pkgs; [
          dosfstools
          mtools
          systemdUkify
          util-linux
        ];
      }
      ''
        ukify build \
          --linux=${pkgs.linuxPackages.kernel}/bzImage \
          --cmdline=console=ttyS0 \
          --os-release='ID=guest' \
          --stub=${pkgs.systemd}/lib/systemd/boot/efi/linuxx64.efi.stub \
          --output=boot.efi
        truncate -s 64M esp
        mkfs.vfat esp
        mmd -i esp ::/EFI ::/EFI/BOOT
        mcopy -i esp boot.efi ::/EFI/BOOT/BOOTX64.EFI
        mkdir $out
        truncate -s 66M $out/guest.raw
        printf 'label: gpt\nstart=2048, size=131072, type=uefi\n' | sfdisk $out/guest.raw
        dd if=esp of=$out/guest.raw bs=1M seek=1 conv=notrunc
      '';
in
pkgs.testers.runNixOSTest {
  name = "velstra-cloud-guest-cloud-hypervisor";
  nodes.cell =
    { nodes, ... }:
    {
      imports = [
        controlPlaneNode
        nodeModule
        ./starts-guests.nix
      ];
      velstra.cloud.node = {
        enable = true;
        package = velstra-cloud;
        imageServers = [ testImageServer ];
        sharedState = true;
        migrationPeers = [ nodes.peer.networking.primaryIPAddress ];
      };
      environment.systemPackages = [ pkgs.jq ];
      virtualisation = {
        memorySize = 4096;
        cores = 2;
        diskSize = diskWithImages;
      };
    };
  nodes.peer = {
    imports = [ nodeModule ];
    velstra.cloud.node = {
      enable = true;
      package = velstra-cloud;
      migrationInterfaces = [ "eth1" ];
    };
  };
  nodes.stranger = { };
  testScript = ''
    import json

    ${publishZeroImage}

    auth = "-H 'Authorization: Bearer opstoken'"
    ct = "-H 'Content-Type: application/json'"
    api = "http://127.0.0.1:8443/api/v1"

    def create(path, document):
        return json.loads(cell.succeed(
            f"curl -fsS -X POST {auth} {ct} -d '{json.dumps(document)}' {api}/{path}"
        ))

    start_all()
    cell.wait_for_unit("velstra-cloud-api.service")
    cell.wait_for_unit("velstra-cloud-controller.service")
    cell.succeed("test -c /dev/kvm")
    cell.wait_until_succeeds(f"curl -fsS {auth} {api}/nodes")

    with subtest("a node with Cloud Hypervisor registers and may start guests"):
        token = create("nodes", {"id": "node-1", "spec": {"schedulable": True}})["nodeToken"]
        cell.succeed(
            "mkdir -p /var/lib/velstra",
            f"(umask 077; echo {token} > /var/lib/velstra/node-token)",
            "printf 'VELSTRA_NODE=node-1\nVELSTRA_CELL=cell-1\n"
            "VELSTRA_REGION=eu-central\nVELSTRA_API_URL=http://127.0.0.1:8443\n"
            "VELSTRA_VMM=cloud-hypervisor\nVELSTRA_HOSTNAME=cell\n'"
            " > /var/lib/velstra/node.env",
            "systemctl start velstra-cloud-nodeagent",
        )
        node = f"curl -fsS {auth} {api}/nodes/node-1"
        cell.wait_until_succeeds(
            f"{node} | jq -e '.status.conditions[]"
            " | select(.kind == \"GuestsCanStart\" and .status == \"True\")'",
            timeout=120,
        )
        cell.succeed(f"{node} | jq -e .status.sharedState")

    with subtest("a guest boots its own disk"):
        create("projects", {"id": "p1", "spec": {"quota": {}}})
        slug = publish_image(cell, "p1", auth, ct, api, "${image}/guest.raw")
        create("projects/p1/networks", {"id": "n1", "spec": {}})
        create("projects/p1/subnets", {"id": "s1", "spec": {
            "network": "projects/p1/networks/n1",
            "cidr": "10.44.0.0/24",
            "gateway": "10.44.0.1",
        }})
        create("projects/p1/ports", {"id": "g1", "spec": {
            "network": "projects/p1/networks/n1",
            "subnet": "projects/p1/subnets/s1",
        }})
        create("projects/p1/instances", {"id": "g1", "spec": {
            "vcpus": 1,
            "memoryMib": 512,
            "image": f"projects/p1/images/{slug}",
            "rootDiskGib": 1,
            "desiredState": "Running",
            "ports": ["projects/p1/ports/g1"],
        }})
        console = "/var/lib/velstra/instances/projects~p1~instances~g1/console.log"
        try:
            cell.wait_until_succeeds(f"grep -aq 'Linux version' {console}", timeout=300)
        except Exception:
            print(cell.succeed(f"curl -fsS {auth} {api}/projects/p1/instances/g1"))
            print(cell.execute(f"tail -c 2000 {console}")[1])
            print(cell.succeed("journalctl -u velstra-cloud-nodeagent --no-pager | tail -60"))
            raise
        # The place that every node has it at, which a move takes along.
        cell.succeed(
            "tr '\\0' ' ' < /proc/$(pgrep -o cloud-hyperviso)/cmdline"
            " | grep -q -- '--kernel /usr/share/cloud-hypervisor/CLOUDHV.fd'"
        )

    with subtest("guests arrive from the nodes that were named, and from nobody else"):
        for machine in (cell, peer):
            for port in (4900, 4951):
                machine.succeed(
                    f"systemd-run --unit=on-{port} ${pkgs.python3}/bin/python3 -m http.server {port}"
                )
                machine.wait_until_succeeds(f"curl -fsS --noproxy '*' http://127.0.0.1:{port}/")
        curl = "${pkgs.curl}/bin/curl --noproxy '*' -fsS --max-time 5"
        peer.succeed(f"{curl} http://cell:4900/")
        peer.fail(f"{curl} http://cell:4951/")
        stranger.succeed("ping -c 1 cell")
        stranger.fail(f"{curl} http://cell:4900/")
        # By interface, everybody who is on it.
        stranger.succeed(f"{curl} http://peer:4900/")
        stranger.fail(f"{curl} http://peer:4951/")
  '';
}
