# 08: Scale baseline for memory per idle session and recovery

Measured on 2026-12-18 between 10:10:12 UTC and 10:13:55 UTC on the revision `653bbfc0b58c6a597d375d231ead2bd0f4a0e4a9` (`sf 0.0.0+653bbfc`). The product binaries were built from that revision; this script, its results and this document were added in the following change. The raw output is [`bench/scale/results/2026-12-18.json`](../../bench/scale/results/2026-12-18.json); every number below comes from that file or from the configuration recorded in it.

## Hardware and configuration

- **Host:** NixOS 27.05 (Axolotl), host kernel Linux 6.18.66.
- **CPU:** 13th Gen Intel(R) Core(TM) i5-13500. `nproc` reported 12 usable CPUs; `os.cpu_count()` reported 20 online logical CPUs.
- **Memory:** 31.09 GiB total RAM; 19.22 GiB `MemAvailable` in the N=0 baseline.
- **Firecracker:** v1.18.0.
- **Guest kernel:** Linux 6.1.194, SHA-256 `bd5a9e387316661ffbe4fe37c016856c7d9e03123a6842b3e88d2b9d2ce325f9`.
- **Guest rootfs:** `rootfs.ext4`, 571,473,920 bytes, SHA-256 `1f7cdbd9421b297f909f527ea1f2978ba1645e20a3fc72952b3d87022790fd3f`.
- **Guest agent image:** `agent.ext4`, 1,548,746,752 bytes, SHA-256 `e9e0fb35419b009594509a67f6f3bfcf860488aebc9cb1736a2fa4daf51ba27d`.
- **Guest binary:** `sf-guest`, SHA-256 `02f60d361e53d0630601e5603600673f9d68a148b7543e31b3b7f6457c8e0fda`.
- **Control plane:** `sf server run --listen 127.0.0.1:<port> --public-url http://127.0.0.1:<port> --data-dir <run>/data --allow-private-providers`, with its own database `postgres:///sf_scale_213?host=/tmp/sf-pg`.
- **Node:** `sf-node --url ws://127.0.0.1:<port>/v1/node/connect --state-dir <run>/node --vcpus 512 --memory-mib 262144 --disk-gib 2048 --kernel vmlinux --rootfs rootfs.ext4 --agent-image agent.ext4 --guest-bin sf-guest`. The Firecracker, `resize2fs` and `e2fsck` binaries came from `nix develop`'s `PATH`.
- **Model provider:** the local fake provider in `web/e2e/fake-provider.mjs`, registered as `fake` (`openai-compatible`, base URL `http://127.0.0.1:<fake_port>/v1`, model `fake/fake-model`, input and output price 1000 USD per million tokens, throwaway key `fake-key-not-real`). No real API key was used and no real model was contacted.
- **Memory benchmark computers:** 2 vCPUs, 2048 MiB RAM and 10 GiB disk per session (the API defaults, passed explicitly), `OPENCODE_DISABLE_MODELS_FETCH` unset. Each session was created with no prompt and measured once idle.
- **Kill-test computers:** 1 vCPU, 512 MiB RAM and 4 GiB disk per session, with environment `OPENCODE_DISABLE_MODELS_FETCH=1` so OpenCode does not fetch model metadata from the internet during the test.

## Method and reproduction

The benchmark is [`bench/scale/scale.py`](../../bench/scale/scale.py). It starts a private fake provider, control plane, node and Postgres database; keeps everything in `/tmp/sfs213` and port range `19180` upward; measures; kills processes with `SIGKILL`; and tears down its own processes, database and run directory in a `finally` block, including on failure. It does not touch the demo stack or any process it did not start.

Reproduce from the repository root:

```sh
nix develop
cargo build --release -p sf-cli -p sf-node
python3 bench/scale/scale.py \
  --guest-dir .sf/guest \
  --output bench/scale/results/2026-12-18.json
```

The run read prebuilt guest files from the `.sf/guest` directory of another checkout of the same revision; the paths in the JSON are written relative to the repository root. When the files are under this checkout, omit `--guest-dir`. The script also accepts `--mode memory` or `--mode kill` to run one half.

**Limits applied to the run.** These tighter host-safety limits were in force for the measured run and are recorded in the JSON configuration:

- Memory-ramp targets were N = 1, 10, 25 and 50; N = 100 was not run.
- At most 2 sessions were started concurrently in every phase.
- Before starting each further session the script checked `MemAvailable` and the 1-minute load average. It stopped ramping, reporting the N reached and why, if `MemAvailable` was below 8.00 GiB or the 1-minute load average was above 6.00. If the load average was above 6.00 it waited up to 60 s for it to settle before giving up and stopping the ramp.
- Never more than 50 microVMs were alive at once, in any phase. Before starting a run, the script checked that no Firecracker process remained for its state directory (0 found before each stack start) and took an exclusive lock at `/tmp/sf-scale-213.lock` so two instances of the script cannot run at once.
- Every run removes its own state directory under `/tmp` (including on failure); `/tmp/sfs213` was removed after the run.
- Smoke runs were kept to N <= 3. No smoke run was made after the tightened-limit change; the single complete memory-plus-kill run above is the run whose results are published here.

**Memory and session-start method.** Sessions were started with `POST /v1/projects/default/sessions` with the resources above and no prompt. Before dispatching each further session, the script read `/proc/meminfo` and the 1-minute load average and stopped when `MemAvailable` was below 8.00 GiB, when the measured per-session footprint plus sessions already starting would take it below 8.00 GiB, or when the load average stayed above 6.00 after the 60 s wait. Starts were bounded to at most 2 in flight and to the 50-microVM cap. Session start time was measured from immediately before the create request until a poll of `GET /v1/sessions/{id}` first reported `status: idle`, polling every 0.1 s. Before each memory measurement and before each kill action, the script waits until the 1-minute load average is below 4.00 and records it; the recorded 1-minute load averages were 3.60, 3.82 and 4.29 at N = 1, 10 and 17, and 3.84, 3.30 and 3.10 immediately before the three kills.

Memory was read from `/proc/<pid>/smaps_rollup` for the control plane, the node agent and every Firecracker process belonging to the run's node state directory. PSS is the primary attribution; RSS is reported alongside it. Guest page cache is the host page-cache residency of every per-computer `disk.ext4`, read with `fincore --json --bytes`. Postgres connections were counted from `pg_stat_activity` for the run's database. Per-session host PSS is `(node PSS + Firecracker PSS total + guest disk page cache) / N`; the control plane is reported separately. PSS counts shared pages once across processes, so summed PSS of node, Firecracker and disk cache is an attribution, not a promise that another process's shared pages behave identically.

**Kill-test method.** Each kill scenario started 20 idle sessions and 5 mid-turn sessions, waited until all 25 were idle and the 1-minute load average was below 4.00, then sent `slow-response for the scale kill test <n>` to the 5 mid-turn sessions through the fake provider. The script confirmed all 5 were `running` and the fake provider had logged all 5 slow requests, then sent `SIGKILL` to the target process. A killed control plane or node agent was restarted by the script with the same command, database and state directory, as a supervisor would. It then probed every session that was no longer `running` with `reply: ok-after-kill`, waiting for sessions to be idle where a slow turn was already in progress. A session counted as surviving only if the probe returned the expected single assistant reply, its event `seq` values were contiguous from 1 with no missing or duplicate sequence numbers, it had one completed run terminal per run, and its expected slow-turn and probe replies each appeared exactly once. Recovery time is measured from the `SIGKILL` to the probe's completion.

## Results

### Memory per idle session

Values are rounded to 0.1 MiB or 0.01 GiB for this table; the JSON has full precision.

| N idle sessions | Node PSS (total) | Node RSS (total) | Firecracker PSS per VM (mean) | Firecracker RSS per VM (mean) | Firecracker PSS (total) | Firecracker RSS (total) | Firecracker SwapPSS per VM (mean) | Guest disk page cache (total) | Host PSS per idle session incl. page cache | Host RSS + page cache per idle session | MemAvailable after measurement |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 0 | 7.6 MiB | 9.6 MiB | — | — | 0.0 MiB | 0.0 MiB | — | 0.0 MiB | — | — | 19.22 GiB |
| 1 | 8.4 MiB | 10.5 MiB | 666.9 MiB | 668.5 MiB | 666.9 MiB | 668.5 MiB | 0.0 MiB | 124.4 MiB | 799.7 MiB | 803.4 MiB | 18.53 GiB |
| 10 | 9.0 MiB | 11.1 MiB | 662.3 MiB | 667.3 MiB | 6622.7 MiB | 6672.8 MiB | 0.0 MiB | 1342.9 MiB | 797.5 MiB | 802.7 MiB | 12.98 GiB |
| 17 | 9.4 MiB | 11.6 MiB | 650.0 MiB | 655.1 MiB | 11049.3 MiB | 11137.5 MiB | 0.0 MiB | 19.9 MiB | 651.7 MiB | 657.0 MiB | 9.05 GiB |

The incremental host PSS per session (against the N=0 node baseline) was 792.2 MiB at N = 1, 796.7 MiB at N = 10 and 651.2 MiB at N = 17. At N = 17 the kernel had reclaimed nearly all of the per-computer disk page cache (1342.9 MiB at N = 10 down to 19.9 MiB); no Firecracker SwapPSS was recorded. The measurements show the cost is dominated by each running Firecracker process and its guest RAM, not by the node agent (about 8–9 MiB PSS total regardless of N).

### Control plane memory and Postgres connections

| N idle sessions | Control plane PSS | Control plane RSS | Postgres connections (total) | Postgres connections by state |
|---:|---:|---:|---:|---|
| 0 | 16.9 MiB | 18.9 MiB | 10 | `idle` 10 |
| 1 | 17.8 MiB | 19.8 MiB | 10 | `idle` 10 |
| 10 | 17.9 MiB | 20.0 MiB | 10 | `idle` 10 |
| 17 | 18.0 MiB | 20.2 MiB | 10 | `idle` 10 |

The control plane's own memory and connection count did not grow measurably across the reached range: 16.9–18.0 MiB PSS and 10 idle Postgres connections at every measurement.

### Session start time (request to idle)

The N = 10 row is the 9 sessions added from N = 1 to reach N = 10; the N = 17 row is the 7 sessions added from N = 10 before the ramp to 25 stopped. Sessions in a step were started with up to 2 concurrent create requests. p95 uses nearest-rank over the step's durations.

| Step | Sessions added | Max concurrent | Min | Median (p50) | p95 | Max |
|---|---:|---:|---:|---:|---:|---:|
| N = 1 | 1 | 1 | 5.05 s | 5.05 s | 5.05 s | 5.05 s |
| N = 10 | 9 | 2 | 2.15 s | 2.26 s | 3.29 s | 3.29 s |
| Ramp to N = 25, stopped at N = 17 | 7 | 2 | 2.29 s | 2.36 s | 3.82 s | 3.82 s |

