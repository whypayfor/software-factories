{ linuxManualConfig, linux_6_1, writeText }:

linuxManualConfig {
  inherit (linux_6_1) version src;
  configfile = writeText "guest-kernel.config" (
    builtins.concatStringsSep "\n" (map builtins.readFile [
      ./microvm-kernel-ci-x86_64-6.1.config
      ./ci.config
      ./pcie.config
      ./virtio-pmem.config
      ./virtio-mem.config
      ./vmclock.config
    ])
  );
  target = "vmlinux";
  extraMakeFlags = [ "KBUILD_IMAGE=vmlinux" ];
  allowImportFromDerivation = true;
}
