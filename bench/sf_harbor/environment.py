"""Harbor environment backed by a Software Factories computer.

Run with: harbor run -e sf_harbor.environment:SfEnvironment ...
"""

from __future__ import annotations

import asyncio
import contextlib
import json
import math
import re
import shlex
import time
from pathlib import Path, PurePosixPath
from typing import Any, override

from harbor.environments.base import BaseEnvironment, ExecResult
from harbor.environments.capabilities import (
    EnvironmentCapabilities,
    EnvironmentResourceCapabilities,
)
from harbor.environments.definition import (
    COMPOSE_FILE_NAME,
    DOCKERFILE_NAME,
    require_agent_environment_definition,
    should_use_prebuilt_docker_image,
)
from harbor.environments.options import EnvironmentOptions
from harbor.environments.tar_transfer import (
    extract_dir_from_bytes,
    pack_dir_to_bytes,
    tar_pack_succeeded,
)
from harbor.models.task.config import NetworkMode, TaskOS
from pydantic import Field

from sf_harbor.client import ExecTimeout, SfClient, SfError
from sf_harbor.dockerfile import LiteBuild, Step, final_workdir, parse_lite

_ENV_KEY = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
_NAME_UNSAFE = re.compile(r"[^A-Za-z0-9._-]")
_ROOT_USERS = (None, "root", 0, "0")
_COMPUTER_TTL_SECS = 43_200
_MEMINFO_PATH = "/proc/meminfo"
_VMSTAT_PATH = "/proc/vmstat"
_MEMORY_EXEC_TIMEOUT_SECS = 5.0


def _parse_meminfo(text: str) -> tuple[int, int] | None:
    """Parses MemTotal and MemAvailable in kB from /proc/meminfo."""
    values: dict[str, int] = {}
    for line in text.splitlines():
        key, separator, rest = line.partition(":")
        if not separator or key not in ("MemTotal", "MemAvailable"):
            continue
        parts = rest.split()
        if not parts or not parts[0].isdigit():
            return None
        values[key] = int(parts[0])
    if "MemTotal" not in values or "MemAvailable" not in values:
        return None
    return values["MemTotal"], values["MemAvailable"]


def _parse_oom_kills(text: str) -> int | None:
    """Parses the oom_kill counter from /proc/vmstat."""
    for line in text.splitlines():
        parts = line.split()
        if len(parts) != 2 or parts[0] != "oom_kill":
            continue
        try:
            return int(parts[1])
        except ValueError:
            return None
    return 0


class SfEnvironmentOptions(EnvironmentOptions):
    """User-facing --ek options."""

    project: str = Field(description="Project slug that owns the benchmark computers.")
    boot_timeout_sec: float = Field(
        default=900.0, description="How long to wait for a computer to reach running."
    )
    memory_mib: int | None = Field(
        default=None,
        description="Override the task's memory size in MiB when set.",
    )
    memory_sample_secs: float | None = Field(
        default=None,
        description="Sample guest memory every this many seconds when set.",
    )


