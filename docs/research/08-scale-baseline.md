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