**Where the ramp stopped.** Targets were 1, 10, 25 and 50. The script reached N = 17, then stopped before starting session 18 of the ramp to 25: `MemAvailable` was 9.32 GiB, the measured footprint per session was 0.78 GiB (`835,926,584` bytes), and 1 session was already starting, so projecting 2 sessions (that in-flight session plus the next) gave 7.76 GiB, below the 8.00 GiB floor. `SwapFree` was 6.77 GiB and the 1-minute load average was 4.31 at that point. The largest N reached was 17; N = 25 and N = 50 were not measured. The script did not work around the floor.

### Kill tests

All three scenarios used 20 idle sessions and 5 mid-turn sessions on the fake provider. The target of the Firecracker kill was the Firecracker process of the first mid-turn session. In the control-plane and Firecracker scenarios the script also verified that all 5 mid-turn sessions were `running` at the moment of the kill.

**Probe results**

| Scenario | Sessions usable after recovery | Idle usable | Mid-turn usable | All usable probes: min / p50 / p95 / max, kill to probe completion | Idle usable probes: p50 / p95 | Mid-turn usable probes: p50 / p95 |
|---|---:|---:|---:|---|---|---|
| Control plane `SIGKILL` | 25 / 25 | 20 / 20 | 5 / 5 | 1.54 s / 2.59 s / 18.35 s / 18.35 s | 2.37 s / 3.01 s | 17.82 s / 18.35 s |
| Node agent `SIGKILL` | 0 / 25 | 0 / 20 | 0 / 5 | — | — | — |
| One Firecracker `SIGKILL` | 24 / 25 | 20 / 20 | 4 / 5 | 0.46 s / 1.41 s / 15.80 s / 15.80 s | 1.25 s / 1.93 s | 15.59 s / 15.80 s |

The mid-turn recovery times include the remaining time of the fake provider's ~15.5 s slow response before the session can accept the probe.

**What survives**

| Failure | What survives | Recovery time | What is lost today |
|---|---|---|---|
| Control plane `SIGKILL` | 25 / 25 sessions usable again with no user action (20 idle and 5 mid-turn); all 25 pass the transcript check: event `seq` contiguous from 1, no missing or duplicate sequence numbers, no duplicate run terminals, no incomplete runs, both the slow reply and the single probe reply present exactly once. | The restarted control plane answered HTTP health checks 0.10 s after the kill; the node link reconnected at 1.20 s. Idle sessions completed a usable probe at p50 2.37 s and p95 3.01 s; mid-turn sessions completed a usable probe at p50 17.82 s and p95 18.35 s (their slow turns finished and are in the transcript). | Nothing was lost in the stored transcripts or in-flight turns in this test: the 5 mid-turn slow turns survived and completed after reconnect. Not tested: prompts sent while the control plane was down. |
| Node agent `SIGKILL` | Only the stored control-plane transcripts survive, and they remain gapless and duplicate-free in event `seq` (all 25 contiguous from 1, no missing or duplicate sequence numbers, no duplicate run terminals). No session is usable; 0 / 25 survive. | The node agent restarted and reconnected at 0.73 s; all 25 sessions were marked failed at 0.97 s with reason `lost: not present on node after reconnect`. No usable recovery. | All 25 computers on that node, including the 20 idle computers and the 5 computers running mid-turn work. All 25 sessions end `failed` and reject prompts with HTTP 409 (conflict, `session has ended`). The 5 in-flight turns are lost with no assistant completion and no run terminal event (5 incomplete runs, each only `run.started` and the user `message.completed`). The 25 Firecracker processes that were still alive after the node kill are killed by the restarted node's leftover-state cleanup (25 cleanup log lines; 0 Firecracker processes remain) and the computer directories are removed. No automatic restore or resume from snapshot happened. |
| One Firecracker `SIGKILL` (a mid-turn session) | The other 24 / 25 sessions (20 idle and 4 remaining mid-turn) are usable again with no user action and pass the transcript check: contiguous `seq` from 1, no missing/duplicate sequence numbers, no duplicate run terminals, no incomplete runs, expected slow and probe replies exactly once. | The killed session's session record became `failed` at 0.13 s with reason `computer failed: firecracker exited unexpectedly`. For the other 24 sessions, usable probes completed at p50 1.41 s (idle p50 1.25 s, p95 1.93 s; remaining mid-turn p50 15.59 s, p95 15.80 s). | The killed session's computer and its in-memory state, including its in-flight slow turn and assistant reply. That session ends `failed` and rejects prompts with HTTP 409 (`session has ended`); its stored transcript has one incomplete run (`run.started` and user `message.completed`, with no assistant message and no run terminal event). The 24 other sessions keep their state. No automatic restore or resume from snapshot happened. |

Across all three scenarios, the control plane's stored event logs remained sequence-contiguous with no duplicate sequence numbers. The loss after a node kill and after a Firecracker kill is the live computer/agent state and the unfinished turn, which the control plane cannot reconstruct from the transcript alone today.

## Caveats

- **Single host, shared machine.** One physical host ran the control plane, node, Postgres, fake provider and all microVMs, and the owner's other services were running on it. The 1-minute load average was checked and recorded before every kill action and every memory measurement, and the run stayed within the 2-session, 8.00 GiB, 6.00 load and 50-microVM limits above. The recorded 1-minute load averages were 3.60, 3.82 and 4.29 at the N = 1, 10 and 17 measurements, and 3.84, 3.30 and 3.10 before the three kills. The script's current partial-stop path also waits for the load average to fall below 4.00 before sampling; the N = 17 partial-stop sample was taken at 4.29 in this run before that wait was added to that branch. This is not a multi-host or production-hardware result.
- **Fake provider only.** No real model or API key was used. Memory sessions had no prompt; kill-test mid-turn sessions streamed a fixed synthetic reply from `web/e2e/fake-provider.mjs` at 200 ms per 12-character chunk. Model-call latency, token throughput and real agent memory growth are not measured.
- **Memory attribution.** PSS from `smaps_rollup` assigns shared pages fractionally; RSS is reported but double-counts shared pages across processes. Guest disk page cache is only the host page cache of each per-computer `disk.ext4`; shared base images, kernel pages and executables cached once are not assigned per session. At N = 17 the kernel had reclaimed most of the per-computer disk page cache (19.9 MiB total versus 1342.9 MiB at N = 10), so the per-session numbers move with host memory pressure and are not a fixed per-VM constant. Memory was sampled after each step became idle and shortly after start, not after hours of idle time.
- **Ramp coverage.** The 8.00 GiB `MemAvailable` safety floor stopped the ramp at N = 17 on this 31 GiB host. N = 25 and N = 50 were not measured (and N = 100 was not run by the tightened limits), and no numbers are extrapolated for them. The N = 17 step had 7 sessions added from N = 10; its start-time statistics describe those 7 concurrent starts, not a single-session start at N = 17.
- **Start-time resolution and concurrency.** Start time is polled at 0.1 s granularity and includes up to 2 concurrent create requests in the same step. N = 1 is a single request; the N = 10 and N = 17 rows are concurrent starts while earlier sessions were already idle. It is not a measurement of one isolated start against a settled N-session server.
- **Kill-test configuration.** Kill-test computers used 1 vCPU, 512 MiB RAM and 4 GiB disk, smaller than the memory benchmark's 2 GiB default, and set `OPENCODE_DISABLE_MODELS_FETCH=1` so OpenCode did not fetch model metadata over the internet during the longer runs. This does not change the control-plane storage or node/Firecracker lifecycle being tested, but it is a different computer spec from the memory table. Only one Firecracker process, belonging to a mid-turn session, was killed; killing an idle session's Firecracker and killing several Firecracker processes at once were not tested.
- **What was not measured.** Client disconnects, lost replies, rolling deploys, cancellation, network partitions, multiple nodes/pools, persistent computers, snapshot save/restore, disk usage per computer beyond the configured sizes, long-idle memory drift, and recovery with a real model were not measured. Control-plane and node kills were followed by the script's own restart with the same database and state directory; no separate supervisor or restart delay was modeled beyond the measured process-ready and reconnect times.

## What the numbers suggest for Part 2

- **Suspend idle computers to disk.** An idle 2 GiB session still costs 651.7–799.7 MiB of host PSS including disk page cache and keeps a live Firecracker process for its whole life (17 idle sessions reached 11.05 GiB of Firecracker PSS). Suspending idle computers to disk snapshots and resuming transparently on the next prompt targets the largest cost in the table. The node-kill result also shows that snapshots plus resume on another node would be needed to recover computers that currently disappear with their node.
- **Smaller memory defaults or ballooning.** The 2 GiB guest default resident-sets to 650.0–666.9 MiB PSS per idle Firecracker VM, while the 512 MiB kill-test computers kept 25 sessions running on this host with 8.85–9.03 GiB `MemAvailable` left after starting all 25. The idle footprint scales with the guest memory touched; smaller defaults or ballooning for idle agents are worth evaluating against real agent workloads, since the default is several times the idle resident cost measured here.
- **Recovery for lost computers and turns.** The node kill lost all 25 sessions, including 20 idle ones, and the Firecracker kill lost one session and its in-flight turn with an incomplete run; the control-plane kill lost nothing observable. Part 2 issues should cover restoring or resuming lost computers from stored state so a node failure does not end every session on the node and a process death does not silently drop an in-flight turn.

## After node recovery (#239 to #242)

Measured on 2026-12-18 between 18:17:55 UTC and 18:21:31 UTC on the revision `41cb79882105c9ec2ba84105b03c147ef0b37312` (`sf 0.0.0+41cb798`). The binaries were built from that revision; the only uncommitted change at run time was the benchmark script change for this issue and the results file. The raw output is [`bench/scale/results/2026-12-18-kill-after-recovery.json`](../../bench/scale/results/2026-12-18-kill-after-recovery.json); every number below comes from that file or the configuration and host metadata recorded in it. The first-run results above and in [`2026-12-18.json`](../../bench/scale/results/2026-12-18.json) are unchanged.

This run measured the kill tests after Part 1 of [09-recovery-and-suspend.md](09-recovery-and-suspend.md): a restarted node agent adopts its live microVMs and the control plane re-attaches their sessions.

### Hardware and configuration

