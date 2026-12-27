# For a test machine that starts guests of its own.
{ lib, ... }:
{
  virtualisation = {
    # The virtualisation extension of the processor, so that they can use KVM.
    qemu.options = [
      "-cpu"
      "max"
    ];
    # NixOS shares the memory of a test machine with the server of its shared
    # directories. On some AMD processors a guest in it then takes minutes to
    # start instead of a second. So the memory is its own, there are no such
    # directories, and the store is on a disk.
    qemu.enableSharedMemory = false;
    sharedDirectories = lib.mkForce { };
    useNixStoreImage = true;
  };
}
