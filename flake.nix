{
  description = "Velstra Cloud — control plane packaging, the immutable compute-node image, and a one-command development cell";

  # Verify with Nix:
  #   nix run   .#dev                      # a whole cell in one process, seeded
  #   nix build .#node-image               # the flashable compute-node appliance
  #   nix build .#node-iso                 # the installer ISO (first-boot wizard)
  #   nix build .#api-image                # OCI image, velstra-cloud-api
  #   nix build .#deb                      # the Debian package (roles chosen at setup)
  #   nix build .#checks.x86_64-linux.register -L      # a node registers over a token
  #   nix build .#checks.x86_64-linux.maintenance -L   # a window closes a node, and expiry reopens it

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.11";
    # The Sentinel appliance factory: A/B slots, dm-verity store, Secure Boot,
    # installer ISO — the node image is a different package set in the SAME
    # machinery (docs/deployment-and-devices.md §2A), so the machinery is an
    # input, not a copy.
    #
    # The public URL rather than the sibling checkout, and the difference is not
    # cosmetic: a `git+file:` pointing into one person's home directory is a
    # flake nobody else can evaluate — not another developer, and not CI, which
    # is why none of the checks below had ever run on a runner.
    #
    # Working on both repos at once still works, and does not need this line
    # edited: pass the checkout for the length of one command.
    #
    #     nix build .#checks.x86_64-linux.guest \
    #       --override-input sentinel path:../sentinel
    #
    # That is better than editing it, because an edit is a thing to remember to
    # undo and an override is not.
    sentinel = {
      url = "github:Velstra/sentinel";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      sentinel,
    }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      inherit (pkgs) rustPlatform;
      lib = nixpkgs.lib;

      # From the api crate's Cargo.toml, so the image tag and `--version`
      # cannot disagree.
      version =
        (builtins.fromTOML (builtins.readFile ./velstra-cloud-api/Cargo.toml)).package.version;

      # What the Debian package calls itself, which is not the same question.
      #
      # `apt` decides whether to do anything by comparing versions, so a package
      # whose version never moves is a package a cell cannot be upgraded with:
      # every build was `0.1.0`, and `apt install ./new.deb` answered
      # "velstra-cloud is already the newest version (0.1.0)" and did nothing.
      # Reported from a real box, where the way out was `--reinstall` — which
      # works and is not an upgrade path anybody should have to know.
      #
      # The timestamp leads and the revision follows, in that order, because
      # only the first is **monotonic**. A git hash sorts lexically: the next
      # commit is as likely to be `a1b2c3d` as `f9e8d7c`, and half the time apt
      # would refuse the newer package as a downgrade. `lastModifiedDate` always
      # moves forward; the revision is there to say exactly which build this is.
      #
      # A dirty tree gets `dirty` in place of a revision — it identifies nothing
      # and says so, and its timestamp still moves, so a working session can keep
      # upgrading a test cell.
      debVersion =
        let
          rev = self.shortRev or self.dirtyShortRev or "dirty";
          stamp = self.lastModifiedDate or "00000000000000";
        in
        "${version}+${stamp}.${rev}";

      # --- the workspace binaries -------------------------------------------
      # One build for all six: api, controller, nodeagent, poolagent, the
      # node installer, and the dev cell. protoc for the tonic build scripts.
      velstra-cloud = rustPlatform.buildRustPackage {
        pname = "velstra-cloud";
        inherit version;
        src = self;
        cargoLock.lockFile = ./Cargo.lock;
        nativeBuildInputs = [ pkgs.protobuf ];
        PROTOC = "${pkgs.protobuf}/bin/protoc";
        # The AWS-LC that Cargo.lock names, built from its source like in every
        # other build of these binaries. nixpkgs asks for one from the system.
        preBuild = "unset AWS_LC_SYS_USE_SYSTEM";
        # The workspace tests need etcd, QEMU, /dev/kvm and a user session bus
        # — they are the repository's CI gate (`cargo test --workspace`), not a
        # sandbox's. This derivation exists for the binaries.
        doCheck = false;
      };

      # --- the operator's console -------------------------------------------
      # Built from its own lockfile, offline, and shipped as files. See the
      # long note in nix/console.nix for why it is not compiled in.
      consoleReact = import ./nix/console.nix {
        inherit pkgs lib version;
      };

      # The fabric eBPF/XDP agent that runs on a compute node, built by the
      # Sentinel flake (which pins the fabric revision and the nightly
      # toolchain its eBPF needs). Reusing that build is the point: one pinned
      # data plane across both products.
      fabricAgent = sentinel.packages.${system}.velstra;

      # --- the compute-node appliance ---------------------------------------
      # Identity + sizing for the shared appliance factory. Everything here is
      # the `velstra.appliance.*` counterpart of what the installer's
      # `product.rs` hardcodes — the two must agree.
      # The modules that make an appliance, in one place.
      #
      # There were two copies of this: `nixosConfigurations.node-image` and the
      # `node-image-boots` check, which exists to prove that what ships boots.
      # A check that assembles its own machine out of a second list proves it
      # about a machine nobody installs — and the first thing that went wrong
      # when the image grew the control-plane and pool roles was that the check
      # still described the old, hypervisor-only box.
      applianceModules = [
        sentinel.nixosModules.applianceImage
        self.nixosModules.node
        self.nixosModules.controlPlane
        self.nixosModules.pool
      ];

      nodeIdentity = {
        velstra.appliance = {
          productName = "Velstra Cloud Node";
          osId = "velstra-cloud-node";
          slotPrefix = "velstra-node";
          defaultHostname = "velstra-node";
          stateDir = "/var/lib/velstra";
          unlockUnit = "velstra-node-unlock.service";
          # Everything that reads the seed or writes the cell's state: ordered
          # after the data partition is mounted. `nofail` on that mount means
          # the boot does not wait for it, and a unit that started first would
          # read no seed — and be skipped by its own role condition — or write
          # under the mount point, onto the tmpfs the mount then hides.
          stateDirServices = [
            "velstra-node-boot"
            "velstra-cloud-nodeagent"
            "etcd"
            "velstra-cloud-api"
            "velstra-cloud-controller"
            "velstra-cloud-poolagent"
          ];
          slotTypesEnvFile = "velstra-node/slot-types.env";
          # The node closure carries two hypervisors *and* all three roles:
          # the API, the controllers, a bundled etcd, the pool agent with its
          # Ceph client, and a QEMU built with the RBD driver. Roomier slots
          # than Sentinel's. Both slots reserve this, so the disk floor is
          # ~2×(store+verity)+data.
          #
          # 4096M was exactly not enough once the image stopped being
          # hypervisor-only: systemd-repart measured the contents at 4G and
          # refused with "Partition 2's contents (4G) don't fit in the
          # partition (4G)" — which is a build failure rather than an image
          # that boots and runs out of room, so it is the good kind of
          # discovery. Measured closure at that point was 4.0 GiB exactly.
          #
          # Worth knowing before trimming this back: `pkgs.qemu_kvm` carries
          # GTK, SDL, SPICE and gstreamer, none of which this image can use —
          # the agent starts every guest with `-display none`. Turning those
          # off would buy back more than Ceph cost. It is a separate change,
          # because a hypervisor that cannot open a display is a decision, not
          # a size tweak.
          storeSize = "6144M";
          veritySize = "320M";
          secureBootCommonName = "Velstra Cloud Node Secure Boot";
        };
        velstra.cloud.node = {
          enable = true;
          package = velstra-cloud;
          fabricAgent = fabricAgent;
          # The image's build stamp — the same string the package carries, so
          # a release names one version for both kinds of machine.
          release = debVersion;
        };
        # All three roles ship, and the machine's seed decides which of them
        # actually runs. Every unit is gated by its own `has-role`, so a box
        # that is only a hypervisor shows the other two as *skipped* — which
        # systemd distinguishes from failed, and which is the difference
        # between "this box is not a pool" and "the pool agent is broken".
        #
        # The image has to carry what it cannot fetch: an appliance is built
        # once for a fleet, and which of those boxes turns out to be the
        # control plane is answered at a console, by an installer, weeks later.
        # Before this the sealed image could only ever be a hypervisor, so a
        # cell built from it still needed a separately-managed Debian machine
        # to be its own control plane and to own its storage.
        #
        # `seedFile` points at the writable partition rather than the usual
        # `/etc/velstra/node.env`, because this machine's `/etc` is on the
        # read-only verity store — there is no writing a seed there. It is the
        # same file `velstra-cloud-node install` writes and the same one the
        # node agent already reads, and it is per-machine here for the same
        # reason `/etc` is per-machine everywhere else: the partition belongs to
        # one box.
        velstra.cloud.controlPlane = {
          enable = true;
          fromSeed = true;
          seedFile = "/var/lib/velstra/node.env";
          package = velstra-cloud;
        };
        velstra.cloud.pool = {
          enable = true;
          fromSeed = true;
          seedFile = "/var/lib/velstra/node.env";
          tokenFile = "/var/lib/velstra/pool-token";
          package = velstra-cloud;
        };
        # The store's data on the data partition. etcd's default is
        # `/var/lib/etcd`, and on this image `/var/lib` is the volatile root:
        # every object in the cell lived in RAM, and the first reboot of the
        # control plane emptied it. The nodes were gone from the list, and so
        # was everything else — but the bootstrap password is under the state
        # directory and survived, so the wiped cell signed the operator in and
        # looked like a cell with no nodes rather than like a wiped machine.
        #
        # The unit is ordered after the mount (`stateDirServices` above), and
        # the directory is made by root just before the store starts: the
        # module's tmpfiles rule is not ordered after a `nofail` mount, and a
        # directory made on the tmpfs under the mount point is one the mount
        # then hides.
        services.etcd.dataDir = "/var/lib/velstra/etcd";
        systemd.services.etcd.serviceConfig.ExecStartPre =
          "+${pkgs.coreutils}/bin/install -d -o etcd -g etcd -m 0700 /var/lib/velstra/etcd";
        system.stateVersion = "26.11";
      };

      nodeImageRaw =
        let
          c = self.nixosConfigurations.node-image.config;
        in
        "${c.system.build.finalImageSigned}/${c.image.filePath}";

      # --- OCI images for the control plane ---------------------------------
      ociImage =
        {
          name,
          binary,
          env ? [ ],
          ports ? { },
        }:
        pkgs.dockerTools.buildLayeredImage {
          inherit name;
          tag = version;
          # The full workspace package: both control-plane binaries are in one
          # closure anyway, and a debugging `docker exec` that finds the other
          # binary present is worth more than a few shaved megabytes.
          contents = [
            velstra-cloud
            pkgs.cacert
          ];
          config = {
            Entrypoint = [ "${velstra-cloud}/bin/${binary}" ];
            Env = env;
            ExposedPorts = ports;
          };
        };

      # --- the development cell ---------------------------------------------
      # `nix run .#dev` — THE onboarding path. The binary itself is the honest
      # one (one process, one store, seeded); the wrapper's job is to make the
      # two ways it can fail loud before they look like a hang.
      dev = pkgs.writeShellApplication {
        name = "dev";
        text = ''
          listen="''${1:-127.0.0.1:8080}"
          host="''${listen%:*}"
          port="''${listen##*:}"
          # A used port surfaces as a bind error eventually — but say it up
          # front, with the fix in the sentence.
          if { exec 3<>"/dev/tcp/$host/$port"; } 2>/dev/null; then
            exec 3>&-
            echo "error: $listen is already in use — pass a free address, e.g.:  nix run .#dev -- 127.0.0.1:9090" >&2
            exit 1
          fi
          echo "starting the Velstra Cloud development cell on $listen"
          echo "(no /dev/kvm needed — the dev cell's hypervisor is fake and no guest is real)"
          echo
          echo "Open the console URL below and sign in with the printed token."
          echo
          exec ${velstra-cloud}/bin/velstra-cloud-dev "$listen"
        '';
      };

      # Chromium in a sandbox has no fonts, and it aborts rather than degrade
      # when fontconfig can supply nothing at all (Sentinel's console check
      # found this the hard way). One family pins the existence of a fallback.
      sandboxFonts = pkgs.makeFontsConf { fontDirectories = [ pkgs.dejavu_fonts ]; };

      # The ISO's product config, shared by `nixosConfigurations.node-iso` and
      # the wizard check so the check drives the medium that actually ships.
      nodeIsoConfig = {
        velstra.iso = {
          productName = "Velstra Cloud Node";
          brandId = "velstra-node";
          installerPackage = velstra-cloud;
          installCommand = "velstra-cloud-node install";
          imageSource = nodeImageRaw;
          sourceEnvVar = "VELSTRA_NODE_INSTALL_SOURCE";
          label = version;
          isoBaseName = "velstra-cloud-node-installer";
          volumeId = "VELSTRA_NODE";
          hostname = "velstra-node-installer";
          tagline = "Installs the immutable compute-node appliance onto internal storage";
        };
        # The installer resolves its disk tools by name on PATH (unlike
        # Sentinel's wrapped CLI) — the live system must carry them.
        environment.systemPackages = [
          pkgs.gptfdisk
          pkgs.parted
          pkgs.mdadm
          pkgs.cryptsetup
          pkgs.e2fsprogs
          # `curl`, for the door where the machine asks the cell to let it in:
          # it announces itself, reads back the certificate it was served, and
          # polls until somebody approves. An installer carrying its own HTTP
          # and TLS stacks to make four requests would be an installer nobody
          # could audit for the sake of four requests.
          pkgs.curl
        ];
      };

      # Where `publishZeroImage` serves its image. No check VM has a public address,
      # so every machine that reads an image is told that this server is allowed.
      # TEST-NET-3 (RFC 5737) is nobody's network and routes nowhere.
      testImageServer = "203.0.113.10";

      # The disk, in MiB, of a check VM that fetches an image. Nodes and pools keep
      # 5 GiB free beside their images, which is more than a check VM usually has.
      diskWithImages = 8192;

      # A VM node running the full control plane with a static operator token —
      # the shared base of the register and guest checks.
      controlPlaneNode = {
        imports = [ self.nixosModules.controlPlane ];
        velstra.cloud.controlPlane = {
          enable = true;
          package = velstra-cloud;
          listen = "0.0.0.0:8443";
          tokenFile = pkgs.writeText "dev-tokens" ''
            opstoken ops
          '';
          cellAdmins = [ "ops" ];
          imageServers = [ testImageServer ];
        };
        networking.firewall.allowedTCPPorts = [ 8443 ];
        # The test scripts talk to the API with curl; a minimal test VM does
        # not carry it.
        environment.systemPackages = [ pkgs.curl ];
      };

      # Test-script helper: publish 8 MiB of zeroes as an image a guest may use.
      #
      # Instance admission refuses an image until the image verifier has read its
      # bytes and matched them to the digest (`Ready=True/Verified`), and the
      # verifier reads only http(s) from a public address or from a server in
      # `imageServers`. The bytes are served at `testImageServer`, on a dummy link
      # inside the VM. Returns the image's slug.
      publishZeroImage = ''
        def publish_zero_image(machine, project, auth, ct, api):
            machine.succeed("dd if=/dev/zero of=/root/zero.raw bs=1M count=8 status=none")
            return publish_image(machine, project, auth, ct, api, "/root/zero.raw")

        def publish_image(machine, project, auth, ct, api, path):
            digest = machine.succeed(f"sha256sum < {path}").split()[0]
            size = int(machine.succeed(f"stat -L -c %s {path}"))
            slug = f"sha256-{digest}"
            machine.succeed(f"mkdir -p /srv/images && cp -L {path} /srv/images/guest.raw")
            machine.succeed(
                "ip link add image-src type dummy && "
                "ip addr add ${testImageServer}/32 dev image-src && "
                "ip link set image-src up"
            )
            machine.succeed(
                "systemd-run --unit=image-src -p WorkingDirectory=/srv/images"
                " ${pkgs.python3}/bin/python3 -m http.server 80 --bind ${testImageServer}"
            )
            machine.wait_until_succeeds(
                "curl -fsS --noproxy '*' -o /dev/null http://${testImageServer}/guest.raw"
            )
            machine.succeed(
                f"curl -fsS -X POST {auth} {ct}"
                f" -d '{{\"id\": \"{slug}\", \"spec\": {{"
                f"\"digest\": \"sha256:{digest}\", \"format\": \"Raw\","
                f" \"sizeBytes\": {size},"
                f" \"sourceUrl\": \"http://${testImageServer}/guest.raw\"}}}}'"
                f" {api}/projects/{project}/images"
            )
            machine.wait_until_succeeds(
                f"curl -fsS {auth} {api}/projects/{project}/images/{slug}"
                " | grep -q '\"reason\":\"Verified\"'",
                timeout=120,
            )
            return slug
      '';
    in
    {
      packages.${system} = {
        default = velstra-cloud;
        inherit velstra-cloud dev;

        # The flashable verified-boot compute-node image (A/B slots, dm-verity
        # store, Secure Boot demo keys — the Sentinel factory).
        #   nix build .#node-image
        node-image = self.nixosConfigurations.node-image.config.system.build.finalImageSigned;

        # The live installer ISO: boots into the first-boot wizard
        # (`velstra-cloud-node install`), which clones the bundled image and
        # seeds the control-plane URL + registration token.
        #   nix build .#node-iso
        node-iso = self.nixosConfigurations.node-iso.config.system.build.isoImage;

        # Control-plane OCI images (`docker load < result`).
        api-image = ociImage {
          name = "velstra-cloud-api";
          binary = "velstra-cloud-api";
          env = [ "VELSTRA_LISTEN=0.0.0.0:8443" ];
          ports."8443/tcp" = { };
        };
        # The Debian package: the same binaries, the same wizard, the same
        # seed — for a fleet that already runs Debian and is not going to be
        # told to install NixOS first.
        #   nix build .#deb
        # The built console on its own, so it can be looked at without building
        # a package around it:  nix build .#console-react
        #
        # Not `console`: there is already a *check* by that name, over the
        # framework-free one, and two different things under one word in two
        # namespaces is how somebody builds the wrong one and believes the
        # answer.
        console-react = consoleReact;

        deb = import ./nix/debian.nix {
          inherit pkgs lib velstra-cloud consoleReact;
          # `debVersion`, not `version`: the package's own name for itself has
          # to move between builds or apt refuses every upgrade. See the long
          # note where it is computed.
          version = debVersion;
        };

        controller-image = ociImage {
          name = "velstra-cloud-controller";
          binary = "velstra-cloud-controller";
          env = [ "VELSTRA_METRICS=0.0.0.0:9310" ];
          ports."9310/tcp" = { };
        };
      };

      apps.${system}.dev = {
        type = "app";
        program = "${dev}/bin/dev";
      };

      nixosModules.node = ./nix/node.nix;
      nixosModules.controlPlane = ./nix/control-plane.nix;
      # Storage, as its own module and not part of the node: a pool is not a
      # machine. A box that is both a hypervisor and a pool imports both and
      # says so.
      nixosModules.pool = ./nix/pool.nix;

      nixosConfigurations.node-image = lib.nixosSystem {
        inherit system;
        modules = applianceModules ++ [
          nodeIdentity
          { nixpkgs.hostPlatform = system; }
        ];
      };

      nixosConfigurations.node-iso = lib.nixosSystem {
        inherit system;
        modules = [
          sentinel.nixosModules.applianceIso
          nodeIsoConfig
          { nixpkgs.hostPlatform = system; }
        ];
      };

      devShells.${system}.default = pkgs.mkShell {
        packages = [
          pkgs.cargo
          pkgs.rustc
          pkgs.clippy
          pkgs.rustfmt
          pkgs.protobuf
          (import ./nix/etcd.nix { inherit pkgs; })
          pkgs.nodejs
        ];
        PROTOC = "${pkgs.protobuf}/bin/protoc";
      };

      checks.${system} = {
        # The development cell actually develops: it comes up, is seeded, and
        # answers as itself — API, console, and the fake node. This is the
        # `nix run .#dev` promise, checked.
        #   nix build .#checks.x86_64-linux.dev-smoke -L
        dev-smoke =
          pkgs.runCommand "velstra-cloud-dev-smoke"
            {
              nativeBuildInputs = [
                velstra-cloud
                pkgs.curl
              ];
            }
            ''
              set -eu
              velstra-cloud-dev 127.0.0.1:18080 > dev.log 2>&1 &
              pid=$!
              auth="Authorization: Bearer devtoken"
              up=0
              for _ in $(seq 150); do
                if curl -fsS -H "$auth" http://127.0.0.1:18080/api/v1/nodes >/dev/null 2>&1; then
                  up=1; break
                fi
                sleep 0.2
              done
              if [ "$up" != 1 ]; then
                echo "the dev cell never answered:"; cat dev.log; exit 1
              fi
              # Downloads land in files first: `curl | grep -q` dies of SIGPIPE
              # when grep quits at the first match, and set -e calls that a
              # failed check.
              curl -fsS -H "$auth" http://127.0.0.1:18080/api/v1/nodes > nodes.json
              grep -q node-a nodes.json
              curl -fsS -H "$auth" http://127.0.0.1:18080/api/v1/projects/p1/instances > instances.json
              grep -q web-1 instances.json
              # The console ships on the same port, as itself.
              curl -fsS http://127.0.0.1:18080/ > console.html
              grep -qi velstra console.html
              # …and the startup banner tells the operator how to get in.
              grep -q "token" dev.log
              kill $pid
              cp dev.log $out
            '';

        # The console suite in a real browser, against the in-repo contract
        # server — Sentinel's console-check pattern, minus its cargo step (the
        # page generator is already built).
        #   nix build .#checks.x86_64-linux.console -L
        console =
          pkgs.runCommand "velstra-cloud-console"
            {
              nativeBuildInputs = [
                velstra-cloud
                pkgs.nodejs
                pkgs.chromium
              ];
              HOME = "/build";
              FONTCONFIG_FILE = sandboxFonts;
            }
            ''
              set -eu
              cp -r ${./velstra-cloud-console/tests/console} tests-console
              chmod -R u+w tests-console
              velstra-console-page > console.html
              # The whole console is one script in one scope; a stray brace is
              # a page that parses to nothing. Same early tripwire as run.sh.
              sed -n '/^<script>$/,/^<\/script>$/p' console.html | sed '1d;$d' > console.js
              node --check console.js
              export CHROMIUM=${pkgs.chromium}/bin/chromium
              export CONSOLE_TOKEN=testtoken
              CONSOLE_PAGE=$PWD/console.html FAKE_PORT=0 node tests-console/fake-api.mjs > fake.log 2>&1 &
              port=""
              for _ in $(seq 100); do
                port=$(sed -n 's/^listening //p' fake.log | head -1)
                [ -n "$port" ] && break
                sleep 0.2
              done
              if [ -z "$port" ]; then
                echo "the contract server never came up:"; cat fake.log; exit 1
              fi
              export CONSOLE_URL="http://127.0.0.1:$port/"
              node tests-console/console.test.mjs | tee output
              grep -Eq "^[1-9][0-9]*/[1-9][0-9]* passed" output
              cp output $out
            '';

        # The node image boots as the sealed appliance it claims to be:
        # verity-backed store, volatile root, the agent parked (not
        # crash-looping) until a seed exists, the metadata address bindable,
        # and the IOMMU-ready cmdline present. Boots via a qcow2 overlay of
        # the actual built image — Sentinel's verified-boot pattern.
        #   nix build .#checks.x86_64-linux.node-image-boots -L
        node-image-boots = pkgs.testers.runNixOSTest {
          name = "velstra-node-image-boots";
          # A second machine on the same network, and the only reason it is
          # here: every assertion about the API used to be a curl on the
          # appliance's own loopback, which passes on a machine the firewall
          # has sealed shut. "The console is reachable" is a statement about
          # somebody else's machine, so it is made from one.
          nodes.client = {
            environment.systemPackages = [ pkgs.curl ];
          };
          nodes.machine = {
            imports = applianceModules ++ [ nodeIdentity ];
            # This test seeds the distribution image directly, bypassing the
            # installer that expands the data partition on the target disk.
            # etcd needs room for its WAL beyond the image's 128 MiB floor.
            velstra.appliance.dataSize = "1G";
            virtualisation = {
              directBoot.enable = false;
              mountHostNixStore = false;
              useEFIBoot = true;
              memorySize = 2048;
              fileSystems = lib.mkVMOverride { };
            };
            # `dmsetup` for the test's own verity assertion.
            environment.systemPackages = [ pkgs.lvm2 ];
          };
          testScript =
            { nodes, ... }:
            ''
              import json
              import os
              import subprocess
              import tempfile

              tmp = tempfile.NamedTemporaryFile()
              subprocess.run([
                "${nodes.machine.virtualisation.qemu.package}/bin/qemu-img",
                "create", "-f", "qcow2",
                "-b", "${nodes.machine.system.build.image}/${nodes.machine.image.filePath}",
                "-F", "raw", tmp.name,
              ], check=True)
              os.environ["NIX_DISK_IMAGE"] = tmp.name

              machine.wait_for_unit("multi-user.target")

              with subtest("verified boot: volatile root + dm-verity store"):
                  machine.succeed("findmnt --kernel --type tmpfs /")
                  verity = machine.succeed("dmsetup info --target verity usr")
                  assert "ACTIVE" in verity, verity
                  backing = machine.succeed("df --output=source /nix/store | tail -n1").strip()
                  assert backing == "/dev/mapper/usr", backing

              with subtest("an unseeded node is parked, not crash-looping"):
                  # No node.env on a fresh image: the agent's condition holds it
                  # off, and `systemctl status` names the file to create.
                  machine.succeed("test ! -f /var/lib/velstra/node.env")
                  out = machine.succeed(
                      "systemctl show velstra-cloud-nodeagent"
                      " -p ActiveState -p ConditionResult"
                  )
                  assert "ActiveState=inactive" in out, out
                  assert "ConditionResult=no" in out, out

              with subtest("the unlock unit is a no-op on a plaintext install"):
                  machine.wait_for_unit("velstra-node-unlock.service")

              with subtest("the compute-node kernel and metadata plumbing are in place"):
                  cmdline = machine.succeed("cat /proc/cmdline")
                  for param in ["intel_iommu=on", "amd_iommu=on", "iommu=pt"]:
                      assert param in cmdline, cmdline
                  # The dummy interface that makes the agent's fatal
                  # 169.254.169.254:80 bind possible.
                  machine.wait_until_succeeds("ip addr show vmeta0 | grep -q 169.254.169.254")

              with subtest("both hypervisors and the fabric agent ship on the image"):
                  machine.succeed("command -v qemu-system-x86_64")
                  machine.succeed("command -v cloud-hypervisor")
                  machine.succeed("command -v ch-remote")
                  machine.succeed("command -v velstra")
                  machine.succeed("command -v velstra-cloud-node")

              with subtest("state persists on a real data partition, not the volatile root"):
                  src = machine.succeed("findmnt -no SOURCE /var/lib/velstra").strip()
                  assert src.startswith("/dev/"), src
                  machine.succeed("echo persisted > /var/lib/velstra/marker")
                  machine.succeed("grep -qx persisted /var/lib/velstra/marker")

              # Everything above is a machine nobody has told anything. The
              # half that was never proven here is the one an operator
              # actually gets: a seed written by the installer, and a first
              # boot that has to turn it into a cell. Seeded the way door 1
              # seeds it, then rebooted, because the units under test are
              # first-boot units and restarting them by hand would prove
              # something else.
              machine.succeed(
                  "install -d -m 0755 /var/lib/velstra",
                  "printf '%s\\n' "
                  "VELSTRA_REGION=eu-central VELSTRA_CELL=cell-1"
                  " VELSTRA_ROLES=control-plane,hypervisor,pool"
                  " VELSTRA_NODE=node-1 VELSTRA_VMM=qemu"
                  " VELSTRA_POOL=local VELSTRA_POOL_BACKEND=directory"
                  " VELSTRA_STORE=127.0.0.1:2379 VELSTRA_LISTEN=0.0.0.0:8443"
                  " VELSTRA_BOOTSTRAP_ADMIN=admin"
                  " > /var/lib/velstra/node.env",
                  "printf 'correcthorsebattery\\n' > /var/lib/velstra/bootstrap-password",
                  "chmod 600 /var/lib/velstra/bootstrap-password",
              )
              machine.shutdown()
              machine.start()
              machine.wait_for_unit("multi-user.target")

              with subtest("the first boot makes the cell's certificate"):
                  machine.wait_for_unit("velstra-cell-tls.service")
                  seed = machine.succeed("cat /var/lib/velstra/node.env")
                  for key in ["VELSTRA_TLS_CERT=", "VELSTRA_TLS_KEY=", "VELSTRA_ADVERTISE="]:
                      assert key in seed, f"ensure-tls wrote no {key}:\n{seed}"

              with subtest("the API answers over the TLS it just made"):
                  machine.wait_for_unit("velstra-cloud-api.service")
                  machine.wait_for_open_port(8443)
                  cert = "/var/lib/velstra/tls/cert.pem"
                  machine.wait_until_succeeds(
                      f"curl -sS --cacert {cert} https://127.0.0.1:8443/healthz"
                  )

              # The store used to live on the volatile root — etcd's default
              # data directory — so a cell's every object lived in RAM and the
              # first reboot of the control plane emptied it. The nodes were
              # gone from the list; so was everything else. Proven the only
              # way it can be: an object made, the machine rebooted, the
              # object still there.
              with subtest("the store is on the data partition and survives a reboot"):
                  at = machine.succeed("findmnt -no TARGET -T /var/lib/velstra/etcd").strip()
                  assert at == "/var/lib/velstra", f"the store writes under {at}, which a reboot empties"
                  # The cell bootstrap makes this machine's own Node object:
                  # the one that has to still be there afterwards.
                  machine.wait_for_unit("velstra-cell-bootstrap.service")

                  def nodes():
                      session = json.loads(machine.succeed(
                          f"curl -sS --cacert {cert} https://127.0.0.1:8443/api/v1/sessions"
                          " -H 'content-type: application/json'"
                          " -d '{\"username\":\"admin\",\"password\":\"correcthorsebattery\"}'"
                      ))
                      listing = json.loads(machine.succeed(
                          f"curl -sS --cacert {cert} https://127.0.0.1:8443/api/v1/nodes"
                          f" -H 'authorization: Bearer {session['token']}'"
                      ))
                      return sorted(item["meta"]["name"] for item in listing["items"])

                  before = nodes()
                  assert before, "the cell bootstrap made no node object"
                  machine.shutdown()
                  machine.start()
                  machine.wait_for_unit("velstra-cloud-api.service")
                  machine.wait_until_succeeds(
                      f"curl -sS --cacert {cert} https://127.0.0.1:8443/healthz"
                  )
                  after = nodes()
                  assert after == before, f"the reboot lost the cell's objects: {before} -> {after}"

              # And from somewhere that is not this machine. The loopback curl
              # above passed on a box whose firewall dropped every packet from
              # the network: the API was active, listening on 0.0.0.0:8443 and
              # unreachable, and nothing in `systemctl status` said so.
              with subtest("and from another machine on the network"):
                  # NIX_DISK_IMAGE is global to the driver and points at the
                  # appliance's overlay, so the client would try to open the
                  # same qcow2 and be refused the write lock. Taken away for
                  # the length of its boot and put back, because `machine` is
                  # rebooted from that same variable.
                  overlay = os.environ.pop("NIX_DISK_IMAGE")
                  client.start()
                  client.wait_for_unit("multi-user.target")
                  os.environ["NIX_DISK_IMAGE"] = overlay
                  # The address on the test network, not the first one listed:
                  # 10.0.2.x is QEMU's user-mode NAT, which this machine can
                  # reach out through and nobody can reach in on — asking there
                  # would prove nothing about a firewall.
                  address = machine.succeed(
                      "ip -4 -brief addr show scope global"
                      " | awk '{print $3}' | cut -d/ -f1"
                      " | grep -v '^10[.]0[.]2[.]' | head -n1"
                  ).strip()
                  assert address, "the appliance has no address on the test network"
                  client.wait_until_succeeds(
                      f"curl -sS -k --max-time 5 https://{address}:8443/healthz"
                  )

              with subtest("the cell has its Node and Pool, made by the machine itself"):
                  machine.wait_for_unit("velstra-cell-bootstrap.service")
                  machine.succeed("test -s /var/lib/velstra/node-token")

              # The one thing somebody standing at the machine needs, and the
              # reason this subtest exists: a first boot used to end at a
              # `login:` prompt over a box whose DHCP lease nobody could read.
              with subtest("the console says where this machine is"):
                  machine.wait_for_unit("velstra-node-banner.service")
                  issue = machine.succeed("cat /run/issue.d/50-velstra.issue")
                  for want in [
                      # The name the cell knows it by, which is what somebody
                      # standing here is about to look for in the console.
                      "node-1",
                      "control-plane",
                      "https://",
                      # And the fingerprint of the certificate the browser is
                      # about to warn about. The banner ran before
                      # `velstra-cell-tls` had made one, so this line — the
                      # reason the banner exists — was simply absent.
                      "certificate:  sha256 ",
                  ]:
                      assert want in issue, f"the banner does not say {want}:\n{issue}"
                  # And it is on the screen. Everything above is a file and a
                  # unit state; this is the only assertion that says an
                  # operator standing at the machine can read it — which is
                  # the entire point, and which a check that asked units
                  # instead of the console could not have caught. The nixpkgs
                  # this image is pinned to does not pass agetty
                  # `--issue-file`, so the banner was written every boot into
                  # a directory nothing read, and the screen said `login:`.
                  screen = machine.get_tty_text("1")
                  assert "node-1" in screen, f"the console does not show it:\n{screen}"
                  # And it has to be there *before* the prompt is drawn. The
                  # banner unit and getty@tty1 are both Before=getty.target,
                  # which orders neither against the other — so the ordering
                  # is stated against the getty itself, and this is what says
                  # it stayed stated.
                  order = machine.succeed(
                      "systemctl show velstra-node-banner.service -p Before"
                  )
                  assert "getty@tty1.service" in order, order
            '';
        };

        # The management story end to end: an operator creates the node at the
        # API and gets the one-time token; the node is seeded exactly the way
        # the ISO wizard seeds it; the agent comes up and the node starts
        # reporting. Two machines, a real network between them.
        #   nix build .#checks.x86_64-linux.register -L
        register = pkgs.testers.runNixOSTest {
          name = "velstra-node-register";
          nodes.cell = controlPlaneNode;
          nodes.node = {
            imports = [ self.nixosModules.node ];
            velstra.cloud.node = {
              enable = true;
              package = velstra-cloud;
            };
          };
          testScript = ''
            import json

            cell.wait_for_unit("velstra-cloud-api.service")
            cell.wait_for_unit("velstra-cloud-controller.service")
            auth = "-H 'Authorization: Bearer opstoken'"
            api = "http://127.0.0.1:8443/api/v1"
            cell.wait_until_succeeds(f"curl -fsS {auth} {api}/nodes")

            with subtest("an operator registers the node and is shown the token once"):
                created = json.loads(cell.succeed(
                    f"curl -fsS -X POST {auth} -H 'Content-Type: application/json'"
                    f" -d '{{\"id\": \"node-1\", \"spec\": {{\"schedulable\": true}}}}'"
                    f" {api}/nodes"
                ))
                assert created["target"] == "nodes/node-1", created
                token = created["nodeToken"]
                assert len(token) == 64, created

            with subtest("the wizard's seed brings the agent up"):
                node.wait_for_unit("multi-user.target")
                # Exactly the files `velstra-cloud-node install` writes.
                node.succeed("mkdir -p /var/lib/velstra")
                node.succeed(
                    "printf 'VELSTRA_NODE=node-1\nVELSTRA_CELL=cell-1\n"
                    "VELSTRA_REGION=eu-central\nVELSTRA_API_URL=http://cell:8443\n"
                    "VELSTRA_VMM=fake\nVELSTRA_HOSTNAME=node-t1\n'"
                    " > /var/lib/velstra/node.env"
                )
                node.succeed(f"echo {token} > /var/lib/velstra/node-token")
                node.succeed("chmod 600 /var/lib/velstra/node-token")
                node.succeed("systemctl start velstra-cloud-nodeagent")
                node.wait_for_unit("velstra-cloud-nodeagent.service")

            with subtest("the node reports itself to the cell"):
                # The agent's first status report carries its capacity — that
                # arriving over the node token IS the registration working.
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/nodes/node-1 | grep -q vcpus",
                    timeout=120,
                )

            with subtest("nobody reaches the ports for arriving guests unless told"):
                node.succeed(
                    "systemd-run --unit=arrivals ${pkgs.python3}/bin/python3 -m http.server 4900"
                )
                node.wait_until_succeeds("ss -ltn | grep -q :4900")
                cell.succeed("ping -c 1 node")
                cell.fail("curl -sS --max-time 5 http://node:4900/")
                node.succeed("systemctl stop arrivals")

            with subtest("nobody else reaches the store"):
                cell.succeed("curl -fsS http://127.0.0.1:2379/version")
                address = "$(ip -4 -o addr show dev eth1 | awk '{ sub(\"/.*\", \"\", $4); print $4; exit }')"
                for port in [2379, 2380]:
                    # etcd is on loopback. Something on the other address, so
                    # that it is the firewall that answers here.
                    cell.succeed(
                        f"systemd-run --unit=on-{port} ${pkgs.python3}/bin/python3"
                        f" -m http.server {port} --bind {address}"
                    )
                    cell.wait_until_succeeds(f"curl -fsS http://{address}:{port}/")
                    node.fail(f"curl -sS --max-time 5 http://cell:{port}/")
                    cell.succeed(f"systemctl stop on-{port}")

            with subtest("guest metadata crosses the host firewall only from a guest interface"):
                node.succeed("nft list table inet nixos-fw")
                # A host firewall reload must preserve agent-owned tables.
                node.succeed("nft add table inet velstra-reload-test")
                # A network namespace represents the guest side of the same
                # bridge input path used by a VM. The real metadata service
                # must answer an unknown source with 404, never guest data.
                node.succeed(
                    "ip netns add metadata-guest",
                    "ip link add vbr-test type bridge",
                    "ip addr add 10.250.0.1/24 dev vbr-test",
                    "ip link set vbr-test up",
                    "ip link add metadata-host type veth peer name guest0",
                    "ip link set metadata-host master vbr-test",
                    "ip link set metadata-host up",
                    "ip link set guest0 netns metadata-guest",
                    "ip -n metadata-guest link set lo up",
                    "ip -n metadata-guest addr add 10.250.0.2/24 dev guest0",
                    "ip -n metadata-guest link set guest0 up",
                    "ip -n metadata-guest route add 169.254.169.254/32 via 10.250.0.1",
                )
                for _ in range(2):
                    node.wait_until_succeeds(
                        "test $(ip netns exec metadata-guest ${pkgs.curl}/bin/curl"
                        " --noproxy '*' --max-time 5 -s -o /dev/null -w '%{http_code}'"
                        " http://169.254.169.254/latest/meta-data/instance-id) = 404"
                    )
                    node.succeed("systemctl restart nftables")
                    node.succeed("nft list table inet velstra-reload-test")

                address = node.succeed(
                    "ip -4 -o addr show dev eth1 | awk '{print $4}' | cut -d/ -f1"
                ).strip()
                cell.succeed(f"ip route replace 169.254.169.254/32 via {address}")
                cell.fail(
                    "curl --noproxy '*' --max-time 5 -s -o /dev/null"
                    " http://169.254.169.254/latest/meta-data/instance-id"
                )
          '';
        };

        # One box that is the whole cell.
        #
        # The smallest real installation: control plane, hypervisor and storage
        # pool on one machine, with the bundled etcd, which is what somebody
        # running this at home has. It is also the shape most likely to rot
        # unnoticed — every other check runs two of the three roles together
        # (`guest` takes control plane + hypervisor, `storage` control plane +
        # pool) and nothing ran all three, so anything that only breaks when
        # they share a machine had nowhere to be caught.
        #
        # What it proves is the whole chain on one host: the pool provisions a
        # volume, the scheduler places a guest on the only node there is, and
        # the agent runs it. Then the two things a single node makes awkward on
        # purpose — a spread policy with nothing to spread across, and drain,
        # which on one machine means "nothing may run here".
        #   nix build .#checks.x86_64-linux.single-node -L
        single-node = pkgs.testers.runNixOSTest {
          name = "velstra-single-node";
          nodes.home = {
            imports = [
              controlPlaneNode
              self.nixosModules.node
              self.nixosModules.pool
            ];
            velstra.cloud.node = {
              enable = true;
              package = velstra-cloud;
              imageServers = [ testImageServer ];
              reservedNetworks = [ "192.0.2.0/24" ];
            };
            velstra.cloud.pool = {
              enable = true;
              package = velstra-cloud;
              imageServers = [ testImageServer ];
              reservedNetworks = [ "192.0.2.0/24" ];
              id = "local";
              # The cell's own etcd — the one the control plane on this very
              # machine brought up. `memory` would give the pool agent a store
              # of its own, and it would report a pool nobody can see.
              store = "127.0.0.1:2379";
              resyncSeconds = 2;
            };
            velstra.cloud.controlPlane.resyncSeconds = 5;
            velstra.cloud.controlPlane.reservedNetworks = [ "192.0.2.0/24" ];
            # Deliberately modest. A machine somebody has at home is not a
            # rack, and a cell that needs a rack to hold its own control plane
            # would not be the thing this claims to be.
            virtualisation = {
              memorySize = 2048;
              diskSize = diskWithImages;
            };
          };
          testScript = ''
            import json

            ${publishZeroImage}

            auth = "-H 'Authorization: Bearer opstoken'"
            ct = "-H 'Content-Type: application/json'"
            api = "http://127.0.0.1:8443/api/v1"

            with subtest("all three roles come up on one machine"):
                for unit in [
                    "etcd.service",
                    "velstra-cloud-api.service",
                    "velstra-cloud-controller.service",
                    "velstra-cloud-poolagent.service",
                ]:
                    home.wait_for_unit(unit)
                home.wait_until_succeeds(f"curl -fsS {auth} {api}/pools")

            with subtest("the store stays in the etcd series it has"):
                # Written out, and not read from ci/etcd.version: whoever moves
                # it has to look here: a cell with data takes one minor release
                # at a time (docs/operations.md).
                store = json.loads(home.succeed(
                    "curl -fsS http://127.0.0.1:2379/version"
                ))
                for part in ["etcdserver", "etcdcluster"]:
                    assert store[part].startswith("3.7."), store

            with subtest("the box registers as its own node"):
                created = json.loads(home.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"home-1\", \"spec\": {{\"schedulable\": true}}}}'"
                    f" {api}/nodes"
                ))
                token = created["nodeToken"]
                home.succeed("mkdir -p /var/lib/velstra")
                home.succeed(f"echo {token} > /var/lib/velstra/node-token")
                home.succeed("chmod 600 /var/lib/velstra/node-token")
                # The seed a home installation actually writes: every role on
                # one line, which is what `velstra-cloud-node setup` produces
                # when somebody answers "1 2 3".
                home.succeed(
                    "printf 'VELSTRA_ROLES=control-plane,hypervisor,pool\n"
                    "VELSTRA_NODE=home-1\nVELSTRA_CELL=cell-1\n"
                    "VELSTRA_REGION=eu-central\nVELSTRA_API_URL=http://127.0.0.1:8443\n"
                    "VELSTRA_VMM=fake\nVELSTRA_POOL=local\n"
                    "VELSTRA_POOL_BACKEND=directory\nVELSTRA_HOSTNAME=home\n"
                    "VELSTRA_RESERVED_NETWORKS=198.51.100.0/24\n'"
                    " > /var/lib/velstra/node.env"
                )
                home.succeed("systemctl start velstra-cloud-nodeagent")
                home.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/nodes/home-1 | grep -q vcpus",
                    timeout=120,
                )

            with subtest("the local pool provisions a volume"):
                home.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"local\", \"spec\": {{\"accepting\": true}}}}'"
                    f" {api}/pools"
                )
                home.succeed(
                    f"curl -fsS -X POST {auth} {ct} -d '{{\"id\": \"home\","
                    f" \"spec\": {{\"quota\": {{}}}}}}' {api}/projects"
                )
                home.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"disk\", \"spec\": {{\"sizeGib\": 1,"
                    f" \"pool\": \"local\"}}}}'"
                    f" {api}/projects/home/volumes"
                )
                home.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/projects/home/volumes/disk"
                    " | grep -q '\"provisioned\":true'",
                    timeout=180,
                )
                # The bytes, not the object.
                home.succeed("ls /var/lib/velstra/pool | grep -q qcow2")

            with subtest("every service that reads images knows the servers it may ask"):
                for unit in ["api", "controller", "nodeagent", "poolagent"]:
                    home.succeed(
                        f"systemctl show -p Environment velstra-cloud-{unit}"
                        " | grep -qF VELSTRA_IMAGE_SERVERS=${testImageServer}"
                    )

            with subtest("ranges of the module and of node.env are both reserved"):
                pid = home.succeed(
                    "systemctl show -p MainPID --value velstra-cloud-nodeagent"
                ).strip()
                told = home.succeed(f"tr '\\0' '\\n' < /proc/{pid}/environ").splitlines()
                assert "VELSTRA_MODULE_RESERVED_NETWORKS=192.0.2.0/24" in told, told
                assert "VELSTRA_RESERVED_NETWORKS=198.51.100.0/24" in told, told
                home.succeed(
                    f"curl -fsS -X POST {auth} {ct} -d '{{\"id\": \"lan\","
                    f" \"spec\": {{}}}}' {api}/projects/home/networks"
                )
                refused = home.succeed(
                    f"curl -sS -X POST {auth} {ct} -d '{{\"id\": \"lan\", \"spec\":"
                    f" {{\"network\": \"projects/home/networks/lan\","
                    f" \"cidr\": \"192.0.2.0/25\", \"gateway\": \"192.0.2.1\","
                    f" \"dns\": [], \"reserved\": []}}}}' {api}/projects/home/subnets"
                )
                assert "gives to no guest" in refused, refused

            with subtest("a guest is placed on the only node there is"):
                slug = publish_zero_image(home, "home", auth, ct, api)
                home.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"g1\", \"spec\": {{\"vcpus\": 1,"
                    f" \"memoryMib\": 256, \"rootDiskGib\": 1,"
                    f" \"image\": \"projects/home/images/{slug}\"}}}}'"
                    f" {api}/projects/home/instances"
                )
                home.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/projects/home/instances/g1"
                    " | grep -q '\"node\":\"home-1\"'",
                    timeout=180,
                )

            def guest(name, policy=""):
                extra = f" \"placementPolicy\": {{{policy}}}," if policy else ""
                return (
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"{name}\", \"spec\": {{\"vcpus\": 1,"
                    f" \"memoryMib\": 256, \"rootDiskGib\": 1,{extra}"
                    f" \"image\": \"projects/home/images/{slug}\"}}}}'"
                    f" {api}/projects/home/instances"
                )

            with subtest("keeping a pair apart is a wish a one-node cell can still grant"):
                # This is the difference a home installation actually feels.
                # `Preferred` means "put it elsewhere if anywhere else will take
                # it, rather than not running at all" — and on one machine there
                # is nowhere else, so it runs beside its sibling. A cell of one
                # must not be a cell where half the placement vocabulary means
                # "never starts".
                home.succeed(guest("g2", "\"antiAffinityGroup\": \"web\","
                                         " \"spread\": \"Preferred\""))
                home.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/projects/home/instances/g2"
                    " | grep -q '\"node\":\"home-1\"'",
                    timeout=180,
                )

            with subtest("and demanding it is refused in words, not left pending"):
                # `Required` genuinely cannot be met here, and the important
                # thing is that somebody is told which rule stopped it — not a
                # guest that sits unplaced with nothing said.
                home.succeed(guest("g3", "\"antiAffinityGroup\": \"web\","
                                         " \"spread\": \"Required\""))
                said = home.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/projects/home/instances/g3:explainPlacement"
                    " | grep -o '\"[^\"]*\"' | head -40",
                    timeout=180,
                )
                # It names the node it could not use, so the answer is about
                # this cell rather than a generic "no valid host".
                assert "home-1" in said, said

            with subtest("the one node can still be taken out of service"):
                # Somebody has to be able to take their own machine down, and
                # the platform has to say what that costs rather than refuse or
                # pretend the guests moved somewhere.
                said = home.succeed(
                    f"curl -fsS {auth} {api}/nodes/home-1:explainMaintenance"
                )
                assert "home-1" in said, said
          '';
        };

        # A node that comes up has a data plane — or says why it does not.
        #
        # This is the check for the gap that existed until now: the fabric agent
        # shipped on the node image, sat on PATH, and no unit anywhere started
        # it. Every node installed from this module got tenant networks that
        # were records in a database and separated no traffic, and nothing
        # anywhere said so. Everything reported healthy.
        #
        # A stub agent rather than the real one. What is under test is the
        # wiring — does a unit exist, is it gated on the right two things, does
        # it get the controller and the node id, does it load before the node
        # agent starts asking for ports. Whether eBPF verifies on this kernel is
        # fabric's own question and it has its own VM tests for it; pulling that
        # in here would make this check slow, and make it fail for reasons that
        # are not about the wiring.
        #   nix build .#checks.x86_64-linux.fabric-agent -L
        fabric-agent = pkgs.testers.runNixOSTest {
          name = "velstra-fabric-agent";
          nodes.node =
            { pkgs, ... }:
            {
              imports = [ self.nixosModules.node ];
              velstra.cloud.node = {
                enable = true;
                package = velstra-cloud;
                # Records how it was called and then stays up, the way the real
                # agent does — a stub that exited would make "the unit is
                # active" untestable.
                fabricAgent = pkgs.writeShellScriptBin "velstra" ''
                  case "$*" in
                    'run --state-dir' | 'run --query-socket' | 'run --guest-prefix')
                      test -e /var/lib/velstra/velstra-fabric-agent-socket || echo "$2" >> /run/asked-without-the-file
                      if [ -e /run/fabric-0.6 ] && [ "$*" != 'run --query-socket' ]; then
                        echo "error: unexpected argument found" >&2
                      else
                        echo "error: one of the values isn't valid for an argument" >&2
                      fi
                      exit 2
                      ;;
                  esac
                  echo "$@" > /run/fabric-agent-argv.new
                  mv /run/fabric-agent-argv.new /run/fabric-agent-argv
                  exec sleep infinity
                '';
              };
              networking.hosts = {
                "10.9.0.1" = [ "fab-a" ];
                "10.9.0.2" = [ "fab-b" ];
              };
            };
          testScript = ''
            node.wait_for_unit("multi-user.target")
            node.succeed("mkdir -p /var/lib/velstra")

            seed = (
                "VELSTRA_NODE=node-1\nVELSTRA_CELL=cell-1\nVELSTRA_REGION=eu-central\n"
                "VELSTRA_API_URL=http://cell:8443\nVELSTRA_VMM=fake\n"
            )

            with subtest("a cell with no fabric skips it, and the journal says why"):
                node.succeed(f"printf '{seed}' > /var/lib/velstra/node.env")
                # `start` on a unit whose condition fails is success: systemd
                # records it as skipped. What must NOT happen is a failed unit —
                # a cell without an overlay is a real way to run.
                node.succeed("systemctl start velstra-fabric-agent.service")
                state = node.succeed(
                    "systemctl show -p ActiveState --value velstra-fabric-agent.service"
                ).strip()
                assert state != "failed", f"a fabric-less cell must not fail the unit, got {state}"
                node.fail("test -e /run/fabric-agent-argv")
                # And it is discoverable rather than silent: the condition says
                # what is missing and what to do about it.
                #
                # `journal`, not `log`: the test driver already has a global
                # `log` (its logger), and the name is not rejected, it is
                # shadowed — the type checker catches it here, a plain
                # assignment would not have.
                journal = node.succeed("journalctl -u velstra-fabric-agent --no-pager -o cat")
                assert "VELSTRA_FABRIC_CONTROL" in journal, journal
                assert "separate no traffic" in journal, journal

            with subtest("naming a fabric brings the data plane up"):
                node.succeed(
                    f"printf '{seed}VELSTRA_FABRIC=http://fab:50052\n"
                    "VELSTRA_FABRIC_CONTROL=http://fab:50051\n"
                    "VELSTRA_FABRIC_VTEP=10.0.0.7\nVELSTRA_FABRIC_UNDERLAY=eth1\n'"
                    " > /var/lib/velstra/node.env"
                )
                node.succeed("systemctl daemon-reload")
                node.succeed("systemctl restart velstra-fabric-agent.service")
                node.wait_for_unit("velstra-fabric-agent.service")

            with subtest("it watches the agent-facing service, under the cell's node id"):
                # The unit is active before the stub has written its first line.
                node.wait_for_file("/run/fabric-agent-argv", timeout=60)
                argv = node.succeed("cat /run/fabric-agent-argv").strip()
                # The config service, NOT the orchestrator on :50052. They are
                # different services on different ports with different amounts
                # of trust, and pointing this at the other one gets
                # `unimplemented` — a confusing way to learn that.
                assert "--controller http://fab:50051" in argv, argv
                assert "50052" not in argv, f"that is the orchestrator, not the config service: {argv}"
                # The cell's node id, not the hostname the agent would default
                # to: the orchestrator is told about this host under that id.
                assert "--node-id node-1" in argv, argv
                assert "--iface eth1" in argv, f"underlay must receive tunneled traffic: {argv}"
                # Beside the node's other state, which outlives a reboot.
                assert "--state-dir /var/lib/velstra/fabric-agent" in argv, argv

            with subtest("the node agent learns where to ask about a new port"):
                assert "--query-socket /run/velstra/query.sock --guest-prefix vt" in argv, argv
                said = node.succeed("cat /var/lib/velstra/velstra-fabric-agent-socket").strip()
                assert said == "/run/velstra/query.sock", said
                # The socket can change the firewall. Only root gets to it.
                assert node.succeed("stat -c '%a %U' /run/velstra").strip() == "700 root"
                # Both units have the same prefix and the same file.
                environment = [
                    sorted(
                        word
                        for word in node.succeed(
                            f"systemctl show -p Environment --value {unit}"
                        ).split()
                        if word.startswith(("VELSTRA_TAP_PREFIX=", "VELSTRA_FABRIC_AGENT_SOCKET_FILE="))
                    )
                    for unit in ("velstra-fabric-agent", "velstra-cloud-nodeagent")
                ]
                assert len(environment[0]) == 2 and environment[0] == environment[1], environment

            with subtest("the node agent can read that at any moment of a restart"):
                node.succeed("rm /run/asked-without-the-file /run/fabric-agent-argv")
                node.succeed("systemctl restart velstra-fabric-agent.service")
                node.wait_for_file("/run/fabric-agent-argv", timeout=60)
                node.fail("test -e /run/asked-without-the-file")

            with subtest("and after a reboot, before the agent has run"):
                node.succeed("cp /var/lib/velstra/node.env /var/lib/velstra/with-fabric.env")
                node.succeed(f"printf '{seed}' > /var/lib/velstra/node.env")
                node.shutdown()
                node.wait_for_unit("multi-user.target")
                node.fail("test -e /run/fabric-agent-argv")
                said = node.succeed("cat /var/lib/velstra/velstra-fabric-agent-socket").strip()
                assert said == "/run/velstra/query.sock", said
                node.succeed("mv /var/lib/velstra/with-fabric.env /var/lib/velstra/node.env")
                node.succeed("systemctl restart velstra-fabric-agent.service")
                node.wait_for_file("/run/fabric-agent-argv", timeout=60)

            with subtest("an agent of 0.6 is asked nothing"):
                node.succeed("touch /run/fabric-0.6; rm /run/fabric-agent-argv")
                node.succeed("systemctl restart velstra-fabric-agent.service")
                node.wait_for_file("/run/fabric-agent-argv", timeout=60)
                argv = node.succeed("cat /run/fabric-agent-argv").strip()
                assert "--query-socket" not in argv and "--guest-prefix" not in argv, argv
                node.fail("test -e /var/lib/velstra/velstra-fabric-agent-socket")
                node.succeed("rm /run/fabric-0.6")

            with subtest("the agent this flake ships answers the start script as the stub does"):
                # The script asks it for an option by leaving out the value.
                agent = "${fabricAgent}/bin/velstra run"
                for option in ("--state-dir", "--query-socket", "--guest-prefix"):
                    refused = node.fail(f"{agent} {option} 2>&1")
                    assert "unexpected argument" not in refused, refused
                refused = node.fail(f"{agent} --no-such-option 2>&1")
                assert "unexpected argument" in refused, refused

            with subtest("HTTPS fabric passes a separate data-plane identity"):
                node.succeed(
                    f"printf '{seed}VELSTRA_FABRIC=https://fab:50052\n"
                    "VELSTRA_FABRIC_CONTROL=https://fab:50051\n"
                    "VELSTRA_FABRIC_UNDERLAY=eth1\n"
                    "VELSTRA_FABRIC_AGENT_CA=/run/fabric-ca.pem\n"
                    "VELSTRA_FABRIC_AGENT_CERT=/run/fabric-node.pem\n"
                    "VELSTRA_FABRIC_AGENT_KEY=/run/fabric-node.key\n'"
                    " > /var/lib/velstra/node.env"
                )
                # Or the wait below finds what the start before has left.
                node.succeed("rm /run/fabric-agent-argv")
                node.succeed("systemctl restart velstra-fabric-agent.service")
                node.wait_for_unit("velstra-fabric-agent.service")
                # The unit is active before the stub has written its first line.
                node.wait_for_file("/run/fabric-agent-argv", timeout=60)
                argv = node.succeed("cat /run/fabric-agent-argv").strip()
                assert "--controller https://fab:50051" in argv, argv
                assert "--tls-ca /run/fabric-ca.pem" in argv, argv
                assert "--tls-cert /run/fabric-node.pem" in argv, argv
                assert "--tls-key /run/fabric-node.key" in argv, argv

            with subtest("the node agent is given the overlay too"):
                # The other half of the same seed. Without these the agent keeps
                # its default datapath — real taps, nothing programmed — and a
                # port carrying security groups is refused rather than quietly
                # given a wire that enforces none of them.
                #
                # The generated start script, not `systemctl cat`: NixOS turns a
                # `script` into its own store path, so the unit file names a
                # wrapper and says nothing about what it runs.
                start = node.succeed(
                    "systemctl show -p ExecStart --value velstra-cloud-nodeagent.service"
                )
                # systemd renders ExecStart as a record — `{ path=/nix/...;
                # argv[]=...; }` — so the word carries a `path=` prefix.
                word = [w for w in start.split() if "unit-script" in w][0]
                path = word.split("=", 1)[1].rstrip(";")
                body = node.succeed(f"cat {path}")
                assert "--datapath fabric" in body, body
                assert "fabric-vtep" in body, body
                assert "fabric-underlay" in body, body

            with subtest("no guest gets an address of any fabric controller"):
                # The node agent says in its log what it keeps free, before it asks the
                # cell anything, and here no cell answers. One of the three controllers
                # has a name that nobody knows.
                node.succeed(
                    f"printf '{seed}VELSTRA_FABRIC=http://fab-a:50052,http://fab-c:50052,http://fab-b:50052\n"
                    "VELSTRA_FABRIC_CONTROL=http://10.9.0.3:50051\n"
                    "VELSTRA_FABRIC_VTEP=10.0.0.7\nVELSTRA_FABRIC_UNDERLAY=eth1\n'"
                    " > /var/lib/velstra/node.env"
                )
                node.succeed("echo none > /var/lib/velstra/node-token")
                node.succeed("systemctl restart velstra-cloud-nodeagent.service")
                for address in ["10.9.0.1", "10.9.0.2", "10.9.0.3"]:
                    node.wait_until_succeeds(
                        "journalctl -u velstra-cloud-nodeagent --no-pager -o cat"
                        f" | grep 'kept free of guests' | grep -F '{address}'",
                        timeout=60,
                    )

            with subtest("the data plane is ordered before the ports are asked for"):
                # A port programmed against a data plane that is not loaded yet
                # is a guest with a wire and no rules for however long the gap
                # lasts. Ordering is the whole fix, so it is asserted.
                after = node.succeed(
                    "systemctl show -p After --value velstra-cloud-nodeagent.service"
                )
                assert "velstra-fabric-agent.service" in after, after
          '';
        };

        # Two tenants' segments on one node do not route into each other, and a
        # guest cannot ask DHCP for its neighbour's lease.
        #
        # Every segment on the local datapath is a connected route on one host
        # with forwarding on, and nothing in the firewall said otherwise: a
        # guest that set a route to another project's range was forwarded
        # there. This loads the node agent's own rulesets into a real kernel —
        # the files are compared byte for byte with what the agent writes, by
        # `segment_isolation::the_vm_check_loads_what_this_code_writes` — between
        # two real bridges, with network namespaces as guests, and asserts what
        # each can and cannot reach. No agent, no control plane and no nested
        # guests: the question is what the kernel does with these rules.
        #   nix build .#checks.x86_64-linux.local-isolation -L
        local-isolation =
          let
            fixtures = ./velstra-cloud-nodeagent/tests/fixtures;
            ip = "${pkgs.iproute2}/bin/ip";
            python = "${pkgs.python3}/bin/python3";
            # The node as `localnet` builds it: one bridge per segment, the
            # gateway on it, each guest's tap enslaved — here a veth whose far
            # end is a namespace. p1's `front` carries `a` and `a2`; p2's
            # `back` carries `b`, which also holds a routed public address the
            # node routes in.
            setup = pkgs.writeShellScript "local-isolation-setup" ''
              set -eux
              echo 1 > /proc/sys/net/ipv4/ip_forward
              bridge() {
                ${ip} link add "$1" type bridge stp_state 0
                ${ip} link set "$1" up
                ${ip} addr add "$2" dev "$1"
              }
              guest() {
                ${ip} netns add "$1"
                ${ip} link add "$2" type veth peer name eth0 netns "$1"
                ${ip} link set "$2" master "$3" up
                ${ip} -n "$1" link set lo up
                ${ip} -n "$1" link set eth0 address "$6"
                ${ip} -n "$1" link set eth0 up
                ${ip} -n "$1" addr add "$4" dev eth0
                ${ip} -n "$1" route add default via "$5"
              }
              bridge vbrfront5ddb 10.1.0.1/24
              bridge vbrback8a3f 10.2.0.1/24
              guest a vtporta vbrfront5ddb 10.1.0.10/24 10.1.0.1 52:54:00:00:00:0a
              guest a2 vtporta2 vbrfront5ddb 10.1.0.11/24 10.1.0.1 52:54:00:00:00:a2
              guest b vtportb vbrback8a3f 10.2.0.10/24 10.2.0.1 52:54:00:00:00:0b
              ${ip} -n b addr add 203.0.113.10/32 dev eth0
              ${ip} route replace 203.0.113.10/32 dev vbrback8a3f
            '';
            # Records who the first datagram came from, then exits.
            listen = pkgs.writeText "listen.py" ''
              import socket
              import sys

              port, out = int(sys.argv[1]), sys.argv[2]
              s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
              s.bind(("0.0.0.0", port))
              _, peer = s.recvfrom(64)
              with open(out, "w") as f:
                  f.write(peer[0])
            '';
            send = pkgs.writeText "send.py" ''
              import socket
              import sys

              s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
              s.sendto(b"x", (sys.argv[1], int(sys.argv[2])))
            '';
            # The node's side of DHCP, as far as this check needs it: the
            # `chaddr` of every request that reaches port 67, one per line.
            dhcpListen = pkgs.writeText "dhcp-listen.py" ''
              import socket
              import sys

              s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
              s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
              s.bind(("0.0.0.0", 67))
              while True:
                  data, _ = s.recvfrom(1500)
                  with open(sys.argv[1], "a") as f:
                      f.write(data[28:34].hex() + "\n")
            '';
            # A DHCPREQUEST naming `chaddr` (argv 2), sent to the gateway the
            # way a renewal is — from the guest's own address, which the
            # anti-spoofing table accepts on the address alone.
            dhcpSend = pkgs.writeText "dhcp-send.py" ''
              import socket
              import sys

              chaddr = bytes.fromhex(sys.argv[2].replace(":", ""))
              bootp = (
                  bytes([1, 1, 6, 0])
                  + bytes([0x12, 0x34, 0x56, 0x78])
                  + bytes(20)
                  + chaddr
                  + bytes(10)
                  + bytes(192)
                  + bytes([0x63, 0x82, 0x53, 0x63, 53, 1, 3, 255])
              )
              s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
              s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
              s.bind(("0.0.0.0", 68))
              s.sendto(bootp, (sys.argv[1], 67))
            '';
          in
          pkgs.testers.runNixOSTest {
            name = "velstra-local-isolation";
            nodes.machine =
              { pkgs, ... }:
              {
                # Nothing of the machine's own between the guests and the
                # rules under test.
                networking.firewall.enable = false;
                environment.systemPackages = [
                  pkgs.nftables
                  pkgs.iproute2
                  pkgs.iputils
                  pkgs.python3
                ];
              };
            testScript = ''
              machine.wait_for_unit("multi-user.target")
              machine.succeed("${setup}")
              # A slow machine may take a while to answer, or lose the first
              # question. What must not get through is given longer than that needs.
              def answers(ping):
                  machine.wait_until_succeeds(ping, timeout=60)
              drops = "grep -E 'counter packets [1-9][0-9]* bytes [0-9]+ drop'"

              with subtest("without the separation, one tenant reaches the other: the bug"):
                  # The anti-spoofing and NAT tables, which is all a node had
                  # in front of the forward hook while no port carried a rule.
                  machine.succeed("nft -f ${fixtures}/local-isolation-antispoof.nft")
                  machine.succeed("nft -f ${fixtures}/local-isolation-nat.nft")
                  answers("ip netns exec a ping -c 1 -W 2 10.2.0.10")

              with subtest("the agent's firewall loads"):
                  machine.succeed("nft -f ${fixtures}/local-isolation-filter.nft")

              with subtest("a guest cannot reach another segment's private address"):
                  # `b` admits ICMP from anywhere, so this drop is the
                  # separation's and not `b`'s own rules'.
                  machine.fail("ip netns exec a ping -c 2 -W 5 10.2.0.10")
                  machine.fail("ip netns exec b ping -c 2 -W 5 10.1.0.10")
                  machine.succeed(
                      f"nft list chain inet velstra-filter cross-segment | {drops}"
                  )

              with subtest("its own segment and its own gateway are untouched"):
                  answers("ip netns exec a ping -c 1 -W 2 10.1.0.11")
                  answers("ip netns exec a ping -c 1 -W 2 10.1.0.1")

              with subtest("a routed public address on another segment answers"):
                  answers("ip netns exec a ping -c 1 -W 2 203.0.113.10")

              with subtest("holding a public address opens no way into another segment"):
                  machine.fail("ip netns exec b ping -c 2 -W 5 -I 203.0.113.10 10.1.0.10")

              with subtest("the hairpin arrives untranslated, and b's own rules judge it"):
                  for port in ("5353", "6000"):
                      machine.succeed(
                          f"systemd-run --unit=heard-{port} ${ip} netns exec b"
                          f" ${python} ${listen} {port} /tmp/heard-{port}"
                      )
                      machine.wait_until_succeeds(
                          f"ip netns exec b ss -uln | grep -q ':{port} '", timeout=30
                      )
                  # Allowed by b's ingress rules: arrives, from a's own address
                  # rather than from b's gateway.
                  machine.wait_until_succeeds(
                      "ip netns exec a ${python} ${send} 203.0.113.10 5353"
                      " && test -s /tmp/heard-5353",
                      timeout=30,
                  )
                  heard = machine.succeed("cat /tmp/heard-5353").strip()
                  assert heard == "10.1.0.10", f"b heard {heard}: the hairpin was translated"
                  # Not allowed by b's ingress rules: the exception for the
                  # public address does not step around them.
                  for _ in range(5):
                      machine.succeed("ip netns exec a ${python} ${send} 203.0.113.10 6000")
                  machine.sleep(2)
                  machine.fail("test -e /tmp/heard-6000")
                  machine.succeed(f"nft list chain inet velstra-filter vtportb-in | {drops}")

              with subtest("a DHCP request may name only its own port's MAC"):
                  machine.succeed(
                      "systemd-run --unit=dhcp-heard ${python} ${dhcpListen} /tmp/dhcp-heard"
                  )
                  machine.wait_until_succeeds("ss -uln | grep -q ':67 '", timeout=30)
                  # Its own: heard.
                  machine.wait_until_succeeds(
                      "ip netns exec a ${python} ${dhcpSend} 10.1.0.1 52:54:00:00:00:0a"
                      " && grep -qx 52540000000a /tmp/dhcp-heard",
                      timeout=30,
                  )
                  # Its neighbour's, from its own tap and its own source MAC
                  # and address: never heard, and counted as a claim.
                  for _ in range(5):
                      machine.succeed(
                          "ip netns exec a ${python} ${dhcpSend} 10.1.0.1 52:54:00:00:00:a2"
                      )
                  machine.sleep(2)
                  machine.fail("grep -qx 5254000000a2 /tmp/dhcp-heard")
                  machine.succeed(
                      "nft list chain bridge velstra-antispoof claim-vtporta"
                      " | grep -E 'udp dport 67 .*counter packets [1-9][0-9]* bytes [0-9]+ drop'"
                  )
                  # The neighbour asking for itself is heard.
                  machine.wait_until_succeeds(
                      "ip netns exec a2 ${python} ${dhcpSend} 10.1.0.1 52:54:00:00:00:a2"
                      " && grep -qx 5254000000a2 /tmp/dhcp-heard",
                      timeout=30,
                  )

              with subtest("with br_netfilter loaded, as on a machine that also runs Docker"):
                  # Switched frames now reach the forward hook too, with the
                  # bridge as both ends; the separation must let them be.
                  machine.succeed("modprobe br_netfilter")
                  machine.succeed("sysctl -w net.bridge.bridge-nf-call-iptables=1")
                  answers("ip netns exec a ping -c 1 -W 2 10.1.0.11")
                  machine.fail("ip netns exec a ping -c 2 -W 5 10.2.0.10")
            '';
          };

        # The installer ISO's first-boot wizard, driven prompt by prompt the
        # way an operator answers it, onto a blank disk — then the seed it
        # wrote is read back. The control plane is deliberately unreachable
        # during the install: the wizard records, the first boot registers.
        #   nix build .#checks.x86_64-linux.wizard -L
        wizard = pkgs.testers.runNixOSTest {
          name = "velstra-node-wizard";
          nodes.machine = {
            imports = [
              sentinel.nixosModules.applianceIso
              nodeIsoConfig
            ];
            virtualisation = {
              memorySize = 2048;
              mountHostNixStore = true;
              # vdb — the install target. Comfortably larger than the layout
              # the installer clones onto it (ESP + verity store + data);
              # sized at 8000 it was refused, correctly and by name, for being
              # 7.8 GiB against a layout needing 8.9. Raised again to 16000
              # when the store slot grew to hold all three roles: 12000 is
              # 11.7 GiB against a layout needing 12.9, and the installer said
              # so rather than starting and running out.
              #
              # The layout is 2×(storeSize + veritySize) plus the data
              # partition, so this number follows `nodeIdentity` — and so does
              # the smallest disk a real node can be installed on.
              # vdc — a spare disk, so the first-machine door has something to
              # give Ceph. Small: it is named, never written.
              emptyDiskImages = [
                16000
                4000
              ];
            };
            environment.systemPackages = [ pkgs.expect ];
          };
          testScript = ''
            import re

            token = "ab" * 32

            machine.wait_for_unit("multi-user.target")

            # The wizard's own candidate listing decides the pick — a
            # hardcoded disk number slides out of step on a machine with a
            # different disk set.
            listing = machine.succeed("velstra-cloud-node install </dev/null 2>&1 || true")
            m = re.search(r"\[(\d+)\] /dev/vdb ", listing)
            assert m, "the candidate listing does not offer /dev/vdb:\n" + listing
            pick = m.group(1)

            # Run it detached from the assertion so a failure can show the
            # transcript. `machine.succeed` would raise with nothing but an
            # exit code, and "the installer exited 1" is not a diagnosis of an
            # installer that had just printed the reason.
            status, _ = machine.execute(
                f"API_URL=http://cell.example:8443 TOKEN={token} PICK={pick}"
                # Door 4 now: door 3 became "ask the cell to let it in", which
                # needs a control plane on the wire that this check does not
                # have. The custom door — every question still asked — moved
                # along by one.
                f" ROLES=hypervisor DOOR=4"
                f" expect ${./nix/node-wizard.exp} >/tmp/transcript 2>&1"
            )
            if status != 0:
                print(machine.succeed("cat -v /tmp/transcript"))
                raise Exception(f"the wizard did not finish: exit {status}")

            with subtest("the token never appears in the transcript"):
                machine.fail(f"grep -q {token} /tmp/transcript")

            with subtest("the wizard's seed is on the data partition, ready for first boot"):
                machine.succeed("mkdir -p /mnt && mount /dev/vdb6 /mnt")
                env = machine.succeed("cat /mnt/node.env")
                for line in [
                    "VELSTRA_NODE=node-1",
                    "VELSTRA_CELL=cell-1",
                    "VELSTRA_REGION=eu-central",
                    "VELSTRA_API_URL=http://cell.example:8443",
                    "VELSTRA_VMM=qemu",
                    "VELSTRA_HOSTNAME=node-t1",
                    # The key the installer's own seed writer never wrote. An
                    # absent VELSTRA_ROLES reads as `[hypervisor]`, which is
                    # correct for a seed written before roles existed and
                    # silently wrong for one written by an installer that was
                    # simply never told — so a flashed machine could only ever
                    # be a hypervisor, whatever it was installed to be.
                    "VELSTRA_ROLES=hypervisor",
                ]:
                    assert line in env, f"node.env is missing {line}:\n{env}"
                # And nothing this machine is not: a pool key here would start a
                # pool agent against a pool called nothing.
                assert "VELSTRA_POOL" not in env, env
                assert "VELSTRA_LISTEN" not in env, env
                mode = machine.succeed("stat -c %a /mnt/node-token").strip()
                assert mode == "600", f"the token file is {mode}, not 600"
                machine.succeed(f"grep -qx {token} /mnt/node-token")
                # DHCP was chosen: no static units, so nothing to drift from
                # the image's networkd default.
                machine.fail("test -d /mnt/network")

            with subtest("the clone is a real sealed system, not just a seed"):
                # ESP + both slot-A partitions came over; slot B stayed empty.
                parts = machine.succeed("lsblk -rno NAME /dev/vdb")
                assert "vdb6" in parts, parts
                machine.succeed("sgdisk -p /dev/vdb | grep -q esp")

            # The door an operator actually takes. The token is built here the
            # way the API builds it — the wire format is the contract, and a
            # check that needed a running API to mint one would prove less
            # about the installer and more about the network. It carries a
            # certificate so the seed can name it; nothing verifies it here,
            # because nothing is reached during an install.
            with subtest("joining with a token asks for nothing but the token"):
                machine.succeed("umount /mnt")
                import base64, json
                pem = "-----BEGIN CERTIFICATE-----\nMIIBfake\n-----END CERTIFICATE-----\n"
                join_token = "ab" * 32
                blob = json.dumps({
                    "v": 1, "region": "eu-central", "cell": "cell-1", "node": "node-2",
                    "urls": ["https://10.0.0.8:8443", "https://cell.example:8443"],
                    "ca": pem, "token": join_token,
                }).encode()
                joined = "velstra1." + base64.urlsafe_b64encode(blob).decode().rstrip("=")
                status, _ = machine.execute(
                    f"PICK={pick} DOOR=2 JOIN={joined} ROLES= API_URL= TOKEN="
                    f" expect ${./nix/node-wizard.exp} >/tmp/transcript2 2>&1"
                )
                if status != 0:
                    print(machine.succeed("cat -v /tmp/transcript2"))
                    raise Exception(f"the join install did not finish: exit {status}")
                machine.fail(f"grep -q {join_token} /tmp/transcript2")
                machine.succeed("mount /dev/vdb6 /mnt")
                env = machine.succeed("cat /mnt/node.env")
                for line in [
                    "VELSTRA_ROLES=hypervisor",
                    "VELSTRA_NODE=node-2",
                    "VELSTRA_CELL=cell-1",
                    "VELSTRA_REGION=eu-central",
                    "VELSTRA_API_URL=https://10.0.0.8:8443",
                    "VELSTRA_API_CA=/var/lib/velstra/api-ca.pem",
                    "VELSTRA_VMM=qemu",
                    "VELSTRA_HOSTNAME=node-t1",
                ]:
                    assert line in env, f"node.env is missing {line}:\n{env}"
                assert machine.succeed("cat /mnt/api-ca.pem") == pem, "the certificate was not seeded as given"
                assert machine.succeed("stat -c %a /mnt/node-token").strip() == "600"
                machine.succeed(f"grep -qx {join_token} /mnt/node-token")

            # The door the first machine of a cell takes — the one that used to
            # need a separately-managed Debian box. It asks for an administrator
            # and where the API listens, and everything else it can decide it decides.
            with subtest("the first machine seeds a whole cell, with its volumes in a directory"):
                machine.succeed("umount /mnt")
                password = "correcthorsebattery"
                status, _ = machine.execute(
                    f"PICK={pick} DOOR=1 ADMIN_PASSWORD={password}"
                    f" JOIN= ROLES= API_URL= TOKEN="
                    f" expect ${./nix/node-wizard.exp} >/tmp/transcript3 2>&1"
                )
                if status != 0:
                    print(machine.succeed("cat -v /tmp/transcript3"))
                    raise Exception(f"the first-machine install did not finish: exit {status}")
                machine.fail(f"grep -q {password} /tmp/transcript3")
                machine.succeed("mount /dev/vdb6 /mnt")
                env = machine.succeed("cat /mnt/node.env")
                for line in [
                    "VELSTRA_ROLES=control-plane,hypervisor,pool",
                    "VELSTRA_NODE=node-t1",
                    "VELSTRA_BOOTSTRAP_ADMIN=admin",
                    "VELSTRA_LISTEN=0.0.0.0:8443",
                    "VELSTRA_POOL=local",
                    "VELSTRA_POOL_BACKEND=directory",
                    "VELSTRA_VMM=qemu",
                ]:
                    assert line in env, f"node.env is missing {line}:\n{env}"
                # A Ceph cluster is deployed on Debian nodes only.
                assert "CEPH" not in env, env
                # No credential nothing has issued: the objects are made at
                # first boot, and their tokens with them.
                machine.fail("test -e /mnt/node-token")
                assert machine.succeed("stat -c %a /mnt/bootstrap-password").strip() == "600"
                machine.succeed(f"grep -qx {password} /mnt/bootstrap-password")
                assert password not in env, "the password is in the world-readable seed"
          '';
        };

        # A guest actually starts: the operator path (API → scheduler → agent)
        # ends in a real QEMU/KVM guest printing a kernel banner on its serial
        # console. Needs nested KVM — the agent's QEMU backend is accel=kvm by
        # design, so if /dev/kvm is missing inside the VM this fails loudly
        # rather than proving something weaker.
        #   nix build .#checks.x86_64-linux.guest -L
        guest = pkgs.testers.runNixOSTest {
          name = "velstra-cloud-guest";
          nodes.cell = {
            imports = [
              controlPlaneNode
              self.nixosModules.node
              ./nix/starts-guests.nix
            ];
            velstra.cloud.node = {
              enable = true;
              package = velstra-cloud;
              imageServers = [ testImageServer ];
            };
            # So an assertion can name a field instead of grepping for a word
            # that appears in three of them.
            environment.systemPackages = [ pkgs.jq ];
            virtualisation = {
              memorySize = 4096;
              cores = 2;
              diskSize = diskWithImages;
            };
          };
          testScript = ''
            import json

            ${publishZeroImage}

            kernel = "${pkgs.linuxPackages.kernel}/bzImage"

            cell.wait_for_unit("velstra-cloud-api.service")
            cell.wait_for_unit("velstra-cloud-controller.service")

            with subtest("nested KVM is available (the agent's QEMU is accel=kvm)"):
                cell.succeed("test -c /dev/kvm")

            auth = "-H 'Authorization: Bearer opstoken'"
            ct = "-H 'Content-Type: application/json'"
            api = "http://127.0.0.1:8443/api/v1"
            cell.wait_until_succeeds(f"curl -fsS {auth} {api}/nodes")

            with subtest("node registered over its token, QEMU backend"):
                created = json.loads(cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"node-1\", \"spec\": {{\"schedulable\": true}}}}'"
                    f" {api}/nodes"
                ))
                token = created["nodeToken"]
                cell.succeed("mkdir -p /var/lib/velstra")
                cell.succeed(f"echo {token} > /var/lib/velstra/node-token")
                cell.succeed("chmod 600 /var/lib/velstra/node-token")
                # Seeded for QEMU with a direct kernel boot: the check's guest
                # payload is a bare kernel whose banner on the serial console
                # is the proof of life — no distribution image to fetch.
                cell.succeed(
                    "mkdir -p /run/systemd/system/velstra-cloud-nodeagent.service.d && "
                    "printf '[Service]\nExecStart=\nExecStart=${velstra-cloud}/bin/velstra-cloud-nodeagent "
                    "--node node-1 --cell cell-1 --region eu-central "
                    "--api http://127.0.0.1:8443 --api-token-file /var/lib/velstra/node-token "
                    "--vmm qemu --vmm-binary ${pkgs.qemu_kvm}/bin/qemu-system-x86_64 "
                    "--state-dir /var/lib/velstra "
                    f"--boot-kernel {kernel} --boot-cmdline console=ttyS0\n'"
                    " > /run/systemd/system/velstra-cloud-nodeagent.service.d/boot.conf"
                )
                cell.succeed(
                    "printf 'VELSTRA_NODE=node-1\nVELSTRA_CELL=cell-1\n"
                    "VELSTRA_REGION=eu-central\nVELSTRA_API_URL=http://127.0.0.1:8443\n"
                    "VELSTRA_VMM=qemu\nVELSTRA_HOSTNAME=cell\n'"
                    " > /var/lib/velstra/node.env"
                )
                cell.succeed("systemctl daemon-reload")
                cell.succeed("systemctl start velstra-cloud-nodeagent")
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/nodes/node-1 | grep -q vcpus",
                    timeout=120,
                )

            with subtest("project, image and instance via the API"):
                # Pre-placed under its published slug: content-addressed means
                # "already here" is a complete answer, so the agent skips the
                # fetch (hostfs::fetch_image's first check).
                #
                # The digest is the one 8 MiB of zeroes really has. It used to be
                # thirty-two `ab`s, which was fine until the agent started
                # checking — and then this check spent five minutes waiting for a
                # guest the platform was correctly refusing to start, saying so
                # on the object where nothing was looking.
                cell.succeed("dd if=/dev/zero of=/root/guest.raw bs=1M count=8")
                cell.succeed(
                    "mkdir -p /var/lib/velstra/images && "
                    "cp /root/guest.raw"
                    " '/var/lib/velstra/images/projects~p1~images~sha256-2daeb1f36095b44b318410b3f4e8b5d989dcc7bb023d1426c492dab0a3053e74'"
                )
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d @${pkgs.writeText "project.json" (builtins.toJSON {
                      id = "p1";
                      # An empty quota is the api tests' own idiom for "not the
                      # thing under test" (delete_guards.rs) — spec fields all
                      # default.
                      spec.quota = { };
                    })}"
                    f" {api}/projects"
                )
                publish_zero_image(cell, "p1", auth, ct, api)
                # With a port, as nearly every guest has one. It is what a guest is
                # told its address by, and that needs a tool of its own.
                for kind, document in (
                    ("networks", {"id": "n1", "spec": {}}),
                    ("subnets", {"id": "s1", "spec": {
                        "network": "projects/p1/networks/n1",
                        "cidr": "10.44.0.0/24",
                        "gateway": "10.44.0.1",
                    }}),
                    ("ports", {"id": "g1", "spec": {
                        "network": "projects/p1/networks/n1",
                        "subnet": "projects/p1/subnets/s1",
                    }}),
                ):
                    cell.succeed(
                        f"curl -fsS -X POST {auth} {ct}"
                        f" -d '{json.dumps(document)}' {api}/projects/p1/{kind}"
                    )
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d @${pkgs.writeText "instance.json" (builtins.toJSON {
                      id = "g1";
                      spec = {
                        vcpus = 1;
                        memoryMib = 512;
                        image = "projects/p1/images/sha256-2daeb1f36095b44b318410b3f4e8b5d989dcc7bb023d1426c492dab0a3053e74";
                        rootDiskGib = 1;
                        desiredState = "Running";
                        ports = [ "projects/p1/ports/g1" ];
                      };
                    })}"
                    f" {api}/projects/p1/instances"
                )

            with subtest("the guest runs, and really booted a kernel"):
                # `.status.state`, not a grep for the word: `desiredState` is
                # also "Running", so a substring match passes the moment the
                # object exists and this test would only ever fail later, on
                # the console, with the useful evidence already gone.
                try:
                    cell.wait_until_succeeds(
                        f"curl -fsS {auth} {api}/projects/p1/instances/g1"
                        " | jq -e '.status.state == \"Running\"'",
                        timeout=300,
                    )
                except Exception:
                    print(cell.succeed(f"curl -fsS {auth} {api}/projects/p1/instances/g1"))
                    print(cell.succeed("journalctl -u velstra-cloud-nodeagent --no-pager | tail -60"))
                    raise
                console = "/var/lib/velstra/instances/projects~p1~instances~g1/console.log"
                cell.wait_until_succeeds(
                    f"grep -q 'Linux version' {console}",
                    timeout=300,
                )
          '';
        };
        # The same with Cloud Hypervisor, and with the unit as the module ships it:
        # nothing is replaced, so the guest boots its own disk with the firmware
        # the module brings.
        #
        # The other two machines are for the ports a guest arrives at.
        #   nix build .#checks.x86_64-linux.guest-cloud-hypervisor -L
        guest-cloud-hypervisor = import ./nix/guest-cloud-hypervisor-check.nix {
          inherit
            pkgs
            velstra-cloud
            controlPlaneNode
            publishZeroImage
            testImageServer
            diskWithImages
            ;
          nodeModule = self.nixosModules.node;
        };
        # A machine taken out of service on purpose, end to end: the API accepts
        # a window, the scheduler stops placing on the node while it is open,
        # and — the claim the whole design rests on — service comes back when
        # the window *expires*, with nobody having flipped anything back.
        #
        # Nothing here is faked but the hypervisor: a real API, a real
        # controller and a real node agent, on a real clock. The guest is left
        # `Stopped`, so this needs no nested KVM and no image bytes — what is
        # under test is placement, not boot.
        #   nix build .#checks.x86_64-linux.maintenance -L
        # A guest moved from one machine to another, live, with nothing faked
        # but the bytes it boots. Two real node agents, a real QEMU on each, a
        # real transfer over the wire between them.
        #
        # This is the feature with the most machinery behind it — two finalizers,
        # a receiver, an assignment that must not move until the source has let
        # go — and the highest price for being wrong: a guest running twice, or
        # not at all. Everything about it was written against fakes. The disk
        # path looked just as finished and had seven defects the first time
        # somebody actually walked it.
        #
        #   nix build .#checks.x86_64-linux.migration -L
        # There is no two-machine check here, and that is a decision rather than
        # an omission.
        #
        # One was written: two nodes, a guest, and an attempt to move it. It
        # found the thing worth finding — a migration transfers memory and not
        # disks, so a guest whose root disk is private to its machine cannot
        # arrive anywhere, and a maintenance window would have created one doomed
        # migration per guest. That rule now lives in `may_migrate`
        # (`RootDiskIsNotShared`), with its own tests in the model, in the API,
        # and in the evacuation controller — which is where a rule belongs.
        #
        # What the VM check added beyond those was a guest that would not boot
        # for reasons belonging to the harness rather than to the platform: two
        # agents for one node, a token on a filesystem two machines shared, a
        # scheduler that placed nothing. Each was a day's worth of a different
        # question. A check that costs that much to keep green, and that proves
        # something three cheaper checks already prove, is a check that will be
        # skipped the first time it goes red for real.
        #
        # What is genuinely not covered: a *live* two-machine cell, which needs
        # hardware rather than a test driver — and the disk-copying that would
        # make moving a guest possible at all, which is named in
        # `docs/rest-contract.md` under "Not yet built".

        maintenance = pkgs.testers.runNixOSTest {
          name = "velstra-cloud-maintenance";
          nodes.cell = {
            imports = [
              controlPlaneNode
              self.nixosModules.node
            ];
            velstra.cloud.node = {
              enable = true;
              package = velstra-cloud;
              imageServers = [ testImageServer ];
            };
            # A window closing is not a write, so nothing announces it: the
            # scheduler notices on its next pass. Five seconds rather than the
            # default three hundred — what is being shown is that one pass is
            # all it takes, not what the default happens to be.
            velstra.cloud.controlPlane.resyncSeconds = 5;
            virtualisation = {
              memorySize = 2048;
              cores = 2;
              diskSize = diskWithImages;
            };
          };
          testScript = ''
            import json
            import time

            ${publishZeroImage}

            cell.wait_for_unit("velstra-cloud-api.service")
            cell.wait_for_unit("velstra-cloud-controller.service")

            auth = "-H 'Authorization: Bearer opstoken'"
            ct = "-H 'Content-Type: application/json'"
            api = "http://127.0.0.1:8443/api/v1"
            cell.wait_until_succeeds(f"curl -fsS {auth} {api}/nodes")

            with subtest("a node registers and reports itself"):
                created = json.loads(cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"node-1\", \"spec\": {{\"schedulable\": true}}}}'"
                    f" {api}/nodes"
                ))
                token = created["nodeToken"]
                cell.succeed("mkdir -p /var/lib/velstra")
                cell.succeed(f"echo {token} > /var/lib/velstra/node-token")
                cell.succeed("chmod 600 /var/lib/velstra/node-token")
                cell.succeed(
                    "printf 'VELSTRA_NODE=node-1\nVELSTRA_CELL=cell-1\n"
                    "VELSTRA_REGION=eu-central\nVELSTRA_API_URL=http://127.0.0.1:8443\n"
                    "VELSTRA_VMM=fake\nVELSTRA_HOSTNAME=cell\n'"
                    " > /var/lib/velstra/node.env"
                )
                cell.succeed("systemctl start velstra-cloud-nodeagent")
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/nodes/node-1 | grep -q vcpus",
                    timeout=120,
                )

            with subtest("a project and an image to point a guest at"):
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct} -d '{{\"id\": \"p1\","
                    f" \"spec\": {{\"quota\": {{}}}}}}' {api}/projects"
                )
                slug = publish_zero_image(cell, "p1", auth, ct, api)

            with subtest("the node is declared out of service for a minute"):
                # The *cell's* clock, not the test driver's. They are two
                # machines, and a window is arithmetic on the clock of whoever
                # is reading it — taking the host's would make the window open
                # or expire at a time the API does not agree with.
                now = int(cell.succeed("date +%s%3N").strip())
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"dimm-swap\", \"spec\": {{"
                    f"\"node\": \"node-1\", \"startsAt\": {now},"
                    f" \"minutes\": 1, \"drain\": false,"
                    f" \"note\": \"swapping the failed DIMM in slot 3\"}}}}'"
                    f" {api}/maintenance-windows"
                )
                said = json.loads(cell.succeed(
                    f"curl -fsS {auth} {api}/nodes/node-1:explainMaintenance"
                ))
                assert said["open"] is not None, said
                assert said["open"]["note"].startswith("swapping"), said
                # Nothing is being asked to leave: that is what `drain: false`
                # means, and a fleet moving here would be the bug.
                assert said["draining"] is False, said

            with subtest("nothing new is placed there, in the operator's own words"):
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"g1\", \"spec\": {{"
                    f"\"vcpus\": 1, \"memoryMib\": 512,"
                    f" \"image\": \"projects/p1/images/{slug}\","
                    f" \"rootDiskGib\": 1, \"desiredState\": \"Stopped\","
                    f" \"ports\": []}}}}'"
                    f" {api}/projects/p1/instances"
                )

                def rejection():
                    answer = json.loads(cell.succeed(
                        f"curl -fsS {auth}"
                        f" {api}/projects/p1/instances/g1:explainPlacement"
                    ))
                    if answer["placed"] is not None:
                        return None
                    for r in answer["rejected"]:
                        if r["node"] == "node-1":
                            return r
                    return None

                deadline = time.time() + 60
                seen = None
                while time.time() < deadline:
                    seen = rejection()
                    if seen:
                        break
                    time.sleep(2)
                assert seen is not None, "a guest was placed on a node that is out of service"
                assert seen["why"] == "InMaintenance", seen
                # Relative, and carrying what the operator typed: "no valid
                # host" is not a sentence anybody can act on.
                assert "another" in seen["detail"], seen
                assert "DIMM" in seen["detail"], seen

                # And the operator's own two switches were never touched. That
                # is the whole design: a window is a declaration, and nothing
                # writes `schedulable` or `evacuate` on their behalf.
                node = json.loads(cell.succeed(f"curl -fsS {auth} {api}/nodes/node-1"))
                assert node["spec"]["schedulable"] is True, node
                assert node["spec"]["evacuate"] is False, node

            with subtest("the window ends and the machine takes work again"):
                # Nothing is flipped back and nothing is deleted: the window is
                # still there, it has simply stopped being open.
                #
                # Read as JSON rather than grepped. `grep node-1` over the whole
                # object passes the moment the guest is *refused*, because the
                # rejection chain on its condition names every node it was
                # refused by — so the loose version reported a placement that
                # had not happened, and the assertions below then ran while the
                # window was still open.
                def placed():
                    guest = json.loads(cell.succeed(
                        f"curl -fsS {auth} {api}/projects/p1/instances/g1"
                    ))
                    return guest["spec"]["node"]

                deadline = time.time() + 240
                where = None
                while time.time() < deadline:
                    where = placed()
                    if where:
                        break
                    time.sleep(3)
                assert where == "node-1", (
                    f"the guest was not placed once the window closed: {where!r}"
                )
                still = json.loads(cell.succeed(
                    f"curl -fsS {auth} {api}/maintenance-windows/dimm-swap"
                ))
                assert still["spec"]["node"] == "node-1", still
                after = json.loads(cell.succeed(
                    f"curl -fsS {auth} {api}/nodes/node-1:explainMaintenance"
                ))
                assert after["open"] is None, after
                node = json.loads(cell.succeed(f"curl -fsS {auth} {api}/nodes/node-1"))
                assert node["spec"]["schedulable"] is True, node
          '';
        };
        # Storage, end to end, on a real filesystem: a volume asked for through
        # the API is provisioned by a pool agent as a qcow2 file, a backup of it
        # lands on a target as real bytes, and a second volume is restored from
        # that copy.
        #
        # Until the pool module existed there was no process in any deployment
        # that would put a byte on a disk — the agent was a binary nothing
        # started. This is what makes that a property rather than a claim.
        #   nix build .#checks.x86_64-linux.storage -L
        storage = pkgs.testers.runNixOSTest {
          name = "velstra-cloud-storage";
          nodes.cell = {
            imports = [
              controlPlaneNode
              self.nixosModules.pool
            ];
            velstra.cloud.pool = {
              enable = true;
              package = velstra-cloud;
              id = "nvme";
              # The cell's own etcd, which the control plane brings up here.
              # `memory` would give this agent a store of its very own — it
              # would come up, report a pool nobody can see, and provision
              # nothing, which is a shape worth *not* writing a test around.
              store = "127.0.0.1:2379";
              resyncSeconds = 2;
            };
            virtualisation = {
              memorySize = 2048;
              # Backups require 8 GiB of free target headroom in addition
              # to the operating system and volume files.
              diskSize = 16384;
            };
          };
          testScript = ''
            import json

            cell.wait_for_unit("velstra-cloud-api.service")
            cell.wait_for_unit("velstra-cloud-poolagent.service")

            auth = "-H 'Authorization: Bearer opstoken'"
            ct = "-H 'Content-Type: application/json'"
            api = "http://127.0.0.1:8443/api/v1"
            cell.wait_until_succeeds(f"curl -fsS {auth} {api}/pools")

            with subtest("the pool registers itself and reports what it has"):
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"nvme\", \"spec\": {{\"accepting\": true}}}}'"
                    f" {api}/pools"
                )
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/pools/nvme | grep -q capacityGib",
                    timeout=120,
                )

            with subtest("a volume asked for becomes a file on the disk"):
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct} -d '{{\"id\": \"p1\","
                    f" \"spec\": {{\"quota\": {{}}}}}}' {api}/projects"
                )
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"v1\", \"spec\": {{\"sizeGib\": 1,"
                    f" \"pool\": \"nvme\"}}}}'"
                    f" {api}/projects/p1/volumes"
                )
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/projects/p1/volumes/v1"
                    " | grep -q '\"provisioned\":true'",
                    timeout=120,
                )
                # The bytes, not the object: a status that said `provisioned`
                # over an empty directory is exactly what this check exists to
                # rule out.
                cell.succeed("ls /var/lib/velstra/pool | grep -q qcow2")

            with subtest("a backup of it is real bytes on a target"):
                cell.succeed("mkdir -p /srv/archive")
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"archive\", \"spec\": {{\"kind\": \"directory\","
                    f" \"path\": \"/srv/archive\", \"accepting\": true,"
                    f" \"agent\": \"nvme\"}}}}'"
                    f" {api}/backup-targets"
                )
                # A target reports whether it is writable, and a backup is
                # refused until it has: the platform does not assume a path it
                # has never touched is one it can write.
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/backup-targets/archive | grep -q '\"writable\":true'",
                    timeout=120,
                )
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"b1\", \"spec\": {{"
                    f"\"volume\": \"projects/p1/volumes/v1\","
                    f" \"target\": \"backup-targets/archive\"}}}}'"
                    f" {api}/projects/p1/backups"
                )
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/projects/p1/backups/b1 | tee /dev/stderr | grep -q '\"taken\":true'",
                    timeout=180,
                )
                # Named for the backup with its slashes flattened, so a person
                # can read the target with `ls` and two cells sharing one cannot
                # collide.
                cell.succeed("test -s /srv/archive/projects~p1~backups~b1")

            with subtest("a volume is restored from that copy"):
                cell.succeed(
                    f"curl -fsS -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"v2\", \"spec\": {{\"sizeGib\": 1,"
                    f" \"pool\": \"nvme\","
                    f" \"sourceBackup\": \"projects/p1/backups/b1\"}}}}'"
                    f" {api}/projects/p1/volumes"
                )
                cell.wait_until_succeeds(
                    f"curl -fsS {auth} {api}/projects/p1/volumes/v2"
                    " | grep -q '\"provisioned\":true'",
                    timeout=180,
                )

            with subtest("a restore with no copy to read is refused, never made blank"):
                # Refused at the door: admission reads the backup to size the
                # volume before quota, so a backup that does not exist is a 404
                # and no volume object is written for anything to make blank.
                code = cell.succeed(
                    f"curl -sS -o /tmp/v3.json -w '%{{http_code}}' -X POST {auth} {ct}"
                    f" -d '{{\"id\": \"v3\", \"spec\": {{\"sizeGib\": 1,"
                    f" \"pool\": \"nvme\","
                    f" \"sourceBackup\": \"projects/p1/backups/never\"}}}}'"
                    f" {api}/projects/p1/volumes"
                ).strip()
                said = json.loads(cell.succeed("cat /tmp/v3.json"))
                assert code == "404", f"a restore from no backup answered {code}: {said}"
                assert "backups/never" in said["error"]["message"], said
                left = cell.succeed(
                    f"curl -sS -o /dev/null -w '%{{http_code}}' {auth}"
                    f" {api}/projects/p1/volumes/v3"
                ).strip()
                assert left == "404", f"a refused restore left a volume behind: {left}"
          '';
        };
        # Images, volumes and guests on the hypervisors a node is given.
        #   nix build .#checks.x86_64-linux.disks -L
        disks = import ./nix/disks-check.nix {
          inherit pkgs velstra-cloud;
          inherit (pkgs) lib;
          nodeModule = self.nixosModules.node;
        };
        # The packaged Cloud Hypervisor knows the option every disk is given.
        #
        # `disks` starts guests with it and needs KVM. This needs nothing, so it
        # runs on every pull request.
        #   nix build .#checks.x86_64-linux.hypervisor -L
        hypervisor =
          let
            node = nixpkgs.lib.nixosSystem {
              inherit system;
              modules = [
                self.nixosModules.node
                { velstra.cloud.node.package = velstra-cloud; }
              ];
            };
          in
          pkgs.runCommand "velstra-packaged-hypervisor"
            { nativeBuildInputs = [ node.config.velstra.cloud.node.cloudHypervisor ]; }
            ''
              cloud-hypervisor --version
              cloud-hypervisor --help | grep image_type || {
                echo "the packaged Cloud Hypervisor does not take the agent's disks" >&2
                exit 1
              }
              touch $out
            '';
        # Every service of the appliance, and its installer, finds the programs
        # that nix/programs.json says it runs.
        #   nix build .#checks.x86_64-linux.programs -L
        programs =
          let
            list = lib.importJSON ./nix/programs.json;
            node = self.nixosConfigurations.node-image.config;
            iso = self.nixosConfigurations.node-iso.config;
            looks = lib.mapAttrs (service: programs: {
              inherit programs;
              path = node.systemd.services.${service}.environment.PATH;
            }) list.services
            // {
              installer = {
                programs = list.installer;
                path = "${iso.system.path}/bin";
              };
            };
          in
          pkgs.runCommand "velstra-programs" { } ''
            missing=
            ${lib.concatStrings (
              lib.mapAttrsToList (who: look: ''
                for program in ${toString look.programs}; do
                  PATH=${look.path} type -P "$program" >/dev/null || missing="$missing
              ${who}: $program"
                done
              '') looks
            )}
            [ -z "$missing" ] || { echo "not in the path of$missing" >&2; exit 1; }
            touch $out
          '';
        # What is actually in the .deb, asked of the .deb.
        #
        # A package is a claim about a machine somebody else will run, and the
        # cheapest way for it to be wrong is silently: a unit that did not make
        # it in, a postinst that is not executable, a binary that is a dangling
        # symlink into a /nix that is not there.
        #   nix build .#checks.x86_64-linux.deb -L
        deb =
          pkgs.runCommand "velstra-cloud-deb-check"
            {
              nativeBuildInputs = [
                pkgs.dpkg
                pkgs.patchelf
                pkgs.llvm
              ];
            }
            ''
              deb=${self.packages.${system}.deb}
              contents=$(dpkg-deb --contents "$deb")

              for want in \
                ./usr/share/velstra-cloud/console/index.html \
                ./usr/bin/velstra-cloud-api \
                ./usr/bin/velstra-cloud-controller \
                ./usr/bin/velstra-cloud-nodeagent \
                ./usr/bin/velstra-cloud-poolagent \
                ./usr/bin/velstra-cloud-node \
                ./usr/bin/velstra-cloud-passthrough \
                ./usr/lib/velstra-cloud/fabric-agent-start \
                ./usr/lib/velstra-cloud/fabric-controller-start \
                ./lib/systemd/system/velstra-cloud-api.service \
                ./lib/systemd/system/velstra-cloud-controller.service \
                ./lib/systemd/system/velstra-cloud-nodeagent.service \
                ./lib/systemd/system/velstra-cloud-poolagent.service \
                ./lib/systemd/system/velstra-fabric-agent.service \
                ./lib/systemd/system/velstra-fabric-controller.service \
                ./usr/share/velstra-cloud/fabric-controller.env.example \
                ./usr/share/doc/velstra-cloud/copyright; do
                echo "$contents" | grep -q " $want\$" || {
                  echo "the package is missing $want" >&2
                  echo "$contents" >&2
                  exit 1
                }
              done

              # Every credential the wizards write has to be looked for where
              # they write it. Both `setup` and `quickstart` put the bootstrap
              # password beside the seed in the identity directory, and the API
              # unit looked only in the state directory — so a freshly
              # quickstarted box had a seed naming a bootstrap administrator, a
              # password the process never saw, and an API that refused to start
              # with "--bootstrap-admin needs --bootstrap-password", restarting
              # every five seconds for ever.
              #
              # The setup check proves the file is written, with the right mode,
              # and nothing proved it was read. This is that half: the unit text
              # has to name the path the writer uses. It is a weaker statement
              # than starting the thing, and it is the strongest one available
              # here — `quickstart` enables units with systemctl and refuses to
              # touch NixOS, so no VM test in this flake can run it.
              mkdir -p units
              dpkg-deb --fsys-tarfile "$deb" | tar -x -C units ./lib/systemd/system
              api=units/lib/systemd/system/velstra-cloud-api.service
              for path in /etc/velstra/bootstrap-password /var/lib/velstra/bootstrap-password; do
                grep -q "$path" "$api" || {
                  echo "the api unit never looks in $path for the bootstrap password," >&2
                  echo "which is where the setup wizards write it:" >&2
                  cat "$api" >&2
                  exit 1
                }
              done

              # The same shape of mistake, one program along: shipping
              # `velstra-cloud-passthrough` and never starting it would give a
              # Debian machine a seed that names cards, a binary that can take
              # them, and nothing to introduce the two — so the guest that was
              # promised a GPU would simply never get one.
              agent=units/lib/systemd/system/velstra-cloud-nodeagent.service
              grep -q "velstra-cloud-passthrough" "$agent" || {
                echo "nothing on a Debian machine ever runs velstra-cloud-passthrough:" >&2
                cat "$agent" >&2
                exit 1
              }

              # A module that is built in, or already loaded by a container's
              # host, is not a reason for a node to have no agent.
              if grep "modprobe" "$agent" | grep -v "^ExecStartPre=-"; then
                echo "the node agent does not start where that module cannot be loaded" >&2
                exit 1
              fi

              # Real files, not symlinks into a /nix that is not on the target.
              # A .deb that depended on the store existing would be a Nix
              # installation wearing a Debian filename.
              if echo "$contents" | grep -E "^l.* \./usr/bin/" ; then
                echo "a binary in the package is a symlink" >&2
                exit 1
              fi

              # And no binary may name the store either — which is the check
              # that was missing, and the reason a package installed cleanly and
              # could not run a single one of its five programs.
              #
              # An ELF binary carries the path of its interpreter inside itself.
              # Copying the file out of the store does not change that path, so
              # every binary here still demanded a /nix/store glibc that a
              # Debian machine does not have; the kernel refused to start them
              # and the shell said "required file not found" about a file that
              # was plainly there.
              mkdir -p bins
              dpkg-deb --fsys-tarfile "$deb" | tar -x -C bins ./usr/bin
              for b in bins/usr/bin/*; do
                  interp=$(patchelf --print-interpreter "$b")
                if [ "$interp" != "/lib64/ld-linux-x86-64.so.2" ]; then
                  echo "::error::$(basename "$b") wants the interpreter $interp," >&2
                  echo "which is not on a Debian machine — it would install and refuse to run." >&2
                  exit 1
                fi
                if patchelf --print-rpath "$b" | grep -q "/nix/store"; then
                  echo "$(basename "$b") carries an rpath into the Nix store" >&2
                  exit 1
                fi
              done
              # The glibc floor the package promises has to be the one the
              # binaries actually need: `Depends: libc6 (>= 2.39)` is a claim,
              # and apt believes it. Too low and it installs on a release whose
              # loader cannot resolve the symbols; too high and it refuses
              # machines that would have worked.
              want=$(for b in bins/usr/bin/*; do
                       llvm-readelf --dyn-syms "$b" | grep -oE "GLIBC_2\.[0-9]+"
                     done | sort -V | tail -1)
              # Asked of the package rather than of a file this script has not
              # unpacked yet — which is what the first version of this check did,
              # and it failed on a package whose control file said exactly the
              # right thing.
              dpkg-deb --field "$deb" Depends | grep -q "libc6 (>= ''${want#GLIBC_})" || {
                echo "::error::the binaries need $want and the package does not say so" >&2
                dpkg-deb --field "$deb" Depends >&2
                exit 1
              }

              # The version has to be something apt will *upgrade to*, which is
              # the one property `debVersion` exists for and the one nothing
              # checked. A package whose version never moves answers
              # "velstra-cloud is already the newest version" and does nothing —
              # reported from a real box, where the way out was `--reinstall`.
              #
              # Two claims, both made with dpkg's own comparison rather than by
              # eye: this build is strictly newer than the plain `${version}` it
              # is built from, and strictly newer than the same version stamped
              # an hour earlier. The second is what proves the *timestamp* leads:
              # with the revision first, half of all builds would sort backwards
              # and apt would refuse them as downgrades.
              got=$(dpkg-deb --field "$deb" Version)
              test -n "$got" || { echo "the package has no Version field" >&2; exit 1; }
              dpkg --compare-versions "$got" gt "${version}" || {
                echo "::error::$got does not sort above ${version}, so apt would not upgrade to it" >&2
                exit 1
              }
              # `0.1.0+20260908180712.65bd401` -> stamp `20260908180712`.
              stamp=''${got#*+}
              stamp=''${stamp%%.*}
              earlier="''${got%%+*}+$((stamp - 1)).zzzzzzz"
              dpkg --compare-versions "$got" gt "$earlier" || {
                echo "::error::$got does not sort above $earlier — the timestamp is not leading" >&2
                exit 1
              }

              # And nothing *inside* a unit may name the store either. The
              # binaries being copied is only half of it: the first build of
              # this package interpolated `''${velstra-cloud}/bin/…` into every
              # `ExecStart`, which installs cleanly and then fails on a machine
              # with no /nix — a package that is wrong only where nobody
              # building it can see.
              mkdir -p units
              dpkg-deb --fsys-tarfile "$deb" | tar -x -C units ./lib/systemd/system
              if grep -rn "/nix/store" units; then
                echo "a unit points into the Nix store, which is not on a Debian machine" >&2
                exit 1
              fi
              # The binary named by an absolute path, whatever wrapper is
              # around it — the agents are started through `sh -c` now, because
              # their answers come out of the seed and a static ExecStart cannot
              # carry them.
              #
              # With a message, because a bare `grep -q` under `set -e` fails
              # the whole derivation and prints nothing at all: this assertion
              # went stale when the unit changed shape and cost an hour of
              # bisecting a check that died in silence.
              grep -q "/usr/bin/velstra-cloud-poolagent" \
                units/lib/systemd/system/velstra-cloud-poolagent.service || {
                echo "the pool unit does not name its binary by absolute path:" >&2
                cat units/lib/systemd/system/velstra-cloud-poolagent.service >&2
                exit 1
              }

              # Every unit is conditional on its own role, and starts nothing on
              # a machine that has not been told what it is for.
              dpkg-deb --fsys-tarfile "$deb" | tar -xO ./lib/systemd/system/velstra-cloud-poolagent.service > unit
              grep -q "ExecCondition=.*has-role pool" unit || {
                echo "the pool unit is not conditional on the pool role:" >&2
                cat unit >&2
                exit 1
              }
              grep -q "EnvironmentFile=-/etc/velstra/node.env" unit

              # The fabric unit is gated twice, and both gates matter.
              #
              # A cell with no fabric is a legitimate way to run — it is what
              # every cell did before the data plane had a unit at all — and the
              # Fabric's executable also has the name `velstra`, which this
              # package already uses for Cloud's CLI. A PATH lookup would find
              # the wrong program and claim that the data plane is installed.
              # The gate must instead require an explicit Fabric binary path.
              dpkg-deb --fsys-tarfile "$deb" | tar -xO ./lib/systemd/system/velstra-fabric-agent.service > fab
              grep -q "ExecCondition=.*has-role hypervisor" fab || {
                echo "the fabric unit is not conditional on the hypervisor role:" >&2
                cat fab >&2
                exit 1
              }
              grep -q '/usr/lib/velstra-cloud/fabric-agent-start --check' fab || {
                echo "the fabric unit does not check the explicit agent path:" >&2
                cat fab >&2
                exit 1
              }
              grep -q 'ExecStart=/usr/lib/velstra-cloud/fabric-agent-start' fab || {
                echo "the fabric unit does not use the checked agent path:" >&2
                cat fab >&2
                exit 1
              }
              dpkg-deb --fsys-tarfile "$deb" | tar -xO ./usr/lib/velstra-cloud/fabric-agent-start > fabric-start
              chmod +x fabric-start
              if VELSTRA_FABRIC_AGENT_BINARY="$PWD/missing" VELSTRA_FABRIC_CONTROL=https://fab:50051 VELSTRA_FABRIC_UNDERLAY=eth1 ./fabric-start --check > fabric-out 2>&1; then
                echo "Cloud's CLI was mistaken for a Fabric agent" >&2
                exit 1
              fi
              grep -q 'not installed' fabric-out
              cat > fabric-fake <<'FAKE'
              #!/bin/sh
              case "$*" in
                'run --state-dir' | 'run --query-socket' | 'run --guest-prefix')
                  echo "error: ''${FAKE_REFUSAL:-unexpected argument found}" >&2
                  exit 2
                  ;;
              esac
              printf '%s\n' "$@" > fabric-argv
              FAKE
              chmod +x fabric-fake
              if VELSTRA_FABRIC_AGENT_BINARY="$PWD/fabric-fake" \
                VELSTRA_FABRIC_CONTROL=https://fab:50051 VELSTRA_NODE=node-1 \
                ./fabric-start > fabric-out 2>&1; then
                echo "Fabric started without an underlay receive interface" >&2
                exit 1
              fi
              grep -q 'requires the underlay interface' fabric-out
              VELSTRA_FABRIC_AGENT_BINARY="$PWD/fabric-fake" \
                VELSTRA_FABRIC_CONTROL=https://fab:50051 VELSTRA_FABRIC_UNDERLAY=eth1 VELSTRA_NODE=node-1 \
                VELSTRA_FABRIC_AGENT_CA=/run/ca.pem \
                VELSTRA_FABRIC_AGENT_CERT=/run/node.pem \
                VELSTRA_FABRIC_AGENT_KEY=/run/node.key ./fabric-start
              for want in '--controller' 'https://fab:50051' '--iface' 'eth1' '--tls-ca' '/run/ca.pem' '--tls-cert' '/run/node.pem' '--tls-key' '/run/node.key'; do
                grep -qx -- "$want" fabric-argv
              done
              # Its configuration is kept apart from what machines may share, by an
              # agent that keeps one. An older one does not know the option.
              if grep -q -- '--state-dir' fabric-argv; then
                echo "an agent that keeps no configuration is told where to" >&2
                exit 1
              fi
              FAKE_REFUSAL="one of the values isn't valid for an argument" STATE_DIRECTORY=/state/agent \
                VELSTRA_FABRIC_AGENT_BINARY="$PWD/fabric-fake" \
                VELSTRA_FABRIC_CONTROL=http://fab:50051 VELSTRA_FABRIC_UNDERLAY=eth1 VELSTRA_NODE=node-1 \
                ./fabric-start
              grep -qx -- '--state-dir' fabric-argv
              grep -qx '/state/agent' fabric-argv
              grep -qx 'StateDirectory=velstra-fabric-agent' fab
              # Where the node agent asks about a new port, if this agent can say.
              # Both units have the prefix of the guests' taps from one place.
              grep -qx 'ExecStartPre=/usr/lib/velstra-cloud/fabric-agent-start --offer' fab
              grep -qx 'RuntimeDirectoryMode=0700' fab
              dpkg-deb --fsys-tarfile "$deb" | tar -xO ./lib/systemd/system/velstra-cloud-nodeagent.service > nodeagent-unit
              grep '^Environment=' fab > fab-environment
              grep '^Environment=' nodeagent-unit | cmp - fab-environment
              grep -qx 'Environment=VELSTRA_TAP_PREFIX=vt' fab-environment
              grep -qx 'Environment=VELSTRA_FABRIC_AGENT_SOCKET_FILE=/var/lib/velstra-fabric-agent-socket' \
                fab-environment
              offers() {
                rm -f fabric-argv
                for step in --offer ""; do
                  VELSTRA_FABRIC_AGENT_SOCKET_FILE="$PWD/offered" VELSTRA_TAP_PREFIX=vt \
                    VELSTRA_FABRIC_AGENT_BINARY="$PWD/fabric-fake" \
                    VELSTRA_FABRIC_CONTROL=http://fab:50051 VELSTRA_FABRIC_UNDERLAY=eth1 VELSTRA_NODE=node-1 \
                    ./fabric-start $step
                done
              }
              FAKE_REFUSAL="one of the values isn't valid for an argument" offers
              grep -qx '/run/velstra/query.sock' offered
              grep -qx -- '--query-socket' fabric-argv
              grep -qx '/run/velstra/query.sock' fabric-argv
              grep -A1 -x -- '--guest-prefix' fabric-argv | grep -qx vt
              # An older one takes its place.
              FAKE_REFUSAL= offers
              if [ -e offered ] || grep -q -- '--guest-prefix' fabric-argv; then
                echo "an agent that cannot say whether a port is filtered is asked" >&2
                exit 1
              fi
              if VELSTRA_FABRIC_AGENT_BINARY="$PWD/fabric-fake" \
                VELSTRA_FABRIC_CONTROL=https://fab:50051 VELSTRA_FABRIC_UNDERLAY=eth1 VELSTRA_NODE=node-1 \
                ./fabric-start > fabric-out 2>&1; then
                echo "HTTPS fabric started without a client identity" >&2
                exit 1
              fi
              grep -q 'requires VELSTRA_FABRIC_AGENT_CA' fabric-out
              if VELSTRA_FABRIC_AGENT_BINARY="$PWD/fabric-fake" \
                VELSTRA_FABRIC_CONTROL=http://fab:50051 VELSTRA_FABRIC_UNDERLAY=eth1 VELSTRA_NODE=node-1 \
                VELSTRA_FABRIC_AGENT_CA=/run/ca.pem ./fabric-start > fabric-out 2>&1; then
                echo "Fabric client credentials were accepted over HTTP" >&2
                exit 1
              fi
              grep -q 'fabric client credentials require HTTPS' fabric-out
              # It must load before the node agent asks the orchestrator to turn
              # a tap into a tenant port: a port programmed against a data plane
              # that is not up yet is a guest with a wire and no rules.
              grep -q "Before=velstra-cloud-nodeagent.service" fab || {
                echo "the fabric unit does not order itself before the node agent:" >&2
                cat fab >&2
                exit 1
              }

              # The Fabric controller: a control plane with its own settings
              # file, and no address off loopback without mutual TLS.
              dpkg-deb --fsys-tarfile "$deb" | tar -xO ./lib/systemd/system/velstra-fabric-controller.service > fabctl
              for want in 'ExecCondition=.*has-role control-plane' \
                'ConditionPathExists=/etc/velstra/fabric-controller.env' \
                'RestartPreventExitStatus=78' \
                'ExecStart=/usr/lib/velstra-cloud/fabric-controller-start'; do
                grep -q "$want" fabctl || { echo "the fabric controller unit lacks $want" >&2; exit 1; }
              done
              dpkg-deb --fsys-tarfile "$deb" | tar -xO ./usr/lib/velstra-cloud/fabric-controller-start > fabctl-start
              bash ${./nix/fabric-controller-start.test.sh} "$PWD/fabctl-start"

              # A machine's identity is not in the directory it may share.
              #
              # Two boxes mounting one state directory is the arrangement that
              # makes moving a guest possible, and it is also the arrangement
              # that had the second one answering to the first one's name. When
              # the package was next upgraded, `has-role control-plane` read a
              # hypervisor's seed and systemd skipped the API and the
              # controller — politely, as a condition unmet, with the cell dark.
              dpkg-deb --fsys-tarfile "$deb" | tar -tf - > files
              grep -q "etc/velstra/" files || {
                echo "the package ships no /etc/velstra for a machine's own identity" >&2
                exit 1
              }
              if grep -q "EnvironmentFile=-/var/lib/velstra/node.env" unit; then
                echo "a unit still reads the seed out of the shared state directory:" >&2
                cat unit >&2
                exit 1
              fi
              dpkg-deb --control "$deb" ctl
              # A machine whose Cloud Hypervisor the new agent would refuse
              # keeps its old package. What the script decides is tested in
              # velstra-cloud-node; that the package carries it, and can run
              # it, is only visible here.
              [ -x ctl/preinst ] && head -n 1 ctl/preinst | grep -qx '#!/bin/sh' || {
                echo "the package has no preinst Debian can run:" >&2
                ls -l ctl >&2
                exit 1
              }
              grep -q "migrate-seed" ctl/postinst || {
                echo "postinst does not move an older machine's seed to /etc:" >&2
                cat ctl/postinst >&2
                exit 1
              }
              # An upgrade has to run what was upgraded. Measured on a live
              # cell: a new package unpacked, said "Setting up", and left every
              # unit running the previous binary — two fixes verified as absent
              # against an API four hours older than its own files, with
              # nothing anywhere saying so.
              grep -q "try-restart" ctl/postinst || {
                echo "postinst does not restart running units on an upgrade:" >&2
                cat ctl/postinst >&2
                exit 1
              }
              # And only the running ones. `restart` here would start an API on
              # every machine that has the package, including the ones whose
              # role is a hypervisor and nothing else.
              if grep -qE "systemctl restart" ctl/postinst; then
                echo "postinst starts units that were not running:" >&2
                cat ctl/postinst >&2
                exit 1
              fi
              # And it does not wait for them. Measured: the API alone took
              # twenty seconds to stop, six units in series make a postinst
              # that runs for a minute, and an upgrade over ssh whose
              # connection drops inside that minute leaves the package
              # `half-configured` with some units on each binary.
              grep -q "try-restart --no-block" ctl/postinst || {
                echo "postinst waits for the restarts it asked for:" >&2
                cat ctl/postinst >&2
                exit 1
              }

              # The console is a tree, not a file, and the page alone proves
              # nothing: an `index.html` whose bundles did not ship is a blank
              # screen with four 404s behind it. So the assets it names are
              # checked against what the package actually carries.
              dpkg-deb --fsys-tarfile "$deb" \
                | tar -xO ./usr/share/velstra-cloud/console/index.html > page.html
              grep -oE '/assets/[A-Za-z0-9._-]+' page.html | sort -u > named
              test -s named || {
                echo "the console page names no assets at all:" >&2
                cat page.html >&2
                exit 1
              }
              while read -r asset; do
                echo "$contents" | grep -q " \./usr/share/velstra-cloud/console$asset\$" || {
                  echo "the console page names $asset and the package does not carry it" >&2
                  exit 1
                }
              done < named
              echo "console: $(wc -l < named) assets named and shipped"

              # The licence travels with the software or it has not been
              # conveyed. Debian Policy §12.5 makes this file mandatory and
              # lintian errors on its absence, but the older reason is the one
              # that matters: the AGPL binds whoever receives the program, and
              # somebody who receives it without its terms has been given no
              # terms.
              dpkg-deb --fsys-tarfile "$deb" | tar -xO ./usr/share/doc/velstra-cloud/copyright > cr
              grep -q "^Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/" cr
              grep -q "AGPL-3.0-or-later" cr || {
                echo "the copyright file does not name the package licence:" >&2
                cat cr >&2
                exit 1
              }
              # And the vendored wire contract, which is somebody else's file
              # under somebody else's terms. Sweeping it under the package
              # licence would be stating something untrue about it.
              grep -q "velstra-cloud-fabric/proto/vendor/velstra.proto" cr || {
                echo "the copyright file does not carry the vendored proto's own terms:" >&2
                cat cr >&2
                exit 1
              }

              # `postinst` runs as root on somebody else's machine. One that is
              # not executable is a package that half-installs.
              dpkg-deb --control "$deb" ctrl
              test -x ctrl/postinst
              test -x ctrl/prerm
              grep -q "velstra-cloud-node setup" ctrl/postinst
              # And it deliberately enables nothing: a unit started before the
              # seed exists is an agent pointing at no cell, retrying for ever.
              #
              # Anchored to the start of a line, because the script *says* it
              # does not enable anything — and a grep for the bare string
              # matches the sentence explaining its own absence. Which it did,
              # on the first run of this check.
              if grep -qE "^[[:space:]]*systemctl enable" ctrl/postinst; then
                echo "postinst enables units; nothing may start before there is a seed" >&2
                exit 1
              fi

              touch $out
            '';
        # The setup wizard, driven answer by answer, with the seed read back.
        #
        # No VM: this wizard writes one file and touches nothing else, which is
        # the whole reason it is separate from the appliance installer. So the
        # check is a pipe and a `grep` — a second, and it exercises the thing an
        # operator actually types.
        #   nix build .#checks.x86_64-linux.setup -L
        setup =
          # nftables because setup asks the one it finds: a node with guests needs it.
          pkgs.runCommand "velstra-cloud-setup-check" { nativeBuildInputs = with pkgs; [ nftables python3 ]; } ''
            PYTHONDONTWRITEBYTECODE=1 ${pkgs.python3}/bin/python3 -m unittest discover \
              -s ${self}/deploy/control-plane -p 'test_register_nodes.py'
            mkdir -p seed
            # roles (control-plane + hypervisor + pool), API url, token, then —
            # because nothing answers in the sandbox — region, cell, node id,
            # hypervisor, pool id, backend, store, other cells, reachable-from,
            # admin + password twice, fabric (no), gateway (yes), confirm.
            #
            # The URL and the token come first now, and region, cell and the
            # node id after them: the cell can say all three, so the wizard
            # asks it and only falls back to asking here. This run *is* the
            # fallback — there is no control plane in a sandbox — which is the
            # half worth pinning, because it is the half that still has to work
            # on an air-gapped machine.
            #
            # Positional, so a question added anywhere above shifts every answer
            # below it — which is exactly what happened when the fabric question
            # arrived: `y` began answering "name a fabric?" instead of "write
            # this?", and the run derailed with no clue attached. It is worth
            # keeping positional rather than driving it with expect: this is the
            # cheapest check in the tree and it is the one that catches a
            # question nobody meant to add.
            answers() {
              cat <<ANSWERS
            1 2 3
            https://cell-7.example:8443
            ${lib.concatStrings (lib.replicate 32 "ab")}
            eu-north
            cell-7
            node-a
            $1
            nvme
            1
            10.0.0.1:2379
            cell-8=https://cell-8.example:8443
            2
            admin
            correcthorsebattery
            correcthorsebattery
            n
            $2
            y
            ANSWERS
            }

            # Cloud Hypervisor first, which this sandbox does not have: the
            # wizard says so and writes nothing.
            if answers 2 y | ${velstra-cloud}/bin/velstra-cloud-node setup --dir "$PWD/seed" --nixos false > out 2>&1; then
              cat out
              echo "a node was set up without the hypervisor it is to use" >&2
              exit 1
            fi
            grep -q "Nothing was written" out || { cat out; exit 1; }
            test -z "$(ls -A seed)"

            # With QEMU, on a machine without nftables: whether or not the node is
            # the gateway for its guests, setup says so and writes nothing.
            for gateway in y n; do
              if answers 1 $gateway | PATH=/nowhere ${velstra-cloud}/bin/velstra-cloud-node setup --dir "$PWD/seed" --nixos false > out 2>&1; then
                cat out
                echo "a node was set up without nftables" >&2
                exit 1
              fi
              grep -q "needs nftables. Nothing was written" out || { cat out; exit 1; }
              test -z "$(ls -A seed)"
            done

            # The same answers with nftables.
            answers 1 y | ${velstra-cloud}/bin/velstra-cloud-node setup --dir "$PWD/seed" --nixos false > out 2>&1 \
              || { cat out; exit 1; }

            seed=$(cat seed/node.env)
            echo "$seed"

            # Every answer, in the file, spelled the way a unit reads it.
            grep -qx "VELSTRA_REGION=eu-north" seed/node.env
            grep -qx "VELSTRA_CELL=cell-7" seed/node.env
            grep -qx "VELSTRA_ROLES=control-plane,hypervisor,pool" seed/node.env
            grep -qx "VELSTRA_NODE=node-a" seed/node.env
            grep -qx "VELSTRA_VMM=qemu" seed/node.env
            grep -qx "VELSTRA_POOL=nvme" seed/node.env
            grep -qx "VELSTRA_POOL_BACKEND=directory" seed/node.env
            grep -qx "VELSTRA_STORE=10.0.0.1:2379" seed/node.env
            grep -qx "VELSTRA_CELLS=cell-8=https://cell-8.example:8443" seed/node.env
            # The answer that decides whether this node's guests can be reached
            # at all. A cell with no fabric and no first hop runs guests that
            # boot, report Running, and can be logged into by nobody — so the
            # wizard asks, and the seed has to carry it.
            grep -qx "VELSTRA_LOCAL_NETWORK=1" seed/node.env
            # The cell's first administrator. Without one the API comes up,
            # serves the console and refuses every sign-in — it says so in a
            # warning, which is not where somebody looking at a login form is
            # looking. The Debian path had no way to supply it at all: the
            # wizard never asked, the seed never carried it, and the unit passed
            # nothing, so a fresh install produced a control plane nobody could
            # get into.
            grep -qx "VELSTRA_BOOTSTRAP_ADMIN=admin" seed/node.env

            # Where the API binds. The default is loopback, and a control plane
            # nobody can reach from another machine is the first thing somebody
            # hits and the last thing they think to look for: every unit green,
            # and the browser saying nothing answered.
            grep -qx "VELSTRA_LISTEN=0.0.0.0:8443" seed/node.env

            # The username is not a secret and the password is. Same split the
            # node token already makes, same mode.
            if grep -q "correcthorsebattery" seed/node.env; then
              echo "the bootstrap password is in the world-readable seed" >&2
              exit 1
            fi
            grep -q "correcthorsebattery" seed/bootstrap-password
            test "$(stat -c %a seed/bootstrap-password)" = 600

            # No fabric was named, so no key for one. A cell that programs no
            # overlay is a real way to run; what must not happen is a seed that
            # half-describes one.
            if grep -q "VELSTRA_FABRIC" seed/node.env; then
              echo "a cell that declined a fabric was given one anyway" >&2
              exit 1
            fi

            # The token is the one secret here, and it is not in the file every
            # unit reads.
            if grep -q "${lib.concatStrings (lib.replicate 32 "ab")}" seed/node.env; then
              echo "the token is in the world-readable seed" >&2
              exit 1
            fi
            grep -q "${lib.concatStrings (lib.replicate 32 "ab")}" seed/node-token
            test "$(stat -c %a seed/node-token)" = 600
            test "$(stat -c %a seed/node.env)" = 644

            # And the same wizard, answering the fabric question this time.
            #
            # Its own run rather than more asserts on the one above, because the
            # two answers produce genuinely different seeds and the interesting
            # one is what a *declined* fabric leaves out.
            mkdir -p fabric-seed
            ${velstra-cloud}/bin/velstra-cloud-node setup --dir "$PWD/fabric-seed" --nixos false <<'ANSWERS' > fabout 2>&1
            2
            https://cell-7.example:8443
            /var/lib/velstra/tls/cert.pem
            ${lib.concatStrings (lib.replicate 32 "cd")}
            eu-north
            cell-7
            node-b
            1
            y
            http://fab.example:50052
            http://fab.example:50051
            10.0.0.7
            eth1
            fc00:0:1::/64
            y
            ANSWERS
            cat fabric-seed/node.env

            # The root the agents verify the API against. A machine joined
            # interactively used to get no such line at all — the wizard never
            # asked — so its seed was one an https cell's own agents refuse,
            # and the operator found out from a unit that would not start
            # rather than from the wizard that wrote it. Named whether or not
            # the file has been copied yet, because the alternative is a wizard
            # that cannot be finished on the machine it is being run on.
            grep -qx "VELSTRA_API_CA=/var/lib/velstra/tls/cert.pem" fabric-seed/node.env
            grep -qx "VELSTRA_FABRIC=http://fab.example:50052" fabric-seed/node.env
            # The orchestrator and the agent-facing service are different
            # endpoints with different amounts of trust. A seed that carried one
            # twice would be a node talking to the wrong one.
            grep -qx "VELSTRA_FABRIC_CONTROL=http://fab.example:50051" fabric-seed/node.env
            grep -qx "VELSTRA_FABRIC_VTEP=10.0.0.7" fabric-seed/node.env
            grep -qx "VELSTRA_FABRIC_UNDERLAY=eth1" fabric-seed/node.env
            grep -qx "VELSTRA_FABRIC_SRV6_LOCATOR=fc00:0:1::/64" fabric-seed/node.env
            # And the question that only a fabric-less cell is asked is not
            # asked here — two things owning the far end of every tap is a
            # combination the agent refuses at startup, so the wizard must not
            # be able to produce it.
            if grep -q "VELSTRA_LOCAL_NETWORK" fabric-seed/node.env; then
              echo "the wizard offered a first hop to a cell that has a fabric" >&2
              exit 1
            fi
            # A hypervisor is told to enable the data plane; it is not one of the
            # roles, so this line only appears when a fabric was actually named.
            grep -q "systemctl enable --now velstra-fabric-agent" fabout

            # Started, not recited. Printing two commands and hoping both are
            # run is how a machine ends up answering `pool` alongside
            # `hypervisor` with only the node agent running — which happened,
            # on a real box, and looked like a broken pool.
            #
            # There is no systemd in this sandbox, so what is asserted here is
            # the pair of units and an honest report of not being able to start
            # them. A wizard that swallowed that would be the same defect in a
            # new place.
            grep -q "velstra-cloud-nodeagent" out
            grep -q "velstra-cloud-poolagent" out
            grep -q "did not start" out
            grep -q "cannot mark itself a gateway" out

            # And a third run: the machine that carries guests *and* volumes,
            # joining a cell it is not the control plane of.
            #
            # This is the shape that was broken. A pool is a second agent with a
            # second identity — it authenticates as `pool:<id>` where the node
            # agent is `node:<id>` — and the API mints the two separately. The
            # wizard only ever knew about the node's, so the seed looked
            # complete, both units started, and the pool agent answered
            # `401 the bearer token was not accepted` on every pass for ever:
            # no claim, no capacity reported, and a cell that went on accepting
            # volumes into a pool nothing was watching. Measured on a live box.
            mkdir -p pool-seed
            ${velstra-cloud}/bin/velstra-cloud-node setup --dir "$PWD/pool-seed" --nixos false <<'ANSWERS' > poolout 2>&1
            2 3
            https://cell-7.example:8443
            /var/lib/velstra/tls/cert.pem
            ${lib.concatStrings (lib.replicate 32 "ef")}
            eu-north
            cell-7
            node-c
            1
            bulk
            ${lib.concatStrings (lib.replicate 32 "12")}
            1
            n
            y
            y
            ANSWERS
            cat pool-seed/node.env

            grep -qx "VELSTRA_ROLES=hypervisor,pool" pool-seed/node.env
            grep -qx "VELSTRA_POOL=bulk" pool-seed/node.env
            # Two credentials, two files, neither of them in the file every unit
            # reads. The pool agent's unit reads exactly this path.
            grep -q "${lib.concatStrings (lib.replicate 32 "ef")}" pool-seed/node-token
            grep -q "${lib.concatStrings (lib.replicate 32 "12")}" pool-seed/pool-token
            test "$(stat -c %a pool-seed/pool-token)" = 600
            if grep -qE "${lib.concatStrings (lib.replicate 32 "ef")}|${lib.concatStrings (lib.replicate 32 "12")}" pool-seed/node.env; then
              echo "a token is in the world-readable seed" >&2
              exit 1
            fi
            # The two are not the same token. One file holding both would be the
            # same defect with an extra step.
            if cmp -s pool-seed/node-token pool-seed/pool-token; then
              echo "the pool was given the node's token" >&2
              exit 1
            fi
            # And the control-plane run above is not asked for one at all: its
            # pool agent reaches the store directly and is given no token on
            # purpose.
            test ! -e seed/pool-token

            touch $out
          '';
      };
    };
}
