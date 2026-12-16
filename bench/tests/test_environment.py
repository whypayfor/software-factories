"""Tests for the Software Factories Harbor environment against a fake API."""

from __future__ import annotations

import asyncio
import os
import stat
from pathlib import Path

import pytest
from fake_sf import FakeSf, run_fake_server
from harbor.environments.definition import COMPOSE_FILE_NAME
from harbor.models.task.config import EnvironmentConfig, NetworkMode, NetworkPolicy
from harbor.models.trial.paths import TrialPaths

from sf_harbor.environment import SfEnvironment


def make_environment(
    tmp_path: Path,
    *,
    docker_image: str | None = None,
    dockerfile: str | None = None,
    workdir: str | None = None,
    task_env: dict[str, str] | None = None,
    network_policy: NetworkPolicy | None = None,
    extra_files: dict[str, str] | None = None,
    compose: bool = False,
    os_name: str = "linux",
) -> SfEnvironment:
    """Builds an SfEnvironment rooted in tmp_path."""
    env_dir = tmp_path / "environment"
    env_dir.mkdir(parents=True, exist_ok=True)
    if dockerfile is not None:
        (env_dir / "Dockerfile").write_text(dockerfile)
    if compose:
        (env_dir / COMPOSE_FILE_NAME).write_text("services: {}\n")
    for relative, content in (extra_files or {}).items():
        path = env_dir / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content)
    trial_dir = tmp_path / "trial"
    trial_dir.mkdir(parents=True, exist_ok=True)
    config = EnvironmentConfig(
        docker_image=docker_image,
        cpus=2,
        memory_mb=4096,
        storage_mb=10240,
        workdir=workdir,
        env=task_env or {},
        os=os_name,
    )
    return SfEnvironment(
        environment_dir=env_dir,
        environment_name="task",
        session_id="task__trial__env",
        trial_paths=TrialPaths(trial_dir),
        task_env_config=config,
        network_policy=network_policy or NetworkPolicy(),
        project="bench",
        boot_timeout_sec=5,
    )


