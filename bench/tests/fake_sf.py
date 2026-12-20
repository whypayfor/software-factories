"""In-process fake of the Software Factories REST and exec WebSocket API."""

from __future__ import annotations

import asyncio
import io
import json
import posixpath
import re
import shlex
import tarfile
import threading
import time
from contextlib import contextmanager
from dataclasses import dataclass, field
from typing import Any

import uvicorn
from fastapi import FastAPI, Request, WebSocket, WebSocketDisconnect
from fastapi.responses import JSONResponse, Response


@dataclass
class VirtualFileSystem:
    """A tiny in-memory POSIX filesystem used by the fake exec endpoint."""

    dirs: set[str] = field(
        default_factory=lambda: {"/", "/tmp", "/bin", "/usr", "/usr/bin", "/etc"}
    )
    files: dict[str, bytes] = field(default_factory=dict)
    modes: dict[str, int] = field(default_factory=dict)
    symlinks: dict[str, str] = field(default_factory=dict)

    @staticmethod
    def normalize(path: str, cwd: str = "/") -> str:
        """Returns an absolute normalized path."""
        if not path.startswith("/"):
            path = posixpath.join(cwd, path)
        return posixpath.normpath(path)

    def mkdir_p(self, path: str, cwd: str = "/") -> None:
        """Creates a directory and its parents."""
        normalized = self.normalize(path, cwd)
        current = "/"
        for part in [part for part in normalized.split("/") if part]:
            current = posixpath.join(current, part)
            self.dirs.add(current)
        self.dirs.add(normalized)

    def ensure_parent(self, path: str) -> None:
        """Creates the parent directory of path."""
        parent = posixpath.dirname(path)
        if parent:
            self.mkdir_p(parent)

    def write_file(self, path: str, data: bytes, mode: int = 0o644, cwd: str = "/") -> None:
        """Writes a regular file."""
        normalized = self.normalize(path, cwd)
        self.ensure_parent(normalized)
        self.dirs.discard(normalized)
        self.symlinks.pop(normalized, None)
        self.files[normalized] = data
        self.modes[normalized] = mode

    def read_file(self, path: str, cwd: str = "/") -> bytes:
        """Reads a regular file, following one symlink."""
        normalized = self.normalize(path, cwd)
        if normalized in self.symlinks:
            normalized = self.normalize(self.symlinks[normalized], posixpath.dirname(normalized))
        if normalized not in self.files:
            raise FileNotFoundError(path)
        return self.files[normalized]

    def exists(self, path: str, cwd: str = "/") -> bool:
        """Whether a file, directory or symlink exists at path."""
        normalized = self.normalize(path, cwd)
        return normalized in self.dirs or normalized in self.files or normalized in self.symlinks

    def extract_tar(self, data: bytes, target: str) -> None:
        """Extracts a gzip tar stream into target."""
        root = self.normalize(target)
        self.mkdir_p(root)
        with tarfile.open(fileobj=io.BytesIO(data), mode="r:gz") as archive:
            for member in archive:
                name = member.name
                if name in (".", "./"):
                    continue
                relative = name[2:] if name.startswith("./") else name
                destination = posixpath.normpath(posixpath.join(root, relative))
                if member.isdir():
                    self.mkdir_p(destination)
                elif member.issym():
                    self.ensure_parent(destination)
                    self.symlinks[destination] = member.linkname
                else:
                    extracted = archive.extractfile(member)
                    content = extracted.read() if extracted is not None else b""
                    self.write_file(destination, content, member.mode or 0o644)

    def pack_dir(self, source: str) -> bytes:
        """Packs a directory into a gzip tar stream rooted at dot."""
        root = self.normalize(source)
        if root not in self.dirs:
            raise FileNotFoundError(source)
        buffer = io.BytesIO()
        prefix = root.rstrip("/") + "/"

        def add_dir(name: str, archive_name: str) -> None:
            info = tarfile.TarInfo(archive_name)
            info.type = tarfile.DIRTYPE
            info.mode = 0o755
            archive.addfile(info)

        def add_paths(archive: tarfile.TarFile) -> None:
            add_dir(root, ".")
            for directory in sorted(self.dirs):
                if directory != root and directory.startswith(prefix):
                    relative = directory[len(prefix) :]
                    info = tarfile.TarInfo("./" + relative)
                    info.type = tarfile.DIRTYPE
                    info.mode = 0o755
                    archive.addfile(info)
            for path in sorted(self.files):
                if path.startswith(prefix):
                    relative = path[len(prefix) :]
                    data = self.files[path]
                    info = tarfile.TarInfo("./" + relative)
                    info.size = len(data)
                    info.mode = self.modes.get(path, 0o644)
                    archive.addfile(info, io.BytesIO(data))
            for path, link_target in sorted(self.symlinks.items()):
                if path.startswith(prefix):
                    relative = path[len(prefix) :]
                    info = tarfile.TarInfo("./" + relative)
                    info.type = tarfile.SYMTYPE
                    info.linkname = link_target
                    info.mode = 0o777
                    archive.addfile(info)

        with tarfile.open(fileobj=buffer, mode="w:gz") as archive:
            add_paths(archive)
        return buffer.getvalue()

    def remove(self, path: str, cwd: str = "/") -> None:
        """Removes a file, symlink or directory."""
        normalized = self.normalize(path, cwd)
        if normalized in self.dirs:
            prefix = normalized.rstrip("/") + "/"
            self.dirs = {d for d in self.dirs if d != normalized and not d.startswith(prefix)}
            self.files = {p: d for p, d in self.files.items() if not p.startswith(prefix)}
            self.modes = {p: m for p, m in self.modes.items() if not p.startswith(prefix)}
            self.symlinks = {
                p: target for p, target in self.symlinks.items() if not p.startswith(prefix)
            }
            return
        self.files.pop(normalized, None)
        self.modes.pop(normalized, None)
        self.symlinks.pop(normalized, None)


