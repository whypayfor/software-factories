"""Tests for the Software Factories Harbor session agent against a fake API."""

from __future__ import annotations

import asyncio
import json
from pathlib import Path

import pytest
from fake_sf import FakeSf, run_fake_server
from harbor.models.agent.context import AgentContext
from harbor.models.task.config import EnvironmentConfig, NetworkPolicy
from harbor.models.trial.paths import TrialPaths

from sf_harbor.agent import SfSessionAgent
from sf_harbor.environment import SfEnvironment


def make_environment(tmp_path: Path) -> SfEnvironment:
    """Builds a started-able environment with a known workdir."""
    env_dir = tmp_path / "environment"
    env_dir.mkdir(parents=True, exist_ok=True)
    trial_dir = tmp_path / "trial"
    trial_dir.mkdir(parents=True, exist_ok=True)
    config = EnvironmentConfig(
        docker_image="ubuntu:24.04",
        cpus=2,
        memory_mb=4096,
        storage_mb=10240,
        workdir="/app",
    )
    return SfEnvironment(
        environment_dir=env_dir,
        environment_name="task",
        session_id="task__trial__env",
        trial_paths=TrialPaths(trial_dir),
        task_env_config=config,
        network_policy=NetworkPolicy(),
        project="bench",
        boot_timeout_sec=5,
    )


def test_session_agent_creates_session_with_expected_fields_and_reads_result(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    fake.session_events = [
        {"session_id": "ses_test1", "seq": 1, "type": "session.started", "payload": {}},
        {"session_id": "ses_test1", "seq": 2, "type": "run.started", "payload": None},
        {
            "session_id": "ses_test1",
            "seq": 3,
            "type": "model.usage",
            "payload": {
                "model": "test/model",
                "usage": {
                    "input_tokens": 100,
                    "cached_input_tokens": 20,
                    "output_tokens": 50,
                    "cost_micros": 1234,
                },
            },
        },
        {
            "session_id": "ses_test1",
            "seq": 4,
            "type": "model.usage",
            "payload": {
                "model": "test/model",
                "usage": {
                    "input_tokens": 10,
                    "cached_input_tokens": 0,
                    "output_tokens": 5,
                    "cost_micros": 100,
                },
            },
        },
        {
            "session_id": "ses_test1",
            "seq": 5,
            "type": "run.completed",
            "payload": {"stop_reason": "end_turn"},
        },
    ]
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path)
        logs_dir = tmp_path / "logs"
        logs_dir.mkdir()

        async def run() -> None:
            await env.start(force_build=False)
            agent = SfSessionAgent(
                logs_dir=logs_dir,
                model_name="test/model",
                agent="opencode",
                max_cost_usd=1.5,
                poll_sec=0.01,
            )
            context = AgentContext()
            await agent.setup(env)
            await agent.run("solve the task", env, context)
            assert fake.session_create_requests == [
                {
                    "project": "bench",
                    "body": {
                        "model": "test/model",
                        "agent": "opencode",
                        "prompt": "solve the task",
                        "title": "task__trial__env",
                        "computer_id": "cmp_test1",
                        "end_when_idle": True,
                        "cwd": "/app",
                        "max_cost_micros": 1_500_000,
                    },
                }
            ]
            assert context.n_input_tokens == 130
            assert context.n_cache_tokens == 20
            assert context.n_output_tokens == 55
            assert context.cost_usd == pytest.approx(0.001334)
            assert context.metadata == {
                "sf_session_id": "ses_test1",
                "sf_stop_reason": "end_turn",
            }
            logged = [
                json.loads(line) for line in (logs_dir / "sf-events.jsonl").read_text().splitlines()
            ]
            assert logged == fake.session_events
            await env.stop(delete=True)

        asyncio.run(run())


def test_session_agent_raises_on_failed_run(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    fake.session_events = [
        {
            "session_id": "ses_test1",
            "seq": 1,
            "type": "run.failed",
            "payload": {"error": "model refused"},
        }
    ]
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path)
        logs_dir = tmp_path / "logs"
        logs_dir.mkdir()

        async def run() -> None:
            await env.start(force_build=False)
            agent = SfSessionAgent(
                logs_dir=logs_dir,
                model_name="test/model",
                poll_sec=0.01,
            )
            with pytest.raises(RuntimeError, match="model refused"):
                await agent.run("solve", env, AgentContext())
            await env.stop(delete=True)

        asyncio.run(run())


def test_session_agent_cancels_session_when_cancelled(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path)
        logs_dir = tmp_path / "logs"
        logs_dir.mkdir()

        async def run() -> None:
            await env.start(force_build=False)
            agent = SfSessionAgent(
                logs_dir=logs_dir,
                model_name="test/model",
                poll_sec=0.05,
            )
            task = asyncio.create_task(agent.run("solve", env, AgentContext()))
            while not fake.session_create_requests:
                await asyncio.sleep(0.005)
            await asyncio.sleep(0.01)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            assert fake.cancelled_sessions == ["ses_test1"]
            await env.stop(delete=True)

        asyncio.run(run())


def test_session_agent_requires_started_environment(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:
        monkeypatch.setenv("SF_URL", server.url)
        monkeypatch.setenv("SF_API_KEY", fake.api_key)
        env = make_environment(tmp_path)
        logs_dir = tmp_path / "logs"
        logs_dir.mkdir()
        agent = SfSessionAgent(logs_dir=logs_dir, model_name="test/model")

        async def run() -> None:
            with pytest.raises(RuntimeError, match="not a started SfEnvironment"):
                await agent.run("solve", env, AgentContext())

        asyncio.run(run())