- **Host:** NixOS 27.05 (Axolotl), host kernel Linux 6.18.66; 13th Gen Intel(R) Core(TM) i5-13500, `nproc` 12 usable CPUs and `os.cpu_count()` 20 online logical CPUs; 31.09 GiB total RAM.
- **Firecracker:** v1.18.0.
- **Guest image:** read with `--guest-dir .sf/guest` for the current revision. Guest kernel Linux 6.1.194, SHA-256 `bd5a9e387316661ffbe4fe37c016856c7d9e03123a6842b3e88d2b9d2ce325f9`; `rootfs.ext4` 571,473,920 bytes, SHA-256 `3805cff667d938b2981defcf95ed23e3ad1760e3695c519cedfdb386405ec8fe`; `agent.ext4` 1,548,746,752 bytes, SHA-256 `02b9d8872edee61153d6d4c78fb1604172cdfe969c91eab1262d45523f2846a9`; `sf-guest` SHA-256 `802ea688e24df79b152ba492e58c8aa762535332c0258b60770ec5aa76497fb4`.
- **Control plane:** `sf server run --listen 127.0.0.1:<port> --public-url http://127.0.0.1:<port> --data-dir <run>/data --allow-private-providers`, against its own database (`postgres:///sf_scale_250_full?host=/tmp/sf-pg`).
- **Node:** `sf-node --url ws://127.0.0.1:<port>/v1/node/connect --state-dir <run>/node --vcpus 512 --memory-mib 262144 --disk-gib 2048 --kernel vmlinux --rootfs rootfs.ext4 --agent-image agent.ext4 --guest-bin sf-guest --stop-computers-on-exit`. The Firecracker, `resize2fs` and `e2fsck` binaries came from `nix develop`'s `PATH`. The node scenario restarted the node with this same command and the same state directory after the `SIGKILL`; `--stop-computers-on-exit` only affects clean `SIGTERM` teardown, not the `SIGKILL` or adoption.
- **Model provider:** the local fake provider in `web/e2e/fake-provider.mjs`, registered through the current instance-provider API (`POST /v1/instance/providers`, then scoped to the `default` org through `PUT /v1/instance/providers/{id}/access`) as `fake` (`openai-compatible`, base URL `http://127.0.0.1:<fake_port>/v1`, model `fake/fake-model`, input and output price 1000 USD per million tokens, throwaway key `fake-key-not-real`). No real API key was used and no real model was contacted.
- **Kill-test computers:** 1 vCPU, 512 MiB RAM and 4 GiB disk per session, with environment `OPENCODE_DISABLE_MODELS_FETCH=1`.

### Method differences from the first run

- This was a kill-only run (`bench/scale/scale.py --mode kill`); no memory ramp was run. The kill tests otherwise used 20 idle sessions and 5 mid-turn sessions on the fake provider, probed every session after the kill, and counted a session as surviving only if the probe returned the expected single assistant reply and the transcript checks of the first run passed.
- The script now registers the fake provider through the current instance-provider API with access limited to the `default` org; the current revision uses instance-owned providers, so the old `POST /v1/providers` route is no longer a create endpoint and an `all_orgs` provider would require prepaid org credit.
- The node scenario now expects recovery rather than failing every session. After `SIGKILL` the script starts the node again on the same state directory without wiping it, waits for the node link to reconnect, records cleanup and adoption log lines and the live Firecracker count, then probes sessions as in the other scenarios. It no longer waits for all sessions to end. The script also records the terminal event and payload for each of the 5 mid-turn runs.
- The script's kill scenarios each start 25 sessions, so at most 25 microVMs were alive at once. Before starting each further session it checked `MemAvailable` and the 1-minute load average, stopped or held dispatch at `MemAvailable` below 8.00 GiB or a 1-minute load average above 6.00 (waiting up to 60 s for the load to settle), took an exclusive lock so only one instance ran, and removed its state directory `/tmp/sf-scale-250-full` and database afterwards, including on failure.
- The guest image was rebuilt for the current revision and differs from the first run's image hashes; the host hardware and kernel are the same.

### Results

**Probe results**

| Scenario | Sessions usable after recovery | Idle usable | Mid-turn usable | All usable probes: min / p50 / p95 / max, kill to probe completion | Idle usable probes: p50 / p95 | Mid-turn usable probes: p50 / p95 |
|---|---:|---:|---:|---|---|---|
| Control plane `SIGKILL` | 25 / 25 | 20 / 20 | 5 / 5 | 1.55 s / 2.60 s / 17.94 s / 18.04 s | 2.44 s / 3.12 s | 17.62 s / 18.04 s |
| Node agent `SIGKILL` | 25 / 25 | 20 / 20 | 5 / 5 | 1.00 s / 1.96 s / 18.20 s / 18.20 s | 1.85 s / 2.70 s | 17.78 s / 18.20 s |
| One Firecracker `SIGKILL` | 24 / 25 | 20 / 20 | 4 / 5 | 0.69 s / 2.00 s / 15.77 s / 15.77 s | 1.57 s / 2.52 s | 15.56 s / 15.77 s |

The mid-turn recovery times include the remaining time of the fake provider's ~15.5 s slow response before the session can accept the probe.

**Process and recovery timings**

- **Control plane:** the restarted control plane answered HTTP health checks 0.11 s after the kill; the node link reconnected at 1.21 s; all sessions were settled at 17.82 s.
- **Node agent:** all 25 Firecracker processes were alive 0.3 s after the node `SIGKILL` and before the restart. The restarted node reconnected at 0.43 s, logged 0 cleanup lines and 25 `adopted running firecracker` lines, and still had 25 live Firecracker processes after the restart. All sessions were settled at 17.99 s.
- **One Firecracker:** the killed process belonged to mid-turn session `ses_01a28a62d9aa76f0be81d3eb978b1f7c` on computer `cmp_01a28a62d4e070aba0ee245d801cce63`; 24 Firecracker processes remained. The killed session's record became `failed` at 0.15 s with reason `computer failed: firecracker exited unexpectedly`. All sessions were settled at 15.56 s.

**Transcript checks**

All 25 sessions in all three scenarios had contiguous event `seq` values from 1, no missing or duplicate sequence numbers and no duplicate run terminals. In the control-plane and node scenarios all 25 sessions had no incomplete runs, had exactly one probe reply and had exactly one slow reply for each mid-turn session (the 20 idle sessions had no slow turn). In the Firecracker scenario the other 24 sessions passed the same checks; the killed session `ses_01a28a62d9aa76f0be81d3eb978b1f7c` ended `failed` with reason `computer failed: firecracker exited unexpectedly`, rejected the probe with HTTP 409 (`conflict`, `session has ended`), and its transcript had one incomplete run `run_01a28a62fe7575dd9b27672caa362526` containing only `run.started` and the user `message.completed` (no assistant message and no run terminal).

**Node scenario mid-turn outcomes**

All 5 mid-turn runs in the node-agent scenario ended `run.completed` with `stop_reason: end_turn`; none ended `run.failed`. Each produced one slow assistant reply in its transcript and its probe reply once.

| Session | Mid-turn run | Terminal | Reason |
|---|---|---|---|
| `ses_01a28a618ab875918533b564175d0d84` | `run_01a28a61aa1370dab383da15c21606e2` | `run.completed` | `end_turn` |
| `ses_01a28a618b1d731382cd58eb5f68c8db` | `run_01a28a61aa1471c2bb05bdff0d38466a` | `run.completed` | `end_turn` |
| `ses_01a28a6196a474aeb209f00c5d3295b5` | `run_01a28a61aa1576d4838a2d2f6c788e4e` | `run.completed` | `end_turn` |
| `ses_01a28a6196637422a560ea875c7ecffc` | `run_01a28a61aa16774781b5b34491a7a5d7` | `run.completed` | `end_turn` |
| `ses_01a28a61a1ce72ce900b6de5f620a652` | `run_01a28a61aa177716a1ed764cc51ccca7` | `run.completed` | `end_turn` |

**Before and after, per scenario**

- **Control plane `SIGKILL`:** before, 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes min / p50 / p95 / max 1.54 s / 2.59 s / 18.35 s / 18.35 s, idle p50 / p95 2.37 s / 3.01 s, mid-turn p50 / p95 17.82 s / 18.35 s, control plane ready 0.10 s and node reconnected 1.20 s, all transcripts passing. After, 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes 1.55 s / 2.60 s / 17.94 s / 18.04 s, idle 2.44 s / 3.12 s, mid-turn 17.62 s / 18.04 s, control plane ready 0.11 s and node reconnected 1.21 s, all transcripts passing; all 5 mid-turn runs ended `run.completed` (`end_turn`).
- **Node agent `SIGKILL`:** before, 0 / 25 sessions usable (0 idle, 0 mid-turn), no usable recovery times; the restarted node adopted 0 microVMs and logged 25 cleanup lines, all 25 sessions were failed at 0.97 s with reason `lost: not present on node after reconnect`, all 25 stored transcripts stayed contiguous and duplicate-free but the 5 mid-turn runs were incomplete (`run.started` and user `message.completed`, no terminal). After, 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes 1.00 s / 1.96 s / 18.20 s / 18.20 s, idle 1.85 s / 2.70 s, mid-turn 17.78 s / 18.20 s; the restarted node adopted all 25 microVMs (`25` adoption lines, `0` cleanup lines, 25 Firecracker processes alive) and reconnected at 0.43 s; all 25 transcripts passed with no incomplete runs, and all 5 mid-turn runs ended `run.completed` (`end_turn`).
- **One Firecracker `SIGKILL`:** before, 24 / 25 sessions usable (20 idle, 4 mid-turn), usable probes 0.46 s / 1.41 s / 15.80 s / 15.80 s, idle 1.25 s / 1.93 s, mid-turn 15.59 s / 15.80 s; the killed session became `failed` at 0.13 s with reason `computer failed: firecracker exited unexpectedly` and had one incomplete run while the other 24 passed the transcript checks. After, 24 / 25 sessions usable (20 idle, 4 mid-turn), usable probes 0.69 s / 2.00 s / 15.77 s / 15.77 s, idle 1.57 s / 2.52 s, mid-turn 15.56 s / 15.77 s; the killed session became `failed` at 0.15 s with the same reason and the same one incomplete run, while the other 24 passed all transcript checks.

### Caveats specific to this run

- **Shared host load.** An earlier invocation of the full kill command stopped during session start at 12 of 25 sessions because the 1-minute load average was 7.10 after a 60 s settle wait, above the 6.00 limit; it performed no kill and its partial output was replaced by the results file above. In the measured run, load averages before the three kills were 3.93, 3.69 and 3.93. Separately, in the Firecracker scenario the script read `MemAvailable` 8.11 GiB before starting the 25th and last session and 7.58 GiB once all 25 were started (7.95 GiB after the probes); no further sessions were started after it crossed below 8.00 GiB.
- **Provider scope.** The fake provider was scoped to the `default` org so the current revision's provider budget check did not charge prepaid org credit; no real provider or real credit was involved.
- **Not measured again.** The memory-per-session table, host reboot recovery, restarting a dead microVM from its disk, suspend and resume, and recovery with a real model were not measured in this run. A host reboot is not part of the kill tests.

## After crash recovery (#252 to #255)

Measured on 2026-12-19 between 18:22:13 UTC and 18:26:21 UTC on the revision `c6f4090b76027bc858912b8ced977ebc4065889e` (`sf 0.0.0+c6f4090`). The binaries were built from that revision; the only uncommitted change at run time was the benchmark script change for this issue and the results file. The raw output is [`bench/scale/results/2026-12-19-kill-after-crash-recovery.json`](../../bench/scale/results/2026-12-19-kill-after-crash-recovery.json); every number below comes from that file or the configuration and host metadata recorded in it. The earlier results above and in [`2026-12-18.json`](../../bench/scale/results/2026-12-18.json) and [`2026-12-18-kill-after-recovery.json`](../../bench/scale/results/2026-12-18-kill-after-recovery.json) are unchanged.

This run measured the kill tests after Part 2 of [09-recovery-and-suspend.md](09-recovery-and-suspend.md): when a microVM dies, its computer keeps its disk and is restarted by the control plane, and its active sessions resume their agent.

