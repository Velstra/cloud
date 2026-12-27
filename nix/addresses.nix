# What the control plane, a node and a pool are told alike about addresses: the
# options, and the variables that their services read. The three have to agree, so
# there is one description of them.
{ lib }:
let
  # They go into one variable, separated by commas.
  entry = lib.types.strMatching "[^,[:space:]]+";
in
{
  options = {
    imageServers = lib.mkOption {
      type = lib.types.listOf entry;
      default = [ ];
      example = [
        "images.example.internal"
        "10.0.0.5:8080"
      ];
      description = ''
        Servers that images may be fetched from without being at a public
        address, each as the image's URL names it. Without a port, 80 and 443
        are meant. Everybody who may create an image can have files of such a
        server fetched, so name only servers whose files all projects may read.

        Set the same on every control plane, node and pool. A
        `VELSTRA_IMAGE_SERVERS` in the machine's `node.env`, where the service
        reads one, is used instead of this list.
      '';
    };

    reservedNetworks = lib.mkOption {
      type = lib.types.listOf entry;
      default = [ ];
      example = [
        "10.20.0.0/16"
        "fd00:20::/32"
      ];
      description = ''
        Ranges that no guest of this cell may have and no image comes from: a
        management network, or a company's networks behind the router.

        Set the same on every control plane, node and pool. Ranges that
        `VELSTRA_RESERVED_NETWORKS` in the machine's `node.env` names, where the
        service reads one, are reserved as well.
      '';
    };
  };

  environment =
    cfg:
    lib.optionalAttrs (cfg.imageServers != [ ]) {
      VELSTRA_IMAGE_SERVERS = lib.concatStringsSep "," cfg.imageServers;
    }
    // lib.optionalAttrs (cfg.reservedNetworks != [ ]) {
      # A variable of its own: `node.env` replaces one of the same name.
      VELSTRA_MODULE_RESERVED_NETWORKS = lib.concatStringsSep "," cfg.reservedNetworks;
    };
}
