# Upstreams we follow

Projects we copy files or ideas from. Each entry says what we took, where it lives here, and the upstream revision we last read. When an upstream moves, read what changed since that revision, decide what to bring over, and update the entry in the same pull request.

To see what changed: `gh api repos/OWNER/REPO/compare/LAST_REVIEWED...HEAD --jq '.commits[].commit.message'`, then read the paths named under "Watch".

## Berry

- **Repository:** <https://github.com/turing-machines/berry> (Apache-2.0)
- **Last reviewed:** `292a08a9cee7`, 2026-12-17
- **What it is:** a runtime for agents with persistent sessions, permission and budget checks before every call, and recovery after restarts.
- **Relation:** ideas only. No code is copied and it is not a dependency: its runtime overlaps with our control plane, and it isolates with process sandboxes where we use microVMs.

| Idea | Where it lands here | State |
|---|---|---|
| An idle session costs almost nothing: a waiting session is saved state, not a running process (they report about 42 KiB per waiting session, with in-memory history and a simulated provider). | Suspend idle computers to disk and resume on the next prompt; baseline in `docs/research/08-scale-baseline.md`. Our unit is a microVM with a coding agent, so the comparable target is memory per *suspended* session. | Baseline measured (#213); recovery measured (#250) |
| A published table of what survives each failure: client disconnect, lost reply, restart, deploy, cancellation. | The kill tests in the scale baseline, then a "What survives" section in `docs/architecture.md`. | Kill tests rerun and table in `docs/architecture.md` (#250); restarts and microVM deaths measured |
| An external action whose result is not known is recorded as `unknown` with a receipt and is never retried blindly. | Server-side pull request creation and other boundary actions (decision 25). | Built (#230) |
| A session in flight stays pinned to the version of the package it started with across deploys. | Environments and image upgrades. | Not started |
| Evaluations with a hard spend ceiling, and a compare command. | `bench/`. | Not started |
| Each capacity number is published with its method, date, hardware and caveats. | Every number in `docs/research/` and benchmark reports. | Adopted |
| Immutable history: what ran, with what, is recorded once and cannot be rewritten. | Session manifests and a hash-chained, append-only audit log (decision 35). | Planned |

**Watch:** `docs/content/performance.md`, `docs/content/recovery.md`, `docs/content/sessions.md`, `docs/content/calls.md`, `runtime/README.md`, `bench/`.

## Firecracker guest kernel configuration

- **Repository:** <https://github.com/firecracker-microvm/firecracker> (Apache-2.0)
- **Last reviewed:** `f82c0bd0f0a7` (tag `v1.15.1`)
- **Relation:** files copied. `nix/guest-kernel/` holds Firecracker's CI configuration for the 6.1 guest kernel and its fragments, with one change (`CONFIG_FUSE_FS=y`); see `nix/guest-kernel/README.md`.

**Watch:** `resources/guest_configs/` on each Firecracker release we move to. Copy the new files, reapply the one change, and run the gated microVM tests.
