# Architecture

Software Factories runs AI agents on computers it provisions. A **session** is one agent doing work on one **computer**; a pull request is one possible outcome among files, reports and messages. The same code serves a self-hosted install and a hosted multi-tenant service.

The decisions behind this design are recorded in [decisions.md](decisions.md). The research they rest on is in [research/](research/).

## Processes

```text
                 users, CLI, web UI, GitHub, Slack
                               │ HTTPS (REST + SSE)
┌──────────────────────────────▼───────────────────────────────┐
│ control plane: `sf server`                (crates/sf-server) │
│   api · scheduler · session orchestration · node hub         │
│   inference gateway                       (crates/sf-gateway)│
│   Postgres (crates/sf-db) · blob storage                     │
└──────▲───────────────────────────────────────────▲───────────┘
       │ node link: WebSocket,                     │ HTTPS, session token
       │ dialled by the node                       │ (model calls)
┌──────┴────────────────────────────────┐          │
│ node agent: `sf-node`  (one per host) │          │
│   ComputeBackend (Firecracker, …)     │          │
│   egress proxy                        │          │
│  ┌──────────────────────────────────┐ │          │
│  │ computer (microVM)               │ │          │
│  │   guest agent: `sf-guest` ◄──────┼─┼ guest link (vsock)
│  │     └─ ACP agent (OpenCode) ─────┼─┼──────────┘
│  └──────────────────────────────────┘ │   via the egress proxy
└───────────────────────────────────────┘
```

- **Control plane.** One binary, `sf`, with roles (`api`, `gateway`, `scheduler`) that run in one process for self-hosting or as separate, horizontally scaled processes. Postgres is the only required dependency.
- **Node agent.** Runs on every host in a pool. It dials out to the control plane and never accepts inbound connections, so hosts behind NAT work. It creates computers through a `ComputeBackend`.
- **Guest agent.** Runs inside every computer. It serves exec, terminals, files and port forwards, and it launches the agent harness and speaks ACP to it.
- **Agent harness.** Any Agent Client Protocol agent. OpenCode is the default; our own Rust harness replaces it once it matches OpenCode on the nightly benchmark.

## Crates

| Crate | Kind | Responsibility | May depend on |
|---|---|---|---|
| `sf-core` | lib | Ids, principals, permissions, policy, computer and session models, storage traits. No I/O. | nothing internal |
| `sf-proto` | lib | Node link and guest link messages and framing. | `sf-core` |
| `sf-compute` | lib | `ComputeBackend` trait; in-memory fake backend. | `sf-core` |
| `sf-db` | lib | Postgres migrations and implementations of the storage traits. | `sf-core`, `sf-proto` |
| `sf-gateway` | lib | Model provider adapters, session tokens, budget checks, metering. | `sf-core` |
| `sf-server` | lib | HTTP API, auth, scheduler, session orchestration, node hub. | all libs above |
| `sf-firecracker` | lib | `ComputeBackend` for Firecracker and jailer. | `sf-core`, `sf-compute` |
| `sf-node` | bin | Node agent. | `sf-core`, `sf-proto`, `sf-compute`, `sf-firecracker` |
| `sf-guest` | bin | Guest agent. Statically linked (glibc). | `sf-core`, `sf-proto` |
| `sf-cli` | bin `sf` | `sf server …` and the API client commands. | everything except `sf-guest` |
| `sf-desktop-core` | lib | Desktop shell core: loopback proxy, saved instance list and credential store. | nothing internal |

A crate must not depend on anything outside its "may depend on" column. `sf-guest` in particular stays small: it ships inside every computer.

The Windows desktop app lives in `apps/desktop/src-tauri` as a standalone Tauri 2 crate excluded from the root workspace, because Tauri needs system WebView libraries the Linux workspace build must not require. It starts `DesktopProxy` from `sf-desktop-core` over the bundled `web/dist` files, keeps instance tokens in the Windows Credential Manager under the `sf-desktop` service, and stores `instances.json` in the app data directory. The page runs behind the loopback proxy with no Tauri capabilities or commands; links outside the proxy origin open in the system browser. The desktop app is unsigned for now and built by `.github/workflows/desktop.yml` into an NSIS installer.

