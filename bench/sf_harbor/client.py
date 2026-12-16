"""Minimal async client for the Software Factories REST and exec WebSocket API."""

from __future__ import annotations

import asyncio
import json
import os
from collections.abc import Awaitable, Callable
from dataclasses import dataclass
from typing import Any

import httpx
from websockets.asyncio.client import connect
from websockets.exceptions import ConnectionClosed

_CLOSE_REASONS = {
    4401: "unauthorized",
    4403: "forbidden",
    4404: "computer not found",
    4409: "computer not running or its node is not connected",
}
_STDIN_CHUNK = 64 * 1024
_TERMINAL_COMPUTER_STATES = ("failed", "destroyed", "stopped", "paused", "suspended")


class SfError(RuntimeError):
    """An error reported by the Software Factories API."""


class ExecTimeout(SfError):
    """A command did not finish within its timeout."""


@dataclass
class ExecOutput:
    """Output of one command. stdout and stderr arrive interleaved."""

    output: bytes
    exit_code: int


OutputCallback = Callable[[bytes], Awaitable[None]]


class SfClient:
    """Talks to one Software Factories control plane with one API key."""

    def __init__(self, base_url: str, api_key: str) -> None:
        self.base_url = base_url.rstrip("/")
        self._api_key = api_key
        self._http = httpx.AsyncClient(
            base_url=self.base_url,
            headers={"Authorization": f"Bearer {api_key}"},
            timeout=httpx.Timeout(60.0),
        )

    @classmethod
    def from_env(cls) -> SfClient:
        """Builds a client from SF_URL and SF_API_KEY."""
        url = os.environ.get("SF_URL")
        key = os.environ.get("SF_API_KEY")
        if not url or not key:
            raise SfError("SF_URL and SF_API_KEY must be set")
        return cls(url, key)

    async def aclose(self) -> None:
        """Closes the underlying HTTP connection pool."""
        await self._http.aclose()

    async def _request(self, method: str, path: str, **kwargs: Any) -> Any:
        response = await self._http.request(method, path, **kwargs)
        if response.status_code >= 400:
            try:
                error = response.json()["error"]
                message = f"{error['code']}: {error['message']}"
            except (ValueError, KeyError, TypeError):
                message = response.text
            raise SfError(f"{method} {path} failed with {response.status_code}: {message}")
        if response.status_code == 204 or not response.content:
            return None
        return response.json()

    async def create_computer(self, project: str, body: dict[str, Any]) -> dict[str, Any]:
        """Creates a computer in the project and returns its record."""
        return await self._request("POST", f"/v1/projects/{project}/computers", json=body)

    async def get_computer(self, computer_id: str) -> dict[str, Any]:
        """Returns one computer record."""
        return await self._request("GET", f"/v1/computers/{computer_id}")

    async def delete_computer(self, computer_id: str) -> None:
        """Destroys a computer."""
        await self._request("DELETE", f"/v1/computers/{computer_id}")

    async def wait_running(self, computer_id: str, poll_sec: float = 1.0) -> dict[str, Any]:
        """Polls until the computer is running; the caller bounds the wait."""
        while True:
            computer = await self.get_computer(computer_id)
            state = computer["state"]
            if state == "running":
                return computer
            if state in _TERMINAL_COMPUTER_STATES:
                reason = computer.get("reason") or "no reason given"
                raise SfError(f"computer {computer_id} is {state}: {reason}")
            await asyncio.sleep(poll_sec)

    def _exec_url(self, computer_id: str) -> str:
        scheme, rest = self.base_url.split("://", 1)
        ws_scheme = "wss" if scheme == "https" else "ws"
        return f"{ws_scheme}://{rest}/v1/computers/{computer_id}/exec"

    async def exec(
        self,
        computer_id: str,
        argv: list[str],
        *,
        cwd: str | None = None,
        stdin: bytes | None = None,
        timeout_sec: float | None = None,
        on_output: OutputCallback | None = None,
    ) -> ExecOutput:
        """Runs argv in the computer and waits for it to exit.

        Closing the socket on timeout makes the node stop the process.
        """
        try:
            async with asyncio.timeout(timeout_sec):
                return await self._exec(computer_id, argv, cwd, stdin, on_output)
        except TimeoutError as exc:
            raise ExecTimeout(f"command timed out after {timeout_sec} seconds") from exc

    async def _exec(
        self,
        computer_id: str,
        argv: list[str],
        cwd: str | None,
        stdin: bytes | None,
        on_output: OutputCallback | None,
    ) -> ExecOutput:
        chunks: list[bytes] = []
        exit_code: int | None = None
        headers = {"Authorization": f"Bearer {self._api_key}"}
        try:
            async with connect(
                self._exec_url(computer_id),
                additional_headers=headers,
                max_size=None,
                open_timeout=30,
            ) as ws:
                await ws.send(json.dumps({"type": "start", "argv": argv, "cwd": cwd}))

                async def send_stdin() -> None:
                    """Sends stdin chunks and then an empty binary frame to close stdin."""
                    data = stdin or b""
                    try:
                        for start in range(0, len(data), _STDIN_CHUNK):
                            await ws.send(data[start : start + _STDIN_CHUNK])
                        await ws.send(b"")
                    except ConnectionClosed:
                        return

                sender = asyncio.create_task(send_stdin())
                try:
                    async for message in ws:
                        if isinstance(message, bytes):
                            chunks.append(message)
                            if on_output is not None:
                                await on_output(message)
                            continue
                        event = json.loads(message)
                        if event.get("type") == "exit":
                            code = event.get("code")
                            exit_code = code if code is not None else -1
                            break
                        if event.get("type") == "error":
                            raise SfError(f"exec failed: {event.get('message')}")
                finally:
                    sender.cancel()
                if exit_code is None:
                    code = ws.close_code
                    reason = _CLOSE_REASONS.get(code or 0, f"socket closed with code {code}")
                    raise SfError(f"exec ended without an exit status: {reason}")
        except ConnectionClosed as exc:
            reason = _CLOSE_REASONS.get(exc.rcvd.code if exc.rcvd else 0)
            if reason is None:
                raise
            raise SfError(f"exec refused: {reason}") from exc
        return ExecOutput(output=b"".join(chunks), exit_code=exit_code)

    async def create_session(self, project: str, body: dict[str, Any]) -> dict[str, Any]:
        """Creates a session in the project and returns its record."""
        return await self._request("POST", f"/v1/projects/{project}/sessions", json=body)

    async def session_events(
        self, session_id: str, after_seq: int, limit: int = 1000
    ) -> dict[str, Any]:
        """Returns stored session events after after_seq."""
        return await self._request(
            "GET",
            f"/v1/sessions/{session_id}/events",
            params={"after_seq": after_seq, "limit": limit},
        )

    async def cancel_session(self, session_id: str) -> None:
        """Cancels the session's current run."""
        await self._request("POST", f"/v1/sessions/{session_id}/cancel")
