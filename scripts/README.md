# Scripts

Run these from the repository root inside `nix develop` unless noted otherwise.

## `scripts/dev-db`

Starts a durable Postgres for local development.

`scripts/dev-db [start|stop|reset]` (default `start`).

The socket is in `/tmp/sf-pg` and no TCP port is opened. Data lives outside the
repository in `$SF_DEV_PG_DATA` (default `~/.local/state/sf-dev-pg`), so every
checkout and worktree shares one server and removing a worktree cannot take the
database with it. `reset` recreates only the `sf` database; nothing here deletes
the server's data or its other databases. `stop` refuses while the server holds
another database. Tests do not use this server.

## `scripts/test-db`

Starts the disposable Postgres that tests use.

`scripts/test-db [start|stop|reset|status]` (default `start`).

The socket is in `/tmp/sf-test-pg`. The server gives up all durability, so a new
start always begins empty. Data is in `/dev/shm` when at least 4 GiB of memory
is free, otherwise in `~/.local/state/sf-test-pg`. `start` moves an idle server
to disk when its data reaches 900 MiB or memory runs short. `stop` and `reset`
delete the data, also under running tests. `scripts/check` runs `start` itself,
and refuses to test against the development server.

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

Runs the formatter check, `sf-lint`, clippy and the tests.

`scripts/check [--affected [BASE]]`

With `--affected`, clippy and the tests cover only the crates that changed since
`BASE` (default `origin/main`) and the crates that depend on them. CI does the
same on pull requests and checks every crate on `main`.

## `scripts/affected-crates`

Prints the cargo package arguments for that selection. When a Rust test starts
reading a file outside `crates/`, add the file to `TEST_INPUTS` in this script.

## `scripts/seed-target`

Shares compiled dependencies between worktrees, so that each one compiles and
writes only this repository's crates.

`scripts/seed-target [--save]`

Without arguments, run it in a new worktree before the first build. It takes the
dependencies kept in the main checkout's `target`. `--save` replaces those with
the ones of this worktree; run it after a full `scripts/check` when `Cargo.lock`,
`flake.lock` or the build profiles changed. Nothing needs to be built in the main
checkout.

To move build output to another disk, make the main checkout's `target` a
symbolic link and run `git config sf.targetDisk FOLDER` in that clone, where
`FOLDER` is a folder on that disk. `scripts/check` and `scripts/seed-target` then
stop when `target` is on another disk or the folder is missing, for example
because the disk is not mounted; without the setting they check nothing. Never run `cargo clean` there: it
deletes the link, keeps the files, and the next build writes to the wrong disk.
Empty the folder behind the link instead:

```sh
find "$(readlink -e target)" -mindepth 1 -delete
```

The libraries are hard links when both places are on the same mount, and copies
otherwise.

Worktrees build without incremental compilation, which only pays off when the
same tree is rebuilt many times. Set `CARGO_INCREMENTAL=1` to turn it on.

## `scripts/measure-writes`

Shows how many bytes a command writes to disk.

`scripts/measure-writes [--label TEXT] [--unit USER_UNIT]... -- COMMAND`

It runs the command in its own cgroup, waits until everything is on disk and
prints one line: bytes written to solid-state and to hard disks, bytes written
by the units, bytes the whole machine wrote to swap partitions meanwhile (zram
is memory and does not count; other programs' swapping does), the peak memory of
its programs including files on tmpfs, the peak size of `TMPDIR` (0 when that is the shared `/tmp`), the time and
the exit code. Add `--unit` for each systemd user unit whose writes belong to
the command, such as a database server. Its counters cover what the unit writes
during the command.
It needs cgroup v2 and a systemd user session.

## `scripts/remove-worktree`

Deletes a finished worktree together with its build output.

`scripts/remove-worktree PATH`

It refuses the main checkout, a worktree with uncommitted or untracked files, and
one whose commits are neither pushed nor already part of `origin/main` (squash
merges count). The branch itself is kept.

## `scripts/with-tmpdir`

Runs a command with a temporary directory of its own, `/tmp/sft-*`.

`scripts/with-tmpdir COMMAND`

The directory is deleted when the command ends, fails or is interrupted, together
with any process that still uses it. If the run itself is killed, the next run
deletes it. Nothing else in `/tmp` is touched. `scripts/check` runs the tests this
way.

## `scripts/measure-tests`

Shows how much each group of tests writes, and where.

`scripts/measure-tests [--only TEXT]`

It runs every test binary on its own and prints what it wrote to `TMPDIR`, to
`target/` and through the test Postgres, and the peak size of `TMPDIR`. The VM
tests count when the `SF_TEST_FC_*` variables are set.