## Tenancy and access

`Instance → Org → Project`. An org is the tenant and billing boundary. Projects own environments, secrets and sessions. Teams are groups of members used for role bindings and budgets; they are not a nesting level.

Every API action checks one `Permission` (`sf_core::authz`). The four built-in roles (Owner, Admin, Member, Viewer) are bundles of permissions bound to a user, team or service account at org or project scope. API keys carry a subset of their owner's permissions. Handlers receive an `AuthContext` and call `ctx.can(permission, project)`.

**Agent policy** (`sf_core::policy`) is one document per level: instance, org, project, session. Levels merge with `Policy::narrow`, which can only tighten. The merged policy is frozen on the session at start.

Agents are never interrupted for actions inside their own computer. Approvals apply only to actions that leave it: git pushes, credentialed writes through the egress proxy, and write-capable MCP tools.

## Computers

A computer is a first-class object with its own lifecycle:

```text
Pending → Creating → Running ⇄ Paused
                        │  ▲
                        ▼  │
              Suspended / Stopped → Destroyed          (any state → Failed)
```

Ephemeral and persistent computers differ only in `Retention`. A node advertises `BackendCapabilities`; the scheduler places a `ComputerSpec` on a node whose capabilities, labels, free capacity and isolation level satisfy it. Hosted shared pools only run `IsolationLevel::MicroVm`.

`ComputeBackend` covers lifecycle only. All interaction goes through the guest agent over `connect_guest`, so the guest protocol is implemented once for every backend.