### Hardware and configuration

- **Host:** NixOS 27.05 (Axolotl), host kernel Linux 6.18.66; 13th Gen Intel(R) Core(TM) i5-13500, `nproc` 12 usable CPUs and `os.cpu_count()` 20 online logical CPUs; 31.09 GiB total RAM.
- **Firecracker:** v1.18.0.
- **Guest image:** read with `--guest-dir .sf/guest` for the current revision. Guest kernel Linux 6.1.194, SHA-256 `bd5a9e387316661ffbe4fe37c016856c7d9e03123a6842b3e88d2b9d2ce325f9`; `rootfs.ext4` 571,473,920 bytes, SHA-256 `1d2f881d948a49ec89e4a60b7e0cd684520e86188d5f7e8ba22f953f48fc7217`; `agent.ext4` 1,548,746,752 bytes, SHA-256 `de2e61d1c742b8bd00d263f448819ee5c056149750c808f9efb0e34ba03e7de0`; `sf-guest` SHA-256 `a8dc852bd6b13c7a08822b204ef03ec5ed1c2c17d83ebdf356ae5a8027908fa0`.
- **Control plane:** `sf server run --listen 127.0.0.1:<port> --public-url http://127.0.0.1:<port> --data-dir <run>/data --allow-private-providers`, against its own database (`postgres:///sf_bench_260?host=/tmp/sf-pg`) under `/tmp/sf-bench-260` and ports from `19580`.
- **Node:** `sf-node --url ws://127.0.0.1:<port>/v1/node/connect --state-dir <run>/node --vcpus 512 --memory-mib 262144 --disk-gib 2048 --kernel vmlinux --rootfs rootfs.ext4 --agent-image agent.ext4 --guest-bin sf-guest --stop-computers-on-exit`. The Firecracker, `resize2fs` and `e2fsck` binaries came from `nix develop`'s `PATH`. The node scenario restarted the node with this same command and the same state directory after the `SIGKILL`.
- **Model provider:** the local fake provider in `web/e2e/fake-provider.mjs`, registered through the instance-provider API as `fake` (`openai-compatible`, base URL `http://127.0.0.1:<fake_port>/v1`, model `fake/fake-model`, input and output price 1000 USD per million tokens, throwaway key `fake-key-not-real`) and scoped to the `default` org. No real API key was used and no real model was contacted.
- **Kill-test computers:** 1 vCPU, 512 MiB RAM and 4 GiB disk per session, with environment `OPENCODE_DISABLE_MODELS_FETCH=1`.

### Method differences from the previous run

