# The firmware that Cloud Hypervisor boots guests with. It has none of its own.
#
# The project's own build of EDK II, and the file that docs/install.md names for
# Debian: a guest that is moved finds the same bytes at the same place on every
# node. The digest is the one GitHub publishes for the asset. The source is the
# commit the release is called after.
{
  lib,
  stdenvNoCC,
  fetchurl,
}:
let
  release = "ch-97eeb7b09";
  source = "https://github.com/cloud-hypervisor/edk2";
  firmware = fetchurl {
    url = "${source}/releases/download/${release}/CLOUDHV.fd";
    sha256 = "dc2fc8f0e43b96712d9fccc52a3a590769606412b3e1bc911d217addd3bef624";
  };
in
stdenvNoCC.mkDerivation {
  pname = "cloud-hypervisor-firmware";
  version = release;

  dontUnpack = true;
  installPhase = ''
    runHook preInstall
    install -Dm644 ${firmware} $out/CLOUDHV.fd
    runHook postInstall
  '';

  meta = {
    description = "UEFI firmware (EDK II) for guests of Cloud Hypervisor";
    homepage = source;
    license = lib.licenses.bsd2Patent;
    sourceProvenance = [ lib.sourceTypes.binaryFirmware ];
    platforms = [ "x86_64-linux" ];
  };
}
