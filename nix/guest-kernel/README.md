# Guest kernel

`guest-kernel` builds the uncompressed x86_64 ELF `vmlinux` that Firecracker boots.

The config files are Firecracker's CI 6.1 guest config and the fragments its build script concatenates for `x86_64`, copied from `resources/guest_configs/` in the firecracker repository at commit `f82c0bd0f0a74015642a0d452880f3ad10147b14` (tag `v1.15.1`):

- `microvm-kernel-ci-x86_64-6.1.config`
- `ci.config`
- `pcie.config`
- `virtio-pmem.config`
- `virtio-mem.config`
- `vmclock.config`

Exactly one change was made: `CONFIG_FUSE_FS=y` replaces `# CONFIG_FUSE_FS is not set` in `microvm-kernel-ci-x86_64-6.1.config`. The source is the Linux 6.1 kernel from the locked nixpkgs. Everything is built in; there are no modules.
