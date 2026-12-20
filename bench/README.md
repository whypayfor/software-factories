# Software Factories Harbor adapter

`bench/` holds the Python adapter that lets [Harbor](https://github.com/harbor-framework/harbor) run maintained benchmarks, starting with Terminal-Bench, against Software Factories computers. It is isolated from the Rust workspace and is run on demand.

The adapter has two pieces:

- `sf_harbor.environment:SfEnvironment` boots one Software Factories computer per trial, using the task's OCI image, resources, workdir and network policy, and implements Harbor's file transfer methods over exec.
- `sf_harbor.agent:SfSessionAgent` runs the task as a normal Software Factories session attached to the trial's computer and waits for the run to finish, so model calls go through the gateway and are metered and budgeted by the platform.

## Install

From `bench/`, using the development shell (`nix develop`):

```sh
cd bench
uv sync
```

Set the control plane URL and a project-scoped API key:

```sh
export SF_URL=http://127.0.0.1:8080
export SF_API_KEY=sf_...
```

Create the project's `bench` project (or pass another slug with `--ek project=...`), and start a server and node as described in `docs/quickstart.md`. The node needs `--guest-bin`, `--crane-bin`, `--agent-image`, `--kernel` and `--rootfs`; public images are pulled with `crane`.

## Zero-cost check: oracle and nop

These runs call no model and cost nothing. They check image boot, file transfer, verifier modes and reward parsing. Run them from `bench/`.

```sh
harbor run -d harbor/hello-world -a oracle \
  -e sf_harbor.environment:SfEnvironment --ek project=bench -o jobs --job-name hello-oracle

SMOKE=$(sed 's|^|-i |' smoke.txt | tr '\n' ' ')
harbor run -d terminal-bench/terminal-bench@6 $SMOKE -a oracle -k 1 -n 5 \
  -e sf_harbor.environment:SfEnvironment --ek project=bench \
  --environment-build-timeout-multiplier 3 -o jobs --job-name tb-oracle

harbor run -d terminal-bench/terminal-bench@6 $SMOKE -a nop -k 1 -n 5 \
  -e sf_harbor.environment:SfEnvironment --ek project=bench \
  -o jobs --job-name tb-nop
```

Expected: `harbor/hello-world` scores 1.0 with oracle; every smoke task scores 1.0 with oracle and 0.0 with nop. A failure is either an adapter bug or a platform defect; the environment is expected to refuse tasks that need Docker Compose sidecars or GPUs.

## Cheap real-model smoke

Run oracle and nop first. Then run the same five tasks with one sample each, a Haiku-class model through the gateway, a per-session budget enforced by the gateway, and the agent timeout cut from 8 hours to 24 minutes. The spend is capped at about $5 for the five tasks.

```sh
harbor run -d terminal-bench/terminal-bench@6 $SMOKE -k 1 -n 5 \
  -e sf_harbor.environment:SfEnvironment --ek project=bench \
  -a sf_harbor.agent:SfSessionAgent -m anthropic/claude-haiku-5-5 --ak max_cost_usd=1 \
  --agent-timeout-multiplier 0.05 -o jobs --job-name tb-smoke
```

This proves the pipeline works; it does not measure quality. Few or no passes are expected on Terminal-Bench 4.x with a small model. A quality signal at low cost needs SWE-bench Verified pinned instances with the same adapter and Dockerfile-lite replay.

## Memory by computer size

To measure peak guest memory per task at 1, 2 and 4 GiB, sample `/proc/meminfo` every 5 seconds and override the task's memory size. Sampling stays off unless `--ek memory_sample_secs` is set, and each computer of a trial writes `memory-<computer id>.jsonl` and `memory-<computer id>.json` (Harbor verifies in a second, fresh computer, so a trial has two of each) in its trial directory. The three runs use the same tasks and settings; only `memory_mib` changes.

```sh
harbor run -d terminal-bench/terminal-bench@6 $SMOKE -k 1 -n 5 \
  -e sf_harbor.environment:SfEnvironment --ek project=bench \
  --ek memory_mib=1024 --ek memory_sample_secs=5 \
  -a sf_harbor.agent:SfSessionAgent -m anthropic/claude-haiku-5-5 --ak max_cost_usd=1 \
  --agent-timeout-multiplier 0.05 -o jobs --job-name tb-memory-1024

harbor run -d terminal-bench/terminal-bench@6 $SMOKE -k 1 -n 5 \
  -e sf_harbor.environment:SfEnvironment --ek project=bench \
  --ek memory_mib=2048 --ek memory_sample_secs=5 \
  -a sf_harbor.agent:SfSessionAgent -m anthropic/claude-haiku-5-5 --ak max_cost_usd=1 \
  --agent-timeout-multiplier 0.05 -o jobs --job-name tb-memory-2048

harbor run -d terminal-bench/terminal-bench@6 $SMOKE -k 1 -n 5 \
  -e sf_harbor.environment:SfEnvironment --ek project=bench \
  --ek memory_mib=4096 --ek memory_sample_secs=5 \
  -a sf_harbor.agent:SfSessionAgent -m anthropic/claude-haiku-5-5 --ak max_cost_usd=1 \
  --agent-timeout-multiplier 0.05 -o jobs --job-name tb-memory-4096

uv run python -m memory.summarise \
  jobs/tb-memory-1024 jobs/tb-memory-2048 jobs/tb-memory-4096 \
  -o jobs/tb-memory-summary.json
```

The summary prints per-trial peaks, per-size p95 peak fractions and OOM counts, and the smallest size with no OOM kills and p95 peak use at most 75% of the size. It reads only task names and numbers from the job directories.

## What is skipped

- **Docker Compose tasks.** The adapter refuses an environment directory containing `docker-compose.yaml` because Software Factories computers are single microVMs and the platform has no compose sidecars. In Terminal-Bench 4.1.1 that is 11 of 66 tasks.
- **GPU tasks.** The adapter declares no GPU capability, so Harbor rejects tasks with `gpus > 0` before starting. In Terminal-Bench 4.1.1 that is 3 tasks. The 14 compose and GPU tasks are outside the 52 runnable tasks; the adapter reports no leaderboard-comparable numbers.
- **Tasks whose Dockerfile needs a real builder.** `dockerfile.py` replays only `FROM`, `WORKDIR`, `ENV` and `RUN`; `COPY`, `ADD`, multi-stage builds and other builder instructions raise `UnsupportedDockerfile`. Terminal-Bench publishes prebuilt images; SWE-bench Verified and `harbor/hello-world` fit this subset.
- **Images with a non-root `USER` or exec `env`/`user` fidelity.** Until the platform exposes native exec user/env fields, the adapter shims `env` with shell exports and non-root users with `runuser`/`setpriv`. It does not declare GPUs, SSH, mounted output directories or dynamic network policies.

## Licensing

Harbor is Apache-2.0, Terminal-Bench is Apache-2.0 and SWE-bench is MIT. The adapter imports Harbor as a library and copies no task data, so it lives under `bench/` in this Apache-2.0 repository. Do not commit downloaded tasks, datasets, job outputs or virtualenvs: every Terminal-Bench file carries a benchmark canary, and some task data is third-party. `bench/.venv`, `bench/jobs`, dataset caches and task directories are ignored by git. Pull tasks at run time with Harbor.

## Tests and style

From `bench/`:

```sh
uv run pytest
uv run ruff check
uv run ruff format --check
```

The tests run against an in-process fake of the Software Factories REST and exec WebSocket API and make no model calls.