def test_start_creates_computer_and_uploads_environment_dir(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(
            tmp_path,
            docker_image="ubuntu:24.04",
            workdir="/app",
            extra_files={"data.txt": "hello\n"},
        )

        async def run() -> None:
            await env.start(force_build=False)
            assert env.computer_id == "cmp_test1"
            assert fake.create_computer_requests == [
                {
                    "project": "bench",
                    "body": {
                        "name": "task__trial__env",
                        "image": "ubuntu:24.04",
                        "resources": {"vcpus": 2, "memory_mib": 4096, "disk_gib": 10},
                        "egress": {"default": "allow", "allow_hosts": [], "deny_hosts": []},
                        "ttl_secs": 43200,
                    },
                    "authorization": f"Bearer {fake.api_key}",
                }
            ]
            assert fake.fs.read_file("/app/data.txt") == b"hello\n"
            assert "/app" in fake.fs.dirs
            await env.stop(delete=True)
            assert fake.deleted_computers == ["cmp_test1"]
            assert env.computer_id is None

        asyncio.run(run())


def test_computer_request_maps_network_policy(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    allowlist = NetworkPolicy(
        network_mode=NetworkMode.ALLOWLIST,
        allowed_hosts=["example.com", "*.example.com"],
    )
    allow_env = make_environment(
        tmp_path / "allow", docker_image="ubuntu:24.04", network_policy=allowlist
    )
    assert allow_env._computer_request("ubuntu:24.04")["egress"] == {
        "default": "deny",
        "allow_hosts": ["example.com", "*.example.com"],
        "deny_hosts": [],
    }
    deny_env = make_environment(
        tmp_path / "deny",
        docker_image="ubuntu:24.04",
        network_policy=NetworkPolicy(network_mode=NetworkMode.NO_NETWORK),
    )
    assert deny_env._computer_request("ubuntu:24.04")["egress"] == {
        "default": "deny",
        "allow_hosts": [],
        "deny_hosts": [],
    }
    public_env = make_environment(
        tmp_path / "public",
        docker_image="ubuntu:24.04",
        network_policy=NetworkPolicy(network_mode=NetworkMode.PUBLIC),
    )
    assert public_env._computer_request("ubuntu:24.04")["egress"] == {
        "default": "allow",
        "allow_hosts": [],
        "deny_hosts": [],
    }
    assert allow_env.options.project == "bench"


def test_dockerfile_lite_replays_steps_and_keeps_env_precedence(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    dockerfile = "\n".join(
        [
            "FROM ubuntu:24.04",
            "WORKDIR /app",
            "ENV FOO=bar BAZ=qux",
            "RUN echo built > /app/built.txt",
            "WORKDIR /srv",
            "RUN printf done > /srv/done.txt",
        ]
    )
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(
            tmp_path, dockerfile=dockerfile, task_env={"FOO": "task", "TASK": "v"}
        )

        async def run() -> None:
            await env.start(force_build=False)
            assert fake.create_computer_requests[0]["body"]["image"] == "ubuntu:24.04"
            assert fake.fs.read_file("/app/built.txt") == b"built\n"
            assert fake.fs.read_file("/srv/done.txt") == b"done"
            step_records = [
                record
                for record in fake.exec_records
                if record.script in ("echo built > /app/built.txt", "printf done > /srv/done.txt")
            ]
            assert [(r.script, r.cwd, r.env) for r in step_records] == [
                ("echo built > /app/built.txt", "/app", {"FOO": "bar", "BAZ": "qux"}),
                ("printf done > /srv/done.txt", "/srv", {"FOO": "bar", "BAZ": "qux"}),
            ]
            result = await env.exec("env", env={"EXTRA": "x"})
            assert result.return_code == 0
            lines = set((result.stdout or "").splitlines())
            assert {"BAZ=qux", "EXTRA=x", "FOO=task", "TASK=v"} <= lines
            last = fake.exec_records[-1]
            assert last.cwd == "/srv"
            assert last.env == {"BAZ": "qux", "EXTRA": "x", "FOO": "task", "TASK": "v"}
            await env.stop(delete=True)

        asyncio.run(run())


def test_exec_merges_env_and_shims_non_root_users(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path, docker_image="ubuntu:24.04", workdir="/work")

        async def run() -> None:
            await env.start(force_build=False)
            result = await env.exec("printf hi", env={"A": "hello world"}, user="alice")
            assert result.return_code == 0
            assert result.stdout == "hi"
            assert result.stderr is None
            record = fake.exec_records[-1]
            assert record.argv[0:4] == ["runuser", "-u", "alice", "--"]
            assert record.argv[4:] == [
                "bash",
                "-c",
                "export A='hello world'\nprintf hi",
            ]
            assert record.cwd == "/work"
            assert record.user == "alice"
            assert record.env == {"A": "hello world"}

            await env.exec("printf num", user=1000)
            numeric = fake.exec_records[-1]
            assert numeric.argv[0:5] == [
                "setpriv",
                "--reuid=1000",
                "--regid=1000",
                "--clear-groups",
                "bash",
            ]
            assert numeric.user == "1000"
            await env.stop(delete=True)

        asyncio.run(run())


def test_upload_and_download_file_roundtrip(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path, docker_image="ubuntu:24.04", workdir="/work")
        source = tmp_path / "source.bin"
        payload = b"\x00\x01binary" + b"x" * 100_000
        source.write_bytes(payload)
        target = tmp_path / "downloaded" / "nested" / "file.bin"

        async def run() -> None:
            await env.start(force_build=False)
            await env.upload_file(source, "/work/sub/file.bin")
            assert fake.fs.read_file("/work/sub/file.bin") == payload
            await env.download_file("/work/sub/file.bin", target)
            assert target.read_bytes() == payload
            with pytest.raises(RuntimeError, match="failed to download /work/missing"):
                await env.download_file("/work/missing", tmp_path / "missing.bin")
            await env.stop(delete=True)

        asyncio.run(run())


def test_upload_and_download_dir_preserve_contents_modes_and_symlinks(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    source = tmp_path / "source_tree"
    (source / "nested").mkdir(parents=True)
    (source / "nested" / "data.txt").write_text("payload\n")
    script = source / "run.sh"
    script.write_text("#!/bin/sh\necho hi\n")
    script.chmod(0o755)
    os.symlink("nested/data.txt", source / "link")
    destination = tmp_path / "downloaded_tree"
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path, docker_image="ubuntu:24.04", workdir="/work")

        async def run() -> None:
            await env.start(force_build=False)
            await env.upload_dir(source, "/work/tree")
            assert fake.fs.read_file("/work/tree/nested/data.txt") == b"payload\n"
            assert fake.fs.modes["/work/tree/run.sh"] & stat.S_IXUSR
            assert fake.fs.symlinks["/work/tree/link"] == "nested/data.txt"
            await env.download_dir("/work/tree", destination)
            assert (destination / "nested" / "data.txt").read_text() == "payload\n"
            downloaded_script = destination / "run.sh"
            assert downloaded_script.stat().st_mode & stat.S_IXUSR
            assert os.readlink(destination / "link") == "nested/data.txt"
            with pytest.raises(RuntimeError, match="failed to download /missing"):
                await env.download_dir("/missing", tmp_path / "missing_tree")
            await env.stop(delete=True)

        asyncio.run(run())


def test_start_deletes_computer_when_boot_fails(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    fake.initial_computer_state = "failed"
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path, docker_image="ubuntu:24.04")

        async def run() -> None:
            with pytest.raises(Exception, match="cmp_test1 is failed"):
                await env.start(force_build=False)
            assert fake.deleted_computers == ["cmp_test1"]
            assert env.computer_id is None
            assert env._client is None

        asyncio.run(run())


def test_validate_definition_rejects_compose_and_windows(tmp_path: Path) -> None:
    with pytest.raises(RuntimeError, match="docker compose"):
        make_environment(tmp_path / "compose", docker_image="ubuntu:24.04", compose=True)
    with pytest.raises(RuntimeError, match="Linux only"):
        make_environment(tmp_path / "windows", docker_image="ubuntu:24.04", os_name="windows")
    with pytest.raises(FileNotFoundError):
        make_environment(tmp_path / "empty")


def test_preflight_checks_environment(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("SF_URL", raising=False)
    monkeypatch.delenv("SF_API_KEY", raising=False)
    with pytest.raises(SystemExit, match="SF_URL and SF_API_KEY must be set"):
        SfEnvironment.preflight({"project": "bench"})
    monkeypatch.setenv("SF_URL", "http://example.test")
    monkeypatch.setenv("SF_API_KEY", "sf_key")
    SfEnvironment.preflight({"project": "bench"})
