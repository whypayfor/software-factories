"""Tests for the Software Factories API client."""

from __future__ import annotations

import asyncio
import json

import pytest
from fake_sf import FakeSf, run_fake_server

from sf_harbor.client import ExecTimeout, SfClient, SfError


def test_from_env_requires_url_and_key(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("SF_URL", raising=False)
    monkeypatch.delenv("SF_API_KEY", raising=False)
    with pytest.raises(SfError, match="SF_URL and SF_API_KEY must be set"):
        SfClient.from_env()
    monkeypatch.setenv("SF_URL", "http://example.test")
    monkeypatch.setenv("SF_API_KEY", "sf_key")
    client = SfClient.from_env()
    assert client.base_url == "http://example.test"
    asyncio.run(client.aclose())


def test_computer_crud_and_api_error_formatting() -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:

        async def run() -> None:
            client = SfClient(server.url, fake.api_key)
            created = await client.create_computer(
                "bench",
                {
                    "name": "job",
                    "image": "ubuntu:24.04",
                    "resources": {"vcpus": 2, "memory_mib": 4096, "disk_gib": 10},
                    "egress": {"default": "allow", "allow_hosts": [], "deny_hosts": []},
                    "ttl_secs": 43200,
                },
            )
            assert created["id"] == "cmp_test1"
            assert created["state"] == "running"
            assert fake.create_computer_requests == [
                {
                    "project": "bench",
                    "body": {
                        "name": "job",
                        "image": "ubuntu:24.04",
                        "resources": {"vcpus": 2, "memory_mib": 4096, "disk_gib": 10},
                        "egress": {"default": "allow", "allow_hosts": [], "deny_hosts": []},
                        "ttl_secs": 43200,
                    },
                    "authorization": f"Bearer {fake.api_key}",
                }
            ]
            fetched = await client.get_computer("cmp_test1")
            assert fetched["image"] == "ubuntu:24.04"
            await client.delete_computer("cmp_test1")
            assert fake.deleted_computers == ["cmp_test1"]
            with pytest.raises(
                SfError,
                match="GET /v1/computers/missing failed with 404: not_found: not found",
            ):
                await client.get_computer("missing")
            await client.aclose()

        asyncio.run(run())


def test_wait_running_polls_until_running_and_reports_failure() -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:

        async def run() -> None:
            client = SfClient(server.url, fake.api_key)
            created = await client.create_computer("bench", {"image": "ubuntu:24.04"})
            computer_id = created["id"]
            fake.state_sequences[computer_id] = ["pending", "creating", "running"]
            running = await client.wait_running(computer_id, poll_sec=0.001)
            assert running["state"] == "running"
            assert fake.state_sequences[computer_id] == []

            failed = await client.create_computer("bench", {"image": "ubuntu:24.04"})
            failed_id = failed["id"]
            fake.computers[failed_id]["state"] = "failed"
            fake.computers[failed_id]["reason"] = "bad image digest"
            with pytest.raises(SfError, match="computer cmp_test2 is failed: bad image digest"):
                await client.wait_running(failed_id, poll_sec=0.001)
            await client.aclose()

        asyncio.run(run())


def test_exec_streams_stdin_output_and_exit_code() -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:

        async def run() -> None:
            client = SfClient(server.url, fake.api_key)
            created = await client.create_computer("bench", {"image": "ubuntu:24.04"})
            computer_id = created["id"]
            payload = b"hello stdin\n" * 20_000
            seen: list[bytes] = []

            async def on_output(data: bytes) -> None:
                seen.append(data)

            result = await client.exec(
                computer_id,
                ["bash", "-c", "cat"],
                cwd="/tmp",
                stdin=payload,
                timeout_sec=5,
                on_output=on_output,
            )
            assert result.output == payload
            assert b"".join(seen) == payload
            assert result.exit_code == 0
            record = fake.exec_records[-1]
            assert record.argv == ["bash", "-c", "cat"]
            assert record.cwd == "/tmp"
            assert record.stdin == payload
            await client.aclose()

        asyncio.run(run())


def test_exec_reports_server_error_and_close_codes() -> None:
    fake = FakeSf()
    with run_fake_server(fake) as server:

        async def run() -> None:
            client = SfClient(server.url, fake.api_key)
            created = await client.create_computer("bench", {"image": "ubuntu:24.04"})
            computer_id = created["id"]

            fake.exec_error = "command failed to spawn"
            with pytest.raises(SfError, match="exec failed: command failed to spawn"):
                await client.exec(computer_id, ["true"])
            fake.exec_error = None

            fake.exec_close_code = 4409
            with pytest.raises(
                SfError,
                match="exec refused: computer not running or its node is not connected",
            ):
                await client.exec(computer_id, ["true"])
            fake.exec_close_code = None

            with pytest.raises(SfError, match="exec refused: computer not found"):
                await client.exec("cmp_missing", ["true"])

            wrong = SfClient(server.url, "sf_wrong")
            with pytest.raises(SfError, match="exec refused: unauthorized"):
                await wrong.exec(computer_id, ["true"])
            await wrong.aclose()
            await client.aclose()

        asyncio.run(run())


def test_exec_timeout_raises_exec_timeout() -> None:
    fake = FakeSf()
    fake.exec_delay = 1.0
    with run_fake_server(fake) as server:

        async def run() -> None:
            client = SfClient(server.url, fake.api_key)
            created = await client.create_computer("bench", {"image": "ubuntu:24.04"})
            with pytest.raises(ExecTimeout, match="command timed out after 0.05 seconds"):
                await client.exec(created["id"], ["true"], timeout_sec=0.05)
            await client.aclose()

        asyncio.run(run())


def test_session_events_paginate_and_cancel() -> None:
    fake = FakeSf()
    fake.session_events = [
        {"session_id": "ses_test1", "seq": 1, "type": "session.started", "payload": {}},
        {
            "session_id": "ses_test1",
            "seq": 2,
            "type": "model.usage",
            "payload": {
                "model": "test/model",
                "usage": {
                    "input_tokens": 10,
                    "cached_input_tokens": 2,
                    "output_tokens": 3,
                    "cost_micros": 50,
                },
            },
        },
        {
            "session_id": "ses_test1",
            "seq": 3,
            "type": "run.completed",
            "payload": {"stop_reason": "end_turn"},
        },
    ]
    with run_fake_server(fake) as server:

        async def run() -> None:
            client = SfClient(server.url, fake.api_key)
            page = await client.session_events("ses_test1", 1, limit=1)
            assert page == {
                "events": [fake.session_events[1]],
                "last_seq": 3,
            }
            page = await client.session_events("ses_test1", 2)
            assert [event["seq"] for event in page["events"]] == [3]
            await client.cancel_session("ses_test1")
            assert fake.cancelled_sessions == ["ses_test1"]
            session = await client.create_session(
                "bench",
                {
                    "model": "test/model",
                    "prompt": "hello",
                    "computer_id": "cmp_test1",
                    "cwd": "/app",
                    "end_when_idle": True,
                },
            )
            assert session["id"] == "ses_test1"
            assert json.dumps(fake.session_create_requests[-1]) == json.dumps(
                {
                    "project": "bench",
                    "body": {
                        "model": "test/model",
                        "prompt": "hello",
                        "computer_id": "cmp_test1",
                        "cwd": "/app",
                        "end_when_idle": True,
                    },
                }
            )
            await client.aclose()

        asyncio.run(run())


def test_client_exec_url_uses_ws_for_http_and_wss_for_https() -> None:
    client = SfClient("http://127.0.0.1:8080/", "sf_key")
    assert client._exec_url("cmp_1") == "ws://127.0.0.1:8080/v1/computers/cmp_1/exec"
    secure = SfClient("https://sf.example.test/", "sf_key")
    assert secure._exec_url("cmp_1") == "wss://sf.example.test/v1/computers/cmp_1/exec"
    asyncio.run(client.aclose())
    asyncio.run(secure.aclose())
