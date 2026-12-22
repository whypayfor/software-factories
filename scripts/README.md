# Scripts

Run these from the repository root inside `nix develop` unless noted otherwise.

## `scripts/dev-db`

Starts a throwaway Postgres for local development and tests.

`scripts/dev-db [start|stop|reset]` (default `start`).

The socket is in `/tmp/sf-pg` and no TCP port is opened. Data lives outside the
repository in `$SF_DEV_PG_DATA` (default `~/.local/state/sf-dev-pg`), so every
checkout and worktree shares one server and removing a worktree cannot take the
database with it.

## `scripts/build-guest-image`

Builds a development guest image for the Firecracker backend:

- `.sf/guest/vmlinux` — guest kernel (Firecracker's CI kernel, x86_64).
- `.sf/guest/rootfs.ext4` — root filesystem with static busybox, `sf-guest` as
  init, the development toolchain and the OpenCode agent with their Nix
  closures. The toolchain includes Rust and Postgres, at the versions
  the repository's own `nix develop` shell uses.

This is a development image, not the product's default environment: it has no
package manager and no network interface. Agents reach the inference gateway
through `sf-guest`'s local proxy. It needs `mkfs.ext4`, `cargo` and `nix`, and
`sf-guest`'s dynamic libraries are copied from the Nix store to the same paths
inside the image.

OpenCode is taken from `opencode` on `PATH` when it lives in the Nix store,
otherwise from nixpkgs. Set `SF_GUEST_OPENCODE=none` to leave it out. Set
`SF_GUEST_TOOLS=none` to leave out the development toolchain.

## `scripts/build-release`

Builds the release binaries with the web UI embedded:

- `target/release/sf`
- `target/release/sf-node`

It needs `pnpm`, `node` and `cargo`.

## `scripts/check`

Runs the full check suite in order, stopping at the first failure:
`cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
`cargo run -q -p sf-lint`, and `cargo test --workspace`.
