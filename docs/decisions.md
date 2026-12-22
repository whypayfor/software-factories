# Decisions

Product and architecture decisions made on 2026-12-15, in the order they were taken. Change one by editing this file in the same pull request that changes the code.

| # | Question | Decision |
|---|---|---|
| 1 | Product shape | Open source and a hosted multi-tenant service, from the same code, from day one. |
| 2 | Isolation bar | MicroVM required on hosted shared capacity. Self-hosters without KVM may opt into a lower-isolation backend, flagged as such. |
| 3 | Unit of work | A session is an agent doing work on a computer. A PR is one workflow, not the target. All entry points are in scope. |
| 4 | Workload scope | Linux, terminal and headless browser in v1. GUI desktop later. |
| 5 | Tenancy | Instance → Org → Project. Teams are groups, not a nesting level. |
| 6 | Inference | Built-in gateway. Orgs bring their own keys; the instance can also offer platform keys. Computers only hold session tokens. |
| 7 | Billing | Usage ledger, budgets and credit balances now. Payments later. |
| 8 | Auth | Built-in accounts, GitHub and Google OAuth, generic OIDC, API keys, service accounts. SAML and SCIM later. |
| 9 | Backend shape | One Rust binary with roles; Postgres is the only required dependency. Storage goes through traits so the event log, bus and queue can move out later. |
| 10 | Self-hosted runtime | Firecracker driven directly, with our own guest agent over vsock. gVisor fallback for hosts without KVM. Not BoxLite. |
| 11 | Harness | ACP at the sandbox boundary. OpenCode is the default first; our own thin Rust harness replaces it at benchmark parity. |
| 12 | Worker model | Outbound-only node agents for every pool, with heartbeats and a lease. |
| 13 | AWS | The same node agent on an autoscaled EC2 fleet (Graviton metal for arm64, Intel nested-virt for x86_64). Lambda MicroVMs is a later optional backend. |
| 14 | Secrets and egress | Per-node egress proxy with a host allowlist that injects credentials. Env-var secrets are an audited opt-in. |
| 15 | Persistence | A computer is its own object. Ephemeral and persistent differ only in retention. |
| 16 | Environments | Base (our Nix-built default or any OCI image) + optional flake or package list + setup script → snapshot. Nix store delivered as read-only block devices: shared public base plus per-environment closure; builds in builder VMs; per-org caches. |
| 17 | Frontend | One React SPA (Vite, TanStack Router and Query, Tailwind, shadcn/ui, xterm.js) with user and admin areas, embedded in the binary. Types generated from OpenAPI. |
| 18 | License | Apache-2.0 for everything. |
| 19 | Surface order | API and CLI → web UI → GitHub App → Slack → automations. |
| 20 | Permissions | Permission strings bundled into four built-in roles. Agent policy cascades instance → org → project → session and can only tighten. |
| 21 | Build process | GitHub epics and issues; one worker per issue in its own worktree; pull requests gated by CI and reviewed before merge. |
| 22 | First milestone | Local single-node slice: `sf run` boots a Firecracker microVM, runs OpenCode through the gateway, streams events, enforces a budget. |
| 23 | Name | `sf` CLI, `sf-*` crates, `SF_*` environment variables. |
| 24 | Session state | The control plane owns the transcript as a sequenced log. Computers are checkpointed and replaceable. |
| 25 | Autonomy | Agents never ask inside their own computer. Approvals apply at the boundary: pushes, credentialed writes, write-capable MCP tools. |
| 26 | Pools | Owned by the instance (shared) or an org (private). Nodes carry labels; the scheduler matches requirements to them. |
| 27 | Spend | One inference key for development. Benchmarks run as replay tests and a cheap-model smoke tier until a budget is set. AWS credentials only when the AWS epic starts. |
| 28 | Benchmarks | Python adapter for Harbor under `bench/`, isolated from the Rust workspace; run on demand, not in the default test suite. |
| 29 | Secret isolation | Secrets never enter a computer. The node's egress proxy attaches them to requests for the hosts each secret is bound to, terminating TLS with a per-node certificate authority the computer trusts. No environment-variable secrets. Revisit case by case when a tool cannot work this way. Model provider keys already work like this through the gateway. Known limit: a bound host that echoes request headers back in its responses shows the secret to the computer, so bind secrets only to hosts that do not. |
| 30 | Goal orchestration | The orchestrator is an agent people talk to; tasks, agents and pull requests are records the control plane owns. The orchestrator's tools ask the server to change them, and the server enforces limits and writes the audit log. Built board first, orchestrator second. See [design/goals.md](design/goals.md). |
| 31 | Where goal agents run | Chosen per agent by whoever starts it: a fresh computer, or the goal's shared computer with a working directory of its own. The goal sets the default. |
| 32 | Goal environment | A prebuilt image, no build step. The orchestrator decides which repositories to work on. |
| 33 | GitHub access | A GitHub App. The control plane mints short-lived installation tokens and the node's proxy attaches them; the computer never holds one. Pull requests are opened by the server on an agent's request. |
| 34 | Goal files | A per-goal file store in the `BlobStore` (S3-compatible), mounted in every computer of the goal and outliving them. |
| 35 | Reproducibility and audit | Every session stores an immutable manifest of exactly what it ran with (software revision, image and kernel digests, agent and version, model, policy, instructions digest, computer spec). The audit log is append-only at the database level and hash-chained per organisation so tampering is detectable. An external action whose result is not known is recorded as `unknown` with its receipt and never retried blindly. Every published measurement carries the revision, configuration and hardware that produced it. |
| 36 | Model providers | Decision (2026-12-18): model providers are set up once for the installation by an instance admin, who then says which organisations may use each provider and which of its models. Organisations no longer hold their own provider credentials. |
| 37 | Default computer memory | Decision (2026-12-20): the default stays at 2,048 MiB. On five benchmark tasks with a real model, peak guest use was 562 to 766 MiB at 1, 2 and 4 GiB; 1 GiB sits at the edge of the rule (p95 peak 74% of the size) and 2 GiB passes at 34%. See [research/08](research/08-scale-baseline.md), "Guest memory by computer size on real tasks". |
| 38 | Free page reporting | Decision (2026-12-20): free page reporting is on by default. On the 5-minute workload, Firecracker CPU rose 0.004% and wall time 0.57%, while settled host memory for a 2 GiB computer fell from 1,255 MiB to 318 MiB. Turn it off with `--free-page-reporting false` or `SF_NODE_FREE_PAGE_REPORTING=false`; snapshots restore the balloon state the computer booted with. See [research/08](research/08-scale-baseline.md), "Free page reporting and reclaim with a long workload". |
| 39 | Memories | Decision (2026-12-21): agent memories are explicit and stored in Postgres at user and organisation scope, with an instance and an organisation switch. They are delivered to agents by the `/memory/mcp` tools `memory_search` and `memory_save`, never placed in session instructions, and their text is never logged or written to audit details. Agents save personal memories only for a session created directly by that person, at most 30 per session per rolling hour, and only when memories are enabled. See [research/12](research/12-agent-memories.md). |
| 40 | Personal nodes | Decision (2026-12-21): a person's own computer runs as a personal node in their own personal pool. It is preferred for that owner's own computers when it is online and has room, is never used for anyone else's computers, and falls back to shared nodes otherwise. MicroVM isolation applies unchanged. See [research/11](research/11-desktop-app-local-node.md). |
| 41 | Organisation digest | Decision (2026-12-21): the organisation digest reads shared goals' metadata only, is off by default, is produced by one capped agent session and replaces its previous output. Its output is organisation memories, so every member can read it, including about shared goals they are not a member of; the switch that enables it must say so (2026-12-22). |
| 42 | Goal runs | Decision (2026-12-22): a repeating goal is a goal with schedules, each firing is a run, and the previous run's summary is the orchestrator's memory between runs. |
