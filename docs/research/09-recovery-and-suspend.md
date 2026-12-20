# 09: Recovery after failures and suspending idle computers

This is a design for four pieces of work, in the order they should be built. Each one follows from a finding in [08-scale-baseline.md](08-scale-baseline.md):

1. A node agent that restarts keeps its running microVMs.
2. A computer whose microVM died is started again from its disk.
3. Idle computers are suspended to disk and resumed when needed.
4. The memory defaults are decided from measurements.

It was written against revision `653bbfc` by reading the code. No microVM, server or benchmark was run for it. Facts about Firecracker and OpenCode come from their documentation and source, linked inline and listed under [Sources](#sources). Every number below is either quoted from 08 or a source, or named as something still to measure. None is an estimate.

## Summary

- **Part 1.** Today a node restart deletes the VMs that are still running (`recover_leftovers` in `sf-firecracker/src/backend.rs`). Instead, each VM gets a small record on disk with its Firecracker pid, the process start time, the host boot id and the Firecracker version. At start-up the node adopts every VM whose process is still the same one, rebinds its vsock listeners and reports it in `Hello`. The control plane then re-attaches every active session with a new attach-only command.
- **Part 1 also requires** that Firecracker no longer dies with the node. That means no `kill_on_drop`, its own process group, `SIGTERM` that detaches instead of killing, and `KillMode=process` under systemd. The guest must also treat a prompt with a known run id as already started, so a prompt retried across the restart is never run twice.
- **Part 2.** When Firecracker exits unexpectedly, or a VM is found dead at node start, the computer becomes a new `Crashed` state with its disk kept, instead of `Failed`. The control plane fails the turn that was in flight, without retrying it (decision 35), and boots the computer again, at most 3 times an hour. The guest then reopens the agent's conversation with ACP `session/resume`, which the OpenCode versions in use advertise. It numbers new events after the last stored one.
- **Part 3.** Firecracker 1.18 full snapshots, `clock_realtime` on load, stable per-computer file paths and a rule that a snapshot is restored at most once give suspend and resume of `Persistent` computers. A computer is suspended only when every session on it is idle, no tunnel is open and the VM's CPU is quiet. A wake-up happens in `handle_prompt`, in the exec and files routes, and when a goal starts an agent on its shared computer.
- **A gateway problem Part 3 cannot avoid.** The token is baked into OpenCode's configuration at launch and expires after one hour (`app.rs:399`). So a session resumed after an hour cannot call the gateway. This already affects any session older than an hour, and must be fixed before Part 3 ships.
- **Part 4.** Keep 2 GiB until measured. The data that decides it is peak and idle guest memory on the benchmark tasks at 1, 2 and 4 GiB, and post-workload host memory with and without virtio-balloon free page reporting, which Firecracker has supported since 1.14 and our guest kernel already has.

## What happens today

| Failure | What the code does | Where |
|---|---|---|
| Control plane restarts | The node keeps its guest links. Guests keep buffering events, and the node replays them after reconnecting. Nothing is lost (08). | `sf-guest/src/sessions.rs` buffer, `EventsAck` |
| Node agent restarts | `FirecrackerBackend::new` calls `recover_leftovers`, which kills every process whose command line contains a computer's `api.sock` and deletes the computer directory. `Hello` then lists no computers. `ControlEvents::reconcile_node` marks each expected computer `failed` with `lost: not present on node after reconnect` and ends its sessions. | `backend.rs:1010`, `main.rs:189`, `ingest.rs:629` |
| Node stops on `SIGTERM` or Ctrl-C | `main` calls `FirecrackerBackend::shutdown`, which kills every VM. Firecracker is also spawned with `kill_on_drop(true)`. The gated test `sigterm_stops_node_and_kills_firecracker` asserts this behaviour. | `main.rs:265`, `vm.rs:55`, `sf-node/tests/shutdown.rs:182` |
| Firecracker process dies | `spawn_watcher` sets the computer `Failed { reason: "firecracker exited unexpectedly" }`. The control plane ends its sessions (`end_reason`). The disk stays on the node until the computer is destroyed. The turn in flight is left open: `run.started` and the user message, with no terminal event (08). | `backend.rs:558`, `ingest.rs:95` |
| Node silent longer than the grace | After `node_loss_grace` (60 s, `sf-cli/src/server.rs:324`), `mark_node_lost` fails its computers and ends their sessions. | `ingest.rs:738`, `sf-db/src/computers.rs:465` |
| Idle computer | Runs indefinitely. `StopMode::Suspend` and `snapshot` return `Unsupported`, the capability says `memory_snapshot: false`, and nothing acts on `Retention::Persistent { idle_suspend_secs }`. | `backend.rs:811`, `:945`, `:241` |

---

## Part 1: a restarted node agent keeps its running microVMs

### What the node holds, and where each piece can come from

| State per computer | Where it lives today | After a node restart | Recover from |
|---|---|---|---|
| Firecracker process: pid, `tokio::process::Child`, monitor task, exit watch (`VmProcess`) | Memory (`ComputerEntry.process`) | Lost. The process itself keeps running after `SIGKILL`, because `kill_on_drop` only acts when the `Child` is dropped. | A record on disk: pid, start time from `/proc/<pid>/stat` field 22, and host boot id. Check against `/proc` and against `GET /` on the API socket, which returns the `--id` the VM was started with. |
| API socket `<state>/vms/<id>/api.sock` | Disk. Firecracker owns the listener. | Still served by the live Firecracker. | Reconnect to it. The path is derived from the id. |
| Lifecycle state, spec and resolved OCI digest | Memory (`ComputerEntry`) | Lost | The record on disk. The state is read back from `GET /` (`InstanceInfo.state`: Running or Paused). |
| Listeners for guest-initiated vsock ports 53, 54 and 55 (`VsockListener`, at `v.sock_<port>`) | Tasks in the node. The socket files remain after a crash, because `RemoveFileOnDrop` does not run. | Nobody accepts. A guest dial to the gateway, egress or goal files fails until the listener is rebound. | Remove and rebind at adoption. `VsockListener::start` already removes a stale file. |
| Guest link: one vsock connection to guest port 52 per computer, with stream ids, reader and writer tasks (`GuestConnections`) | Memory | Lost. The guest sees EOF and kills every process started over that link: exec, terminals, port forwards, file sessions (`shutdown_streams`, `sf-guest/src/server.rs:544`; test `dropping_client_kills_running_process`). Session agents keep running, because `SessionHost` outlives connections. | Reconnect lazily, as today (`GuestConnections::link`). Running terminals are gone and clients must open new ones. |
| Computer environment written to `/run/sf/computer-env.json` | Node inventory `computers.json` (`dispatch.rs` `InventoryEntry`) and the guest's tmpfs | Survives | Already reloaded (`load_inventory`) and rewritten when the link connects. |
| Capacity reservations | `computers.json` | Survive | Already reloaded. But `persist_inventory` uses a plain `std::fs::write`, so a crash during the write leaves an unreadable file, which `load_inventory` treats as empty. It must write a temporary file and rename it. |
| Egress policy (`EgressPolicies`) | Memory, inserted after `start` (`dispatch.rs`) | Lost. The proxy then refuses every request with "denied by egress policy" (`egress.rs:465`). | Add `egress` to `InventoryEntry`. The policy is not secret. |
| Secret rules (`SecretStore`) | Memory only, by decision 29 | Lost | The control plane already re-sends them on reconnect (`node_connected` → `SecretDeliverer::deliver_node`, `control/secrets.rs:347`), and the node accepts them for computers it holds. Until they arrive, a request to a credentialed host goes out without credentials. That fails upstream with 401 and leaks nothing. |
| Secret use counts not yet reported (`take_due_uses`) | Memory, sent every few seconds | Up to one interval of counts is lost on a crash | Accept, and record a `node.restarted` audit event saying counts since the last report may be missing. `SIGTERM` flushes them first. |
| Per-node CA and key | `<state>/` via `CertificateAuthority::load_or_create` | Survive | Already. Leaf certificates are regenerated on demand. |
| Boot digests (`Dispatcher.boot_digests`) used for manifests | Memory | Lost | Add to `InventoryEntry`. |
| Session → computer map (`Dispatcher.sessions`) | Memory | Lost. `Prompt`, `CancelRun` and `RespondApproval` then answer "unknown session". | The control plane re-attaches every active session after reconnect (below). It is the source of truth, so the node does not persist this map. |
| Command outcome cache | Memory | Lost | Nothing to recover. The hub gives every send a fresh command id (`hub.rs:429`), so the cache only covers a retransmission within one node lifetime. Retries across a restart come from the job queue with new ids, so the guest requests themselves must be idempotent (below). |
| Tunnels (`Tunnels`) | Per control-plane connection | Lost, as on any reconnect | Clients reconnect. A terminal's shell is gone (see the guest link row). |
| Goal file relay | Stateless per request. The guest's `NodeClient` opens one vsock connection per request and retries for 30 s (`NODE_WAIT`, `sf-guest/src/goal_files.rs:33`). | A restart shorter than 30 s is invisible to `/goal`. | Nothing. |
| Goal file chunk cache | Files on disk under `<state>/goal-cache`, index in memory (`ChunkCache`) | Files stay. The index starts empty: `read_cached` still serves an old file, but it is never counted or evicted, so the cache bound stops holding across restarts. | Rescan the directory in `ChunkCache::new`. |
| Gateway and egress byte relays in flight (vsock 53/54 → TCP) | Tasks in the node | Cut. A model stream in progress breaks, and so do `git fetch` and downloads. | Cannot be recovered. See [the turn in flight](#the-turn-that-was-in-flight). |
| Console log | `<dir>/console.log`, opened by Firecracker itself | Survives | Already. |
| Guest agent version (`guest_agent_version`) | Memory, learned from the guest's `Hello` | Lost | Re-learned when the link reconnects. |

The guest needs nothing recovered. Its `SessionHost`, the agent processes, the event buffer (up to `MAX_BUFFERED_EVENTS` = 10,000 per session, `sessions.rs:29`) and the FUSE mount all live in guest memory and are unaffected by the node.

### Design

#### What is written to disk, and when

`sf-firecracker` writes `<state>/vms/<id>/computer.json`. The write is atomic: write `computer.json.tmp`, fsync it, rename it, then fsync the directory. The record is versioned:

```json
{
  "format": 1,
  "computer_id": "…",
  "spec": { "…": "ComputerSpec as created" },
  "resolved_digest": "sha256:…",
  "firecracker_bin": "/nix/store/…/bin/firecracker",
  "firecracker_version": "1.18.0",
  "pid": 12345,
  "pid_start_ticks": 987654321,
  "host_boot_id": "…",
  "state": "running"
}
```

It is written at four points: after `create` (spec and digest), after a successful `start` (pid, start ticks, boot id, and the version from `GET /` `vmm_version`), after a pause or resume (state), and in Part 3 after a suspend (snapshot file names). The spec's `env` holds no secrets by contract (`ComputerSpec::env` doc). `sf-node` adds `egress` and `boot_digest` to `InventoryEntry` in `computers.json` and makes that write atomic too. The node keeps policy and the backend keeps process facts, which matches the crate split in architecture.md.

#### Finding and adopting live microVMs at start-up

`recover_leftovers` becomes "adopt or clean". For each computer directory it applies these checks in order:

1. The directory has a readable `computer.json` with a `format` it understands.
2. `host_boot_id` equals `/proc/sys/kernel/random/boot_id`. A different value means the host rebooted, so every VM on it is dead.
3. `/proc/<pid>/stat` exists, its start time equals `pid_start_ticks`, and `/proc/<pid>/cmdline` contains this computer's `api.sock` path. This rules out a reused pid.
4. `GET /` on `api.sock` answers within the existing `API_WAIT`, with `id` equal to the computer id in simple hex and `state` Running or Paused.

If every check passes, the VM is adopted. `ComputerEntry` is rebuilt from the record, the three vsock listeners are rebound, and an exit watcher starts. The adopted process is not a child of the new node, so `try_wait` cannot be used. The watcher instead polls `/proc/<pid>/stat` for the same start time, on the same kind of interval as `vm.rs`'s `monitor`. That needs no new dependency. The exit path is the same as `spawn_watcher`. The exit status cannot be read, which is fine because only the fact of the exit is reported.

If any check fails, the VM is cleaned up exactly as today: `kill_processes_using(api.sock)`, then remove the directory, then report it through `take_recovered`. Part 2 changes this to keep the disk.

The decision is a pure function of record, `/proc` facts, boot id and API answer, returning Adopt, Dead or Foreign, so it can be tested in a table without a VM.

#### Keeping Firecracker alive when the node stops

Adoption only matters if Firecracker survives the node. Three changes are needed:

- **`vm.rs`.** Spawn without `kill_on_drop`, and with `process_group(0)` (`std::os::unix::process::CommandExt`, available through tokio's `Command`). A Ctrl-C in the node's terminal then no longer reaches the VMs. Firecracker's stdout and stderr already go to `console.log` rather than a pipe, so nothing breaks when the node goes away.
- **`main.rs`.** On `SIGTERM` or Ctrl-C, flush secret use counts, write the inventory and exit without calling `FirecrackerBackend::shutdown`. The backend gets a `detach` that stops listeners and watchers and leaves processes alone. `Drop for FirecrackerBackend` stops marking processes as intentionally stopped. The gated test `sigterm_stops_node_and_kills_firecracker` changes to assert that the VMs survive and are adopted by the next run. Stopping every VM becomes an explicit action instead of a side effect (question 1).
- **systemd.** Under systemd's default `KillMode=control-group`, stopping or restarting the unit kills every process in its cgroup, Firecracker included, whatever the node does. The unit we document must say `KillMode=process`. The alternative is to put each VM in its own cgroup outside the unit, with `systemd-run --scope` now or the jailer's `--parent-cgroup` later (question 2). No unit file exists in the repository today. `docs/configuration.md` only says the node stops cleanly on `SIGTERM`.

#### The reconnect handshake

`NodeMessage::Hello.computers` already carries `ComputerReport { computer_id, state }` for every computer the node holds (`link.rs:196`, `Dispatcher::computer_reports`). With adoption, those reports include the live VMs, and `reconcile_node` keeps them, calling `apply_computer_state` for each. For goal computers that already re-mounts `/goal` and rewrites `/etc/gitconfig`. Both are idempotent (`GoalMount::mount` in `sf-guest/src/goal_files.rs` mounts only "if it is not already mounted").

One thing is missing: the node has lost its session map, and the guest only resends its event buffer on attach. So after `reconcile_node`, for every non-terminal session on a computer reported `Running` or `Paused`, the control plane sends a new node command:

```rust
Command::AttachSession { computer_id: ComputerId, session_id: SessionId }
```

The node records the mapping and sends a new guest request:

```rust
GuestRequest::SessionAttach { session_id: SessionId }
```

`SessionHost` answers this by attaching to the running actor and resending its buffer, as the existing attach path does (`attach` in `sessions.rs`). If there is no running agent it returns `SessionError`, which becomes `ErrorCode::NotFound`. It never launches an agent. `SessionStart` must not be reused here: when the agent is not running, it starts a fresh ACP session silently and the conversation's memory is lost.

The control plane handles each outcome:

- `Ok`: nothing more to do. Duplicate events from the resend are dropped on `(session_id, local_seq)`, as today.
- `NotFound` for a session in status `starting`: its `StartSession` never reached the guest, so enqueue `session_start` again. This is safe because nothing started.
- `NotFound` for any other status: in Part 1 alone, end the session `failed` with `agent not running after node restart`. Part 2 instead restarts the agent with `session/resume`.
- `InvalidState` ("session is already starting"): retry after a short delay.

Re-attaching on every reconnect, not only after a node restart, keeps the handshake stateless. After a control-plane-only restart the attach just resends unacknowledged events, which are deduplicated. No new `Hello` field is needed.

`reconcile_node` has one more gap. If the node comes back after `node_loss_grace`, `mark_node_lost` has already set its computers `failed` and ended their sessions. The `stale` check (`ingest.rs`) only destroys rows that are missing, on another node, or `destroyed`, so a `failed` row reported live would be set back to `Running` with its sessions already ended. A `failed` row must count as stale, and the computer must be destroyed on the node.

#### The turn that was in flight

- **The agent keeps working.** The ACP agent runs in the guest and does not notice the node going away. Its events are buffered and replayed on `SessionAttach`.
- **The model call breaks.** A model call relayed through the node (guest `127.0.0.1:7080` → vsock 53 → node → gateway) is cut. Tool commands using the egress proxy see connection resets. **Unsure:** whether OpenCode retries a broken model stream or ends the prompt with an error. Either way the run ends in the transcript, as `run.completed` or as `run.failed` from `finish_run`. To find out, rerun the 08 kill test's node scenario (`bench/scale/scale.py --mode kill`) after Part 1 and record the outcome of the 5 mid-turn sessions.
- **We do not retry.** If the run fails, the control plane does not prompt again (decision 35). The person or the orchestrator sees `run.failed`, and goal agents produce the existing `turn failed: <reason>` wake-up.
- **Prompts sent during the gap wait.** A prompt sent while the node is disconnected fails with `HubError::NotConnected` and is retried by the job queue. `retry_or_fail_prompt` gives up after `MAX_ATTEMPTS` = 5 attempts 2 s apart (`orchestrator.rs:42`, `jobs.fail(.., 2)`), so a restart slower than that loses the prompt. `NotConnected` must not count as an attempt while the node is within `node_loss_grace`.
- **A retried prompt must not run twice.** If the node forwarded a `Prompt` and died before the result reached the control plane, the job retries with the same `run_id`. Today `start_prompt` returns "a run is already in progress" while the first run is going, and after 5 such errors the control plane appends `run.failed` for a run that is actually running. Worse, if the first run already finished, it starts the same prompt again. The guest must remember the run ids it has started per session, a bounded set such as the last 64, and answer a known run id with `Ok` without acting. Cancel is already idempotent. An approval answer is keyed by `approval_id`, and the guest should treat a second answer to the same id as `Ok`.

#### Cleaning up what is really dead

- **The VM failed a check.** It is cleaned exactly as today, and the control plane marks it lost and ends its sessions, as today. Part 2 changes this.
- **The host rebooted.** Every record has a stale boot id, so every VM is dead. Part 2 turns this into restarts.
- **A VM the control plane does not expect.** It is reported in `Hello`, and `reconcile_node` already destroys VMs that are unknown, on another node or destroyed (`destroy_on_node`). Adoption therefore cannot keep a VM the control plane has forgotten.
- **A directory without a record.** This is a computer created before Part 1 shipped, or one whose record write was interrupted during `create`. It is treated as dead.

#### What a node binary upgrade needs beyond a crash restart

A crash restart runs the same binary against the same files. An upgrade changes things underneath running VMs:

1. **Process lifetime.** `SIGTERM` detaches and systemd keeps the VMs (above). A crash already leaves them running.
2. **Record format.** The new node reads every record format the previous release wrote. A record with a newer format, as after a downgrade, is treated as dead. That is safe because the control plane then fails it visibly.
3. **Guest protocol.** The running guests keep the `sf-guest` copied into their own disk at image build time (`docs/quickstart.md:183`). A guest answers a `Hello` with a different `PROTOCOL_VERSION` and then closes (`hello_with_different_version_replies_then_closes`). One `PROTOCOL_VERSION` covers both the node link and the guest link (`sf-proto/src/lib.rs:19`). So a node release that bumps it cannot talk to any adopted guest. The rule must be: guest-link changes are additive within a version, and when the version must change, the node accepts the previous guest version for as long as computers started with it can be alive (question 13).
4. **Firecracker binary.** Running VMs keep their process. New VMs use the new binary. The record keeps the binary path and version: Part 3 needs the same version to load a snapshot, so the node must not let a binary that a suspended computer references be garbage-collected, or must fall back to a cold boot.
5. **Images.** Running VMs hold their kernel and drives open. Booting again (Part 2) uses the paths now configured, and the manifest records `session.environment_changed` (already built). Part 3 needs stable drive paths (below).
6. **Within the lease.** The new process must reconnect within `node_loss_grace` (60 s by default). The 08 node restart reconnected in 0.73 s.

### Smallest version worth shipping

Adopt live VMs and keep them through `SIGTERM`. Persist the egress policy and boot digest. Re-attach sessions with `AttachSession`. Make prompts idempotent by run id. Hold prompt retries during a disconnect. Treat a `failed` row as stale. Rescan the chunk cache. Document the systemd unit. Rerun the kill test.

**Deliberately left out:**

- Restarting VMs that are found dead. That is Part 2.
- Keeping terminals open across a restart.
- Holding credentialed egress until secrets arrive.
- Moving VMs into separate cgroups.
- Rolling upgrades that drain a node.

### Contract changes

- `sf-proto` node link: `Command::AttachSession { computer_id, session_id }`.
- `sf-proto` guest link: `GuestRequest::SessionAttach { session_id }`. Document on `SessionPrompt` that a run id already started is acknowledged without acting.
- `sf-compute`: no trait change. Adoption happens inside `FirecrackerBackend::new`, and `take_recovered` keeps meaning "cleaned up". `FakeBackend` already survives a simulated node restart in tests (`hello_after_node_restart_lists_backend_computers`).
- Database: none.
- Node files: `computer.json` per VM, and an extended, atomically written `computers.json`.

### Failure cases and how to test each without a real model

| Case | Test |
|---|---|
| Live VM adopted; reused pid; host rebooted; API answers another id; no record | Table test of the adopt/dead/foreign function in `sf-firecracker`. |
| Adopted VM is reachable and keeps its processes | Gated Firecracker test (`SF_TEST_FC_*`). Boot, start `sleep 3600` through exec, `detach` the backend, build a new backend on the same state directory. The new backend reports `Running`, `connect_guest` works, the same `sleep` pid is alive, and a guest dial to port 53 arrives on the new backend's `guest_dials`. |
| Adopted VM exits later | Same gated test: `kill -9` the pid and expect `Failed`. In Part 2, expect `Crashed`. |
| `SIGTERM` keeps VMs | Change `sf-node/tests/shutdown.rs` to assert that Firecracker is still alive after the node exits and is adopted by a second run. |
| Session re-attach replays buffered events once | `sf-node` link test with a shared `FakeBackend` and a real `SessionHost` running the fake ACP agent already used in `sf-guest` tests. Produce events while the "node" is down, restart the link, and expect each event stored once. |
| Attach for a dead agent, or a starting session | `sf-server` test (`SF_TEST_DATABASE_URL`). A reconnect with inventory produces `AttachSession`. A `NotFound` answer gives `failed` with the reason, or a re-enqueued `session_start` for a session still `starting`. |
| Node back after grace | `sf-server` test: a `failed` row reported in `Hello` is destroyed, not revived. |
| Prompt retried across a restart | `sf-guest` test: two `SessionPrompt`s with one run id give one `run.started`. |
| Inventory write interrupted | Unit test: a truncated temporary file leaves the previous inventory readable. |
| Whole scenario | Rerun `bench/scale/scale.py --mode kill` with the same limits as 08. Acceptance: 25/25 sessions usable after a node `SIGKILL`, and the transcript checks of 08 pass. Report what the 5 mid-turn runs ended with. |

### Issues

1. **guest: attach-only session requests and run-id idempotent prompts.** Add `GuestRequest::SessionAttach` to `sf-proto` and handle it in `SessionHost`. It never launches an agent. `SessionPrompt` with a run id already started answers `Ok` without acting, keeping a bounded set per session, and a repeated approval answer for the same id is `Ok`. Tests use the fake ACP agent.
2. **firecracker: computer records and adoption of live VMs at start-up.** Write `computer.json` atomically at create, start and pause. Replace `recover_leftovers` with adopt-or-clean using the four checks. Rebind vsock listeners and watch adopted processes through `/proc`. Spawn without `kill_on_drop` in their own process group, and add `detach`. Table tests plus a gated adoption test.
3. **node: keep computers across restarts and `SIGTERM`.** Persist `egress` and `boot_digest` in an atomically written `computers.json`. `SIGTERM` flushes secret uses and detaches instead of killing, and the shutdown test is updated. Rescan the goal chunk cache at start. Record a `node.restarted` audit event. Document a systemd unit with `KillMode=process` in `docs/configuration.md`.
4. **server: re-attach sessions after a node reconnects.** Add `Command::AttachSession` and handle it in `Dispatcher`. After `reconcile_node`, attach every active session on a live computer, handling `NotFound` and `starting` as described. Treat `failed` rows as stale. Do not count `NotConnected` prompt attempts within `node_loss_grace`. Postgres tests.
5. **bench: rerun the kill tests after node recovery.** Run the 08 kill mode, publish the results with revision and hardware, and add a "What survives" section to `docs/architecture.md` replacing its unbuilt sentence about restoring lost computers from snapshots.

---

## Part 2: a computer whose microVM died is started again

### What is on disk and what was only in memory

The computer directory holds `disk.ext4`, the writable root filesystem, and `console.log`. The disk contains `/workspace`, the run user's home with OpenCode's data, `/.sf/ca.pem`, `/.sf/sessions/<id>/` (standing instructions, `instructions.rs:22`) and `/etc/gitconfig`. The agent image and kernel are shared read-only files.

Lost with the microVM's memory:

- **Every process.** This includes the ACP agent, language servers, dev servers and shells.
- **Guest tmpfs.** `/tmp` and `/run` are tmpfs (`sf-guest/src/init.rs`). `/run/sf/computer-env.json` is rewritten by the node when the link connects, so it is safe to lose.
- **Unflushed file writes.** Writes the guest kernel had not flushed are gone. The journal keeps the filesystem consistent, but files written without `fsync` shortly before the crash can be lost or truncated. **Unsure** how much in practice; measure in the gated test below.
- **Unacknowledged events.** These are events the guest had produced and the control plane had not stored. The transcript may lack the last tool updates of the interrupted turn.
- **Session numbering.** The ACP session id exists only in `SessionActor.acp_session_id`, and the actor's `next_local_seq` counter is gone too.
- **Unfinished goal file writes.** A file open for writing under `/goal` at the crash is not committed, because goal files are whole-file and close-to-open.

### Can OpenCode reload its session over ACP?

Yes, at the versions in use. Nixpkgs has OpenCode 2.4.1 and this host has 2.4.6. The ACP `initialize` result in `packages/cli/src/acp/service.ts` advertises `loadSession: true` and `sessionCapabilities` with `resume`, `list`, `fork`, `close` and `delete`. The same holds at `v2.4.6` and on `dev` at `1917f0eb` (2026-11-26) ([service.ts@v2.4.6](https://raw.githubusercontent.com/anomalyco/opencode/v2.4.6/packages/cli/src/acp/service.ts)).

- **`session/load`.** OpenCode replays the whole history as `session/update` notifications, paging through stored messages (`replay.ts`). The ACP spec requires this replay ([session setup](https://agentclientprotocol.com/protocol/session-setup)).
- **`session/resume`.** It "MUST NOT replay the conversation history". It was stabilised on 2026-04-22 ([session resume RFD](https://agentclientprotocol.com/rfds/session-resume)), and OpenCode's resume only reattaches and returns config options.
- **Same `cwd`.** OpenCode requires load and resume to pass the session's directory, or another directory in the same project, as `cwd` ([OpenCode ACP docs](https://opencode.ai/docs/acp/)).
- **Where the history lives.** OpenCode keeps sessions in SQLite at `~/.local/share/opencode/opencode.db`, which `OPENCODE_DB` can override ([troubleshooting](https://opencode.ai/docs/troubleshooting/)). In our guests that is on the run user's home on `disk.ext4`, so it survives a crash up to its last committed transaction.

So the guest uses `session/resume`, which is cheaper and replays nothing. It falls back to `session/load` with every `session/update` discarded until the load returns, for an agent that only advertises `loadSession`.

Two points are **unsure**:

- The OpenCode docs mention a shared server registered in `~/.local/state/opencode/service.json`, which suggests `opencode acp` may talk to a separate background process. If so, the restart path must start that process too. A gated test must check this with a real `opencode acp` in a guest, still without a model.
- Whether OpenCode marks the interrupted assistant message as aborted when the session is resumed, or leaves a half-written message in the history the model sees next. Check the `session_message` and `session_part` rows after a kill.

### Design

#### A new state: crashed, disk intact

`Failed` means unrecoverable and ends sessions. `Stopped` ends sessions too (`end_reason` in `ingest.rs`). So add:

```rust
ComputerState::Crashed { reason: String }
```

`Crashed` means the process is gone, the disk is intact, and the computer can be started again. Two paths lead to it:

- **The process exits unexpectedly.** `spawn_watcher` (and the adopted-process watcher from Part 1) sets `Crashed { reason: "firecracker exited unexpectedly" }`, keeps the directory and emits the event.
- **The VM is found dead at node start.** "Adopt or clean" reports it as `Crashed` and keeps its disk, instead of deleting the directory. This includes the host-reboot case, where the boot id differs, so Part 2 also makes a host reboot survivable for computers on local disk.

`FirecrackerBackend::start` accepts `Crashed` and boots it the same way as `Stopped` (`start_stopped`). The guest replays the ext4 journal when it mounts the disk.

#### The control plane decides and restarts

On a `Crashed` report, the control plane does not end sessions. Instead it does five things:

1. Appends `run.failed` to the open run of every active session on the computer. `fail_current_run` in `ingest.rs` already finds it. The message is `computer stopped unexpectedly during this turn; changes made in the turn may be incomplete`. This closes the "incomplete run" 08 found.
2. Enqueues a `computer_restart` job. Using the job queue means a control-plane restart does not lose the restart.
3. The job checks the limit: at most **3 restarts per computer in a rolling hour**, counted in new columns. A boot that fails also counts. Over the limit, the computer becomes `Failed { reason: "crashed 3 times within an hour" }` and its sessions end `failed` with that reason.
4. Sends `StartComputer`. When the computer reports `Running`, existing code re-mounts `/goal` and rewrites gitconfig. Secrets are delivered on every transition to `Running`. Today they are only delivered on create and on node reconnect, and the reconnect path lists only computers already `Running` (`deliver_node`).
5. For each active session, sends `StartSession` with `resume: true` and `next_local_seq = sessions.last_local_seq + 1`, and a freshly minted gateway token. When it succeeds, appends `session.resumed` (`EventBody::SessionResumed { computer_id }` already exists; its doc comment changes from "on a new computer" to "after its computer started again"). The guest's new agent emits `session.started` as usual, so the manifest check records `session.environment_changed` if the restart picked up different images.

The restart is decided in the control plane rather than the node because the control plane holds the sessions, the counts and the policy. It also already owns the job queue that survives restarts.

#### Starting the agent again in the guest

- **At `session/new` time.** The guest writes `/.sf/sessions/<session_id>/acp.json` with `{ "acp_session_id", "cwd", "agent" }`, then fsyncs the file and its directory. This file describes OpenCode's data on the same disk, so it lives next to that data rather than in the control plane.
- **`SessionStart { resume: true }`.**
  1. Read that file, launch the agent with the new token and instructions, and send `initialize`.
  2. Call `session/resume { sessionId, cwd, mcpServers: [] }` if `sessionCapabilities.resume` is present, otherwise `session/load` with replayed updates discarded.
  3. Set the model config option as today.
  4. A missing file or an agent that offers neither method is a `SessionError` with a clear message.
- **`next_local_seq`.** The guest starts numbering at `next_local_seq`. Without it, the new actor starts at 1, and the event store drops everything up to `last_local_seq` as duplicates (`skip`, `sf-db/src/event_store.rs:682`). A restarted agent's first events would vanish.

#### Retry and the transcript

The interrupted turn is **not retried**. Its tool calls may have pushed a branch, asked for a pull request, written goal files or called external APIs, and their outcomes are unknown. Re-running the prompt would repeat them (decision 35). The transcript shows:

- the stored part of the turn;
- `run.failed` with the reason above;
- `session.resumed`;
- the restarted agent's `session.started`.

The inbox item is `failed`. A goal agent produces the existing `turn failed: <reason>` wake-up, so the orchestrator decides what to do.

The agent itself is not told by default that its computer restarted (question 4).

### Smallest version worth shipping

The `Crashed` state, restart with the hourly limit, `session/resume` with the `session/load` fallback, `next_local_seq`, and the transcript events above.

**Deliberately left out:**

- Restoring on another node. That needs disks or snapshots in shared storage, and architecture.md's "restored from the last snapshot on another node" stays unbuilt.
- Telling the agent that its turn was interrupted (question 4).
- Continuing with a fresh agent when resume fails (question 5).
- Checking the filesystem on the host before boot.

### Contract changes

- `sf-core`: `ComputerState::Crashed { reason }`, and a doc change on `EventBody::SessionResumed`.
- `sf-proto`: `Command::StartSession` and `GuestRequest::SessionStart` gain `#[serde(default)] resume: bool` and `#[serde(default)] next_local_seq: u64`. A value of 0 means "start at 1", which keeps old senders working.
- `sf-compute`: the doc of `ComputeBackend::start` includes `Crashed`. No signature change. `FakeBackend::start` accepts `Crashed`.
- Database migration:
  - extend the `computers.state` check with `'crashed'`;
  - add `computers.restart_count int NOT NULL DEFAULT 0`;
  - add `computers.restart_window_started_at timestamptz`.

### Failure cases and tests

| Case | Test |
|---|---|
| Crash in the middle of a turn | `sf-server` Postgres test with `FakeBackend::inject_event(Crashed)`. Expect `run.failed` for the open run, a restart command, `StartSession { resume: true, next_local_seq: last+1 }`, `session.resumed`, and a later prompt that works. |
| Crash loop | Inject four crashes within an hour: three restarts, then `Failed` with the reason, and sessions `failed`. |
| Boot fails after a crash | The `FakeBackend` start error counts toward the limit. |
| Resume impossible (no `acp.json`, or an agent without resume or load) | `sf-guest` test with the fake ACP agent: `SessionError`. `sf-server` test: the session ends `failed` with that message. |
| `load` replay not leaking into the transcript | Fake ACP agent that offers only `loadSession` and replays two messages: no events emitted before the load returns. |
| Events after restart stored | `sf-db` test: a batch starting at `last_local_seq + 1` after a restart is stored, and one starting at 1 is not. |
| Disk survives a kill | Gated Firecracker test: write and `sync` a file, `kill -9` Firecracker, expect `Crashed`, call `start`, and the file is there. Also write without `sync` immediately before the kill, and record whether that file survived. It is a measurement, not an assertion. |
| Real OpenCode resumes from disk | Gated guest test without a model: start `opencode acp`, `session/new`, kill the VM, restart, `session/resume` with the same id and cwd succeeds. Also list processes to settle the background-server question. |
| Host reboot or node start with dead VMs | Table test: a stale boot id gives `Crashed` with the disk kept. A link test: `Hello` reports `Crashed`. |

### Issues

6. **core: crashed computer state and restart counters.** Add `ComputerState::Crashed { reason }` in `sf-core`, update `SessionResumed`'s doc, and accept `Crashed` in `FakeBackend::start`. Add a migration extending the state check and adding `restart_count` and `restart_window_started_at`. Add `sf-db` accessors and tests.
7. **firecracker: crashed VMs keep their disk and boot again.** Unexpected exit sets `Crashed` and keeps the directory. Dead VMs found at start are reported `Crashed`, not removed. `start` boots from `Crashed`. Gated kill-and-restart test.
8. **guest: resume an agent's ACP session after a restart.** Write `acp.json` with fsync after `session/new`. Add `resume` and `next_local_seq` to `StartSession` and `SessionStart`. Use `session/resume`, else `session/load` with replay discarded. Extend the fake ACP agent with both methods. Add the gated real-OpenCode resume test.
9. **server: restart crashed computers within limits.** On `Crashed`, fail the open run and enqueue `computer_restart`. Apply the three-per-hour limit, deliver secrets on every transition to `Running`, and restart sessions with `resume` and `next_local_seq`. Append `session.resumed`. Postgres tests for each case above.

---

## Part 3: idle computers are suspended to disk and resumed on demand

### What Firecracker 1.18 snapshots give and cost

The version in use is v1.18.0 (08). Unless marked otherwise, every quote is from the docs at that tag.

- **Full and diff snapshots.** Snapshots are created with `PATCH /vm {"state":"Paused"}` and then `PUT /snapshot/create { snapshot_type, snapshot_path, mem_file_path }`. `Full` is the default and "always create[s] a complete, resume-able snapshot". Diff snapshots "are generally not resume-able, but must be merged with a base snapshot" using `snapshot-editor`, and "Diff snapshot support is in developer preview". Diffs need `track_dirty_pages`, which uses KVM's dirty log at a cost, or `mincore`, which only works with host swap disabled ([snapshot-support.md](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md)). Since 1.17, `sync_snapshot_files` (default true) fsyncs both files before the call returns ([CHANGELOG](https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.18.0/CHANGELOG.md)). **Use full snapshots only.**
- **Memory file size.** The full memory file "contains a full copy of the guest memory". **Unsure** whether untouched pages are left as holes. The doc says diff memory files are sparse and says nothing about full ones. For a 2 GiB guest the apparent size is the guest memory size; the allocated size must be measured (`du --apparent-size` against `du`).
- **Resume.**
  - Load only into a fresh process, before it is configured. `PUT /snapshot/load` takes `snapshot_path`, `mem_backend { backend_type: File | Uffd, backend_path }`, `resume_vm`, `track_dirty_pages`, `network_overrides`, `vsock_override` (since 1.16), `clock_realtime` (x86_64, since 1.16) and `huge_pages`. If loading fails, "the current Firecracker process is ended".
  - With `File`, Firecracker maps the memory file `MAP_PRIVATE`, so pages load on demand and writes go to anonymous copy-on-write memory. The memory file must therefore stay "around for the entire lifetime of the resumed microVM" and be treated as immutable. The next suspend must write a new file name, never overwrite the mapped one.
  - The docs warn of high restore latency with cgroups v1. NixOS uses v2.
  - The v1.18 docs publish no resume latency. The production host guide mentions restore times of 3 ms and 8.5 ms with console logging ([prod-host-setup.md](https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.18.0/docs/prod-host-setup.md)). Our guests log to the console, and our resume also includes reconnecting the guest link. **Measure ours.**
- **What must be identical.** "Snapshots must be resumed on an software and hardware configuration which is identical". Each Firecracker binary reads one snapshot format version, and nearly every change bumps it ([versioning.md](https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.18.0/docs/snapshotting/versioning.md)). Disks and the vsock socket must be at the same paths. Network devices and vsock can be overridden on load, but **block devices cannot**: `SnapshotLoadParams` has no drive override.
- **vsock across a snapshot.** "The vsock device is reset across snapshot/restore". Firecracker sends `VIRTIO_VSOCK_EVENT_TRANSPORT_RESET` during `SnapshotCreate`, the guest driver closes every connection, and guest listening sockets stay active ([vsock.md](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/vsock.md)). The host side must reconnect. Fixes to vsock after restore landed in 1.15.0, 1.16.0, 1.16.1 and 1.17.0 (port reuse, an RX race, guest-to-host timeouts, RX after a bare pause and resume), so Part 3 must not run on Firecracker older than 1.17.
- **Network.** Not guaranteed across a resume. Our VMs have no network device, so this does not apply.
- **Clock.** After resume the guest wall clock continues from the snapshot time, and "the wall-clock should be updated to the current time, on the guest-side". `clock_realtime: true` on load does this from the host, with host Linux ≥ 5.16 (ours is 6.18.66), but the clock "will appear to suddenly jump". The VMClock device added in 1.15 does not yet pass clock information to the guest.
- **Entropy.** Firecracker always enables VMGenID (x86_64 since 1.8.0). Our 6.1 guest kernel has `CONFIG_VMGENID=y` (`nix/guest-kernel/microvm-kernel-ci-x86_64-6.1.config:2116`), so the kernel reseeds its random generator on resume. A window remains before the reseed, and user-space generators (OpenCode's runtime, `sf-guest`) are not reseeded ([random-for-clones.md](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/random-for-clones.md)). On aarch64, a 6.1 guest needs a backport.
- **Restoring more than once.** "we consider resuming execution from the same state more than once insecure". This is why a snapshot is restored at most once (below).
- **Security of the files.** Firecracker trusts snapshot files. It has only a CRC, so "users need to secure snapshot files", and the memory file holds everything in guest memory. The production guide recommends disabling host swap against data remanence.

### What we arrange for

- **Stable per-computer paths.** The root disk is already per computer. The agent image is a node-wide path from `--agent-image`, and an upgrade can change it, for example to a new Nix store path. Since drives cannot be overridden on load, `create` gives each computer `<dir>/agent.ext4`. That is a hard link when on the same filesystem, otherwise a symlink, with the image's SHA-256 in `computer.json` (the node already computes it for manifests). Resume checks the digest. A mismatch is `IncompatibleSnapshot`, which falls back to a cold boot through Part 2. The vsock base path `<dir>/v.sock` is already stable.
- **Suspend** (`stop(id, StopMode::Suspend)`):
  1. Pause the VM.
  2. Snapshot it, full, to `snap-<n>.vmstate` and `snap-<n>.mem`.
  3. Write `computer.json` with `state: "suspended"`, the file names, and the Firecracker binary and version.
  4. Kill the process and stop the listeners.
  5. Then delete the memory file of the previous resume, which is no longer mapped.
- **Resume** (`start` from `Suspended`):
  1. Check the recorded Firecracker version is the one available. Otherwise `IncompatibleSnapshot`, then a cold boot.
  2. Bind the listeners for ports 53, 54 and 55.
  3. Spawn Firecracker and load with `resume_vm: false`, `clock_realtime: true` and `mem_backend: File`.
  4. Mark the snapshot consumed: rename the `.vmstate` file and fsync.
  5. `PATCH /vm Resumed`.
  6. Wait for the guest `Hello`, as `boot_vm` does.

  If the load fails, nothing ran and it may be tried once more. If anything fails after step 4, the snapshot is never loaded again: the computer becomes `Crashed`, and Part 2 boots it cold from disk and resumes the agent's session from OpenCode's database. Every snapshot is therefore resumed at most once.
- **Clock.** `clock_realtime` is used. A gated test checks that the guest's `date` is within one second of the host after a suspension of at least 60 s. If the jump misbehaves, the fallback is a guest request that sets the time, which needs a `sf-proto` change.
- **vsock.** The guest link drops at the reset. The node reconnects lazily, as after Part 1. A goal file request in flight is retried by the guest for up to 30 s. A suspend happens only when nothing is running (below), so no model call or terminal is cut.
- **Files and capabilities.** Snapshot files are created with mode 0600 in the computer directory and deleted on destroy. The capability flag becomes `memory_snapshot: true`, and `api.rs` gains `clock_realtime` and `vsock_override` in `SnapshotLoad`.

### When a computer is idle

The control plane suspends a computer only if all of the following hold:

- its spec is `Retention::Persistent { idle_suspend_secs }`;
- it is `Running`;
- every session on it is ended, or `idle` with `sessions.idle_since` older than `idle_suspend_secs`;
- no `session_start` or `session_prompt` job is queued for those sessions;
- no tunnel is open to it, which needs the hub to count tunnels per computer;
- no tunnel has been opened for `idle_suspend_secs`, for computers with no sessions.

A session `awaiting_approval` is not idle in the first version.

The node then checks that the VM is quiet. The Firecracker process's CPU time (`utime + stime` in `/proc/<pid>/stat`) must have grown by less than a threshold over the last 60 s. If not, the node refuses with `ErrorCode::InvalidState` ("computer busy") and the control plane tries again later. This keeps a build or dev server the agent left running in the background from being frozen. The threshold must be set from the measured CPU of an idle VM (question 9).

### What wakes a computer, and where each event enters

| Event | Entry point today | Change |
|---|---|---|
| Prompt from a person, the API or the CLI | `SessionOrchestrator::prompt` → `session_prompt` job → `handle_prompt` (`control/orchestrator.rs`) | `ensure_running` before sending `Prompt` |
| Message to a goal thread, or a goal wake-up | `WakeupDeliverer` → `session_prompt` job → `handle_prompt` | Same |
| Terminal, exec or port forward | `http/exec.rs` (refuses unless `Running`, `:131`) → `hub.open_tunnel` | `ensure_running` instead of refusing |
| Files API on a computer | `http/files.rs` (refuses unless `Running`, `:519`) | `ensure_running` |
| New agent on the goal's shared computer | `ensure_shared_computer_running` (`goals/start.rs:339`, starts only `Stopped`) | Also start `Suspended` |
| Approval answer | `RespondApproval` | None in the first version, because computers with a pending approval are not suspended |
| Cancel | `CancelRun` | No wake. A suspended computer has no run. |
| Goal file mount traffic | Guest-initiated vsock 55 | None. It only comes from inside the computer. |
| Goal file changes by people, pull request poller and reconciler | Control plane only | No wake. The poller wakes the orchestrator through a wake-up, which is a prompt. |
| Secret changes and GitHub token refresh | `SecretDeliverer` | Skip suspended computers, and deliver before resuming (below) |
| Destroy (reaper, API, goal close) | `DestroyComputer` | Must work on `Suspended` and delete the snapshot files |

`ensure_running(computer)` lives in `sf-server/src/control`:

1. Set the row from `suspended` to `running` with a compare-and-set, so one caller wins.
2. Send `SetComputerSecrets`.
3. Send `StartComputer` and wait.

Other callers wait for `Running`. The node already serialises commands per computer (`Dispatcher::handle`), and a `StartComputer` on a running computer returns `InvalidState`, which counts as success here.

If the node answers `IncompatibleSnapshot` or the resume fails, the computer is cold-booted through Part 2. The transcript then says so (`session.resumed` after a restart), because processes in the computer were lost.

### What the user sees

- **Resume time.** It is unknown until measured. Prompts already return `202` and run asynchronously, so a fast resume is invisible apart from the delay.
- **States.** The computer shows `suspended` in the API and UI. While a queued prompt waits for a resume, the session page shows "Resuming computer". This is derived from the computer state and the queued job, with no new stored transcript event.
- **Audit.** Audit events `computer.suspended` and `computer.resumed` carry durations and file sizes. These also give the data for the next decision.
- **Waits.** A terminal attach waits for the resume and then opens.

### Goals: fresh and shared computers, idle limits, secrets and tokens

- **Fresh computers** (decision 31) are `Ephemeral`. Their agent ends after 30 idle minutes, and the reaper then destroys the computer. They are not suspended: suspending would only save memory between the suspend threshold and the 30th minute, and `Ephemeral` has no idle setting.
- **The shared computer** is `Persistent { idle_suspend_secs: 1800 }` (`SHARED_IDLE_SUSPEND_SECS`, `sf-db/src/goals.rs:29`). It hosts the orchestrator, which is not ended by the 30-minute rule (`docs/design/goals.md`), so today it runs for the goal's whole life. It is the computer this part helps most. Once its task agents have hit the 30-minute limit and the orchestrator is idle, it suspends. A shorter threshold should be chosen after resume is measured (question 8).
- **The idle limit for goal agents** keeps counting from `idle_since` while the computer is suspended. Ending an idle agent is a database change and needs no wake.
- **Secret and token rules.** The node drops a computer's rules when it suspends, so it holds no secrets for computers that are not running. On wake, `ensure_running` sends `SetComputerSecrets` before `StartComputer`, so the first request after resume carries current credentials. The node accepts rules for any computer it holds. GitHub token refresh already targets only running goal computers (`deliver_goal_computers` uses `list_running_for_org`), so suspended ones are skipped and get a fresh mint on resume.

### The gateway token must outlive a suspend

`handle_start` mints the session's gateway token with `token_ttl` (one hour, `sf-server/src/app.rs:399`). The guest bakes it into OpenCode's configuration at launch (`OPENCODE_CONFIG_CONTENT`, `sf-guest/src/launch.rs`). Nothing refreshes it, and the gateway rejects expired tokens (`sf-gateway/src/proxy.rs:107`).

From reading the code, without testing it, any session whose agent was started more than an hour ago can no longer call a model. A long-lived goal orchestrator is the obvious case. Suspend makes it certain for every computer idle longer than an hour.

The gateway already refuses tokens of sessions that have ended (`grant` filters terminal sessions, `pg/gateway_backend.rs`). The smallest fix is therefore to make the token valid for the session's life, with expiry far in the future, and rely on that check to revoke it. The alternative is a token the guest's local gateway proxy attaches and the node refreshes, which turns the plain byte relay in `gateway_proxy.rs` into an HTTP proxy. Question 7.

### What a suspended computer costs, and how that is bounded

**On disk**, a suspended computer holds:

- its disk;
- the memory file, up to the guest memory size (its allocated size is to be measured);
- the small vmstate file (to be measured).

After a resume the memory file stays until the next suspend or stop, because it is mapped.

**The bound.** The node counts `memory_mib` of every suspended computer, and of every running computer that was resumed from a snapshot, against its disk capacity (`Capacity.disk_gib_free`). When the files would not fit, it refuses the suspend and the computer keeps running. Suspended computers that are never woken still hold disk indefinitely. Converting them to `Stopped` after a period, by deleting the memory file and letting the next wake cold-boot through Part 2, would cap that. Question 10.

**Memory and vCPUs** are reserved by spec, not by use (`CapacityTracker` in `dispatch.rs`). Suspending a computer frees real host memory. It frees scheduling capacity only if the node also releases the reservation, which in turn means a resume can find the node full. Question 11.

### Smallest version worth shipping

Full-snapshot suspend and resume of `Persistent` computers on Firecracker, the idle rules above, wake-up at the entry points listed, the restore-once rule, `clock_realtime`, disk accounting, and the gateway token fix.

**Deliberately left out:**

- Diff snapshots, and the Uffd memory backend.
- Moving suspended computers to another node, and uploading snapshots to blob storage.
- Suspending computers with pending approvals.
- Suspending `Ephemeral` computers.
- Evicting other computers to make room for a resume.
- Converting long-suspended computers to stopped.

### Contract changes

- `sf-core`: none. `StopMode::Suspend`, `ComputerState::Suspended` and `BackendCapabilities.memory_snapshot` already exist.
- `sf-compute`: none. `start` already says it resumes a suspended computer.
- `sf-proto`: none for suspend itself. `ErrorCode::InvalidState` carries "computer busy". A guest set-time request is needed only if `clock_realtime` proves unusable.
- Database migration: add `computers.suspended_at timestamptz`, and `computers.last_activity_at timestamptz` for computers without sessions. The state check already allows `'suspended'`.
- Gateway: the token lifetime change (question 7).

### Failure cases and tests

| Case | Test |
|---|---|
| Suspend and resume keep processes, `/tmp` and the agent | Gated Firecracker test. Start `sleep 3600` and write `/tmp/x`, suspend, check the process is gone on the host and the files exist, resume, and check the same pid, `/tmp/x` and a working guest link. Record the timings and file sizes. |
| Clock after resume | Gated test: suspend for 60 s, resume, and the guest `date` is within 1 s of the host. |
| Snapshot restored at most once | Gated test: after a resume, a second load of the same snapshot is refused. Kill Firecracker after the resume and expect `Crashed`, not a second load. |
| Agent image changed during suspend | Table test: a digest mismatch gives `IncompatibleSnapshot`. A `sf-server` test then cold-boots through the Part 2 path. |
| Concurrent wakes | `sf-server` Postgres test: two prompts and a terminal attach on a suspended computer send exactly one `StartComputer`. |
| Busy computer | `sf-node` test with injected CPU readings: a suspend is refused with "computer busy". |
| Idle rules | `sf-server` Postgres tests with `FakeBackend` (which supports `Suspend`): no suspend with a running or awaiting-approval session, a queued prompt or an open tunnel; suspend after `idle_suspend_secs`. |
| Secrets around suspend | Link test: the node drops the rules on suspend. `sf-server` test: `SetComputerSecrets` is sent before `StartComputer`. |
| Gateway token after an hour | `sf-gateway` test: a token for a live session older than the old lifetime is accepted, and one for an ended session is refused. |
| Disk bound | `sf-node` test: a suspend that would exceed `disk_gib_total` is refused. |

### Issues

10. **gateway: session tokens stay valid for the session's life.** Mint tokens that the gateway accepts while the session is live and refuses once it has ended. Test with a session older than the current one-hour lifetime. This fixes long-lived sessions today and is a prerequisite for suspend.
11. **firecracker: suspend to disk and resume.** Implement `StopMode::Suspend` and `start` from `Suspended` as described: full snapshot, stable `agent.ext4`, `clock_realtime`, mark consumed before resume, alternating memory file names, files deleted on destroy, `memory_snapshot: true`. Gated tests for processes, clock, restore-once and timings.
12. **node: suspend accounting and the busy check.** Count memory files against disk capacity and refuse a suspend that does not fit. Refuse with "computer busy" when Firecracker CPU time grew over the threshold in the last minute. Drop secret rules on suspend. Unit and link tests.
13. **server: wake suspended computers on demand.** Add `ensure_running` with compare-and-set, secrets first, and a cold-boot fallback through Part 2. Use it in `handle_prompt`, `http/exec.rs`, `http/files.rs` and `ensure_shared_computer_running`. Destroy deletes suspended computers. Add `computer.resumed` audit events. Postgres tests.
14. **server: suspend idle persistent computers.** Add a loop like the reaper that applies the idle rules, plus per-computer tunnel counts in the hub, `suspended_at` and `last_activity_at`, and `computer.suspended` audit events. Postgres tests with `FakeBackend`.
15. **bench: measure suspend and resume.** Extend `bench/scale` within the 08 safety limits. Measure snapshot time, memory file apparent and allocated size, vmstate size, resume time to the guest `Hello`, first-prompt latency after resume against before, host `MemAvailable` freed, and idle VM CPU. Publish with revision and hardware. These numbers set the idle threshold and the busy threshold.

---

## Part 4: memory defaults

### What we know

- **Idle cost.** An idle 2 GiB computer costs 650.0–666.9 MiB of Firecracker PSS (08). The 512 MiB kill-test computers ran the fake-provider workload. Neither number says what a real agent needs during a build or a test run.
- **Placement is by spec, not use.** The scheduler and node reserve memory by spec size (`CapacityTracker`), and the node offers 75% of `MemTotal` by default (`default_memory_mib` in `sf-node/src/main.rs`). On a 31 GiB host that is room for about eleven 2 GiB computers whatever they actually use. 08 had to override it with `--memory-mib`. A smaller default raises density without any balloon.
- **Touched memory never goes back.** Without a balloon, memory a guest has touched is never returned to the host until the VM stops. No balloon is configured (`sf-firecracker/src/api.rs` has no balloon call). A computer that peaked during a build stays at its peak while idle.
- **What the balloon offers.** Firecracker 1.18's balloon has three relevant features ([ballooning.md](https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/ballooning.md)):
  - an inflate/deflate target, which needs a controller to choose targets, and `deflate_on_oom` is "not meant to be used continually";
  - free page reporting (since 1.14), enabled before boot and running continually, so the guest hands freed pages back;
  - free page hinting, which is a developer preview.

  Our guest kernel has `CONFIG_VIRTIO_BALLOON=y` and `CONFIG_PAGE_REPORTING=y`.
- **What reporting cannot do.** Free page reporting returns free pages only. Guest page cache is not free, and it stays.

### Is a balloon worth it, given Part 3?

After Part 3 an idle computer costs no host memory once it suspends. A balloon would then matter in two places:

- **Between suspends.** These are computers active recently, or kept awake by the busy check, that hold their peak.
- **Snapshot size.** It would only help if the full memory file leaves reported pages as holes, which is unsure (Part 3).

So free page reporting, the one feature that needs no controller, is worth enabling only if measurement shows it cuts post-workload memory or snapshot size enough, at a small CPU cost. Inflate/deflate targets and hinting are not worth it now.

**Decided (2026-12-20):** free page reporting is on by default. On the 5-minute workload Firecracker CPU rose 0.004% and wall time 0.57%, while settled host memory for a 2 GiB computer fell from 1,255 MiB to 318 MiB, and snapshots keep the balloon state the computer booted with (decision 38, [08](08-scale-baseline.md), "Free page reporting and reclaim with a long workload").

### What to measure to decide

Run within the 08 safety limits, with a cheap model and the benchmark task set from `bench/`:

1. Peak and idle guest memory per task at 1, 2 and 4 GiB: `MemTotal − MemAvailable` from guest `/proc/meminfo`, sampled through exec. Also record OOM kills from guest `dmesg`, task success, and wall time.
2. Host Firecracker PSS 5 minutes after each task returns to idle, at 2 GiB, with and without `free_page_reporting`.
3. Firecracker CPU time during a build with and without reporting.
4. Snapshot memory file allocated size with and without reporting, and after `echo 3 > /proc/sys/vm/drop_caches` in the guest before the snapshot.

Proposed decision rule (question 12): the default is the smallest size at which the task set has no OOM kill and p95 peak use is at most 75% of the size. Reporting is enabled if it lowers post-workload idle PSS or snapshot allocated size by at least a quarter, at under 1% extra CPU.

### Issues

16. **bench: memory by computer size on real tasks.** Measurements 1 to 4 above, published with revision, configuration and hardware. No product change.
17. **firecracker: free page reporting** (only if issue 16 meets the rule). Configure the balloon with `free_page_reporting` before boot, plus a gated test that guest memory freed after a large allocation returns to the host.
18. **server: default computer memory** (after issue 16). Change the API default in one place and record the measurement that justifies it in `docs/decisions.md`.

---

## All issues in dependency order

| # | Title | Depends on |
|---|---|---|
| 1 | guest: attach-only session requests and run-id idempotent prompts | none |
| 2 | firecracker: computer records and adoption of live VMs at start-up | none |
| 3 | node: keep computers across restarts and `SIGTERM` | 2 |
| 4 | server: re-attach sessions after a node reconnects | 1, 3 |
| 5 | bench: rerun the kill tests after node recovery | 4 |
| 6 | core: crashed computer state and restart counters | none |
| 7 | firecracker: crashed VMs keep their disk and boot again | 2, 6 |
| 8 | guest: resume an agent's ACP session after a restart | 1 |
| 9 | server: restart crashed computers within limits | 4, 6, 7, 8 |
| 10 | gateway: session tokens stay valid for the session's life | none; can go first |
| 11 | firecracker: suspend to disk and resume | 2, 7 |
| 12 | node: suspend accounting and the busy check | 3, 11 |
| 13 | server: wake suspended computers on demand | 9, 10, 11 |
| 14 | server: suspend idle persistent computers | 12, 13 |
| 15 | bench: measure suspend and resume | 14 |
| 16 | bench: memory by computer size on real tasks | none |
| 17 | firecracker: free page reporting | 16 |
| 18 | server: default computer memory | 16 |

## Open questions

1. **What should `SIGTERM` do to running computers?** Recommendation: detach and leave them running, because that is how upgrades and supervisor restarts arrive. Stopping every computer on a node becomes an explicit drain that the control plane or an operator asks for. This reverses the current tested behaviour.
2. **How do VMs escape the node's cgroup?** Recommendation: document `KillMode=process` now. Put each VM in its own cgroup under a dedicated slice when the jailer is adopted, which also brings per-VM memory accounting. A transient `systemd-run --scope` per VM is the runner-up: it ties nodes to systemd and adds a process per start.
3. **After Part 1 but before Part 2, what happens to a session whose agent is gone after a node restart?** Recommendation: end it `failed` with `agent not running after node restart`, never start a fresh agent silently.
4. **Should the agent be told its previous turn was interrupted?** Recommendation: yes. Prefix the next prompt after a restart with one fixed line saying the computer restarted, running processes and unsaved changes were lost, and it should check its work before continuing. Store it in the transcript as part of that prompt so people see what the agent saw.
5. **If `session/resume` and `session/load` both fail after a crash, should a fresh agent continue?** Recommendation: no, end the session `failed` with the reason. A fresh agent without its history would act on a task it no longer understands. Revisit if crashes turn out to be common.
6. **Is three restarts per hour the right crash-loop limit, and should it be configurable?** Recommendation: a constant of 3 in a rolling hour, not configurable until a real need appears.
7. **How should the gateway token survive long sessions and suspends?** Recommendation: valid for the session's life, relying on the existing refusal of ended sessions as revocation. A leaked token then works until the session ends rather than for an hour. Refreshing tokens through an HTTP-aware guest proxy is the runner-up and costs a proxy rewrite.
8. **What idle threshold suspends the shared goal computer?** Recommendation: keep 1800 s until issue 15 measures resume. If resume to the guest `Hello` is under one second, lower it to 300 s for shared goal computers.
9. **Should a computer with background CPU activity be kept awake?** Recommendation: yes, with the CPU threshold set from the measured idle VM. Freezing a build the agent left running would surprise people more than the memory it costs.
10. **How long are suspended computers kept with their memory file?** Recommendation: convert a computer suspended for 7 days to `Stopped`, deleting the memory file, so the next wake cold-boots and resumes the agent's history through Part 2. This needs Part 2 and is a separate issue after 14.
11. **Should a suspended computer release its memory and vCPU reservation?** Recommendation: yes. Otherwise suspend saves host memory the scheduler will not use. When a resume finds no room, the control plane suspends the least recently active idle computer on that node and retries, and the prompt waits meanwhile. This adds an eviction issue after 14.
12. **Are the memory decision rule and thresholds right** (no OOM, p95 peak ≤ 75%, reporting kept at ≥ 25% saving for < 1% CPU)? Recommendation: adopt them for issue 16 and record the result in `docs/decisions.md`.
13. **Must a node release always be able to talk to the guests already running?** Recommendation: yes. Guest-link changes stay additive within a protocol version. When the version must change, the node accepts the previous guest version for as long as computers started with it may be alive.
14. **Should snapshot files be encrypted at rest?** Recommendation: not in this work. They hold the same kind of data as `disk.ext4`, which is not encrypted either. Keep them 0600 in the node's state directory, never copy them off the host, and document that host disks and swap need the operator's protection, as Firecracker's production guide says.
15. **Should a host reboot restart computers automatically?** Recommendation: yes, through Part 2, counted against the same restart limit, so a node coming back after maintenance resumes its work.

## Sources

Firecracker, at tag v1.18.0:

- Snapshot support: <https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/snapshot-support.md>
- Snapshot versioning: <https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.18.0/docs/snapshotting/versioning.md>
- Random for clones (VMGenID and entropy): <https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/random-for-clones.md>
- Page faults on resume (Uffd): <https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/snapshotting/handling-page-faults-on-snapshot-resume.md>
- Vsock: <https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/vsock.md>
- Ballooning: <https://github.com/firecracker-microvm/firecracker/blob/v1.18.0/docs/ballooning.md>
- Production host setup: <https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.18.0/docs/prod-host-setup.md>
- API definition: <https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.18.0/src/firecracker/swagger/firecracker.yaml>
- Changelog: <https://raw.githubusercontent.com/firecracker-microvm/firecracker/v1.18.0/CHANGELOG.md>

OpenCode and ACP:

- OpenCode ACP capabilities: <https://raw.githubusercontent.com/anomalyco/opencode/v2.4.6/packages/cli/src/acp/service.ts> and <https://github.com/anomalyco/opencode/blob/1917f0eb4a91e2b2b1a6c6ef62ed63e679165d64/packages/cli/src/acp/service.ts>
- OpenCode history replay: <https://raw.githubusercontent.com/anomalyco/opencode/dev/packages/cli/src/acp/replay.ts>
- OpenCode session storage schema: <https://raw.githubusercontent.com/anomalyco/opencode/v2.4.6/packages/core/src/session/sql.ts>
- OpenCode ACP docs: <https://opencode.ai/docs/acp/>
- OpenCode troubleshooting (storage location): <https://opencode.ai/docs/troubleshooting/>
- ACP session setup (`session/load`, `session/resume`): <https://agentclientprotocol.com/protocol/session-setup>
- ACP session resume RFD: <https://agentclientprotocol.com/rfds/session-resume>