- This was a kill-only run (`bench/scale/scale.py --mode kill`); no memory ramp was run. The control-plane and node scenarios used 20 idle sessions and 5 mid-turn sessions on the fake provider as before. The Firecracker scenario was run twice as separate scenarios: `firecracker_idle` killed the Firecracker process of the first idle session, and `firecracker_midturn` killed that of the first mid-turn session, each with all 20 idle and 5 mid-turn sessions running.
- After the Firecracker `SIGKILL` the script no longer waits for the killed session to become `failed`. It waits up to 180 s for the killed session to be `idle` again with one `session.resumed` event and at least a second `session.started` event, records the time from kill to resumed, and then probes every session with `reply: ok-after-kill` as before.
- The transcript summary now records `session.resumed` and `session.started` counts and the error text of every `run.failed`. A session counted as surviving only if the probe returned the expected single assistant reply, its event `seq` values were contiguous from 1 with no missing or duplicate sequence numbers, it had one completed run terminal per run, its expected slow-turn and probe replies each appeared once, and: the killed session had exactly one `session.resumed` (and all other sessions none); the killed idle session had no `run.failed`; the killed mid-turn session had its open run ended by exactly one `run.failed` with the fixed message `computer stopped unexpectedly during this turn; changes made in the turn may be incomplete` and no slow assistant reply (because the interrupted turn was not retried); every other session had no `run.failed`.
- The kill scenarios now enforce the 25-microVM cap explicitly (`max_live_microvms: 25` in each scenario's JSON config). The cap check was corrected to count each started computer once rather than double-counting an in-flight session's computer.
- **Limits applied to the run.** At most 2 session starts ran at once; before starting each further session the script checked `MemAvailable` and the 1-minute load average and stopped or held dispatch if `MemAvailable` was below 8.00 GiB or load was above 6.00 (waiting up to 60 s for load to settle); before each scenario and each kill it waited for load below 4.00; never more than 25 microVMs were alive; one instance ran under the exclusive lock `/tmp/sf-scale-213.lock`; and the run directory and database were removed afterwards. The recorded 1-minute load averages were 1.81, 2.77, 3.48 and 3.37 before the four scenarios and 2.30, 3.47, 3.29 and 3.40 before the four kills. `MemAvailable` was 19.03, 19.31, 19.44 and 19.08 GiB before each scenario's first session, 9.19, 9.27, 8.84 and 9.07 GiB after all 25 sessions were started, and 9.49, 9.42, 8.89 and 9.06 GiB after the probes.
- The guest image was rebuilt for the current revision and again differs from the earlier runs' image hashes; the host hardware and kernel are the same. No product code was changed.

### Results

**Probe results**

| Scenario | Sessions usable after recovery | Idle usable | Mid-turn usable | All usable probes: min / p50 / p95 / max, kill to probe completion | Idle usable probes: p50 / p95 | Mid-turn usable probes: p50 / p95 |
|---|---:|---:|---:|---|---|---|
| Control plane `SIGKILL` | 25 / 25 | 20 / 20 | 5 / 5 | 1.65 s / 2.69 s / 17.87 s / 18.19 s | 2.44 s / 3.12 s | 17.87 s / 18.19 s |
| Node agent `SIGKILL` | 25 / 25 | 20 / 20 | 5 / 5 | 0.88 s / 1.72 s / 18.52 s / 18.52 s | 1.61 s / 2.34 s | 17.89 s / 18.52 s |
| One Firecracker `SIGKILL` (idle session) | 25 / 25 | 20 / 20 | 5 / 5 | 3.25 s / 4.20 s / 15.51 s / 15.51 s | 4.04 s / 4.73 s | 15.51 s / 15.51 s |
| One Firecracker `SIGKILL` (mid-turn session) | 25 / 25 | 20 / 20 | 5 / 5 | 2.86 s / 3.81 s / 15.53 s / 15.53 s | 3.65 s / 4.32 s | 15.53 s / 15.53 s |

The mid-turn probe times for sessions whose slow turn was not interrupted include the remaining time of the fake provider's ~15.5 s slow response before the session can accept the probe. The killed mid-turn session was usable at 4.65 s without waiting for that response because its interrupted run ended `run.failed` and was not retried.

**Process and recovery timings**

- **Control plane:** the restarted control plane answered HTTP health checks 0.11 s after the kill; the node link reconnected at 1.11 s; all sessions were settled at 18.08 s.
- **Node agent:** all 25 Firecracker processes were alive 0.3 s after the node `SIGKILL` and before the restart. The restarted node reconnected at 0.43 s, logged 0 cleanup lines and 25 `adopted running firecracker` lines, and still had 25 live Firecracker processes after the restart. All sessions were settled at 18.10 s.
- **Firecracker, idle session:** the killed process belonged to session `ses_01a28f8c46ce763595292f3c90cb0a12` on computer `cmp_01a28f8c42c57063a8f91ef89fa1e95d`; 24 Firecracker processes remained. The session resumed and was `idle` at 2.81 s after the kill, and its probe completed at 3.25 s (accepted 2.83 s after kill, HTTP 202, `run.completed` with `end_turn`). All sessions were settled at 15.29 s.
- **Firecracker, mid-turn session:** the killed process belonged to session `ses_01a28f8da3ad749eb56405629a0eb52e` on computer `cmp_01a28f8d9f447209ba18b4ef27a2bca7`; 24 Firecracker processes remained. The session resumed and was `idle` at 2.52 s after the kill, and its probe completed at 4.65 s (accepted 4.23 s after kill, HTTP 202, `run.completed` with `end_turn`). All sessions were settled at 15.21 s.

**Transcript checks**

All 25 sessions in all four scenarios had contiguous event `seq` values from 1, no missing or duplicate sequence numbers, no duplicate run terminals and no incomplete runs. Every session had exactly one probe reply.

- In the control-plane, node and idle-Firecracker scenarios all 25 sessions had no `run.failed` and no `session.resumed`, except the killed idle session in the idle-Firecracker scenario, which had exactly one `session.resumed`, two `session.started` events, no `run.failed`, no slow reply and one probe reply. All 5 mid-turn runs in each of those scenarios ended `run.completed` with `stop_reason: end_turn`, each mid-turn session had exactly one slow reply, and the 20 idle sessions had none.
- In the mid-turn Firecracker scenario the killed session `ses_01a28f8da3ad749eb56405629a0eb52e` had exactly one `session.resumed`, two `session.started` events and no slow reply. Its open run `run_01a28f8dcad176ca888a93a341c052ff` contained `run.started`, the user `message.completed` and exactly one `run.failed` with error `computer stopped unexpectedly during this turn; changes made in the turn may be incomplete`; its probe run `run_01a28f8ddd3e7441986196741fdbe5cb` ended `run.completed` with `end_turn`. The other four mid-turn runs ended `run.completed` with `end_turn`, each with one slow reply, and the 20 idle sessions had no slow reply and no `run.failed`.

**Node scenario mid-turn outcomes**

All 5 mid-turn runs in the node-agent scenario ended `run.completed` with `stop_reason: end_turn`; none ended `run.failed`. Each produced one slow assistant reply in its transcript and its probe reply once. The same held for the control-plane and idle-Firecracker scenarios.

**Before and after, per scenario**

- **Control plane `SIGKILL`:** before (After node recovery #239 to #242), 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes min / p50 / p95 / max 1.55 s / 2.60 s / 17.94 s / 18.04 s, idle 2.44 s / 3.12 s, mid-turn 17.62 s / 18.04 s, control plane ready 0.11 s and node reconnected 1.21 s, all transcripts passing and all 5 mid-turn runs `run.completed` (`end_turn`). After, 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes 1.65 s / 2.69 s / 17.87 s / 18.19 s, idle 2.44 s / 3.12 s, mid-turn 17.87 s / 18.19 s, control plane ready 0.11 s and node reconnected 1.11 s, all transcripts passing and all 5 mid-turn runs `run.completed` (`end_turn`).
- **Node agent `SIGKILL`:** before (After node recovery #239 to #242), 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes 1.00 s / 1.96 s / 18.20 s / 18.20 s, idle 1.85 s / 2.70 s, mid-turn 17.78 s / 18.20 s; the restarted node adopted all 25 microVMs (`25` adoption lines, `0` cleanup lines, 25 Firecracker processes alive) and reconnected at 0.43 s; all transcripts passed and all 5 mid-turn runs `run.completed` (`end_turn`). After, 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes 0.88 s / 1.72 s / 18.52 s / 18.52 s, idle 1.61 s / 2.34 s, mid-turn 17.89 s / 18.52 s; the restarted node adopted all 25 microVMs (`25` adoption lines, `0` cleanup lines, 25 Firecracker processes alive) and reconnected at 0.43 s; all transcripts passed and all 5 mid-turn runs `run.completed` (`end_turn`).
- **One Firecracker `SIGKILL` (idle session):** before, not measured: the earlier runs killed only a mid-turn session's Firecracker (24 / 25 usable, the killed session failed). After, 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes 3.25 s / 4.20 s / 15.51 s / 15.51 s, idle 4.04 s / 4.73 s, mid-turn 15.51 s / 15.51 s; the killed idle session resumed at 2.81 s and completed its probe at 3.25 s with one `session.resumed`, no `run.failed` and all transcript checks passing, while the other 24 sessions passed all checks too.
- **One Firecracker `SIGKILL` (mid-turn session):** before (After node recovery #239 to #242), 24 / 25 sessions usable (20 idle, 4 mid-turn), usable probes 0.69 s / 2.00 s / 15.77 s / 15.77 s, idle 1.57 s / 2.52 s, mid-turn 15.56 s / 15.77 s; the killed session became `failed` at 0.15 s with reason `computer failed: firecracker exited unexpectedly`, rejected the probe with HTTP 409 (`session has ended`) and had one incomplete run. After, 25 / 25 sessions usable (20 idle, 5 mid-turn), usable probes 2.86 s / 3.81 s / 15.53 s / 15.53 s, idle 3.65 s / 4.32 s, mid-turn 15.53 s / 15.53 s; the killed mid-turn session resumed at 2.52 s and completed its probe at 4.65 s, its open run ended with exactly one `run.failed` carrying the fixed message, it had exactly one `session.resumed`, and all 25 transcripts passed every check.

### Caveats specific to this run

- **Shared host memory and retries.** The host's `MemAvailable` moved between 15.6 and 19.8 GiB while this run was being prepared. Before the measured run, one invocation stopped during session start at 22 of 25 sessions because `MemAvailable` reached 7.90 GiB, below the 8.00 GiB floor; a second stopped at 24 of 25 because the new kill-scenario cap check double-counted an in-flight session's computer. Neither performed a kill, both removed their state directory and database and left 0 Firecracker processes. The cap check was fixed, the script was retried after waiting for the host to recover, and the run above is the one whose results are published here; it started all 25 sessions in every scenario and stayed within the limits.
- **Guest image and provider scope.** The guest image was the prebuilt `.sf/guest` for this revision, read through a relative path; its rootfs, agent image and guest binary hashes differ from the previous run, while the kernel is the same. The fake provider was scoped to the `default` org; no real provider or credit was involved.
- **Not measured again.** The memory-per-session table, host reboot recovery, restarting a dead microVM when its guest refuses to resume, the three-restarts-per-hour limit, suspend and resume, and recovery with a real model were not measured in this run. Only one Firecracker process was killed in each Firecracker scenario; killing several at once and killing an idle and a mid-turn Firecracker in the same scenario were not tested.

## Suspend and resume (#263 to #269)

Measured on 2026-12-20 between 01:06:32 UTC and 01:09:33 UTC on the revision `cea481c64feaa769abd7d628350e0d735ce932ea` (`sf 0.0.0+cea481c`). The product binaries were built from that revision; the only uncommitted changes at run time were `bench/scale/scale.py` and `crates/sf-server/tests/firecracker_e2e.rs`. The raw output is [`bench/scale/results/2026-12-20-suspend.json`](../../bench/scale/results/2026-12-20-suspend.json); every number below comes from that file or from the configuration recorded in it.

This run measured Part 3 of [09-recovery-and-suspend.md](09-recovery-and-suspend.md): a persistent computer is suspended to a Firecracker memory snapshot when idle and resumed by a prompt. A product issue observed during the 10-computer concurrent wake is recorded under "Observed wake failure" below; no product code was changed.

### Hardware and configuration

- **Host:** NixOS 27.05 (Axolotl), host kernel Linux 6.18.66; 13th Gen Intel(R) Core(TM) i5-13500, `nproc` 12 usable CPUs and `os.cpu_count()` 20 online logical CPUs; 31.09 GiB total RAM.
- **Firecracker:** v1.18.0.
- **Guest image:** read with `--guest-dir .sf/guest` for the current revision. Guest kernel Linux 6.1.194, SHA-256 `bd5a9e387316661ffbe4fe37c016856c7d9e03123a6842b3e88d2b9d2ce325f9`; `rootfs.ext4` 571,473,920 bytes, SHA-256 `1d2f881d948a49ec89e4a60b7e0cd684520e86188d5f7e8ba22f953f48fc7217`; `agent.ext4` 1,548,746,752 bytes, SHA-256 `de2e61d1c742b8bd00d263f448819ee5c056149750c808f9efb0e34ba03e7de0`; `sf-guest` SHA-256 `a8dc852bd6b13c7a08822b204ef03ec5ed1c2c17d83ebdf356ae5a8027908fa0`. The node logged that the guest agent version (`0.0.0+c3a73c5`) differed from the node version (`0.0.0+cea481c`).
- **Control plane:** `sf server run --listen 127.0.0.1:<port> --public-url http://127.0.0.1:<port> --data-dir <run>/data --allow-private-providers`, against its own database (`postgres:///sf_bench_271?host=/tmp/sf-pg`) under the relative run directory `.sf/bench-271` and ports from `19780`.
- **Node:** `sf-node --url ws://127.0.0.1:<port>/v1/node/connect --state-dir <run>/node --vcpus 512 --memory-mib 262144 --disk-gib 2048 --kernel vmlinux --rootfs rootfs.ext4 --agent-image agent.ext4 --guest-bin sf-guest --stop-computers-on-exit --suspend-busy-window-secs 0`. The zero busy window skips the node's deliberate 60-second quiet observation so the measured suspend duration is the snapshot and command time; the idle CPU of running VMs was measured separately over 60 s. The Firecracker, `resize2fs` and `e2fsck` binaries came from `nix develop`'s `PATH`.
- **Model provider:** the local fake provider in `web/e2e/fake-provider.mjs`, registered through the instance-provider API as `fake` (`openai-compatible`, base URL `http://127.0.0.1:<fake_port>/v1`, model `fake/fake-model`, input and output price 1000 USD per million tokens, throwaway key `fake-key-not-real`) and scoped to the `default` org. No real API key was used and no real model was contacted.
- **Suspend computers:** persistent computers created through `POST /v1/projects/default/computers` with `persistent: true`, then a session attached to each existing computer with `POST /v1/projects/default/sessions` and `computer_id`. The 2 GiB group used 10 computers at 2 vCPUs, 2,048 MiB RAM and 10 GiB disk; the 8 GiB group used 1 computer at 2 vCPUs, 8,192 MiB RAM and 10 GiB disk. Sessions used `OPENCODE_DISABLE_MODELS_FETCH=1` and were started sequentially, one at a time. The API creates persistent computers with `idle_suspend_secs: 1800`; the benchmark set that field in the computer spec to 1 s through the run database to trigger the control plane's idle suspender, then restored it to 1800 s after all computers were suspended and before waking them.
- **Prompt:** `reply: suspend-probe-271`, expected assistant reply `suspend-probe-271`, sent once to every session while running (baseline) and again at once to all sessions after suspension (wake).

### Method differences and limits

- This was a suspend-only run (`bench/scale/scale.py --mode suspend --guest-dir .sf/guest --run-dir .sf/bench-271 --db sf_bench_271 --start-port 19780 --output bench/scale/results/2026-12-20-suspend.json`); no memory ramp or kill scenario was run. The 10-computer 2 GiB group ran first, its computers were destroyed, and the single 8 GiB computer ran afterwards. At most 10 microVMs were alive in the 2 GiB group and 1 in the 8 GiB group.
- Before the stack and before each computer start the script waited for 1-minute load <= 6.00 and `MemAvailable` >= 8.00 GiB, up to 30 minutes, and checked the 8 GiB computer stayed above the floor while running (minimum `MemAvailable` seen with it running was 17.37 GiB). Before waking the suspended computers it waited again for 1-minute load <= 6.00 and `MemAvailable` >= 8.00 GiB after restoring the idle limit to 1800 s; the recorded load and `MemAvailable` before wake were 5.80 and 18.09 GiB for the 2 GiB group and 4.87 and 18.00 GiB for the 8 GiB computer. The 2 GiB group's earlier steps ran at recorded loads 4.07 before stack start, 5.52 before the idle CPU window, 3.65 before suspension and 8.49 after the concurrent snapshots finished.
- The idle CPU window read `utime + stime` from `/proc/<pid>/stat` of each Firecracker process, slept 60.000 s, and read it again; the value is the delta converted to milliseconds and normalised to 60 s. All 10 2 GiB sessions were idle and the fake provider log had been quiet for 2 s before the window started.
- Suspend duration is the `duration_ms` recorded by the control plane in the `computer.suspended` audit event, from sending `StopComputer { mode: Suspend }` to the node's successful answer. For the 2 GiB group all 10 candidates were suspended by one idle-suspender pass concurrently, so its durations include 20 GiB of memory files being written at once; the 8 GiB computer was suspended alone. The wall time from changing the idle limit to all computers reporting `suspended` is also recorded.
- Resume-to-guest-link duration is the `duration_ms` in the control plane's `computer.resumed` audit event, written after `StartComputer` and session re-attachment completed; it was triggered by a prompt in both groups.
- First-prompt latency is measured from sending `POST /v1/sessions/{id}/prompts` until the run's `run.completed` event was observed with the expected assistant reply once; the same prompt and reply were used for the baseline on the running computer and for the post-resume measurement. Polling interval was 0.1 s, so times have up to about 0.1 s polling overhead. Memory file apparent size is `st_size`, allocated size is `st_blocks * 512`, and the vmstate sizes are reported the same way.
- Host `MemAvailable` freed per computer is the change in `/proc/meminfo` `MemAvailable` across the whole suspension step divided by the number of suspended computers; Firecracker PSS freed per computer is the summed PSS of the firecracker processes before suspension divided by the count. The host also ran the owner's services during the run, so `MemAvailable` includes unrelated activity.
- Every run removed its own relative run directory and database; no Firecracker process from the run remained.

### Results

**Idle Firecracker CPU (10 idle 2 GiB computers with idle sessions)**

| Computers | Window | CPU time per 60 s: min | p50 | p95 | max | mean |
|---:|---:|---:|---:|---:|---:|---:|
| 10 | 60.000 s | 360.0 ms | 455.0 ms | 680.0 ms | 680.0 ms | 477.0 ms |

The ten per-computer readings were 360, 380, 390, 420, 430, 480, 530, 550, 550 and 680 ms per 60 s. The 8 GiB computer's idle CPU was not part of the 10-computer table.

**Suspend duration and snapshot files**

| Guest memory | Computers suspended | Suspend duration: min / p50 / p95 / max | Memory file apparent | Memory file allocated | vmstate apparent / allocated | Limit change to all suspended |
|---:|---:|---|---:|---:|---|---:|
| 2 GiB | 10 (one concurrent pass) | 26.565 s / 26.651 s / 26.704 s / 26.704 s | 2,147,483,648 bytes (2,048.0 MiB) | 2,147,487,744 bytes (2,048.0 MiB) | 25,642–25,706 bytes (p50 25,706) / 28,672 bytes | 26.84 s |
| 8 GiB | 1 | 3.764 s | 8,589,934,592 bytes (8,192.0 MiB) | 8,589,942,784 bytes (8,192.0 MiB) | 25,731 bytes / 28,672 bytes | 5.38 s |

The 2 GiB memory file was fully allocated at 2,048.0 MiB rather than sparse, and the 8 GiB memory file was fully allocated at 8,192.0 MiB. The 8 GiB computer's 8,192 MiB allocation on disk is about 12.5 times the 653.0 MiB of host `MemAvailable` it freed.

**Resume, prompt latency, wake result and host memory freed**

| Guest memory | Resume to working guest link: min / p50 / p95 / max | Baseline prompt on running computer: min / p50 / p95 / max | Post-resume prompts usable | Post-resume prompt usable seconds: min / p50 / p95 / max | Computers running after wake | `MemAvailable` freed per computer | Firecracker PSS freed per computer | Minimum `MemAvailable` while running |
|---:|---|---|---:|---|---:|---:|---:|---:|
| 2 GiB | 153 ms / 231 ms / 246 ms / 246 ms | 0.432 s / 0.638 s / 0.745 s / 0.745 s | 9 / 10 | 2.850 s / 3.857 s / 8.484 s / 8.484 s | 10 / 10 | 482.7 MiB | 479.7 MiB | 13.13 GiB |
| 8 GiB | 129 ms | 0.431 s | 1 / 1 | 2.875 s | 1 / 1 | 653.0 MiB | 678.1 MiB | 17.37 GiB |

The 2 GiB sweep freed 5,061,726,208 bytes of `MemAvailable` in total (506,172,620.8 bytes, or 482.7 MiB, per computer) while the before-suspension Firecracker PSS was 5,029,699,584 bytes total (502,969,958.4 bytes, or 479.7 MiB, per computer). The 8 GiB computer freed 684,765,184 bytes of `MemAvailable` (653.0 MiB) with 711,005,184 bytes of Firecracker PSS (678.1 MiB) before suspension. All 10 resumed audits in the 2 GiB group had `trigger: "prompt"` and all 10 computers reported `running` after wake; one of the ten post-resume prompts still ended `run.failed`.

### Observed wake failure

In the 2 GiB concurrent wake, 9 of 10 sessions completed their post-resume prompt; one session failed immediately inside the guest agent and did not contact the fake provider. Server and node logs show all ten computers resumed and no warning or error for the failed prompt; the failure is in the session transcript:

- Failed session `ses_01a290fc7d947454bd454db25264f6ad` on computer `cmp_01a290fc75ef72afbc90ba9ddb535c43`. The computer had a `computer.suspended` audit with `duration_ms: 26704`, a `computer.resumed` audit with `duration_ms: 229` and `trigger: "prompt"`, and state `running` after wake.
- The baseline run (`run_01a290fdcd41756b804ed31e17cd4817`, seq 7) ended `run.completed` with assistant text `suspend-probe-271` at 01:08:02.55969 UTC.
- The post-resume wake run `run_01a290feda077300801fe7f0946a837d` sent HTTP 202, then its transcript recorded seq 8 `run.started`, seq 9 `message.completed` (user `reply: suspend-probe-271`), and seq 10 `run.failed` at 01:09:12.776644 UTC with `json-rpc error -32603: Internal error: OpenCode server is unavailable`; it has no `model.usage`, no assistant completion and no fake-provider request. The session ended `idle` at 2.024 s after the prompt.
- A separate temporary reproduction with 10 fresh 2 GiB computers suspended and woken the same way produced the same failure in 5 of 10 sessions: all 10 computers resumed to `running`, each with a `computer.resumed` audit `trigger: "prompt"`, and each failed session's transcript had the same baseline `run.completed` followed by `run.started`, user `message.completed` and `run.failed` with the same OpenCode error; all 5 failed runs had no fake-provider request, while the 5 successful runs did. The server and node logs for that reproduction again showed all ten `computer resumed` and `resumed firecracker from snapshot` lines and no error or warning for the failed prompts; the guest console logs had no OpenCode output. A single-computer 75 s suspend and a 3-computer concurrent wake both completed every prompt in separate checks.

### Cause and fix of the wake failure (#273)

The error is OpenCode's, and the evidence shows a lost idle HTTP keep-alive race rather than a slow first prompt timing out while memory pages in. In OpenCode 2.4.6 the ACP process (`opencode acp`) starts a child `opencode serve --stdio --port 0` and drives it over loopback HTTP. The bundled ACP service maps any Effect HTTP client `TransportError` from an ACP request to the child server to JSON-RPC error `-32603` with `data.errorName: "ServerUnavailable"` and message `Internal error: OpenCode server is unavailable` (`ACPServerUnavailableError`). The client keeps a pool of idle keep-alive connections from session setup and the baseline prompt. While the guest is frozen both processes pause with those sockets open; on restore the child server's Bun/Node HTTP keep-alive timers (5 s default) fire and it closes the idle connections. A prompt sent to the resumed session at once can race that close: the ACP process writes `POST /api/session/<id>/prompt` on a pooled socket the server is closing and gets `ECONNRESET`, which becomes the `TransportError` and the error above, before any model request.

The evidence is:

- In the saved 5 / 10 reproduction, every failed prompt returned after its computer resumed in 71–210 ms (`run.started` to `run.failed`: 80, 112, 153, 210 and 71 ms), far too fast for a paging timeout, and no server, node or guest-console error was logged. The session stayed `idle`; it did not end because the agent exited. The same error was reproduced on the host with OpenCode 2.4.6 and no Firecracker snapshot by freezing the ACP process and its `serve --stdio --port 0` child together after a baseline prompt: 1 of 6 sessions failed at a 60 s freeze and 3 of 6 at 120 s, with the exact same JSON-RPC error. Freezing only the ACP process does not reproduce it because the child is spawned in its own session/process group; that also rules out snapshot memory paging and the `clock_realtime` jump as requirements.
- A `strace -f -e trace=network` of the host reproduction after a 120 s freeze caught a failed session's ACP process writing the prompt `POST` on a pre-existing pooled socket and then reading `ECONNRESET` from it (`recvfrom(...) = -1 ECONNRESET`), while a successful session in the same wake read EOF from its idle pooled sockets first, opened a new connection and completed the `POST`. Both the ACP process and the server child were still alive after the failed prompt, and the server's live event-stream heartbeat kept arriving in both sessions. The failure is on the request connection, not the agent process or its server being down.
- With one or three computers the race is rarely hit; with ten concurrent wakes each resumed ACP process has several idle sockets from setup and competes for host CPU, so some send on a stale socket before noticing its EOF.

The fix is in `sf-guest`'s attach path. When the node attaches to an idle session after a resume, `SessionActor` now sends a cheap `session/list` ACP request over the existing ACP stdio connection before completing `SessionAttach`, and waits up to 5 s, retrying every 50 ms when the agent answers with the exact `-32603` `OpenCode server is unavailable` error or does not answer in time. The control plane sends `AttachSession` in `reattach_resumed_sessions` before `ensure_running` returns to `handle_prompt`, so no prompt is sent until this check has answered. For OpenCode the request crosses the same loopback HTTP client and child server as `session/prompt`, forcing the stale pooled-connection race to resolve before the node reports the session attached; a successful request also leaves a fresh connection at the head of the pool. Any other JSON-RPC response (including method not found from an agent without `session/list`) counts as responsive, and an exited or closed agent fails immediately. If the agent is still unavailable at the 5 s bound, `SessionAttach` returns the error and the prompt runs and fails exactly as before. The check is skipped while a run is already active, so reattaching during a turn is unaffected. It never retries a turn, never retries `session/prompt`, and never starts a fresh agent.

Two tests in `crates/sf-guest/src/server.rs` cover this with the fake ACP agent: `attach_retries_agent_server_unavailable_before_reporting_resumed_session` makes the agent reject the first `session/list` with the exact OpenCode error and then answer; the attach succeeds with no error, the prompt completes once (`run.started` once, assistant reply `hello world`), and the agent logs the retried readiness requests as `unavailable` then `ok`. `persistent_agent_server_unavailable_fails_run_once` makes the agent reject every `session/list` and `session/prompt` with the same error; the attach returns an `agent did not become ready` error after the bound and the prompt ends in exactly one `run.failed` carrying `json-rpc error -32603: Internal error: OpenCode server is unavailable`, with no `run.completed`.

### Concurrent wake after the fix (#273)

Three consecutive `bench/scale/scale.py --mode suspend` runs were made on 2026-12-20 between 03:20:35 UTC and 03:31:42 UTC on the same revision and host as above, with the rebuilt guest image in `.sf/guest`: kernel SHA-256 unchanged at `bd5a9e387316661ffbe4fe37c016856c7d9e03123a6842b3e88d2b9d2ce325f9`, `rootfs.ext4` SHA-256 `ce7cd8bf2eea3cab30449dadf54de679e429a20096f5695d8f9706a8c31f31b3`, `agent.ext4` SHA-256 `5469072d1c75ade3e130456af6517f7601da55c0cf550347cff0f3ce5ebbda73`, `sf-guest` SHA-256 `a4988cbb5bd8cb95e1af5f0f456e86c553a5f24425b401da95b664670c95db5c`. The raw output is in [`bench/scale/results/2026-12-20-suspend-after-1.json`](../../bench/scale/results/2026-12-20-suspend-after-1.json), [`2026-12-20-suspend-after-2.json`](../../bench/scale/results/2026-12-20-suspend-after-2.json) and [`2026-12-20-suspend-after-3.json`](../../bench/scale/results/2026-12-20-suspend-after-3.json). All three runs used the same fake provider, configuration and method as above, with no real model or API key; every run waited for 1-minute load <= 6.00 and `MemAvailable` >= 8.00 GiB before the stack, each computer start and the wake.

| Run | 2 GiB wake usable | Resume audit: min / p50 / p95 / max | Wake prompt usable seconds: min / p50 / p95 / max | Baseline prompt p50 / max | 8 GiB wake usable | 8 GiB wake prompt / resume | Load before 2 GiB wake |
|---|---:|---|---|---|---:|---|---|---:|
| before (`2026-12-20-suspend.json`) | 9 / 10 | 153 / 231 / 246 / 246 ms | 2.850 / 3.857 / 8.484 / 8.484 s | 0.638 / 0.745 s | 1 / 1 | 2.875 s / 129 ms | 5.80 |
| after 1 (`...-after-1.json`) | 10 / 10 | 377 / 426.5 / 461 / 461 ms | 2.582 / 5.209 / 7.496 / 7.496 s | 0.654 / 0.754 s | 1 / 1 | 2.219 s / 183 ms | 5.74 |
| after 2 (`...-after-2.json`) | 10 / 10 | 388 / 413.5 / 458 / 458 ms | 2.577 / 5.878 / 10.168 / 10.168 s | 0.554 / 0.669 s | 1 / 1 | 2.203 s / 165 ms | 5.70 |
| after 3 (`...-after-3.json`) | 10 / 10 | 345 / 393 / 403 / 403 ms | 2.575 / 4.789 / 8.821 / 8.821 s | 0.663 / 0.764 s | 1 / 1 | 2.311 s / 157 ms | 5.74 |

Across the three runs, all 30 of the 2 GiB post-resume prompts and all 3 of the 8 GiB post-resume prompts were usable: each recorded `run.started`, the user `message.completed`, the assistant `message.completed` with `suspend-probe-271`, and `run.completed`; none recorded `run.failed`. Every run resumed 10 of 10 2 GiB computers to `running` with one `computer.resumed` audit each, `trigger: "prompt"`, and destroyed all computers with 0 Firecracker processes left; the 8 GiB computer resumed `1 / 1` in every run. Resume audit duration is longer than before because it now includes the guest's readiness request: its p50 was 393–426.5 ms against 231 ms before. Wake prompt latency was 4.79–5.88 s p50 and 7.50–10.17 s max across the three runs against 3.86 / 8.48 s before; the health request pages in the agent's server before the prompt run starts, and host load before wake was 5.70–5.74 in these runs (5.80 before), so these after latencies are not a faster-wake improvement. The 2 GiB suspend duration varied from 28.1 s to 53.5 s across the three runs and the 8 GiB suspend from 6.3 s to 12.5 s because of shared-host I/O load; the suspended memory files were still 2,048.0 MiB and 8,192.0 MiB allocated and the freed `MemAvailable` per 2 GiB computer was 417.3–527.1 MiB (478.4 MiB in run 2, against 482.7 MiB before). The host's `MemAvailable` was 17.09–18.02 GiB before the 2 GiB wake and 16.27–17.37 GiB before the 8 GiB wake, with minimum while running 12.26–13.26 GiB and 16.26–17.37 GiB. The results JSON uses repo-relative paths and contains no secrets.

### What the numbers suggest for suspend settings

- **Busy threshold: keep 3000 ms per 60 s.** The measured idle CPU of ten 2 GiB computers over 60 s was 360–680 ms (p50 455 ms, p95 680 ms, max 680 ms), roughly 0.6–1.1% of a core. The 3000 ms default is about 4.4 times the measured maximum and 6.6 times the p50, so idle VMs are comfortably below it (they would not be falsely refused as busy); a background build or server using more than about 5% of a core in a minute still crosses it and keeps the computer awake. Lowering the threshold below about 1500 ms would leave less than twice the measured maximum margin for no measured benefit.
- **Goal shared computer idle threshold: keep 1800 s.** Suspending an idle 2 GiB computer frees about 482.7 MiB of host `MemAvailable` (479.7 MiB Firecracker PSS) but writes a fully allocated 2,048.0 MiB memory file to disk, and an 8 GiB computer frees 653.0 MiB while writing 8,192.0 MiB; the disk cost is 4.2 to 12.5 times the memory freed. Resuming to a working guest link is quick (129–246 ms), but the first prompt after resume took 3.86 s p50 and 8.48 s max against 0.64 s p50 while running in the 10-computer concurrent wake, and 2.87 s against 0.43 s on the 8 GiB computer. Keeping 1800 s matches the 30-minute idle limit for goal agents and avoids holding multi-gigabyte memory files for brief pauses, while still releasing a long-idle goal's computer before it sits idle for hours; a shorter threshold would free memory sooner but increase disk held per goal and expose more prompts to the slower wake path (the wake failure above is fixed in #273).

### Caveats specific to this run

- **Shared host load.** The host ran the owner's services during the run. The 1-minute load average rose from 3.65 before the 2 GiB suspension to 8.49 while ten 2 GiB snapshots were being written, then was 5.80 before wake after waiting; the 8 GiB computer ran at loads 4.87–5.21 around suspension and wake. All start and wake checks stayed within the recorded load and `MemAvailable` limits; the 8 GiB computer stayed above the 8 GiB floor with a minimum of 17.37 GiB available while running.
- **Concurrent 2 GiB suspension.** The ten 2 GiB suspend durations (26.565–26.704 s) are a concurrent batch writing 20 GiB of memory files at once, not isolated one-computer suspends; the single 8 GiB computer took 3.764 s.
- **Product issue on concurrent wake.** The published 9 / 10 wake result and the separate 5 / 10 reproduction are a product failure in the concurrent wake path (`run.failed` from OpenCode inside the resumed guests), not a timeout in the benchmark probe: the failed runs produced `run.failed` with HTTP 202, the computers were `running` with `computer.resumed` audits, and the fake provider never saw those prompts. The single-computer gated test passes because it wakes one computer at a time.
- **Fake provider and images.** No real model or API key was used, and the guest image was the prebuilt `.sf/guest` linked for this checkout with the hashes above; the node warned that the guest agent version was `0.0.0+c3a73c5` against node `0.0.0+cea481c`. The memory benchmark, kill tests and earlier baseline results were not rerun. The results JSON uses repo-relative paths and contains no secrets.

## Free page reporting and reclaim (#278)

Measured on 2026-12-20 between 13:01:19 UTC and 14:11:06 UTC on revision `b39166f4568d864a6084099fbf3025410aa42b08` with the issue #278 changes in the working tree, including the rebuilt `sf` and `sf-node` release binaries. The raw output is [`bench/scale/results/2026-12-20-reclaim.json`](../../bench/scale/results/2026-12-20-reclaim.json); every number below comes from that file or from the configuration recorded in it.

This run measured Part 4 of [09-recovery-and-suspend.md](09-recovery-and-suspend.md): the Firecracker virtio-balloon free page reporting feature added behind the off-by-default node flag `--free-page-reporting`, compared with the same node without the flag.

### Hardware and configuration

- **Host:** NixOS 27.05 (Axolotl), host kernel Linux 6.18.66; 13th Gen Intel(R) Core(TM) i5-13500, `nproc` 12 usable CPUs and `os.cpu_count()` 20 online logical CPUs; 31.09 GiB total RAM.
- **Firecracker:** v1.18.0.
- **Guest image:** `/home/t3/whypayfor/software-factories/.sf/guest`, Linux 6.1.194, kernel SHA-256 `bd5a9e387316661ffbe4fe37c016856c7d9e03123a6842b3e88d2b9d2ce325f9`; `rootfs.ext4` 571,473,920 bytes, SHA-256 `ce7cd8bf2eea3cab30449dadf54de679e429a20096f5695d8f9706a8c31f31b3`; `agent.ext4` 1,548,746,752 bytes, SHA-256 `5469072d1c75ade3e130456af6517f7601da55c0cf550347cff0f3ce5ebbda73`; `sf-guest` SHA-256 `a4988cbb5bd8cb95e1af5f0f456e86c553a5f24425b401da95b664670c95db5c`.
- **Stacks:** two sequential `bench/scale/scale.py --mode reclaim --settle-secs 300` stacks, one node without `--free-page-reporting` and one node with it, each on a fresh database under `.sf/bench-278` with node capacity `--vcpus 512 --memory-mib 262144 --disk-gib 2048` and the default suspend busy window (60 s, 3,000 ms). Each stack started the local fake provider but no session, prompt, model or API key was used; the workload ran directly through the guest exec WebSocket as root shell commands.
- **Computers:** one persistent 2,048 MiB computer at a time, with 2 vCPUs and a 10 GiB disk, created through `POST /v1/projects/default/computers` and destroyed after each measurement. Each configuration ran 3 times; each run measured a computer without `drop_caches` and then a second computer that ran `echo 3 > /proc/sys/vm/drop_caches` after settling and immediately before the idle limit was lowered to 1 s for suspension.
- **Workload:** phase 1 wrote a 960 MiB file to the guest's `/tmp` tmpfs (`dd`), held it while host PSS was sampled, and deleted it; 960 MiB was used because the 2 GiB guest's default 1,024 MiB tmpfs did not accept a 1,024 MiB file. Phase 2 wrote 8 files of 128 MiB each (1,024 MiB) to `/workspace` on the computer's disk with `dd`, ran `sync`, read and checksummed each with `sha256sum`, and deleted them. Only shell tools present in the default guest image were used.
- **Measurements:** Firecracker PSS is the `Pss` field of `/proc/<pid>/smaps_rollup`, read 1 s after the computer became running, immediately after phase 1's file was written, immediately after the workload ended, and after the 300 s settle. Firecracker CPU seconds is the `utime + stime` delta from `/proc/<pid>/stat` across the three exec calls (phase 1 allocate, free and phase 2); workload wall time is the host elapsed time across the same calls. Snapshot size is `st_size` and `st_blocks * 512` of the single `snap-1.mem` file after suspension, taken through the control plane's idle suspender and `computer.suspended` audit as in the suspend measurement.

### Results

Each cell is the mean across 3 runs with the minimum–maximum range in parentheses unless noted.

| Free page reporting | `drop_caches` before suspend | PSS idle after boot | PSS while workload holds memory | PSS settled after 300 s | Firecracker CPU over workload | Workload wall time | Snapshot memory apparent / allocated |
|---|---:|---:|---:|---:|---:|---:|---:|
| off | no | 87.1 MiB (85.6–89.6) | 1,058.1 MiB (1,057.8–1,058.8) | 1,154.7 MiB (1,150.7–1,161.2) | 4.073 s (3.960–4.270) | 3.817 s (3.736–3.880) | 2,048.0 / 2,048.0 MiB |
| off | yes | 83.8 MiB (82.3–85.7) | 1,055.6 MiB (1,054.1–1,057.6) | 1,149.9 MiB (1,149.1–1,150.7) | 4.160 s (4.030–4.340) | 3.905 s (3.726–4.157) | 2,048.0 / 2,048.0 MiB |
| on | no | 84.7 MiB (84.5–85.1) | 1,056.6 MiB (1,055.7–1,057.2) | 84.8 MiB (26.6–122.5) | 4.410 s (4.190–4.660) | 4.186 s (4.017–4.409) | 2,048.0 / 2,048.0 MiB |
| on | yes | 85.2 MiB (84.1–85.9) | 1,057.4 MiB (1,055.9–1,058.6) | 120.5 MiB (115.8–129.8) | 4.147 s (3.950–4.260) | 3.854 s (3.725–3.923) | 2,048.0 / 2,048.0 MiB |

The vmstate file was 25,828–25,984 bytes apparent and 28,672 bytes allocated in every suspend. The settled PSS without `drop_caches` was 1,154.7 MiB with reporting off and 84.8 MiB with reporting on (a 92.7% reduction); with `drop_caches` it was 1,149.9 MiB off and 120.5 MiB on (an 89.5% reduction). Snapshot memory file apparent and allocated sizes did not change at all: every full snapshot was a fully allocated 2,048.0 MiB file of guest memory.

The rule is **not met**: reporting lowered settled PSS by more than 25% (92.7% and 89.5%) but did not reduce snapshot allocated size (0%), and Firecracker CPU over the workload rose by 8.3% in the mean without `drop_caches` (4.073 s to 4.410 s; p50 3.990 s to 4.380 s) and was 0.3% lower in the mean with `drop_caches` (4.160 s to 4.147 s; p50 4.110 s to 4.230 s), so the under-1% extra-CPU condition did not hold across both configurations.

### Caveats specific to this run

- **Short workload and CPU noise.** The synthetic workload completed in about 3.8–4.2 s, so the page-reporting kernel work after freeing the 960 MiB tmpfs file is a large fraction of the measured Firecracker CPU time, and the per-run CPU readings varied by up to about 0.3 s even within one configuration. The `drop_caches` mean CPU difference is within that noise and its p50 was higher with reporting, not lower.
- **Shared host load and limits.** Before every computer start the script waited for 1-minute load <= 6.00 and `MemAvailable` >= 8.00 GiB, up to 30 minutes; all 12 starts had recorded load between 2.39 and 5.96 and `MemAvailable` between 15.58 and 17.21 GiB before start and at least 15.54 GiB after start. One wait occurred before run 3 with `drop_caches` of the off configuration, and another before run 2 with `drop_caches` of the on configuration; both resolved within the recorded limits. Only one 2,048 MiB computer was running at any time, and no Firecracker process, state directory or database from the run remained.
- **Interpretation of one run.** One run with reporting on and no `drop_caches` settled at 26.6 MiB PSS, below the 84.5 MiB idle PSS for that run; the other two settled at 105.3 and 122.5 MiB. The table reports the mean and the full range rather than hiding that spread.
- **No real model or key.** The fake provider was started because the scale script stack expects it, but no session was created and no prompt or model call was made; no real API key was used. The results JSON uses an absolute guest directory path and contains no secrets.

## Free page reporting and reclaim with a long workload (#297)

Measured on 2026-12-20 between 21:26:31 UTC and 22:10:58 UTC on revision `d3e8cfcee1cb4f04679ff61598e7f2b722c49174` with the issue #297 changes in the working tree, including rebuilt `sf` and `sf-node` release binaries. The raw output is [`bench/scale/results/2026-12-20-reclaim-long.json`](../../bench/scale/results/2026-12-20-reclaim-long.json); every number below comes from that file or from the configuration recorded in it.

This extends the #278 measurement with a longer workload so the CPU and wall-time cost of free page reporting can be separated from startup noise. It compares the same node without `--free-page-reporting` and with it.

### Hardware and configuration

- **Host and guest:** same i5-13500 host, NixOS 27.05 host kernel 6.18.66, 31.09 GiB RAM and Firecracker v1.18.0 as in #278; the guest image metadata in the results file has the same kernel, rootfs, agent image and `sf-guest` SHA-256 hashes as the #278 run.
- **Stacks:** two sequential `bench/scale/scale.py --mode reclaim --reclaim-workload long --settle-secs 120` stacks, one node without `--free-page-reporting` and one node with it, each on a fresh database under `.sf/bench-297` with node capacity `--vcpus 512 --memory-mib 262144 --disk-gib 2048` and the default suspend busy window. Each stack started the local fake provider but no session, prompt, model or API key was used; the workload ran directly through the guest exec WebSocket as root shell commands.
- **Computers:** one persistent 2,048 MiB computer at a time, with 2 vCPUs and a 10 GiB disk, created through `POST /v1/projects/default/computers` and destroyed after each run. Each configuration ran 3 times; the long workload did not run the short workload's `drop_caches`, suspend or snapshot steps. Before every computer start the script waited for 1-minute load <= 6.00 and `MemAvailable` >= 8.00 GiB.
- **Workload:** a fixed 44 cycles per computer. Each cycle wrote 8 files of 128 MiB each to `/workspace` with `dd`, ran `sync`, checksummed each with `sha256sum`, compressed and decompressed each with `gzip` and checked the round trip with `cmp`, deleted the files, then wrote a 960 MiB file to the guest's `/tmp` tmpfs and deleted it. Fixed-cycle wall time was a result, not a timeout. Every run exited 0.
- **Measurements:** Firecracker PSS is the `Pss` field of `/proc/<pid>/smaps_rollup`, read 1 s after the computer became running, immediately after the workload ended and after the 120 s settle. Firecracker CPU seconds is the `utime + stime` delta from `/proc/<pid>/stat` across the workload exec; workload wall time is the host elapsed time across the same exec.

### Results

Each cell is the mean across 3 runs with the minimum–maximum range in parentheses unless noted.

| Free page reporting | PSS idle after boot | PSS after workload | PSS settled after 120 s | Firecracker CPU over workload | Workload wall time |
|---|---:|---:|---:|---:|---:|
| off | 86.0 MiB (85.2–87.7) | 1,266.8 MiB (1,232.0–1,315.1) | 1,255.2 MiB (1,224.7–1,315.1) | 307.230 s (302.330–314.120) | 292.744 s (288.760–299.637) |
| on | 86.3 MiB (83.7–89.1) | 1,081.1 MiB (1,049.3–1,097.8) | 318.3 MiB (276.7–342.2) | 307.243 s (303.580–313.230) | 294.418 s (291.306–300.508) |

With reporting on, mean settled PSS fell from 1,255.2 MiB to 318.3 MiB (a 74.6% reduction), and mean PSS immediately after the workload fell from 1,266.8 MiB to 1,081.1 MiB (14.7% lower). Mean Firecracker CPU rose by 0.013 s (0.004%, from 307.230 s to 307.243 s) and mean workload wall time rose by 1.674 s (0.57%, from 292.744 s to 294.418 s). The off-run min–max ranges were 11.790 s for CPU and 10.877 s for wall time, so both mean differences were also smaller than the off-run range.

The rule, recorded in the results file before the runs, is: the default should become **on** when, with the long workload, mean Firecracker CPU and mean wall time with reporting on are each at most 3% above reporting off, or the difference is smaller than the min–max range of the off runs. Otherwise it stays off. Here both metrics are within 3% and both differences are smaller than the off-run ranges, so the rule says the default should become **on**. The default of `--free-page-reporting` is not changed in this issue.

### Caveats specific to this run

- **Shared host load.** All 6 starts had recorded 1-minute load between 2.86 and 5.91 and `MemAvailable` between 16.27 and 18.38 GiB before start and at least 16.15 GiB after start. Two waits occurred: before run 3 without reporting and before the stack with reporting; both resolved within the recorded limits. Only one 2,048 MiB computer was running at any time, and no Firecracker process, state directory or database from the run remained.
- **Fixed cycle count sizing.** The count was chosen from a separate one-computer trial to land near five minutes, then fixed at 44 cycles before the 6 measured runs; the measured wall times were 288.760–300.508 s.
- **Sequential stacks and load drift.** The off stack ran first and the on stack second, not interleaved, as in the issue; host load differed between runs, though both configurations finished within similar wall times and the measured CPU difference is far smaller than the off-run range.
- **Compressible files.** The workload writes zero-filled files, as #278 did, so `gzip` compresses them quickly. Both configurations see the same workload, but the CPU and wall mix on incompressible data would differ.
- **Reporting does not restore the idle baseline.** Settled PSS with reporting on was 318.3 MiB against 86.3 MiB idle, so reporting reclaimed most but not all of the memory used by the workload.
- **No suspend or snapshot measurement.** The long workload skipped suspension and snapshot sizing because #278 already showed snapshots do not change.
- **No real model or key.** The fake provider was started because the scale script stack expects it, but no session was created and no prompt or model call was made; no real API key was used. The results JSON uses an absolute guest directory path and contains no secrets.

## Guest memory by computer size on real tasks (#277)

Measured on 2026-12-20 between 15:01:59 UTC and 17:04:55 UTC on the demo instance, with server and node release binaries built from revision `09698e9` and free page reporting off. The per-trial numbers are in [`bench/memory/results/2026-12-20-memory-by-size.json`](../../bench/memory/results/2026-12-20-memory-by-size.json).

This is measurement 1 of Part 4 of [09-recovery-and-suspend.md](09-recovery-and-suspend.md): how much memory an agent's computer uses on benchmark tasks at 1, 2 and 4 GiB.

### Configuration

- **Tasks:** the five Terminal-Bench tasks in `bench/smoke.txt`, one sample each per size, 15 trials in total, run through the Harbor adapter as normal sessions.
- **Model:** `openrouter/deepseek/deepseek-v4.1-flash-1214` through the gateway, capped at $0.35 per session, with the agent timeout cut to 24 minutes.
- **Sizes:** 1,024, 2,048 and 4,096 MiB, set with `--ek memory_mib`; two trials at a time for 1 and 2 GiB, one at a time for 4 GiB.
- **Sampling:** `MemTotal - MemAvailable` from guest `/proc/meminfo` every 5 seconds through exec. Only the agent's computer is counted, not the fresh computer Harbor verifies in.
- **Host:** as in the sections above (i5-13500, 31.09 GiB RAM, Firecracker v1.18.0).

### Results

| Size | Peak used, range over 5 tasks | p95 peak as a share of the size | Lowest `MemAvailable` seen | Tasks passed | Cost |
|---|---:|---:|---:|---:|---:|
| 1,024 MiB | 562–757 MiB | 74.0% | 227 MiB | 1 of 5 | $0.99 |
| 2,048 MiB | 562–699 MiB | 34.1% | 1,292 MiB | 3 of 5 | $1.13 |
| 4,096 MiB | 605–766 MiB | 18.7% | 3,173 MiB | 1 of 5 | $0.99 |

Total model spend was $3.11.

- **Use does not grow with size.** Peak use was between 562 and 766 MiB at every size, so on these tasks the agent and its tools need about 0.6 to 0.8 GiB and extra memory is left untouched.
- **1 GiB is at the edge of the rule.** The rule proposed in 09 is no out-of-memory kill and p95 peak at most 75% of the size. At 1 GiB the p95 peak is 74.0% of the nominal size and 76.9% of the 984 MiB the guest actually sees as `MemTotal`.
- **2 GiB passes with room.** p95 peak is 34.1%.
- **Pass counts say nothing about memory.** Two of the 4 GiB failures were agent timeouts and one 1 GiB failure was a provider error (`Response still truncated after two output token limit continuations`); with one sample per task the differences are noise.

### Caveats specific to this run

- **Out-of-memory kills were not counted for the agent's computers.** The adapter wrote one `memory.json` per trial, and the verifier's computer overwrote the agent's, taking the `oom_kill` counter with it. The peaks above come from the raw samples, which were complete. `MemAvailable` never fell below 227 MiB at a 5-second resolution, which makes a kill unlikely but does not rule one out. The adapter now writes one file per computer.
- **Five light tasks.** None of them builds a large project or runs a heavy test suite. A compile of a large Rust or C++ code base, or a browser test run, will use more.
- **5-second sampling** misses shorter spikes.
- **One model.** A different agent or model may run different tools.

### What this means for the default

The default stays at 2,048 MiB. 1 GiB only just meets the rule on light tasks, with no margin and an uncounted kill risk. Memory a guest never touches costs the host nothing, so the cost of the larger default is only in placement, which reserves by size. Lowering the reservation, or enabling free page reporting, would raise density more safely than a smaller default.