class SfEnvironment(BaseEnvironment):
    """One Harbor environment is one Software Factories computer."""

    options_model = SfEnvironmentOptions
    options: SfEnvironmentOptions

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        super().__init__(*args, **kwargs)
        self._client: SfClient | None = None
        self.computer_id: str | None = None
        self._build: LiteBuild | None = None
        self._requested_memory_mib: int | None = None
        self._sampler_task: asyncio.Task[None] | None = None
        self._sampler_started_at: float | None = None
        self._sample_count = 0
        self._failed_sample_count = 0
        self._peak_used_kb: int | None = None
        self._final_used_kb: int | None = None
        self._workdir: str | None = self.task_env_config.workdir or final_workdir(
            self.environment_dir / DOCKERFILE_NAME
        )

    @staticmethod
    @override
    def type() -> str:
        return "software-factories"

    @property
    @override
    def capabilities(self) -> EnvironmentCapabilities:
        return EnvironmentCapabilities(
            disable_internet=True,
            network_allowlist=True,
            network_allowlist_hostnames=True,
            network_allowlist_wildcard_hostnames=True,
        )

    @classmethod
    @override
    def resource_capabilities(cls) -> EnvironmentResourceCapabilities:
        return EnvironmentResourceCapabilities(cpu_limit=True, memory_limit=True)

    @classmethod
    @override
    def preflight(cls, kwargs: dict[str, Any] | None = None) -> None:
        super().preflight(kwargs)
        try:
            SfClient.from_env()
        except SfError as exc:
            raise SystemExit(str(exc)) from None

    @override
    def _validate_definition(self) -> None:
        if self.os != TaskOS.LINUX:
            raise RuntimeError("software-factories computers run Linux only")
        if (self.environment_dir / COMPOSE_FILE_NAME).exists():
            raise RuntimeError("multi-container (docker compose) tasks are not supported")
        require_agent_environment_definition(
            self.environment_dir, docker_image=self.task_env_config.docker_image
        )

    def _boot_image(self, force_build: bool) -> str:
        image = self.task_env_config.docker_image
        if image and should_use_prebuilt_docker_image(
            self.environment_dir, docker_image=image, force_build=force_build
        ):
            return image
        self._build = parse_lite(self.environment_dir / DOCKERFILE_NAME)
        self._workdir = self.task_env_config.workdir or self._build.workdir
        return self._build.image

    def _computer_request(self, image: str) -> dict[str, Any]:
        cfg = self.task_env_config
        cpus = math.ceil(cfg.cpus) if cfg.cpus else 1
        memory_mib = (
            self.options.memory_mib
            if self.options.memory_mib is not None
            else cfg.memory_mb or 2048
        )
        disk_gib = math.ceil((cfg.storage_mb or 10240) / 1024)
        policy = self.network_policy
        if policy.network_mode == NetworkMode.PUBLIC:
            egress = {"default": "allow", "allow_hosts": [], "deny_hosts": []}
        elif policy.network_mode == NetworkMode.ALLOWLIST:
            egress = {"default": "deny", "allow_hosts": policy.allowed_hosts, "deny_hosts": []}
        else:
            egress = {"default": "deny", "allow_hosts": [], "deny_hosts": []}
        return {
            "name": _NAME_UNSAFE.sub("_", self.session_id)[:63],
            "image": image,
            "resources": {"vcpus": cpus, "memory_mib": memory_mib, "disk_gib": disk_gib},
            "egress": egress,
            "ttl_secs": _COMPUTER_TTL_SECS,
        }

    @override
    async def start(self, force_build: bool) -> None:
        self._client = SfClient.from_env()
        image = self._boot_image(force_build)
        request = self._computer_request(image)
        computer = await self._client.create_computer(self.options.project, request)
        self.computer_id = computer["id"]
        self._requested_memory_mib = request["resources"]["memory_mib"]
        self.logger.debug(f"created computer {self.computer_id} from {image}")
        try:
            async with asyncio.timeout(self.options.boot_timeout_sec):
                await self._client.wait_running(self.computer_id)
            if self.options.memory_sample_secs is not None:
                self._start_sampler()
            if self._workdir:
                await self._run_root(f"mkdir -p {shlex.quote(self._workdir)}", 60)
            if self._build is not None:
                await self._replay_build(self._build)
            await self.ensure_dirs(self._mount_targets(writable_only=True))
            await self._upload_environment_dir_after_start()
        except BaseException:
            await self._stop_sampler()
            self._sampler_started_at = None
            await asyncio.shield(self._delete())
            if self._client is not None:
                await self._client.aclose()
                self._client = None
            raise

    def _start_sampler(self) -> None:
        """Starts the background guest memory sampler."""
        if self.options.memory_sample_secs is None:
            return
        self._sampler_started_at = time.monotonic()
        self._sampler_task = asyncio.create_task(self._sample_loop(self.options.memory_sample_secs))

    async def _sample_loop(self, interval_secs: float) -> None:
        """Samples guest memory repeatedly until cancelled."""
        while True:
            await self._sample_memory()
            await asyncio.sleep(interval_secs)

    async def _sample_memory(self) -> None:
        """Runs one memory sample, appending it or counting the failure."""
        sample_started = time.monotonic()
        try:
            result = await self._run_root(f"cat {_MEMINFO_PATH}", _MEMORY_EXEC_TIMEOUT_SECS)
            if result.return_code != 0:
                raise RuntimeError(f"meminfo read failed with {result.return_code}")
            parsed = _parse_meminfo(result.stdout or "")
            if parsed is None:
                raise ValueError("unparsable meminfo")
            total_kb, available_kb = parsed
            used_kb = total_kb - available_kb
            started_at = self._sampler_started_at
            elapsed = sample_started - (started_at if started_at is not None else sample_started)
            record = {
                "t": elapsed,
                "mem_total_kb": total_kb,
                "mem_available_kb": available_kb,
                "used_kb": used_kb,
            }
            log_path = self.trial_paths.trial_dir / f"memory-{self.computer_id}.jsonl"
            log_path.parent.mkdir(parents=True, exist_ok=True)
            with log_path.open("a") as handle:
                handle.write(json.dumps(record) + "\n")
            self._sample_count += 1
            self._final_used_kb = used_kb
            if self._peak_used_kb is None or used_kb > self._peak_used_kb:
                self._peak_used_kb = used_kb
        except Exception:
            self._failed_sample_count += 1

    async def _stop_sampler(self) -> None:
        """Cancels and waits for the background memory sampler."""
        task = self._sampler_task
        self._sampler_task = None
        if task is None:
            return
        task.cancel()
        with contextlib.suppress(asyncio.CancelledError, Exception):
            await task

    async def _read_oom_kills(self) -> int | None:
        """Reads the guest oom_kill counter, returning None if the exec fails."""
        try:
            result = await self._run_root(f"cat {_VMSTAT_PATH}", _MEMORY_EXEC_TIMEOUT_SECS)
        except Exception:
            return None
        if result.return_code != 0:
            return None
        return _parse_oom_kills(result.stdout or "")

    def _write_memory_json(self, oom_kills: int | None) -> None:
        """Writes the memory summary of this environment's computer.

        A trial can use more than one computer (Harbor verifies in a fresh
        environment), so the files are named after the computer.
        """
        payload = {
            "memory_mib": self._requested_memory_mib,
            "samples": self._sample_count,
            "failed_samples": self._failed_sample_count,
            "peak_used_kb": self._peak_used_kb,
            "final_used_kb": self._final_used_kb,
            "oom_kills": oom_kills,
        }
        path = self.trial_paths.trial_dir / f"memory-{self.computer_id}.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(payload) + "\n")

    async def _replay_build(self, build: LiteBuild) -> None:
        for step in build.steps:
            await self._run_step(step)
        self._persistent_env = {**build.env, **self._persistent_env}

    async def _run_step(self, step: Step) -> None:
        await self._run_root(f"mkdir -p {shlex.quote(step.cwd)}", 60)
        result = await self._exec_script(
            step.command, cwd=step.cwd, env=step.env, user=None, timeout_sec=1800
        )
        if result.return_code != 0:
            raise RuntimeError(
                f"RUN {step.command!r} failed with {result.return_code}: {result.stdout}"
            )

    @override
    async def stop(self, delete: bool) -> None:
        if self.options.memory_sample_secs is not None and self._sampler_started_at is not None:
            await self._stop_sampler()
            oom_kills = await self._read_oom_kills()
            self._write_memory_json(oom_kills)
            self._sampler_started_at = None
        if not delete:
            self.logger.info(f"keeping computer {self.computer_id} (delete=False)")
        else:
            await self._delete()
        if self._client is not None:
            await self._client.aclose()
            self._client = None

    async def _delete(self) -> None:
        if self._client is None or self.computer_id is None:
            return
        try:
            await self._client.delete_computer(self.computer_id)
        except SfError as exc:
            self.logger.error(f"failed to delete computer {self.computer_id}: {exc}")
        self.computer_id = None

    def _require(self) -> tuple[SfClient, str]:
        if self._client is None or self.computer_id is None:
            raise RuntimeError("environment is not started")
        return self._client, self.computer_id

    async def _exec_script(
        self,
        command: str,
        *,
        cwd: str | None,
        env: dict[str, str] | None,
        user: str | int | None,
        timeout_sec: float | None,
        stdin: bytes | None = None,
    ) -> ExecResult:
        client, computer_id = self._require()
        exports = ""
        for key, value in (env or {}).items():
            if not _ENV_KEY.match(key):
                raise ValueError(f"invalid environment variable name {key!r}")
            exports += f"export {key}={shlex.quote(value)}\n"
        argv = ["bash", "-c", exports + command]
        if user not in _ROOT_USERS:
            if isinstance(user, int) or str(user).isdigit():
                argv = ["setpriv", f"--reuid={user}", f"--regid={user}", "--clear-groups", *argv]
            else:
                argv = ["runuser", "-u", str(user), "--", *argv]
        callback = self._output_callback()

        async def emit(data: bytes) -> None:
            """Forwards one output chunk to Harbor's scoped callback."""
            if callback is not None:
                await callback(data.decode(errors="replace"), "stdout")

        try:
            output = await client.exec(
                computer_id,
                argv,
                cwd=cwd,
                stdin=stdin,
                timeout_sec=timeout_sec,
                on_output=emit if callback is not None else None,
            )
        except ExecTimeout as exc:
            raise RuntimeError(str(exc)) from exc
        return ExecResult(
            stdout=output.output.decode(errors="replace") or None,
            stderr=None,
            return_code=output.exit_code,
        )

    @override
    async def exec(
        self,
        command: str,
        cwd: str | None = None,
        env: dict[str, str] | None = None,
        timeout_sec: int | None = None,
        user: str | int | None = None,
    ) -> ExecResult:
        return await self._exec_script(
            command,
            cwd=cwd or self._workdir,
            env=self._merge_env(env),
            user=self._resolve_user(user),
            timeout_sec=timeout_sec,
        )

    async def _run_root(
        self, command: str, timeout_sec: float, stdin: bytes | None = None
    ) -> ExecResult:
        return await self._exec_script(
            command, cwd="/", env=None, user=None, timeout_sec=timeout_sec, stdin=stdin
        )

    @override
    async def upload_file(self, source_path: Path | str, target_path: str) -> None:
        data = Path(source_path).read_bytes()
        parent = str(PurePosixPath(target_path).parent)
        result = await self._run_root(
            f"mkdir -p {shlex.quote(parent)} && cat > {shlex.quote(target_path)}",
            600,
            stdin=data,
        )
        if result.return_code != 0:
            raise RuntimeError(f"failed to upload {target_path}: {result.stdout}")

    @override
    async def upload_dir(self, source_dir: Path | str, target_dir: str) -> None:
        archive = await asyncio.to_thread(pack_dir_to_bytes, source_dir, compress=True)
        target = shlex.quote(target_dir)
        result = await self._run_root(
            f"mkdir -p {target} && tar -xzf - --no-same-owner -C {target}",
            600,
            stdin=archive.getvalue(),
        )
        if result.return_code != 0:
            raise RuntimeError(f"failed to upload {source_dir} to {target_dir}: {result.stdout}")

    @override
    async def download_file(self, source_path: str, target_path: Path | str) -> None:
        client, computer_id = self._require()
        output = await client.exec(
            computer_id, ["cat", "--", source_path], cwd="/", timeout_sec=600
        )
        if output.exit_code != 0:
            raise RuntimeError(f"failed to download {source_path}: {output.output[:500]!r}")
        target = Path(target_path)
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(output.output)

    @override
    async def download_dir(self, source_dir: str, target_dir: Path | str) -> None:
        client, computer_id = self._require()
        errors = "/tmp/.sf-harbor-tar.err"
        script = f"tar -czf - -C {shlex.quote(source_dir)} . 2>{errors}"
        output = await client.exec(computer_id, ["bash", "-c", script], cwd="/", timeout_sec=600)
        if output.exit_code != 0:
            diagnostics = await self._run_root(f"cat {errors}", 30)
            if not tar_pack_succeeded(
                output.exit_code, stderr=diagnostics.stdout, logger=self.logger
            ):
                raise RuntimeError(
                    f"failed to download {source_dir}: {diagnostics.stdout or 'no output'}"
                )
        await asyncio.to_thread(extract_dir_from_bytes, output.output, target_dir)