**Pools** group nodes. A pool belongs to the instance (shared capacity) or to one org (private capacity, including an org's own hosts attached to the hosted service). A **personal pool** belongs to one person in one org and is named `personal-<user id>`; a node that joins it is that person's personal node. A person creates a 15-minute one-time join token with `POST /v1/me/personal-node/join-token`, reads their node and preference with `GET /v1/me/personal-node`, toggles the preference with `PUT /v1/me/personal-node`, and removes the node and pool with `DELETE /v1/me/personal-node`; `GET` and `PUT /v1/instance/personal-nodes` control the instance switch for instance admins. Pending computers created by a person prefer that person's online, preferred personal node when it qualifies for the spec, and otherwise fall back to their own shared pool; a personal node is never chosen for another person's, a service account's or a minion's computer, is never chosen when the instance switch is off, and an `sf-node` that tries to connect as a personal node while the switch is off is refused at the node link. The computer's `pool_id` stays its shared pool, so resumes, restarts, adoption and lost-node handling keep using its assigned node and never move it to anyone else's. Node removal fails its live computers like node loss.

**Environments** define what a fresh computer contains: a base (our Nix-built default image or any OCI image), an optional flake or package list, and a setup script. A build runs in a builder computer and produces a snapshot; new computers boot from the latest one. Nix store paths are delivered as read-only block devices: a shared public base plus a per-environment closure, never the host's whole store. Computers boot the Linux 6.1 kernel built in Nix (`nix/guest-kernel`) from Firecracker's CI guest config with `CONFIG_FUSE_FS=y` added.

**Suspended computers.** A persistent computer whose sessions are ended or idle for its `idle_suspend_secs`, with no queued start or prompt job, no open tunnel and, when it has no live session, no tunnel or Files API activity for that long, is suspended to a full memory snapshot. The suspender checks that the node is connected and reports `memory_snapshot`, sends `StopComputer { mode: Suspend }` with a timeout longer than the node's 60-second busy window, and runs candidates concurrently so one slow suspend does not hold up the others. A node answering `computer busy` or `not enough disk to suspend computer` leaves the computer running and is retried no sooner than half its idle limit later. A successful suspend sets `computers.suspended_at` and records `computer.suspended` with `idle_secs` and `duration_ms`. After the snapshot record is written, Firecracker exits and the previous memory file is removed, the node punches holes for runs of zero 4 KiB pages in the new memory file in a blocking task, keeping its apparent size; a failure is logged as a warning and the suspend still succeeds. Prompts, tunnels, Files API calls and goal agent starts wake the computer through `ensure_running`, which reattaches active sessions to the resumed guest link; if a prompt job or tunnel arrives while a suspend is in flight the suspender wakes the computer after the suspend completes, and a node report of `suspended` never ends sessions. Tunnel opens and closes and Files API calls update `computers.last_activity_at`. Idle goal agents still end at 30 minutes while their computer is suspended because ending a session needs no wake.

**Computer state periods.** A trigger on `computers` keeps one row per `running` or `suspended` interval in `computer_state_periods`, closing the open period and opening a new one when the state really changes, using `clock_timestamp()` so a transaction that waited on the row lock still records the correct boundary; other states count as neither and ending a period happens on destroy, crash or node loss. The backfill opens a period at migration time for computers already running or suspended because earlier time was never recorded. Computer responses expose `active_compute_ms`, `suspended_ms` and `suspended_at` over the computer's whole life, session responses expose `cost_micros` and `active_compute_ms` clipped to `[created_at, COALESCE(ended_at, now())]`, and goal counts, the current run and goal run responses expose `active_compute_ms` over the whole life of the goal's computers or over each run's window. Computer, session and goal durations are `null` when an involved computer started before recording and has no periods; a run is `null` only when it opened before recording began (`goal_runs.compute_recorded`). Sessions without a computer are `null`, while goals and runs with no computers are `0`.

**Free page reporting.** Cold boots configure a virtio-balloon device with free page reporting so the guest returns freed pages to the host; snapshots restore the balloon state the computer booted with, so a resume never adds or changes the device. It is on by default and is turned off with `--free-page-reporting false` or `SF_NODE_FREE_PAGE_REPORTING=false`.

**Secrets** never enter a computer. Each secret is bound to hosts; the node's egress proxy attaches it to requests for those hosts and to no others. For HTTPS it terminates TLS with a per-node certificate authority that the computer is set up to trust, only for hosts that have a secret; every other connection is tunnelled untouched. The control plane sends a computer's secrets to its node in `SetComputerSecrets`; the node holds them in memory only and reports each use for the audit log. Secrets exist at three levels (personal, organisation, minion), and a minion's secret overrides an organisation secret of the same name. Goal computers in an organisation with a linked, unsuspended GitHub App also receive short-lived installation tokens: the control plane mints them, caches one per installation in memory only, and never stores or logs them. The App's token is delivered as a basic-auth rule for its git host (`x-access-token`) and a bearer rule for its API host; personal, organisation and minion secrets bound to either host are dropped for that goal computer. Tokens are refreshed before expiry and the rules are re-sent to every running goal computer of the organisation, and removed immediately on unlink or suspension. When a goal computer reaches `Running`, the server writes `/etc/gitconfig` with the App bot's commit identity and an empty credential helper; this is not a credential.

**Network.** A microVM has no network interface. Local listeners in the guest carry everything over vsock: `127.0.0.1:7080` reaches the inference gateway (`GATEWAY_VSOCK_PORT`), and `127.0.0.1:3128` is an HTTP forward proxy (`EGRESS_VSOCK_PORT`) that the guest agent sets as `HTTP_PROXY`/`HTTPS_PROXY` for every process it starts. The node's egress proxy applies the computer's `EgressPolicy` by host name, and always refuses destinations that resolve to loopback, private, link-local or otherwise non-public addresses. The guest agent sets `GIT_TERMINAL_PROMPT=0` for every process it starts, so git fails fast instead of prompting. Every goal computer also dials `GOAL_FILES_VSOCK_PORT` on its node, where the guest's FUSE mount at `/goal` is relayed to the control plane's goal file routes through an on-disk chunk cache shared by the node's computers.

## Sessions and events

The control plane owns the transcript. Every event gets a gapless per-session `seq` when it is stored (`EventStore::append`). Clients read with `after_seq` and can reconnect without loss.

Every session also has an immutable manifest in `session_manifests`. Its requested half is written in the same transaction that creates the session and records the control-plane version and git revision, model, agent, frozen policy, SHA-256 of the standing instructions (never their text), computer spec, who it runs as and who asked, and any goal, role and task. Its resolved half is written once when the session's agent first starts from what the node and guest report: node id and agent version, kernel, root filesystem and agent image SHA-256 digests, resolved OCI digest, guest agent version, and the ACP agent name and version from `initialize`. When the resolved half is written, `sha256` is set to the SHA-256 of the compact canonical JSON (object keys sorted recursively) of `{"requested": ..., "resolved": ...}`. A later start that reports different values never rewrites the manifest; it records `session.environment_changed` with the differing keys. The manifest is available at `GET /v1/sessions/{id}/manifest` with the same authorisation as the session, and `sf sessions manifest <id>` prints it.

The audit log is append-only at the database level and hash-chained per organisation; the sealer, canonical encoding, verification endpoint `GET /v1/audit/verify`, head anchor `GET /v1/audit/head` and `sf audit verify` are described in [audit.md](audit.md).

A minion session's standing instructions travel with `StartSession` and are given to that session's agent only through a per-session file named in its OpenCode process configuration, removed when the session ends.

```text
ACP agent ──stdio──► sf-guest ──guest link──► sf-node ──node link──► control plane
                     numbers events             relays                 append → seq
                     with local_seq                                    publish wake-up
                     buffers until acked ◄────── EventsAck ◄────────── ack local_seq
```

- Delivery from the guest is at least once. The control plane deduplicates on `(session_id, local_seq)`.
- `message.delta` events are live-only: they travel as unsequenced `SessionLive` messages, are fanned out through the `EventBus` and are never stored or resent. Whole messages, tool calls and usage are stored.
- `model.usage` events come from the gateway, which is the only trusted source of token counts and cost.
- Tool output over 64 KiB is stored in the `BlobStore` and referenced from the event.
- If a node's heartbeats stop for longer than its lease, its computers are marked failed and their sessions end. Lost computers are not restored from snapshots on another node; snapshot save and restore is not built. A node agent that restarts on the same host and state directory adopts its live microVMs, and the control plane re-attaches their sessions.

## What survives

The table records what survives each failure today. Restarts and microVM deaths were measured by the kill tests in [research/08-scale-baseline.md](research/08-scale-baseline.md), which kill processes with `SIGKILL` on one host and start them again with the same database and node state directory; no real model was contacted.

| Failure | What survives | What is lost today | Where it was measured |
|---|---|---|---|
| Control plane restart | All 25 / 25 sessions (20 idle and 5 mid-turn) were usable again with no user action; all 25 transcripts were sequence-contiguous from 1 with no missing or duplicate sequence numbers, no duplicate run terminals and no incomplete runs; the 5 mid-turn slow turns finished `run.completed`. | Nothing was lost in the stored transcripts or in-flight turns in this test. Prompts sent while the control plane is down and client reconnects were not tested. | `docs/research/08-scale-baseline.md` kill tests (control-plane scenario, first run and "After node recovery (#239 to #242)": 25 / 25 usable both times). |
| Node agent restart | All 25 / 25 sessions (20 idle and 5 mid-turn) were usable again with no user action. The restarted node adopted all 25 live Firecracker microVMs from its state directory (`25` adoption lines, `0` cleanup lines, 25 Firecracker processes alive), the control plane re-attached the sessions, all 25 transcripts passed the checks, and all 5 mid-turn slow runs ended `run.completed` with `stop_reason: end_turn`. | Nothing in these 25 sessions or their stored transcripts in this test. Guest-link connections are cut, so running terminals, exec, port forwards and file sessions are lost and clients must reconnect or open new ones; in-flight gateway and egress byte relays are cut; secret use counts not yet reported can be up to one report interval behind, and prompts sent while the node is disconnected wait. | `docs/research/08-scale-baseline.md` "After node recovery (#239 to #242)" (node-agent scenario: 25 / 25 usable and survived, against 0 / 25 in the first run). |
| MicroVM death | The crashed computer keeps its disk and is restarted by the control plane, at most three times in a rolling hour, with secrets and GitHub token rules delivered again before its active sessions resume. The interrupted run, if any, ends with `run.failed` (`computer stopped unexpectedly during this turn; changes made in the turn may be incomplete`) and is not retried; active sessions resume their agent over ACP with `next_local_seq` continuing from the stored high-water mark, recording `session.resumed` before the restarted agent's `session.started`. In the gated test, an idle session's second prompt completed after its Firecracker was killed with `SIGKILL`; the transcript was contiguous from 1 with no duplicates and contained one `session.resumed`. Other sessions on other computers are unaffected; the earlier kill test's 24 / 25 surviving sessions stayed usable. | Processes in the microVM and its in-memory state, unflushed file writes, and events the guest produced but the control plane had not stored; the interrupted turn is not retried (decision 35), and the inbox shows it `failed`. If the guest refuses to resume, the session ends `failed` with the guest's message and no fresh agent starts. A fourth crash within an hour fails the computer and ends its sessions with `crashed 3 times within an hour`. | `crates/sf-server/tests/firecracker_e2e.rs` (`killed_microvm_restarts_and_resumes_session_for_second_prompt`) and `docs/research/08-scale-baseline.md` "After crash recovery (#252 to #255)" kill tests (Firecracker idle-session and mid-turn scenarios: 25 / 25 usable and survived in both, against 24 / 25 before Part 2; the killed session resumed at 2.81 s and 2.52 s and completed its probe at 3.25 s and 4.65 s, with one `session.resumed`; the killed mid-turn open run ended with one `run.failed` carrying the fixed message). |
| Idle persistent computer suspended | The guest's processes, `/tmp`, files and agent conversation survive a full memory snapshot in the gated test (`persistent_computer_suspends_when_idle_and_resumes_for_second_prompt`), where the control plane suspended an idle persistent computer, its Firecracker process exited, `computer.suspended` was audited once, and a second prompt resumed the computer with the same agent conversation, a contiguous transcript, no `session.resumed` and one `computer.resumed` audit. In the measured 10-computer concurrent run, all 10 computers resumed to `running` with `computer.resumed` audited once each (231 ms p50 and 246 ms max from prompt to a working guest link for 2 GiB guests; 129 ms for the 8 GiB guest), and the first prompt after resume completed in 3.86 s p50 / 8.48 s max against 0.64 s p50 / 0.75 s max while running; 9 of the 10 resumed prompts were usable because one ended `run.failed` (`json-rpc error -32603: Internal error: OpenCode server is unavailable`). | Nothing is lost from the guest while it is suspended, but every suspended computer keeps its full apparent memory file on disk, with runs of zero pages punched to holes: measured 2,048 MiB apparent and 464 to 990 MiB allocated (plus a 25.7 KiB vmstate file) for a 2 GiB guest, and 8,192 MiB apparent and 569 to 1,107 MiB allocated (plus a 25.7 KiB vmstate) for an 8 GiB guest, while freeing 482.7 MiB of host `MemAvailable` (479.7 MiB Firecracker PSS) per 2 GiB computer and 653.0 MiB (678.1 MiB PSS) for the 8 GiB computer. A prompt whose agent fails on concurrent wake fails that run instead of retrying. | `bench/scale/results/2026-12-20-suspend.json`, `docs/research/08-scale-baseline.md` "Suspend and resume (#263 to #269)" and `crates/sf-server/tests/firecracker_e2e.rs` (`persistent_computer_suspends_when_idle_and_resumes_for_second_prompt`). |
| Host reboot | Only the control plane's stored transcripts survive, remaining gapless and duplicate-free in event `seq`; no live microVM does. | Every computer on the host and its in-memory and disk state. Every computer record has the previous boot id, so the restarted node treats each computer directory as dead, removes it, and reports no computers; the control plane marks the missing computers `failed` with `lost: not present on node after reconnect` and ends their sessions. Restoring from disk or snapshot is not built. | Not directly measured by a kill test; the boot-id adoption check and node-loss behaviour are described in `docs/research/09-recovery-and-suspend.md` Part 1. Stored-transcript survival after the control-plane and node kills was measured in `docs/research/08-scale-baseline.md`. |

## Goals

A **goal** is shared outcome-level work owned by a project. It has members, a board of numbered tasks with dependencies, and agent sessions that work on those tasks under limits on concurrent agents and total spend. A private goal runs as its creator; a shared goal runs as its minion, with the person who asked recorded as the requester. People talk to the goal in one shared thread; the first message creates the goal's orchestrator session, which coordinates on the board and starts task agents. Agents run either on a fresh ephemeral computer destroyed when the session ends or on the goal's persistent shared computer with a working directory per session. Goal agents stay idle rather than ending after a turn; the server stops them on request, on failure, or after 30 minutes idle, and closing a goal ends its orchestrator and agents. They reach the board through an MCP endpoint on the gateway at `/goal/mcp`, and a background deliverer sends queued messages and wake-ups to the goal's idle orchestrator as one prompt. The records, permissions, tools and limits are described in [design/goals.md](design/goals.md).

Every goal also has a file store: names, versions and quotas are rows in Postgres, contents are immutable objects in the `BlobStore`, and a periodic garbage collection job removes released objects after an hour and never-committed uploads after a day. People reach it through `/v1/goals/{id}/files`; nodes reach it under `/v1/node/computers/{computer_id}/goal-files/` using the node credential as a bearer token, for computers they host that belong to a goal. Web downloads stream through the control plane, while node object reads redirect to a presigned GET when the blob store supports presigning.

Agents push branches through the proxy and ask the server to open pull requests with `pull_request_open`; people can ask through `POST /v1/goals/{id}/pull-requests`. The server checks the installation and repository, mints a token scoped to that repository with only `pull_requests: write` (never the computers' token), writes the record as `opening` with a request id and body before calling GitHub, and records the result. A timeout, lost connection or 5xx leaves the record `unknown` with what was sent; it is never retried blindly, and a reconciler looks once a minute, marking it `open` if a pull request for that head exists or `failed` after two empty looks. A control-plane poller per installation reads state, merged, draft, review decision, head commit and check rollup with one GraphQL `nodes(ids:)` query every 60 seconds while any tracked pull request is open or unknown, backs off under 10% rate-limit remaining and on errors, queueing wake-ups for the orchestrator when something changes. `GET /v1/goals/{id}/pull-requests` lists them and `POST /v1/goals/{id}/pull-requests/{pr}/refresh` polls one now; tokens are never stored, logged or returned.

Agents and the orchestrator report things a person must see with `issue_create` and `issue_comment`. The server checks the installation and repository, mints a token scoped to that repository with only `issues: write` (never the computers' token), records each successful call in `goal_github_issues`, and limits a goal to 20 issues and 100 comments in any rolling 24 hours; a timeout, lost connection or 5xx returns an unknown outcome with no record.

Goals also have schedules: saved prompts attached to one goal that can fire on a five-field UTC cron expression, from an external webhook, or when something happens in a GitHub repository. A time-based firing queues a `schedule` wake-up with text `[schedule "<title>"] <prompt>`; a webhook firing appends the request body as labelled external data, truncated to 8,000 characters when it is valid UTF-8 and omitted when binary; a GitHub firing appends the event kind, repository, number, truncated title, author and URL, or for a failed default-branch check run the branch, commit, failed check names and URL, never an issue or pull request body. Each firing appears in the goal thread as a `schedule` entry carrying the schedule id and title, and starts the orchestrator when none is live as the schedule's creator. A runner started with the control loops ticks every 15 seconds and claims due schedules with `FOR UPDATE SKIP LOCKED`, recording each run in `goal_schedule_runs` and moving `next_run_at` to the next occurrence after now; missed occurrences while the server was down are not replayed. A GitHub poller loops every 120 seconds over enabled schedules on active goals, checks installation access and repository coverage, records a baseline cursor without firing old events on its first pass, then fires new issues, pull requests and failed default-branch head checks oldest first at most five per schedule per pass, leaving failed lookups and access refusals for the next pass without recording a run. `POST /v1/hooks/{token}` fires a schedule without a session or API key: the token is 32 random bytes shown as unpadded URL-safe base64 once, only its SHA-256 hash is stored, unknown tokens answer 404, disabled schedules answer 409 `{"error": "schedule_disabled"}`, bodies over 16 KiB answer 413, and accepted requests are limited to one per schedule per 60 seconds (429 with `Retry-After` otherwise) before returning 202 with the run outcome. Overlap with an undelivered previous firing, the goal's spend limit and a paused or done goal skip a firing; only cron-triggered runs count consecutive misses, with five misses disabling the schedule until it is enabled again, and a delivered run of any trigger resets the count. A delivered firing opens a numbered run on the goal: if the open run still has work going on, a schedule or manual firing is skipped with `skipped_running` (not counting as a miss) while a webhook or GitHub event joins the open run; an open run with nothing going on is closed `unfinished` before the next run opens. Tasks created while a run is open carry its run id, and the orchestrator finishes it with `run_finish`, recording `done` or `needs_person` with a summary and Markdown report. The next opening firing's `[schedule "…"]` message says `Run <number>.` after its tag, then the previous finished run's number, date and summary. The goal's `max_run_cost_micros` limits each run separately: agent starts are refused at the limit, and the schedule loop stops the goal's live agents, cancels its orchestrator turn and closes the run `limit_reached` while the goal stays active. Setting a goal done or archived closes its open run `unfinished`; pausing leaves it open. `GET /v1/goals/{id}/runs` pages runs newest first with `before` and `limit`, `GET /v1/goals/{id}/runs/{number}` returns one with its report and tasks, task responses carry `run_number`, and goal responses include `current_run`, `run_count` and `next_run_at`. Archiving a goal disables its schedules, and a creator who can no longer act in the organisation disables theirs. The orchestrator creates, lists, updates and deletes schedules through `schedule_*` tools, only when a person in the thread asked or agreed, and `board_read` includes a short schedule list, run and previous-run summaries, and each task's run number. `GET /v1/goals/{id}/schedules` lists schedules with their ten newest runs; `POST /v1/goals/{id}/schedules`, `PATCH` and `DELETE` on `/v1/goals/{id}/schedules/{schedule_id}`, `POST /v1/goals/{id}/schedules/{schedule_id}/run`, and `POST /v1/goals/{id}/schedules/{schedule_id}/webhook/rotate` create, edit, delete, run one now and replace a webhook URL. A schedule needs a cron expression, a webhook, or a GitHub trigger; turning a webhook on generates a token, and the create, update or rotate response that generated one carries its `/v1/hooks/<token>` path once. Tokens are never logged, audited or returned again.

## Inference gateway

Model providers are configured once for the installation by an instance admin, who records which organisations may use each provider and which of its models; every provider is instance-owned, with either `all_orgs` or per-organisation access rows, and an access row can allow all models or a listed subset. Organisations see only the providers and models they may use, through a read-only view, and may not hold their own provider credentials. A provider or model the organisation may not use is refused exactly like an unknown model, so one organisation cannot probe what another has. All provider changes are recorded on the instance audit chain.

Agents call models only through the gateway, using a token scoped to one session. The token stays valid for the session's life, and a token for a session that has ended, failed or been stopped is refused. Provider credentials never enter a computer. For each call the gateway:

1. authenticates the session token and loads the session's frozen policy;
2. checks the model against the policy, the organisation's provider access and the budget chain (session → principal → project → org);
3. forwards to the provider (Anthropic, OpenAI, Bedrock, any OpenAI-compatible endpoint), streaming the response;
4. records a `UsageRecord` and emits a `model.usage` event.

The gateway exposes the Anthropic Messages API and the OpenAI Chat Completions API, because those are what ACP agents speak. The same listener and gateway prefix also serve the goal board MCP endpoint at `/goal/mcp` and the memory MCP endpoint at `/memory/mcp`, authenticated with the same session token.

## Voice dictation

The server keeps one pinned voice dictation model manifest in `sf_server::voice` and serves its files from the instance's own origin. Files live under `<data-dir>/voice/<model-id>/<revision>/`, or directly in the directory named by `--voice-model-dir` or `SF_VOICE_MODEL_DIR`; the server never downloads them and checks each request that every manifest file exists as a regular file of the expected size. An instance setting controls whether dictation is enabled. Signed-in users read `GET /v1/voice` for the setting, installation status and manifest metadata with file paths; instance admins change the setting with `PUT /v1/instance/voice`, which records `instance.voice_updated` in the audit log when the value changes; and `GET` or `HEAD /v1/voice/model/{revision}/{file}` streams an allow-listed manifest file with an ETag, immutable private caching, a single byte range or `304` support, and `404` when dictation is off or the model is not installed.

## Memories

People and agents keep explicit memories in Postgres at two scopes: personal memories private to one person in an organisation, and organisation memories shared by its members. Text is trimmed to 1–2,000 characters, scanned for obvious credential shapes, checked for normalised duplicates and capped at 500 personal rows per person per organisation and 2,000 organisation rows per organisation; deleting a memory removes the row. Reading personal memories needs only a signed-in person, writing them needs `memories.manage_own`, reading organisation memories needs `memories.view` and writing them needs `memories.manage_all`. Both an instance switch (`instance_settings.memories_enabled`) and an organisation switch (`orgs.memories_enabled`) default to on; when either is off every memory route answers 409 `memories_disabled` while the settings routes still work. `/v1/memories` holds the caller's own memories, `/v1/organisation/memories` the organisation's, `/v1/memories/settings` reports both switches, and changes are audited as `memory.created`, `memory.updated`, `memory.deleted`, `memories.organisation_setting_updated` and `instance.memories_updated` without ever recording memory text. Agents reach memories through `/memory/mcp` on the gateway with the session token: `memory_search` ranks accessible organisation and personal memories with Postgres full-text search, and `memory_save` writes a personal memory for a session whose creator is a person, capped at 30 saves per session per rolling hour and recorded as `memory.created` with the session as actor. Sessions whose organisation has memories enabled start with a fixed server-written instructions paragraph telling the agent the tools exist and that results are reference data; memory text never enters instructions, logs or audit details. An organisation digest is off by default; when enabled with a model, a background runner wakes every 15 minutes and, for an organisation whose last run started more than 24 hours ago, starts one capped agent session from a prompt containing only metadata of shared goals active in the last 14 days (up to 40 goals, 30 tasks each and 20 pull requests each), never message text, task descriptions or file contents. The session runs as the organisation's default minion with `end_when_idle` and a 0.50 USD cap, sees only the `digest_publish` memory tool, and replaces the organisation's generated memories in one transaction with 1–40 entries plus up to 20 server-computed shared-repository links; generated rows do not count toward the organisation limit and cannot be edited. Runs are recorded in `memory_digest_runs`; a timeout after 30 minutes ends the session and fails the run, a skipped run with no qualifying goal removes the previous generated digest, failures keep it, and three consecutive failed runs turn the digest off. Settings are read and changed through `/v1/organisation/memories/digest` and a manual run started with `POST /v1/organisation/memories/digest/run`. See [research/12](research/12-agent-memories.md).

## Storage seams

Callers use the traits in `sf_core::store`, never Postgres directly:

| Trait | Postgres implementation | Why it is a seam |
|---|---|---|
| `EventStore` | partitioned `session_events` table | first thing to outgrow one database |
| `EventBus` | `LISTEN/NOTIFY` carrying wake-ups only | swap for NATS or Redis at scale |
| `JobQueue` | `FOR UPDATE SKIP LOCKED` | swap for a dedicated queue |
| `BlobStore` | local directory or S3-compatible | deployment choice; goal file contents live under `goals/{goal_id}/objects/{object_id}` |
| `UsageLedger` | append-only `usage_records` table | hot path of every model call |

Queries use `sqlx::query` and `sqlx::query_as` with runtime checking (no `query!` macros), so the workspace builds without a database. Tests that need Postgres read `SF_TEST_DATABASE_URL` and skip when it is unset.

## API

REST under `/v1`, JSON bodies, ids as prefixed strings (`ses_…`). Errors are `{"error": {"code": "…", "message": "…"}}`. Session events stream over Server-Sent Events at `GET /v1/sessions/{id}/events?after_seq=N`. Authentication is `Authorization: Bearer <api key or login token>`. The OpenAPI document is generated from the handlers and is the source for the web UI's types.

## Milestone 1

On one machine, with no web UI, AWS or GitHub:

```text
sf server                      # API + gateway + scheduler, against local Postgres
sf-node --join <token>         # Firecracker backend on the same host
sf run --env default "…"       # boots a microVM, runs OpenCode through the gateway,
                               # streams events, enforces a budget, leaves an artifact
```

It is done when that command works end to end with a real model key, a session survives the CLI disconnecting and reconnecting, and a session that exceeds its budget stops with `stop_reason: budget_exhausted`.