@dataclass
class ExecRecord:
    """One exec request observed by the fake."""

    argv: list[str]
    cwd: str | None
    stdin: bytes
    env: dict[str, str]
    user: str | None
    script: str


class FakeSf:
    """State and handlers for the fake control plane."""

    def __init__(self, api_key: str = "sf_test_key") -> None:
        self.api_key = api_key
        self.fs = VirtualFileSystem()
        self.computers: dict[str, dict[str, Any]] = {}
        self.create_computer_requests: list[dict[str, Any]] = []
        self.deleted_computers: list[str] = []
        self.exec_records: list[ExecRecord] = []
        self.session_create_requests: list[dict[str, Any]] = []
        self.cancelled_sessions: list[str] = []
        self.session_events: list[dict[str, Any]] = []
        self.state_sequences: dict[str, list[str]] = {}
        self.script_responses: dict[str, list[tuple[bytes, int]]] = {}
        self.exec_close_code: int | None = None
        self.exec_error: str | None = None
        self.exec_delay: float = 0.0
        self.initial_computer_state = "running"
        self.default_cwd = "/workspace"
        self._computer_counter = 0
        self._session_counter = 0

    def create_app(self) -> FastAPI:
        """Builds the FastAPI app exposing the fake API."""
        app = FastAPI()

        @app.post("/v1/projects/{project}/computers")
        async def create_computer(project: str, request: Request) -> JSONResponse:
            body = await request.json()
            self.create_computer_requests.append(
                {
                    "project": project,
                    "body": body,
                    "authorization": request.headers.get("authorization"),
                }
            )
            self._computer_counter += 1
            computer_id = f"cmp_test{self._computer_counter}"
            record = {
                "id": computer_id,
                "project_id": project,
                "name": body.get("name"),
                "state": self.initial_computer_state,
                "reason": None,
                "persistent": bool(body.get("persistent", False)),
                "resources": body.get("resources"),
                "image": body.get("image"),
                "image_digest": None,
                "egress": body.get("egress"),
                "ttl_secs": body.get("ttl_secs"),
                "node_id": "node_test",
            }
            self.computers[computer_id] = record
            return JSONResponse(record, status_code=201)

        @app.get("/v1/computers/{computer_id}")
        async def get_computer(computer_id: str, request: Request) -> JSONResponse:
            if request.headers.get("authorization") != f"Bearer {self.api_key}":
                return JSONResponse(
                    {"error": {"code": "unauthorized", "message": "unauthorized"}}, status_code=401
                )
            record = self.computers.get(computer_id)
            if record is None:
                return JSONResponse(
                    {"error": {"code": "not_found", "message": "not found"}}, status_code=404
                )
            sequence = self.state_sequences.get(computer_id)
            if sequence:
                record = {**record, "state": sequence.pop(0)}
            return JSONResponse(record)

        @app.delete("/v1/computers/{computer_id}")
        async def delete_computer(computer_id: str, request: Request) -> Response:
            if computer_id not in self.computers:
                return JSONResponse(
                    {"error": {"code": "not_found", "message": "not found"}}, status_code=404
                )
            self.deleted_computers.append(computer_id)
            self.computers[computer_id]["state"] = "destroyed"
            return Response(status_code=204)

        @app.websocket("/v1/computers/{computer_id}/exec")
        async def exec_socket(websocket: WebSocket, computer_id: str) -> None:
            await websocket.accept()
            if websocket.headers.get("authorization") != f"Bearer {self.api_key}":
                await websocket.close(code=4401)
                return
            if computer_id not in self.computers:
                await websocket.close(code=4404)
                return
            if self.exec_close_code is not None:
                await websocket.close(code=self.exec_close_code)
                return
            try:
                start_text = await websocket.receive_text()
                start = json.loads(start_text)
                if start.get("type") != "start" or not start.get("argv"):
                    await websocket.send_json(
                        {"type": "error", "message": "expected start message"}
                    )
                    return
                argv = list(start["argv"])
                cwd = start.get("cwd")
                chunks: list[bytes] = []
                while True:
                    message = await websocket.receive()
                    if message["type"] == "websocket.disconnect":
                        return
                    data = message.get("bytes")
                    if data is None:
                        continue
                    if data == b"":
                        break
                    chunks.append(data)
                stdin = b"".join(chunks)
                if self.exec_delay:
                    await asyncio.sleep(self.exec_delay)
                if self.exec_error is not None:
                    await websocket.send_json({"type": "error", "message": self.exec_error})
                    return
                output, code = self.run_command(argv, cwd, stdin)
                for offset in range(0, len(output), 65536):
                    await websocket.send_bytes(output[offset : offset + 65536])
                await websocket.send_json({"type": "exit", "code": code})
            except WebSocketDisconnect:
                return

        @app.post("/v1/projects/{project}/sessions")
        async def create_session(project: str, request: Request) -> JSONResponse:
            body = await request.json()
            self.session_create_requests.append({"project": project, "body": body})
            if not body.get("model"):
                return JSONResponse(
                    {"error": {"code": "bad_request", "message": "model must not be empty"}},
                    status_code=400,
                )
            self._session_counter += 1
            session_id = f"ses_test{self._session_counter}"
            return JSONResponse(
                {
                    "id": session_id,
                    "project_id": project,
                    "computer_id": body.get("computer_id"),
                    "agent": body.get("agent", "opencode"),
                    "model": body["model"],
                    "status": "starting",
                    "title": body.get("title", "Untitled session"),
                },
                status_code=201,
            )

        @app.get("/v1/sessions/{session_id}/events")
        async def session_events(
            session_id: str, request: Request, after_seq: int = 0, limit: int = 200
        ) -> JSONResponse:
            events = [event for event in self.session_events if event["seq"] > after_seq][:limit]
            last_seq = max((event["seq"] for event in self.session_events), default=0)
            return JSONResponse({"events": events, "last_seq": last_seq})

        @app.post("/v1/sessions/{session_id}/cancel")
        async def cancel_session(session_id: str) -> Response:
            self.cancelled_sessions.append(session_id)
            return Response(status_code=204)

        return app

    def run_command(self, argv: list[str], cwd: str | None, stdin: bytes) -> tuple[bytes, int]:
        """Runs a command against the virtual filesystem."""
        original_argv = list(argv)
        user: str | None = None
        if argv and argv[0] == "runuser":
            user = argv[2]
            argv = argv[4:]
        elif argv and argv[0] == "setpriv":
            for token in argv[1:]:
                if token.startswith("--reuid="):
                    user = token.split("=", 1)[1]
            if "--" in argv:
                argv = argv[argv.index("--") + 1 :]
        effective_cwd = cwd or self.default_cwd
        if argv and argv[0] == "cat" and len(argv) >= 3 and argv[1] == "--":
            try:
                data = self.fs.read_file(argv[2], effective_cwd)
                self.exec_records.append(
                    ExecRecord(original_argv, cwd, stdin, {}, user, " ".join(argv))
                )
                return data, 0
            except FileNotFoundError:
                self.exec_records.append(
                    ExecRecord(original_argv, cwd, stdin, {}, user, " ".join(argv))
                )
                return f"cat: {argv[2]}: No such file or directory\n".encode(), 1
        script = argv[2] if len(argv) >= 3 and argv[0] == "bash" and argv[1] == "-c" else ""
        env: dict[str, str] = {}
        command_lines: list[str] = []
        for line in script.splitlines():
            if line.startswith("export "):
                tokens = shlex.split(line[len("export ") :])
                for token in tokens:
                    key, _, value = token.partition("=")
                    env[key] = value
                continue
            command_lines.append(line)
        command = "\n".join(command_lines).strip()
        self.exec_records.append(ExecRecord(original_argv, cwd, stdin, env, user, command))
        if not command:
            return b"", 0
        scripted = self.script_responses.get(command)
        if scripted:
            return scripted.pop(0)
        output = bytearray()
        for part in command.split(" && "):
            segment_output, code = self.run_segment(part.strip(), effective_cwd, stdin, env)
            output.extend(segment_output)
            if code != 0:
                return bytes(output), code
        return bytes(output), 0

    def run_segment(
        self, command: str, cwd: str, stdin: bytes, env: dict[str, str]
    ) -> tuple[bytes, int]:
        """Runs one command segment against the virtual filesystem."""
        if not command:
            return b"", 0
        tar_pack = re.match(r"^tar -czf - -C (.+) \. 2>(.+)$", command)
        if tar_pack:
            source = shlex.split(tar_pack.group(1))[0]
            error_path = shlex.split(tar_pack.group(2))[0]
            try:
                data = self.fs.pack_dir(self.fs.normalize(source, cwd))
                return data, 0
            except FileNotFoundError:
                message = f"tar: {source}: Cannot open: No such file or directory\n"
                self.fs.write_file(error_path, message.encode())
                return b"", 2
        tokens = shlex.split(command)
        if not tokens:
            return b"", 0
        name = tokens[0]
        if name == "mkdir" and len(tokens) >= 2 and tokens[1] == "-p":
            for path in tokens[2:]:
                self.fs.mkdir_p(path, cwd)
            return b"", 0
        if name == "chmod":
            return b"", 0
        if name == "pwd":
            return (cwd + "\n").encode(), 0
        if name == "true":
            return b"", 0
        if name == "false":
            return b"", 1
        if name == "exit":
            return b"", int(tokens[1]) if len(tokens) > 1 else 0
        if name == "cat" and len(tokens) >= 3 and tokens[1] == ">":
            self.fs.write_file(tokens[2], stdin, 0o644, cwd)
            return b"", 0
        if name == "cat" and len(tokens) == 1:
            return stdin, 0
        if name == "cat" and len(tokens) >= 2:
            path = tokens[-1]
            try:
                return self.fs.read_file(path, cwd), 0
            except FileNotFoundError:
                return f"cat: {path}: No such file or directory\n".encode(), 1
        if name == "tar" and "-xzf" in tokens and "-C" in tokens:
            target = tokens[tokens.index("-C") + 1]
            self.fs.extract_tar(stdin, self.fs.normalize(target, cwd))
            return b"", 0
        if name == "test" and len(tokens) >= 3:
            flag, path = tokens[1], tokens[2]
            normalized = self.fs.normalize(path, cwd)
            if flag == "-d":
                return b"", 0 if normalized in self.fs.dirs else 1
            if flag == "-f":
                return b"", 0 if normalized in self.fs.files else 1
            return b"", 1
        if name == "echo":
            rest = tokens[1:]
            redirect: str | None = None
            if ">" in rest:
                index = rest.index(">")
                redirect = rest[index + 1]
                rest = rest[:index]
            text = " ".join(rest) + "\n"
            if redirect is not None:
                self.fs.write_file(redirect, text.encode(), 0o644, cwd)
                return b"", 0
            return text.encode(), 0
        if name == "printf":
            rest = tokens[1:]
            redirect = None
            if ">" in rest:
                index = rest.index(">")
                redirect = rest[index + 1]
                rest = rest[:index]
            if not rest:
                return b"", 0
            text = rest[0]
            for argument in rest[1:]:
                text = text.replace("%s", argument, 1)
            data = text.encode().decode("unicode_escape").encode()
            if redirect is not None:
                self.fs.write_file(redirect, data, 0o644, cwd)
                return b"", 0
            return data, 0
        if name == "touch":
            for path in tokens[1:]:
                if not self.fs.exists(path, cwd):
                    self.fs.write_file(path, b"", 0o644, cwd)
            return b"", 0
        if name == "rm":
            paths = [token for token in tokens[1:] if token not in ("-f", "--")]
            for path in paths:
                self.fs.remove(path, cwd)
            return b"", 0
        if name == "env":
            lines = [f"{key}={env[key]}" for key in sorted(env)]
            return ("\n".join(lines) + "\n").encode(), 0
        return f"fake exec: unsupported command {command!r}\n".encode(), 127


@dataclass
class FakeServer:
    """A running fake control plane."""

    fake: FakeSf
    url: str
    _server: uvicorn.Server
    _thread: threading.Thread

    def stop(self) -> None:
        """Stops the uvicorn server."""
        self._server.should_exit = True
        self._thread.join(timeout=5)


@contextmanager
def run_fake_server(fake: FakeSf):
    """Runs the fake API on a loopback port for the duration of the context."""
    app = fake.create_app()
    config = uvicorn.Config(app, host="127.0.0.1", port=0, log_level="error")
    server = uvicorn.Server(config)
    thread = threading.Thread(target=server.run, daemon=True)
    thread.start()
    deadline = time.monotonic() + 10
    while not server.started:
        if time.monotonic() > deadline:
            raise RuntimeError("fake server did not start")
        time.sleep(0.01)
    sockets = server.servers[0].sockets
    port = sockets[0].getsockname()[1]
    running = FakeServer(fake=fake, url=f"http://127.0.0.1:{port}", _server=server, _thread=thread)
    try:
        yield running
    finally:
        running.stop()
