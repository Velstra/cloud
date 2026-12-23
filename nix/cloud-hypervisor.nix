# Cloud Hypervisor, the release this platform is tested with.
#
# Our own package because the pinned nixpkgs carries 45.0, which is older than
# what the node agent starts guests with
# (velstra-cloud-wire/src/hypervisor.rs has the minimum and the reasons).
#
# The project's own static binaries, not a build from the tag: they are the
# files CI and the Debian instructions use, so every node runs the same bytes
# under the same digest, and a Rust toolchain newer than the pinned nixpkgs has
# is not needed for them. The digests are the ones GitHub publishes for the
# release's assets.
{
  lib,
  stdenvNoCC,
  fetchurl,
}:
let
  version = "54.2";
  asset =
    name: hash:
    fetchurl {
      url = "https://github.com/cloud-hypervisor/cloud-hypervisor/releases/download/v${version}/${name}";
      sha256 = hash;
    };
  vmm = asset "cloud-hypervisor-static" "44bf32c0806710d3581b3c10f8f9818018f54b3012c4a1a4409550eadcd73839";
  remote = asset "ch-remote-static" "e93f4380a790033afd2c12ebcb85eead1b3bb781309d93d8d20b0b4d2706840a";
in
stdenvNoCC.mkDerivation {
  pname = "cloud-hypervisor";
  inherit version;

  dontUnpack = true;
  installPhase = ''
    runHook preInstall
    install -Dm755 ${vmm} $out/bin/cloud-hypervisor
    install -Dm755 ${remote} $out/bin/ch-remote
    runHook postInstall
  '';

  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    $out/bin/cloud-hypervisor --version | grep -qx "cloud-hypervisor v${version}"
    runHook postInstallCheck
  '';

  meta = {
    description = "Virtual machine monitor for cloud workloads";
    homepage = "https://github.com/cloud-hypervisor/cloud-hypervisor";
    license = with lib.licenses; [
      asl20
      bsd3
    ];
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
    platforms = [ "x86_64-linux" ];
    mainProgram = "cloud-hypervisor";
  };
}
