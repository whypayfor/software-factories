#!/usr/bin/env python3
"""Scale baseline for Software Factories: memory per idle session and kill recovery."""

from __future__ import annotations

import argparse
import concurrent.futures
import contextlib
import fcntl
import hashlib
import json
import math
import os
import platform
import re
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SF_BIN = ROOT / "target" / "release" / "sf"
NODE_BIN = ROOT / "target" / "release" / "sf-node"
FAKE_PROVIDER = ROOT / "web" / "e2e" / "fake-provider.mjs"

MODEL = "fake/fake-model"
SLOW_PROMPT = "slow-response for the scale kill test"
PROBE_PROMPT = "reply: ok-after-kill"
PROBE_REPLY = "ok-after-kill"
CRASHED_RUN_ERROR = (
    "computer stopped unexpectedly during this turn; changes made in the turn may be incomplete"
)
IDLE_COUNT = 20
MIDTURN_COUNT = 5
MEMORY_RESOURCES = {"vcpus": 2, "memory_mib": 2048, "disk_gib": 10}
KILL_RESOURCES = {"vcpus": 1, "memory_mib": 512, "disk_gib": 4}
KILL_SESSION_ENV = {"OPENCODE_DISABLE_MODELS_FETCH": "1"}
NODE_VCPUS = 512
NODE_MEMORY_MIB = 262_144
NODE_DISK_GIB = 2048
DEFAULT_TARGETS = [1, 10, 25, 50]
DEFAULT_SCENARIOS = ["control_plane", "node", "firecracker_idle", "firecracker_midturn"]
MAX_START_CONCURRENCY = 2
MIN_AVAILABLE_GIB = 8.0
MAX_LOAD_AVERAGE = 4.0
RAMP_MAX_LOAD_AVERAGE = 6.0
LOAD_SETTLE_WAIT_SECONDS = 60.0
MAX_LIVE_MICROVMS = 50
KILL_MAX_LIVE_MICROVMS = 25
LOCK_PATH = Path("/tmp/sf-scale-213.lock")
POLL_INTERVAL = 0.1
GIB = 1024**3
MIB = 1024**2
SUSPEND_RESOURCES_2GIB = {"vcpus": 2, "memory_mib": 2048, "disk_gib": 10}
SUSPEND_RESOURCES_8GIB = {"vcpus": 2, "memory_mib": 8192, "disk_gib": 10}
SUSPEND_COMPUTER_COUNT = 10
SUSPEND_IDLE_LIMIT_SECS = 1
SUSPEND_POST_WAKE_IDLE_LIMIT_SECS = 1800
SUSPEND_PROMPT = "reply: suspend-probe-271"
SUSPEND_REPLY = "suspend-probe-271"
SUSPEND_IDLE_CPU_SECONDS = 60.0
SUSPEND_MAX_LIVE_MICROVMS = 12
SUSPEND_BUSY_WINDOW_SECS = 0
RECLAIM_RESOURCES = {"vcpus": 2, "memory_mib": 2048, "disk_gib": 10}
RECLAIM_RUNS = 3
RECLAIM_SETTLE_SECS = 300.0
RECLAIM_ANON_MIB = 960
RECLAIM_FILE_COUNT = 8
RECLAIM_FILE_MIB = 128
RECLAIM_ANON_ALLOC_COMMAND = (
    f"dd if=/dev/zero of=/tmp/sf-reclaim-anon.bin bs=1M count={RECLAIM_ANON_MIB} 2>/dev/null"
)
RECLAIM_ANON_FREE_COMMAND = "rm -f /tmp/sf-reclaim-anon.bin"
RECLAIM_FILE_COMMAND = "\n".join(
    [
        "set -e",
        "mkdir -p /workspace",
        "i=0",
        f'while [ "$i" -lt {RECLAIM_FILE_COUNT} ]; do',
        '  dd if=/dev/zero of="/workspace/sf-reclaim-$i.bin" bs=1M '
        f"count={RECLAIM_FILE_MIB} 2>/dev/null",
        "  i=$((i + 1))",
        "done",
        "sync",
        "i=0",
        f'while [ "$i" -lt {RECLAIM_FILE_COUNT} ]; do',
        '  sha256sum "/workspace/sf-reclaim-$i.bin" >/dev/null',
        "  i=$((i + 1))",
        "done",
        "rm -f /workspace/sf-reclaim-*.bin",
    ]
)
RECLAIM_DROP_CACHES_COMMAND = "echo 3 > /proc/sys/vm/drop_caches"
RECLAIM_LONG_CYCLES = 44
RECLAIM_LONG_MAX_INCREASE_FRACTION = 0.03
RECLAIM_LONG_EXEC_TIMEOUT_SECONDS = 1800.0
RECLAIM_LONG_RULE = (
    "default on when, with the long workload, mean Firecracker CPU and mean wall time "
    "with reporting on are each at most 3% above reporting off, or the difference is "
    "smaller than the min-max range of the off runs; otherwise default off"
)
HOST_READY_TIMEOUT_SECONDS = 1800.0


def reclaim_long_command(cycles: int) -> str:
    """Builds the fixed-cycle long reclaim workload shell command."""
    return "\n".join(
        [
            "set -e",
            "mkdir -p /workspace",
            "cycle=0",
            f'while [ "$cycle" -lt {cycles} ]; do',
            "  i=0",
            f'  while [ "$i" -lt {RECLAIM_FILE_COUNT} ]; do',
            '    file="/workspace/sf-reclaim-$i.bin"',
            f'    dd if=/dev/zero of="$file" bs=1M count={RECLAIM_FILE_MIB} 2>/dev/null',
            "    i=$((i + 1))",
            "  done",
            "  sync",
            "  i=0",
            f'  while [ "$i" -lt {RECLAIM_FILE_COUNT} ]; do',
            '    file="/workspace/sf-reclaim-$i.bin"',
            '    sha256sum "$file" >/dev/null',
            '    gzip -c "$file" > "$file.gz"',
            '    gzip -dc "$file.gz" > "$file.out"',
            '    cmp "$file" "$file.out" >/dev/null',
            '    rm -f "$file" "$file.gz" "$file.out"',
            "    i=$((i + 1))",
            "  done",
            "  dd if=/dev/zero of=/tmp/sf-reclaim-anon.bin "
            f"bs=1M count={RECLAIM_ANON_MIB} 2>/dev/null",
            "  rm -f /tmp/sf-reclaim-anon.bin",
            "  cycle=$((cycle + 1))",
            "done",
        ]
    )


def evaluate_long_reclaim_rule(
    without: dict,
    with_reporting: dict,
    max_increase_fraction: float = RECLAIM_LONG_MAX_INCREASE_FRACTION,
) -> dict:
    """Applies the long-workload default rule to two configuration summaries."""
    metrics = {}
    for key in ("firecracker_cpu_seconds", "workload_wall_seconds"):
        base = without[key]
        improved = with_reporting[key]
        difference = improved["mean"] - base["mean"]
        off_range = base["max"] - base["min"]
        increase_fraction = difference / base["mean"] if base["mean"] else 0.0
        within_margin = difference <= base["mean"] * max_increase_fraction
        smaller_than_range = difference < off_range
        metrics[key] = {
            "without_mean": base["mean"],
            "with_mean": improved["mean"],
            "difference_seconds": difference,
            "increase_fraction": increase_fraction,
            "without_min_max_range_seconds": off_range,
            "within_max_increase": within_margin,
            "difference_smaller_than_without_range": smaller_than_range,
            "acceptable": within_margin or smaller_than_range,
        }
    return {
        "max_increase_fraction": max_increase_fraction,
        "metrics": metrics,
        "default_on": metrics["firecracker_cpu_seconds"]["acceptable"]
        and metrics["workload_wall_seconds"]["acceptable"],
    }


def log(message: str) -> None:
    stamp = time.strftime("%H:%M:%S")
    print(f"[{stamp}] {message}", flush=True)


def percentile(values: list[float], fraction: float) -> float:
    if not values:
        return 0.0
    ordered = sorted(values)
    index = max(0, math.ceil(fraction * len(ordered)) - 1)
    return ordered[min(index, len(ordered) - 1)]


def summarize(values: list[float]) -> dict:
    if not values:
        return {"count": 0, "min": 0.0, "p50": 0.0, "p95": 0.0, "max": 0.0, "mean": 0.0}
    return {
        "count": len(values),
        "min": min(values),
        "p50": statistics.median(values),
        "p95": percentile(values, 0.95),
        "max": max(values),
        "mean": statistics.fmean(values),
    }


def run_capture(command: list[str], timeout: float = 30.0) -> tuple[int, str, str]:
    result = subprocess.run(
        command,
        text=True,
        capture_output=True,
        timeout=timeout,
    )
    return result.returncode, result.stdout, result.stderr


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(8 * MIB)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def extract_linux_version(path: Path) -> str | None:
    try:
        data = path.read_bytes()
    except OSError:
        return None
    marker = b"Linux version "
    index = data.find(marker)
    if index < 0:
        return None
    end = index
    while end < len(data) and end - index < 240:
        byte = data[end]
        if byte == 0 or byte == 10 or byte < 32 or byte > 126:
            break
        end += 1
    return data[index:end].decode("ascii", "replace")


def firecracker_version() -> str | None:
    try:
        _, stdout, stderr = run_capture(["firecracker", "--version"])
    except (OSError, subprocess.SubprocessError):
        return None
    for line in (stdout + "\n" + stderr).splitlines():
        text = line.strip()
        if text.startswith("Firecracker v"):
            return text
    return None


def cpu_model() -> str | None:
    try:
        for line in Path("/proc/cpuinfo").read_text(encoding="utf-8").splitlines():
            if line.startswith("model name"):
                return line.split(":", 1)[1].strip()
    except OSError:
        return None
    return None


def os_pretty_name() -> str | None:
    try:
        for line in Path("/etc/os-release").read_text(encoding="utf-8").splitlines():
            if line.startswith("PRETTY_NAME="):
                return line.split("=", 1)[1].strip().strip('"')
    except OSError:
        return None
    return None


def default_guest_dir() -> Path:
    return ROOT / ".sf" / "guest"


def collect_host_info(paths: GuestPaths) -> dict:
    meminfo = read_meminfo()
    nproc = subprocess.run(["nproc"], text=True, capture_output=True, timeout=10)
    git_head = subprocess.run(
        ["git", "-C", str(ROOT), "rev-parse", "HEAD"],
        text=True,
        capture_output=True,
        timeout=10,
    )
    git_status = subprocess.run(
        ["git", "-C", str(ROOT), "status", "--porcelain"],
        text=True,
        capture_output=True,
        timeout=10,
    )
    return {
        "date_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "git_revision": git_head.stdout.strip(),
        "git_status_porcelain": git_status.stdout.strip(),
        "sf_binary_sha256": sha256_file(SF_BIN),
        "sf_node_binary_sha256": sha256_file(NODE_BIN),
        "host": {
            "cpu_model": cpu_model(),
            "cpu_count_python": os.cpu_count(),
            "nproc": int(nproc.stdout.strip()) if nproc.returncode == 0 else None,
            "os": os_pretty_name(),
            "kernel": platform.release(),
            "kernel_full": " ".join(platform.uname()),
            "mem_total_bytes": meminfo["MemTotal"],
            "mem_total_gib": meminfo["MemTotalGiB"],
            "firecracker_version": firecracker_version(),
        },
        "guest": {
            "directory": str(paths.guest_dir),
            "kernel_path": str(paths.kernel),
            "kernel_sha256": sha256_file(paths.kernel),
            "guest_kernel_version": extract_linux_version(paths.kernel),
            "rootfs_sha256": sha256_file(paths.rootfs),
            "rootfs_bytes": paths.rootfs.stat().st_size,
            "agent_image_sha256": sha256_file(paths.agent_image),
            "agent_image_bytes": paths.agent_image.stat().st_size,
            "guest_bin_sha256": sha256_file(paths.guest_bin),
        },
    }


def read_meminfo() -> dict:
    wanted = {
        "MemTotal",
        "MemFree",
        "MemAvailable",
        "Buffers",
        "Cached",
        "SwapCached",
        "Shmem",
        "SReclaimable",
        "SwapTotal",
        "SwapFree",
    }
    result = {}
    with open("/proc/meminfo", encoding="utf-8") as handle:
        for line in handle:
            key, rest = line.split(":", 1)
            if key not in wanted:
                continue
            parts = rest.split()
            value = int(parts[0])
            if len(parts) > 1 and parts[1] == "kB":
                value *= 1024
            result[key] = value
    result["MemAvailableGiB"] = result["MemAvailable"] / GIB
    result["MemTotalGiB"] = result["MemTotal"] / GIB
    result["SwapFreeGiB"] = result["SwapFree"] / GIB
    return result


def read_loadavg() -> dict:
    raw = Path("/proc/loadavg").read_text(encoding="utf-8").split()
    return {
        "1min": float(raw[0]),
        "5min": float(raw[1]),
        "15min": float(raw[2]),
        "running": raw[3] if len(raw) > 3 else None,
    }


def settle_load_before_start(limit: float, max_wait: float) -> tuple[dict, float, bool]:
    started = time.monotonic()
    load = read_loadavg()
    if load["1min"] <= limit:
        return load, 0.0, True
    log(
        f"1-minute load average {load['1min']:.2f} is above {limit:.2f}; "
        f"waiting up to {max_wait:.0f}s for it to settle before starting another session"
    )
    while time.monotonic() - started < max_wait:
        time.sleep(2.0)
        load = read_loadavg()
        if load["1min"] <= limit:
            return load, time.monotonic() - started, True
    return load, time.monotonic() - started, False


def wait_for_low_load(limit: float, timeout: float = 3600.0, label: str = "measurement") -> dict:
    started = time.monotonic()
    last_log = 0.0
    while True:
        load = read_loadavg()
        if load["1min"] < limit:
            log(f"{label}: 1-minute load average {load['1min']:.2f} is below {limit:.2f}")
            return load
        now = time.monotonic()
        if now - last_log >= 15.0:
            log(
                f"{label}: waiting for 1-minute load average below {limit:.2f}; "
                f"currently {load['1min']:.2f}"
            )
            last_log = now
        if now - started > timeout:
            raise TimeoutError(
                f"1-minute load average stayed at or above {limit:.2f} for {timeout:.0f}s"
            )
        time.sleep(2.0)


def wait_for_host_ready(
    max_load: float,
    min_available_gib: float,
    timeout: float,
    label: str,
) -> dict:
    """Waits until load and MemAvailable are both inside the run limits."""
    started = time.monotonic()
    last_log = 0.0
    while True:
        load = read_loadavg()
        meminfo = read_meminfo()
        available = meminfo["MemAvailableGiB"]
        if load["1min"] <= max_load and available >= min_available_gib:
            log(
                f"{label}: host ready with 1-minute load {load['1min']:.2f} "
                f"and MemAvailable {available:.2f} GiB"
            )
            return {"load_average": load, "meminfo": meminfo}
        now = time.monotonic()
        if now - last_log >= 15.0:
            log(
                f"{label}: waiting for 1-minute load <= {max_load:.2f} and "
                f"MemAvailable >= {min_available_gib:.2f} GiB; currently "
                f"{load['1min']:.2f} and {available:.2f} GiB"
            )
            last_log = now
        if now - started > timeout:
            raise TimeoutError(
                f"host stayed outside load <= {max_load:.2f} and "
                f"MemAvailable >= {min_available_gib:.2f} GiB for {timeout:.0f}s"
            )
        time.sleep(2.0)


def read_process_cpu_seconds(pid: int) -> float | None:
    """Reads utime plus stime for a process from /proc."""
    try:
        raw = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except OSError:
        return None
    end = raw.rfind(")")
    if end < 0:
        return None
    fields = raw[end + 2 :].split()
    if len(fields) < 13:
        return None
    ticks = int(fields[11]) + int(fields[12])
    return ticks / os.sysconf("SC_CLK_TCK")


def id_hex(prefix_id: str) -> str:
    """Converts a prefixed typed id to its 32 hex digit uuid form."""
    value = prefix_id.split("_", 1)[1] if "_" in prefix_id else prefix_id
    if not re.fullmatch(r"[0-9a-fA-F]{32}", value):
        raise RuntimeError(f"unexpected id format: {prefix_id}")
    return value


def snapshot_file_sizes(vms_dir: Path, computer_id: str) -> dict:
    """Returns apparent and allocated sizes of the suspended computer's snapshot files."""
    directory = vms_dir / computer_id
    mem_files = sorted(directory.glob("snap-*.mem"))
    vmstate_files = sorted(directory.glob("snap-*.vmstate"))
    if len(mem_files) != 1 or len(vmstate_files) != 1:
        raise RuntimeError(
            f"expected one mem and one vmstate file for {computer_id}, "
            f"found {[path.name for path in mem_files]} and {[path.name for path in vmstate_files]}"
        )
    mem = mem_files[0]
    vmstate = vmstate_files[0]
    mem_stat = mem.stat()
    vmstate_stat = vmstate.stat()
    return {
        "mem_file": mem.name,
        "mem_apparent_bytes": mem_stat.st_size,
        "mem_allocated_bytes": mem_stat.st_blocks * 512,
        "vmstate_file": vmstate.name,
        "vmstate_apparent_bytes": vmstate_stat.st_size,
        "vmstate_allocated_bytes": vmstate_stat.st_blocks * 512,
    }


def read_smaps_rollup(pid: int) -> dict:
    fields = {
        "Rss",
        "Pss",
        "Pss_Anon",
        "Pss_File",
        "Pss_Shmem",
        "Pss_Dirty",
        "Shared_Clean",
        "Shared_Dirty",
        "Private_Clean",
        "Private_Dirty",
        "Anonymous",
        "Referenced",
        "Swap",
        "SwapPss",
    }
    result = {"pid": pid}
    try:
        with open(f"/proc/{pid}/smaps_rollup", encoding="utf-8") as handle:
            for line in handle:
                if ":" not in line:
                    continue
                key, rest = line.split(":", 1)
                if key not in fields:
                    continue
                parts = rest.split()
                if not parts:
                    continue
                value = int(parts[0]) * 1024
                result[key] = value
    except (FileNotFoundError, ProcessLookupError, PermissionError):
        result["gone"] = True
    return result


def process_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def cmdline(pid: int) -> list[str]:
    try:
        raw = Path(f"/proc/{pid}/cmdline").read_bytes()
    except OSError:
        return []
    return [part.decode("utf-8", "replace") for part in raw.split(b"\0") if part]


def find_free_port(start: int) -> int:
    port = start
    while port < start + 500:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            try:
                sock.bind(("127.0.0.1", port))
                return port
            except OSError:
                port += 1
    raise RuntimeError(f"no free port from {start}")


def wait_until(
    condition,
    timeout: float,
    interval: float = 0.1,
    description: str = "condition",
):
    deadline = time.monotonic() + timeout
    last_error = None
    while time.monotonic() < deadline:
        try:
            value = condition()
            if value:
                return value
        except Exception as error:
            last_error = error
        time.sleep(interval)
    if last_error is not None:
        raise TimeoutError(f"timed out waiting for {description}: {last_error}")
    raise TimeoutError(f"timed out waiting for {description}")


def wait_http(url: str, timeout: float = 120.0) -> None:
    def probe():
        with urllib.request.urlopen(url, timeout=2) as response:
            return response.status == 200

    wait_until(probe, timeout, 0.1, f"HTTP {url}")


def count_slow_provider_requests(path: Path) -> int:
    try:
        text = path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        return 0
    count = 0
    for line in text.splitlines():
        if SLOW_PROMPT not in line:
            continue
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue
        body = entry.get("body", {})
        messages = body.get("messages", [])
        serialized = json.dumps(messages)
        if SLOW_PROMPT in serialized and "You name conversations" not in serialized:
            count += 1
    return count


def log_count(path: Path, needle: str) -> int:
    try:
        return path.read_text(encoding="utf-8", errors="replace").count(needle)
    except OSError:
        return 0


def wait_log(path: Path, needle: str, timeout: float, minimum: int = 1) -> None:
    wait_until(
        lambda: log_count(path, needle) >= minimum,
        timeout,
        0.1,
        f"log {path.name} containing {needle!r}",
    )


class GuestPaths:
    def __init__(self, guest_dir: Path) -> None:
        self.guest_dir = guest_dir
        self.kernel = guest_dir / "vmlinux"
        self.rootfs = guest_dir / "rootfs.ext4"
        self.agent_image = guest_dir / "agent.ext4"
        self.guest_bin = guest_dir / "sf-guest"


class Api:
    def __init__(self, base_url: str, api_key: str) -> None:
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key

    def request(self, method: str, path: str, body=None, timeout: float = 600.0):
        data = None
        headers = {"Authorization": f"Bearer {self.api_key}"}
        if body is not None:
            data = json.dumps(body).encode("utf-8")
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(
            f"{self.base_url}{path}", data=data, headers=headers, method=method
        )
        try:
            with urllib.request.urlopen(request, timeout=timeout) as response:
                raw = response.read()
                status = response.status
        except urllib.error.HTTPError as error:
            raw = error.read()
            status = error.code
        except Exception as error:
            return 0, {"error": {"code": "transport", "message": str(error)}}
        if not raw:
            return status, None
        try:
            return status, json.loads(raw.decode("utf-8"))
        except json.JSONDecodeError:
            return status, {"raw": raw.decode("utf-8", "replace")}

    def get_session(self, session_id: str) -> dict:
        status, body = self.request("GET", f"/v1/sessions/{session_id}")
        if status != 200:
            raise RuntimeError(f"get session {session_id} failed: {status} {body}")
        return body

    def session_status(self, session_id: str) -> str:
        status, body = self.request("GET", f"/v1/sessions/{session_id}", timeout=30)
        if status != 200 or not isinstance(body, dict):
            return "unknown"
        return body.get("status", "unknown")

    def all_events(self, session_id: str) -> list[dict]:
        events = []
        after = 0
        while True:
            status, body = self.request(
                "GET", f"/v1/sessions/{session_id}/events?after_seq={after}&limit=1000"
            )
            if status != 200:
                raise RuntimeError(f"get events {session_id} failed: {status} {body}")
            page = body["events"]
            events.extend(page)
            last_seq = body["last_seq"]
            if not page:
                break
            after = max(event["seq"] for event in page)
            if after >= last_seq:
                break
        return events


class Stack:
    def __init__(
        self,
        run_dir: Path,
        db: str,
        start_port: int,
        paths: GuestPaths,
    ) -> None:
        self.run_dir = run_dir
        self.db = db
        self.paths = paths
        self.server_port = find_free_port(start_port)
        self.fake_port = find_free_port(self.server_port + 1)
        self.base_url = f"http://127.0.0.1:{self.server_port}"
        self.log_dir = run_dir / "logs"
        self.data_dir = run_dir / "data"
        self.node_dir = run_dir / "node"
        self.fake_log = self.log_dir / "fake-provider-requests.jsonl"
        self.server_log = self.log_dir / "server.log"
        self.node_log = self.log_dir / "node.log"
        self.secret = os.urandom(32).hex()
        self.database_url = f"postgres:///{db}?host=/tmp/sf-pg"
        self.env = os.environ.copy()
        self.env["SF_DATABASE_URL"] = self.database_url
        self.env["SF_SECRET_KEY"] = self.secret
        self.env["PATH"] = f"{ROOT / 'target' / 'release'}:{self.env.get('PATH', '')}"
        self.api_key = ""
        self.join_token = ""
        self.fake_proc = None
        self.server_proc = None
        self.node_proc = None
        self.server_seq = 0
        self.node_seq = 0
        self.recorded_computers: set[str] = set()
        self.suspend_busy_window_secs: int | None = None
        self.free_page_reporting = False

    def check_prerequisites(self) -> None:
        required = [
            SF_BIN,
            NODE_BIN,
            self.paths.kernel,
            self.paths.rootfs,
            self.paths.agent_image,
            self.paths.guest_bin,
            FAKE_PROVIDER,
        ]
        for path in required:
            if not path.exists():
                raise RuntimeError(f"missing required file: {path}")
        for tool in ["firecracker", "fincore", "psql", "createdb", "dropdb", "node"]:
            if shutil.which(tool, path=self.env["PATH"]) is None:
                raise RuntimeError(f"missing required tool on PATH: {tool}")
        kvm = Path("/dev/kvm")
        if not kvm.exists() or not os.access(kvm, os.R_OK | os.W_OK):
            raise RuntimeError("/dev/kvm is not readable and writable")
        if not Path("/tmp/sf-pg/.s.PGSQL.5432").exists():
            raise RuntimeError("Postgres is not running on /tmp/sf-pg")

    def shell(
        self, command: list[str], timeout: float = 300.0, check: bool = True
    ) -> subprocess.CompletedProcess:
        result = subprocess.run(
            command,
            env=self.env,
            text=True,
            capture_output=True,
            timeout=timeout,
        )
        if check and result.returncode != 0:
            raise RuntimeError(
                f"command failed: {command}\nstdout: {result.stdout}\nstderr: {result.stderr}"
            )
        return result

    def spawn(self, command: list[str], log_path: Path, env_extra=None) -> subprocess.Popen:
        env = self.env.copy()
        if env_extra:
            env.update(env_extra)
        log_path.parent.mkdir(parents=True, exist_ok=True)
        handle = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o644)
        process = subprocess.Popen(
            command,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=handle,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        os.close(handle)
        return process

    def server_command(self) -> list[str]:
        return [
            str(SF_BIN),
            "server",
            "run",
            "--listen",
            f"127.0.0.1:{self.server_port}",
            "--public-url",
            self.base_url,
            "--data-dir",
            str(self.data_dir),
            "--allow-private-providers",
        ]

    def node_command(self) -> list[str]:
        command = [
            str(NODE_BIN),
            "--url",
            f"ws://127.0.0.1:{self.server_port}/v1/node/connect",
            "--join-token",
            self.join_token,
            "--state-dir",
            str(self.node_dir),
            "--vcpus",
            str(NODE_VCPUS),
            "--memory-mib",
            str(NODE_MEMORY_MIB),
            "--disk-gib",
            str(NODE_DISK_GIB),
            "--kernel",
            str(self.paths.kernel),
            "--rootfs",
            str(self.paths.rootfs),
            "--agent-image",
            str(self.paths.agent_image),
            "--guest-bin",
            str(self.paths.guest_bin),
            "--stop-computers-on-exit",
        ]
        if self.suspend_busy_window_secs is not None:
            command.extend(["--suspend-busy-window-secs", str(self.suspend_busy_window_secs)])
        command.extend(
            ["--free-page-reporting", "true" if self.free_page_reporting else "false"]
        )
        return command

    def leftover_processes(self) -> list[str]:
        prefix = str(self.run_dir)
        vms = str(self.node_dir / "vms")
        found: list[str] = []
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            pid = entry.name
            parts = cmdline(int(pid))
            if not parts:
                continue
            name = Path(parts[0]).name
            joined = " ".join(parts)
            if name.startswith("firecracker") and vms in joined:
                found.append(f"firecracker:{pid}")
            elif name in ("sf", "sf-node") and prefix in joined:
                found.append(f"{name}:{pid}")
        return found

    def check_no_leftover_processes(self) -> None:
        found = self.leftover_processes()
        if found:
            raise RuntimeError(
                f"leftover processes for state directory {self.run_dir}: {', '.join(sorted(found))}"
            )
        log(f"leftover process check: 0 firecracker processes for {self.node_dir / 'vms'}")

    def start(self) -> None:
        self.check_prerequisites()
        self.check_no_leftover_processes()
        if self.run_dir.exists():
            shutil.rmtree(self.run_dir)
        self.log_dir.mkdir(parents=True, exist_ok=True)
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.node_dir.mkdir(parents=True, exist_ok=True)
        self.shell(["dropdb", "-h", "/tmp/sf-pg", "--if-exists", "--force", self.db])
        self.shell(["createdb", "-h", "/tmp/sf-pg", self.db])
        bootstrap = self.shell(
            [
                str(SF_BIN),
                "server",
                "bootstrap",
                "--admin-email",
                "admin@example.com",
            ]
        )
        api_key = ""
        join_token = ""
        for line in bootstrap.stdout.splitlines():
            if line.startswith("api key:"):
                api_key = line.split()[2]
            if line.startswith("join token:"):
                join_token = line.split()[2]
        if not api_key or not join_token:
            raise RuntimeError(f"could not parse bootstrap output: {bootstrap.stdout}")
        self.api_key = api_key
        self.join_token = join_token
        fake_log = self.log_dir / "fake-provider.log"
        self.fake_proc = self.spawn(
            ["node", str(FAKE_PROVIDER)],
            fake_log,
            {
                "FAKE_PROVIDER_PORT": str(self.fake_port),
                "FAKE_PROVIDER_LOG": str(self.fake_log),
            },
        )
        wait_http(f"http://127.0.0.1:{self.fake_port}/healthz")
        self.server_seq += 1
        self.server_log = self.log_dir / f"server-{self.server_seq}.log"
        self.server_proc = self.spawn(self.server_command(), self.server_log)
        wait_http(f"{self.base_url}/healthz")
        api = self.api()
        status, body = api.request(
            "POST",
            "/v1/instance/providers",
            {
                "name": "fake",
                "kind": "openai-compatible",
                "base_url": f"http://127.0.0.1:{self.fake_port}/v1",
                "api_key": "fake-key-not-real",
                "all_orgs": False,
                "models": [
                    {
                        "model": "fake-model",
                        "input": 1000,
                        "cached_input": 0,
                        "output": 1000,
                    }
                ],
            },
        )
        if status not in (200, 201):
            raise RuntimeError(f"failed to create fake provider: {status} {body}")
        provider_id = body["id"]
        status, access = api.request("GET", f"/v1/instance/providers/{provider_id}/access")
        if status != 200:
            raise RuntimeError(f"failed to read fake provider access: {status} {access}")
        org_ids = [org["id"] for org in access["available_orgs"] if org.get("slug") == "default"]
        if len(org_ids) != 1:
            raise RuntimeError(f"could not find the default org for the fake provider: {access}")
        status, body = api.request(
            "PUT",
            f"/v1/instance/providers/{provider_id}/access",
            {
                "all_orgs": False,
                "orgs": [{"org_id": org_ids[0], "models": None}],
            },
        )
        if status != 200:
            raise RuntimeError(f"failed to scope fake provider to the default org: {status} {body}")
        self.node_seq += 1
        self.node_log = self.log_dir / f"node-{self.node_seq}.log"
        self.node_proc = self.spawn(self.node_command(), self.node_log)
        wait_log(self.node_log, "node link connected", 180)
        wait_until(
            lambda: api.request("GET", "/v1/setup", timeout=60)[1].get("node_online") is True,
            120,
            0.2,
            "node online",
        )

    def api(self) -> Api:
        return Api(self.base_url, self.api_key)

    def create_persistent_computer(self, resources: dict, timeout: float = 900.0) -> dict:
        api = self.api()
        started = time.monotonic()
        status, body = api.request(
            "POST",
            "/v1/projects/default/computers",
            {"resources": resources, "persistent": True},
            timeout=300,
        )
        if status != 201:
            raise RuntimeError(f"create computer failed: {status} {body}")
        computer_id = body["id"]
        while True:
            poll_status, info = api.request("GET", f"/v1/computers/{computer_id}", timeout=60)
            if poll_status == 0:
                if time.monotonic() - started > timeout:
                    raise TimeoutError(f"computer {computer_id} did not become running: {info}")
                time.sleep(POLL_INTERVAL)
                continue
            if poll_status != 200:
                raise RuntimeError(f"get computer {computer_id} failed: {poll_status} {info}")
            state = info["state"]
            if state == "running":
                return {"id": computer_id, "seconds": time.monotonic() - started}
            if state in ("failed", "destroyed"):
                raise RuntimeError(f"computer {computer_id} ended during start: {info}")
            if time.monotonic() - started > timeout:
                raise TimeoutError(f"computer {computer_id} did not become running")
            time.sleep(POLL_INTERVAL)

    def exec_computer(
        self, computer_id: str, argv: list[str], timeout: float = 600.0
    ) -> tuple[bytes, int | None]:
        from websockets.sync.client import connect

        url = self.base_url.replace("http://", "ws://", 1) + f"/v1/computers/{computer_id}/exec"
        with connect(
            url,
            additional_headers={"Authorization": f"Bearer {self.api_key}"},
            open_timeout=30,
            max_size=None,
            compression=None,
            proxy=None,
        ) as connection:
            connection.send(json.dumps({"type": "start", "argv": argv, "cwd": None, "tty": None}))
            output = bytearray()
            code = None
            deadline = time.monotonic() + timeout
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise TimeoutError(f"guest exec timed out for {computer_id}: {argv}")
                message = connection.recv(timeout=remaining)
                if isinstance(message, (bytes, bytearray)):
                    output.extend(message)
                    continue
                if not isinstance(message, str):
                    raise RuntimeError(
                        f"unexpected guest exec message type for {computer_id}: {type(message)!r}"
                    )
                value = json.loads(message)
                kind = value.get("type")
                if kind == "exit":
                    code = value.get("code")
                    break
                if kind == "error":
                    raise RuntimeError(
                        f"guest exec error for {computer_id}: {value.get('message')}"
                    )
                raise RuntimeError(f"unexpected guest exec message for {computer_id}: {value}")
            return bytes(output), code

    def firecracker_pids(self) -> dict[int, str]:
        prefix = str(self.node_dir / "vms") + "/"
        found: dict[int, str] = {}
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            pid = int(entry.name)
            parts = cmdline(pid)
            if not parts:
                continue
            if not Path(parts[0]).name.startswith("firecracker"):
                continue
            api_sock = None
            for index, part in enumerate(parts):
                if part == "--api-sock" and index + 1 < len(parts):
                    api_sock = parts[index + 1]
                    break
            if api_sock is None or not api_sock.startswith(prefix):
                continue
            computer_id = Path(api_sock).parent.name
            found[pid] = computer_id
        return found

    def session_statuses(self, session_ids: list[str]) -> dict:
        if not session_ids:
            return {}
        safe_ids = []
        mapping = {}
        for session_id in session_ids:
            value = session_id.split("_", 1)[1] if "_" in session_id else session_id
            if not re.fullmatch(r"[0-9a-fA-F]{32}", value):
                raise RuntimeError(f"unexpected session id format: {session_id}")
            safe_ids.append(value)
            mapping[value] = session_id
        quoted = ",".join(f"'{value}'" for value in safe_ids)
        query = (
            "select replace(id::text, '-', ''), status from sessions "
            f"where replace(id::text, '-', '') in ({quoted})"
        )
        result = self.shell(
            [
                "psql",
                "-h",
                "/tmp/sf-pg",
                "-d",
                self.db,
                "-AtF",
                "\t",
                "-c",
                query,
            ]
        )
        statuses = {}
        for line in result.stdout.strip().splitlines():
            if not line.strip():
                continue
            raw_id, status = line.split("\t")
            if raw_id in mapping:
                statuses[mapping[raw_id]] = status
        return statuses

    def psql_json_rows(self, query: str) -> list[dict]:
        result = self.shell(["psql", "-h", "/tmp/sf-pg", "-d", self.db, "-Atc", query])
        rows = []
        for line in result.stdout.splitlines():
            if line.strip():
                rows.append(json.loads(line))
        return rows

    def computer_states(self, computer_ids: list[str]) -> dict[str, dict]:
        if not computer_ids:
            return {}
        mapping = {id_hex(computer_id): computer_id for computer_id in computer_ids}
        quoted = ",".join(f"'{hex_id}'" for hex_id in mapping)
        rows = self.psql_json_rows(
            "select json_build_object("
            "'id', replace(id::text, '-', ''), "
            "'state', state, "
            "'suspended_at', suspended_at, "
            "'last_activity_at', last_activity_at)::text "
            "from computers "
            f"where replace(id::text, '-', '') in ({quoted})"
        )
        states = {}
        for row in rows:
            if row["id"] in mapping:
                mapped = dict(row)
                mapped["id"] = mapping[row["id"]]
                states[mapped["id"]] = mapped
        return states

    def set_idle_suspend_secs(self, computer_id: str, secs: int) -> None:
        hex_id = id_hex(computer_id)
        self.shell(
            [
                "psql",
                "-h",
                "/tmp/sf-pg",
                "-d",
                self.db,
                "-Atc",
                "update computers set spec = jsonb_set("
                "spec, '{retention,idle_suspend_secs}', to_jsonb("
                f"{int(secs)}::bigint)) where replace(id::text, '-', '') = '{hex_id}'",
            ]
        )

    def audit_details(self, action: str) -> list[dict]:
        return self.psql_json_rows(
            "select json_build_object('target', target, 'detail', detail)::text "
            f"from audit_events where action = '{action}' order by id asc"
        )

    def prompt_round_trip(
        self,
        session_id: str,
        text: str,
        expected_reply: str,
        timeout: float = 300.0,
    ) -> dict:
        api = self.api()
        started = time.monotonic()
        status, body = api.request(
            "POST",
            f"/v1/sessions/{session_id}/prompts",
            {"text": text},
            timeout=60,
        )
        if status != 202:
            return {
                "session_id": session_id,
                "http_status": status,
                "error": body,
                "usable": False,
                "seconds": time.monotonic() - started,
                "_started": started,
                "_finished": time.monotonic(),
            }
        run_id = body["run_id"]
        result = None
        while time.monotonic() - started < timeout:
            current_status = api.session_status(session_id)
            if current_status != "running":
                events = api.all_events(session_id)
                run_events = [event for event in events if event.get("run_id") == run_id]
                terminals = [
                    event
                    for event in run_events
                    if event["type"] in ("run.completed", "run.failed")
                ]
                if terminals:
                    assistant_texts = [
                        event["payload"].get("text", "")
                        for event in run_events
                        if event["type"] == "message.completed"
                        and event["payload"].get("role") == "assistant"
                    ]
                    finished = time.monotonic()
                    result = {
                        "session_id": session_id,
                        "http_status": status,
                        "run_id": run_id,
                        "status_after": current_status,
                        "terminal_event": terminals[-1],
                        "run_event_types": [event["type"] for event in run_events],
                        "assistant_texts": assistant_texts,
                        "usable": terminals[-1]["type"] == "run.completed"
                        and assistant_texts.count(expected_reply) == 1,
                        "seconds": finished - started,
                        "_started": started,
                        "_finished": finished,
                    }
                    break
                if current_status in ("failed", "completed", "cancelled"):
                    finished = time.monotonic()
                    result = {
                        "session_id": session_id,
                        "http_status": status,
                        "run_id": run_id,
                        "status_after": current_status,
                        "terminal_event": None,
                        "run_event_types": [event["type"] for event in run_events],
                        "assistant_texts": [],
                        "usable": False,
                        "seconds": finished - started,
                        "_started": started,
                        "_finished": finished,
                    }
                    break
            time.sleep(POLL_INTERVAL)
        if result is None:
            finished = time.monotonic()
            result = {
                "session_id": session_id,
                "http_status": status,
                "run_id": run_id,
                "status_after": api.session_status(session_id),
                "terminal_event": None,
                "run_event_types": [],
                "assistant_texts": [],
                "usable": False,
                "seconds": finished - started,
                "error": "prompt timed out",
                "_started": started,
                "_finished": finished,
            }
        return result

    def postgres_connections(self) -> dict:
        safe_db = "".join(ch for ch in self.db if ch.isalnum() or ch == "_")
        query = (
            "select coalesce(state, 'unknown'), count(*) from pg_stat_activity "
            f"where datname = '{safe_db}' group by 1 order by 1"
        )
        result = self.shell(
            [
                "psql",
                "-h",
                "/tmp/sf-pg",
                "-d",
                "postgres",
                "-AtF",
                "\t",
                "-c",
                query,
            ]
        )
        states = {}
        total = 0
        for line in result.stdout.strip().splitlines():
            if not line.strip():
                continue
            state, count = line.split("\t")
            number = int(count)
            states[state] = number
            total += number
        return {"total": total, "by_state": states}

    def guest_page_cache(self) -> dict:
        vms_dir = self.node_dir / "vms"
        files = []
        if vms_dir.exists():
            for entry in sorted(vms_dir.iterdir()):
                disk = entry / "disk.ext4"
                if entry.is_dir() and entry.name != "images" and disk.exists():
                    files.append(disk)
        if not files:
            return {"files": 0, "resident_bytes": 0, "dirty_bytes": 0, "per_file": []}
        result = self.shell(
            [
                "fincore",
                "--json",
                "--bytes",
                "--output",
                "PAGES,SIZE,FILE,RES,DIRTY",
                *[str(path) for path in files],
            ]
        )
        data = json.loads(result.stdout)
        per_file = []
        resident = 0
        dirty = 0
        for item in data.get("fincore", []):
            res = int(item.get("res", 0))
            dirty_bytes = int(item.get("dirty", 0))
            resident += res
            dirty += dirty_bytes
            per_file.append(
                {
                    "computer_id": Path(item["file"]).parent.name,
                    "size_bytes": int(item.get("size", 0)),
                    "resident_bytes": res,
                    "dirty_bytes": dirty_bytes,
                }
            )
        return {
            "files": len(per_file),
            "resident_bytes": resident,
            "dirty_bytes": dirty,
            "per_file": per_file,
        }

    def measure_memory(self, session_count: int, baseline_node_pss: int | None = None) -> dict:
        meminfo = read_meminfo()
        loadavg = read_loadavg()
        server = read_smaps_rollup(self.server_proc.pid)
        node = read_smaps_rollup(self.node_proc.pid)
        fc_map = self.firecracker_pids()
        firecrackers = []
        for pid, computer_id in sorted(fc_map.items()):
            smaps = read_smaps_rollup(pid)
            smaps["computer_id"] = computer_id
            firecrackers.append(smaps)
        fc_pss = sum(item.get("Pss", 0) for item in firecrackers)
        fc_rss = sum(item.get("Rss", 0) for item in firecrackers)
        fc_swap_pss = sum(item.get("SwapPss", 0) for item in firecrackers)
        page_cache = self.guest_page_cache()
        pg = self.postgres_connections()
        node_pss = node.get("Pss", 0)
        node_rss = node.get("Rss", 0)
        cache = page_cache["resident_bytes"]
        measurement = {
            "timestamp_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "sessions": session_count,
            "load_average": loadavg,
            "meminfo": meminfo,
            "server": server,
            "node": node,
            "firecracker": {
                "count": len(firecrackers),
                "pss_sum": fc_pss,
                "rss_sum": fc_rss,
                "swap_pss_sum": fc_swap_pss,
                "pss_mean": fc_pss / len(firecrackers) if firecrackers else 0,
                "rss_mean": fc_rss / len(firecrackers) if firecrackers else 0,
                "pss_min": min((item.get("Pss", 0) for item in firecrackers), default=0),
                "pss_max": max((item.get("Pss", 0) for item in firecrackers), default=0),
                "pss_p50": statistics.median([item.get("Pss", 0) for item in firecrackers])
                if firecrackers
                else 0,
                "processes": firecrackers,
            },
            "guest_page_cache": page_cache,
            "postgres_connections": pg,
        }
        if session_count > 0:
            host_pss = node_pss + fc_pss + cache
            host_rss = node_rss + fc_rss
            measurement["per_session"] = {
                "node_pss": node_pss / session_count,
                "node_rss": node_rss / session_count,
                "firecracker_pss": fc_pss / session_count,
                "firecracker_rss": fc_rss / session_count,
                "firecracker_swap_pss": fc_swap_pss / session_count,
                "guest_page_cache": cache / session_count,
                "host_pss_including_page_cache": host_pss / session_count,
                "host_rss_plus_page_cache": (host_rss + cache) / session_count,
                "host_pss_plus_swap_including_page_cache": (
                    host_pss + fc_swap_pss + node.get("SwapPss", 0)
                )
                / session_count,
            }
            if baseline_node_pss is not None:
                measurement["per_session"]["incremental_host_pss_including_page_cache"] = (
                    host_pss - baseline_node_pss
                ) / session_count
        return measurement

    def start_session(
        self,
        prefix: str,
        index: int,
        resources: dict,
        env: dict | None = None,
        persistent: bool = False,
    ) -> dict:
        api = self.api()
        started = time.monotonic()
        computer_id = None
        if env is not None:
            computer_body = {"env": env, "resources": resources}
            if persistent:
                computer_body["persistent"] = True
            computer_status, computer = api.request(
                "POST",
                "/v1/projects/default/computers",
                computer_body,
                timeout=300,
            )
            if computer_status != 201:
                raise RuntimeError(f"create computer failed: {computer_status} {computer}")
            computer_id = computer["id"]
            while True:
                poll_status, info = api.request("GET", f"/v1/computers/{computer_id}", timeout=60)
                if poll_status == 0:
                    if time.monotonic() - started > 900:
                        raise TimeoutError(f"computer {computer_id} did not become running: {info}")
                    time.sleep(POLL_INTERVAL)
                    continue
                if poll_status != 200:
                    raise RuntimeError(f"get computer {computer_id} failed: {poll_status} {info}")
                state = info["state"]
                if state == "running":
                    break
                if state in ("failed", "destroyed"):
                    raise RuntimeError(f"computer {computer_id} ended during start: {info}")
                if time.monotonic() - started > 900:
                    raise TimeoutError(f"computer {computer_id} did not become running")
                time.sleep(POLL_INTERVAL)
        body = {
            "model": MODEL,
            "title": f"{prefix}-{index}",
            "resources": resources,
        }
        if computer_id is not None:
            body["computer_id"] = computer_id
        status, response = api.request(
            "POST",
            "/v1/projects/default/sessions",
            body,
            timeout=300,
        )
        if status != 201:
            raise RuntimeError(f"create session failed: {status} {response}")
        session_id = response["id"]
        computer_id = response.get("computer_id") or computer_id
        while True:
            poll_status, session = api.request("GET", f"/v1/sessions/{session_id}", timeout=60)
            if poll_status == 0:
                if time.monotonic() - started > 900:
                    raise TimeoutError(f"session {session_id} did not become idle: {session}")
                time.sleep(POLL_INTERVAL)
                continue
            if poll_status != 200:
                raise RuntimeError(f"get session {session_id} failed: {poll_status} {session}")
            state = session["status"]
            if state == "idle":
                computer = session.get("computer_id") or computer_id
                if computer:
                    self.recorded_computers.add(computer)
                return {
                    "id": session_id,
                    "computer_id": computer,
                    "seconds": time.monotonic() - started,
                    "create_status": status,
                    "label_index": index,
                }
            if state in ("failed", "completed", "cancelled"):
                raise RuntimeError(f"session {session_id} ended during start: {state}")
            if time.monotonic() - started > 900:
                raise TimeoutError(f"session {session_id} did not become idle")
            time.sleep(POLL_INTERVAL)

    def start_sessions_guarded(
        self,
        prefix: str,
        needed: int,
        resources: dict,
        guard,
        env: dict | None = None,
        max_live_microvms: int = MAX_LIVE_MICROVMS,
    ) -> tuple[list[dict], dict | None]:
        added: list[dict] = []
        inflight: dict[concurrent.futures.Future, tuple[float, dict]] = {}
        next_index = 0
        stopped = None
        stop_dispatch = False
        with concurrent.futures.ThreadPoolExecutor(max_workers=MAX_START_CONCURRENCY) as pool:
            while len(added) < needed or inflight:
                while (
                    not stop_dispatch
                    and len(inflight) < MAX_START_CONCURRENCY
                    and len(added) + len(inflight) < needed
                ):
                    live = len(self.recorded_computers) + len(inflight)
                    actual = len(self.firecracker_pids())
                    if max(live, actual) >= max_live_microvms:
                        stopped = {
                            "largest_n_reached": live,
                            "reason": (
                                f"starting another session would exceed the "
                                f"{max_live_microvms} live microVM cap"
                            ),
                        }
                        stop_dispatch = True
                        break
                    allowed, stop_reason, info = guard(len(added) + len(inflight), len(inflight))
                    if not allowed:
                        if stop_reason is not None:
                            stopped = stop_reason
                            stop_dispatch = True
                        break
                    future = pool.submit(self.start_session, prefix, next_index, resources, env)
                    next_index += 1
                    inflight[future] = (time.monotonic(), info)
                    log(
                        f"{prefix}: starting session {next_index} "
                        f"(MemAvailable {info['mem_available_gib_before']:.2f} GiB, "
                        f"{len(inflight)} in flight)"
                    )
                if not inflight:
                    break
                done, _ = concurrent.futures.wait(
                    inflight.keys(), return_when=concurrent.futures.FIRST_COMPLETED
                )
                for future in done:
                    _, info = inflight.pop(future)
                    item = future.result()
                    item["mem_available_gib_before"] = info["mem_available_gib_before"]
                    added.append(item)
                added.sort(key=lambda item: item["label_index"])
        return added, stopped

    def send_prompt(self, session_id: str, text: str, timeout: float = 120.0):
        return self.api().request(
            "POST",
            f"/v1/sessions/{session_id}/prompts",
            {"text": text},
            timeout=timeout,
        )

    def probe_prompt(self, session_id: str, kill_at: float) -> dict:
        api = self.api()
        started = time.monotonic()
        try:
            before = api.get_session(session_id)
        except Exception as error:
            return {
                "session_id": session_id,
                "status_before": None,
                "error": str(error),
                "usable": False,
                "requested_seconds_from_kill": started - kill_at,
                "completed_seconds_from_kill": time.monotonic() - kill_at,
                "seconds": time.monotonic() - started,
            }
        status, body = api.request(
            "POST",
            f"/v1/sessions/{session_id}/prompts",
            {"text": PROBE_PROMPT},
            timeout=180,
        )
        requested_seconds = started - kill_at
        if status != 202:
            return {
                "session_id": session_id,
                "status_before": before["status"],
                "http_status": status,
                "error": body,
                "usable": False,
                "requested_seconds_from_kill": requested_seconds,
                "completed_seconds_from_kill": time.monotonic() - kill_at,
                "seconds": time.monotonic() - started,
            }
        run_id = body["run_id"]
        result = None
        while time.monotonic() - started < 300:
            current_status = api.session_status(session_id)
            if current_status != "running":
                events = api.all_events(session_id)
                run_events = [event for event in events if event.get("run_id") == run_id]
                terminal = [
                    event
                    for event in run_events
                    if event["type"] in ("run.completed", "run.failed")
                ]
                if terminal:
                    assistant_texts = [
                        event["payload"].get("text", "")
                        for event in run_events
                        if event["type"] == "message.completed"
                        and event["payload"].get("role") == "assistant"
                    ]
                    result = {
                        "session_id": session_id,
                        "status_before": before["status"],
                        "http_status": status,
                        "run_id": run_id,
                        "status_after": current_status,
                        "terminal_event": terminal[-1],
                        "run_event_types": [event["type"] for event in run_events],
                        "assistant_texts": assistant_texts,
                        "usable": terminal[-1]["type"] == "run.completed"
                        and assistant_texts.count(PROBE_REPLY) == 1,
                        "usable_seconds": time.monotonic() - started,
                        "seconds": time.monotonic() - started,
                    }
                    break
                if current_status in ("failed", "completed", "cancelled"):
                    result = {
                        "session_id": session_id,
                        "status_before": before["status"],
                        "http_status": status,
                        "run_id": run_id,
                        "status_after": current_status,
                        "terminal_event": None,
                        "run_event_types": [event["type"] for event in run_events],
                        "assistant_texts": [],
                        "usable": False,
                        "seconds": time.monotonic() - started,
                    }
                    break
            time.sleep(POLL_INTERVAL)
        if result is None:
            result = {
                "session_id": session_id,
                "status_before": before["status"],
                "http_status": status,
                "run_id": run_id,
                "status_after": api.session_status(session_id),
                "terminal_event": None,
                "run_event_types": [],
                "assistant_texts": [],
                "usable": False,
                "seconds": time.monotonic() - started,
                "error": "prompt timed out",
            }
        result["requested_seconds_from_kill"] = requested_seconds
        result["completed_seconds_from_kill"] = time.monotonic() - kill_at
        return result

    def transcript_summary(self, session_id: str) -> dict:
        events = self.all_events(session_id)
        seqs = [event["seq"] for event in events]
        expected = list(range(1, len(seqs) + 1))
        max_seq = max(seqs) if seqs else 0
        missing = sorted(set(range(1, max_seq + 1)) - set(seqs))
        counts = {}
        for seq in seqs:
            counts[seq] = counts.get(seq, 0) + 1
        duplicate_seqs = sorted(seq for seq, count in counts.items() if count > 1)
        type_counts: dict[str, int] = {}
        for event in events:
            type_counts[event["type"]] = type_counts.get(event["type"], 0) + 1
        assistant_texts = [
            event["payload"].get("text", "")
            for event in events
            if event["type"] == "message.completed" and event["payload"].get("role") == "assistant"
        ]
        run_events: dict[str, list[str]] = {}
        for event in events:
            run_id = event.get("run_id")
            if run_id is None:
                continue
            run_events.setdefault(run_id, []).append(event["type"])
        run_terminals: dict[str, list[str]] = {}
        incomplete_runs: dict[str, list[str]] = {}
        duplicate_run_terminals: dict[str, list[str]] = {}
        for run_id, types in run_events.items():
            terminals = [item for item in types if item in ("run.completed", "run.failed")]
            if terminals:
                run_terminals[run_id] = terminals
                if len(terminals) > 1:
                    duplicate_run_terminals[run_id] = terminals
            else:
                incomplete_runs[run_id] = types
        ended = [event["payload"] for event in events if event["type"] == "session.ended"]
        run_failed_errors = [
            event["payload"].get("error", "") for event in events if event["type"] == "run.failed"
        ]
        return {
            "event_count": len(events),
            "last_seq": max_seq,
            "contiguous_from_1": seqs == expected,
            "missing_seqs": missing,
            "duplicate_seqs": duplicate_seqs,
            "type_counts": type_counts,
            "assistant_text_count": len(assistant_texts),
            "assistant_text_lengths": [len(text) for text in assistant_texts],
            "assistant_text_prefixes": [text[:40] for text in assistant_texts],
            "probe_reply_count": assistant_texts.count(PROBE_REPLY),
            "slow_response_count": sum(
                1
                for text in assistant_texts
                if text.startswith("Slow response from the fake provider.")
            ),
            "session_resumed_count": type_counts.get("session.resumed", 0),
            "session_started_count": type_counts.get("session.started", 0),
            "run_failed_errors": run_failed_errors,
            "run_terminals": run_terminals,
            "incomplete_runs": incomplete_runs,
            "duplicate_run_terminals": duplicate_run_terminals,
            "session_ended": ended,
        }

    def all_events(self, session_id: str) -> list[dict]:
        return self.api().all_events(session_id)

    def kill_state_firecrackers(self) -> list[int]:
        prefix = str(self.node_dir)
        pids: list[int] = []
        for entry in Path("/proc").iterdir():
            if not entry.name.isdigit():
                continue
            pid = int(entry.name)
            parts = cmdline(pid)
            if not parts:
                continue
            if not Path(parts[0]).name.startswith("firecracker"):
                continue
            if prefix not in " ".join(parts):
                continue
            pids.append(pid)
        killed: list[int] = []
        for pid in sorted(set(pids)):
            if not process_alive(pid):
                continue
            parts = cmdline(pid)
            if not parts or prefix not in " ".join(parts):
                continue
            try:
                os.kill(pid, signal.SIGKILL)
                killed.append(pid)
            except ProcessLookupError:
                pass
        if killed:
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline and any(process_alive(pid) for pid in killed):
                time.sleep(0.05)
        return killed

    def stop(self) -> None:
        for label, process in [
            ("node", self.node_proc),
            ("server", self.server_proc),
            ("fake-provider", self.fake_proc),
        ]:
            if process is None:
                continue
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    with contextlib.suppress(subprocess.TimeoutExpired):
                        process.wait(timeout=10)
            log(f"stopped {label} pid {process.pid} rc {process.returncode}")
        leftovers = self.kill_state_firecrackers()
        if leftovers:
            log(f"killed leftover firecracker pids {leftovers}")
        try:
            self.shell(
                ["dropdb", "-h", "/tmp/sf-pg", "--if-exists", "--force", self.db],
                check=False,
            )
        except Exception as error:
            log(f"dropdb failed: {error}")
        shutil.rmtree(self.run_dir, ignore_errors=True)
        log(f"removed state directory {self.run_dir}")


def write_output(path: str, payload: dict) -> None:
    if not path:
        return
    target = Path(path)
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def total_host_pss(measurement: dict) -> int:
    return (
        measurement["node"].get("Pss", 0)
        + measurement["firecracker"]["pss_sum"]
        + measurement["guest_page_cache"]["resident_bytes"]
    )


def run_memory(args, paths: GuestPaths, output: dict, output_path: str) -> dict:
    stack = Stack(Path(args.run_dir) / "mem", args.db, args.start_port, paths)
    results = {
        "config": {
            "model": MODEL,
            "session_resources": MEMORY_RESOURCES,
            "targets": args.targets,
            "min_available_gib": args.min_available_gib,
            "max_start_concurrency": MAX_START_CONCURRENCY,
            "max_load_average_before_measurement": MAX_LOAD_AVERAGE,
            "max_load_average_before_session_start": RAMP_MAX_LOAD_AVERAGE,
            "load_settle_wait_seconds": LOAD_SETTLE_WAIT_SECONDS,
            "max_live_microvms": MAX_LIVE_MICROVMS,
            "poll_interval_seconds": POLL_INTERVAL,
            "node_capacity": {
                "vcpus": NODE_VCPUS,
                "memory_mib": NODE_MEMORY_MIB,
                "disk_gib": NODE_DISK_GIB,
            },
        },
        "steps": [],
        "measurements": [],
        "session_ids": [],
    }
    output["memory"] = results
    try:
        results["load_average_before_start"] = wait_for_low_load(
            MAX_LOAD_AVERAGE, label="memory benchmark"
        )
        log("starting memory benchmark stack")
        stack.start()
        baseline = stack.measure_memory(0)
        results["baseline"] = baseline
        baseline_node_pss = baseline["node"].get("Pss", 0)
        previous_target = 0
        previous_total = total_host_pss(baseline)
        estimate_gib = None
        current = 0
        stopped = None
        for target in args.targets:
            if target > MAX_LIVE_MICROVMS:
                raise RuntimeError(
                    f"target {target} exceeds the {MAX_LIVE_MICROVMS} live microVM cap"
                )
            if target <= current:
                raise RuntimeError(f"target {target} is not greater than current {current}")
            step_durations: list[float] = []
            step_starts: list[dict] = []
            step_started_current = current
            step_started_wall = time.monotonic()
            needed = target - current

            def guard(
                dispatched: int,
                inflight_count: int,
                target_base: int = step_started_current,
                target_value: int = target,
                estimate_gib: float | None = estimate_gib,
            ):
                meminfo = read_meminfo()
                available_gib = meminfo["MemAvailableGiB"]
                load_before = read_loadavg()
                info = {
                    "mem_available_gib_before": available_gib,
                    "load_average_1min_before": load_before["1min"],
                }
                session_number = target_base + dispatched + 1
                if available_gib < args.min_available_gib:
                    return (
                        False,
                        {
                            "at_target": target_value,
                            "largest_n_reached": target_base + dispatched,
                            "mem_available_gib": available_gib,
                            "swap_free_gib": meminfo["SwapFreeGiB"],
                            "phase": "before session start",
                            "reason": (
                                f"MemAvailable {available_gib:.2f} GiB is below the "
                                f"{args.min_available_gib:.2f} GiB floor before starting "
                                f"session {session_number}"
                            ),
                        },
                        info,
                    )
                if load_before["1min"] > RAMP_MAX_LOAD_AVERAGE:
                    load_after, waited, settled = settle_load_before_start(
                        RAMP_MAX_LOAD_AVERAGE, LOAD_SETTLE_WAIT_SECONDS
                    )
                    info["load_wait_seconds"] = waited
                    info["load_average_1min_after_wait"] = load_after["1min"]
                    meminfo = read_meminfo()
                    available_gib = meminfo["MemAvailableGiB"]
                    info["mem_available_gib_before"] = available_gib
                    if available_gib < args.min_available_gib:
                        return (
                            False,
                            {
                                "at_target": target_value,
                                "largest_n_reached": target_base + dispatched,
                                "mem_available_gib": available_gib,
                                "swap_free_gib": meminfo["SwapFreeGiB"],
                                "load_average_1min": load_after["1min"],
                                "phase": "after load wait",
                                "reason": (
                                    f"MemAvailable {available_gib:.2f} GiB is below the "
                                    f"{args.min_available_gib:.2f} GiB floor before "
                                    f"starting session {session_number}"
                                ),
                            },
                            info,
                        )
                    if not settled:
                        return (
                            False,
                            {
                                "at_target": target_value,
                                "largest_n_reached": target_base + dispatched,
                                "mem_available_gib": available_gib,
                                "swap_free_gib": meminfo["SwapFreeGiB"],
                                "load_average_1min": load_after["1min"],
                                "load_wait_seconds": waited,
                                "phase": "before session start",
                                "reason": (
                                    f"1-minute load average {load_after['1min']:.2f} "
                                    f"stayed above {RAMP_MAX_LOAD_AVERAGE:.2f} for "
                                    f"{waited:.0f}s before starting session "
                                    f"{session_number}"
                                ),
                            },
                            info,
                        )
                if estimate_gib is None:
                    if inflight_count > 0:
                        return False, None, info
                    return True, None, info
                projected = available_gib - estimate_gib * (inflight_count + 1)
                if projected < args.min_available_gib:
                    return (
                        False,
                        {
                            "at_target": target_value,
                            "largest_n_reached": target_base + dispatched,
                            "mem_available_gib": available_gib,
                            "swap_free_gib": meminfo["SwapFreeGiB"],
                            "load_average_1min": info["load_average_1min_before"],
                            "phase": "before session start",
                            "estimated_bytes_per_session": int(estimate_gib * GIB),
                            "inflight": inflight_count,
                            "projected_after_next_session_gib": projected,
                            "reason": (
                                f"MemAvailable {available_gib:.2f} GiB minus the measured "
                                f"{estimate_gib:.2f} GiB per session for "
                                f"{inflight_count + 1} starting or new session(s) would "
                                f"fall below the {args.min_available_gib:.2f} GiB floor "
                                f"before starting session {session_number}"
                            ),
                        },
                        info,
                    )
                return True, None, info

            added, stopped = stack.start_sessions_guarded(
                f"scale-{target}", needed, MEMORY_RESOURCES, guard
            )
            step_wall = time.monotonic() - step_started_wall
            for item in added:
                step_durations.append(item["seconds"])
                results["session_ids"].append(item["id"])
                step_starts.append(
                    {
                        "n_after": step_started_current + item["label_index"] + 1,
                        "session_id": item["id"],
                        "seconds": item["seconds"],
                        "mem_available_gib_before": item.get("mem_available_gib_before"),
                    }
                )
            current = step_started_current + len(added)
            if added:
                after_available = read_meminfo()["MemAvailableGiB"]
                log(
                    f"N={target}: started {len(added)} sessions in {step_wall:.2f}s "
                    f"(per-session p50={summarize(step_durations)['p50']:.2f}s "
                    f"p95={summarize(step_durations)['p95']:.2f}s), "
                    f"MemAvailable now {after_available:.2f} GiB"
                )
                write_output(output_path, output)
            if stopped is not None:
                if current > previous_target:
                    time.sleep(1.5)
                    results["load_average_before_measurement"] = wait_for_low_load(
                        MAX_LOAD_AVERAGE, label=f"memory measurement N={current}"
                    )
                    measurement = stack.measure_memory(current, baseline_node_pss)
                    results["measurements"].append(measurement)
                    results["steps"].append(
                        {
                            "target": target,
                            "reached": current,
                            "added": current - previous_target,
                            "partial": True,
                            "start_seconds": summarize(step_durations),
                            "durations_seconds": step_durations,
                            "starts": step_starts,
                            "wall_seconds": step_wall,
                        }
                    )
                    log(
                        f"stopped during N={target}; measured largest N={current}, "
                        f"MemAvailable {measurement['meminfo']['MemAvailableGiB']:.2f} GiB"
                    )
                    write_output(output_path, output)
                break
            time.sleep(1.5)
            results["load_average_before_measurement"] = wait_for_low_load(
                MAX_LOAD_AVERAGE, label=f"memory measurement N={target}"
            )
            measurement = stack.measure_memory(target, baseline_node_pss)
            results["measurements"].append(measurement)
            total = total_host_pss(measurement)
            added_count = current - previous_target
            if added_count > 0 and total > previous_total:
                estimate_gib = (total - previous_total) / added_count / GIB
            previous_total = total
            previous_target = current
            step = {
                "target": target,
                "reached": current,
                "added": added_count,
                "partial": False,
                "start_seconds": summarize(step_durations),
                "durations_seconds": step_durations,
                "starts": step_starts,
                "wall_seconds": step_wall,
            }
            results["steps"].append(step)
            log(
                f"N={target}: server pss={measurement['server'].get('Pss', 0) / MIB:.1f} MiB, "
                f"node pss={measurement['node'].get('Pss', 0) / MIB:.1f} MiB, "
                f"fc count={measurement['firecracker']['count']} "
                f"fc pss={measurement['firecracker']['pss_sum'] / MIB:.1f} MiB "
                f"({measurement['firecracker']['pss_mean'] / MIB:.1f} MiB each), "
                f"cache={measurement['guest_page_cache']['resident_bytes'] / MIB:.1f} MiB, "
                f"pg connections={measurement['postgres_connections']['total']}, "
                f"MemAvailable={measurement['meminfo']['MemAvailableGiB']:.2f} GiB, "
                f"start p50={step['start_seconds']['p50']:.2f}s "
                f"p95={step['start_seconds']['p95']:.2f}s "
                f"max={step['start_seconds']['max']:.2f}s"
            )
            write_output(output_path, output)
        results["largest_n_reached"] = current
        results["stopped"] = stopped
        if stopped is None:
            results["largest_n_reached"] = current
        write_output(output_path, output)
    finally:
        stack.stop()
    return results


def wait_kill_sessions_started(
    stack: Stack, prefix: str, total: int, min_available_gib: float
) -> list[dict]:
    footprint_gib = KILL_RESOURCES["memory_mib"] / 1024.0

    def guard(dispatched: int, inflight_count: int):
        meminfo = read_meminfo()
        available_gib = meminfo["MemAvailableGiB"]
        load_before = read_loadavg()
        info = {
            "mem_available_gib_before": available_gib,
            "load_average_1min_before": load_before["1min"],
        }
        session_number = dispatched + 1
        if available_gib < min_available_gib:
            return (
                False,
                {
                    "largest_n_reached": dispatched,
                    "mem_available_gib": available_gib,
                    "phase": "before session start",
                    "reason": (
                        f"MemAvailable {available_gib:.2f} GiB is below the "
                        f"{min_available_gib:.2f} GiB floor before starting "
                        f"session {session_number}"
                    ),
                },
                info,
            )
        if load_before["1min"] > RAMP_MAX_LOAD_AVERAGE:
            load_after, waited, settled = settle_load_before_start(
                RAMP_MAX_LOAD_AVERAGE, LOAD_SETTLE_WAIT_SECONDS
            )
            info["load_wait_seconds"] = waited
            info["load_average_1min_after_wait"] = load_after["1min"]
            meminfo = read_meminfo()
            available_gib = meminfo["MemAvailableGiB"]
            info["mem_available_gib_before"] = available_gib
            if available_gib < min_available_gib:
                return (
                    False,
                    {
                        "largest_n_reached": dispatched,
                        "mem_available_gib": available_gib,
                        "load_average_1min": load_after["1min"],
                        "phase": "after load wait",
                        "reason": (
                            f"MemAvailable {available_gib:.2f} GiB is below the "
                            f"{min_available_gib:.2f} GiB floor before starting "
                            f"session {session_number}"
                        ),
                    },
                    info,
                )
            if not settled:
                return (
                    False,
                    {
                        "largest_n_reached": dispatched,
                        "mem_available_gib": available_gib,
                        "load_average_1min": load_after["1min"],
                        "load_wait_seconds": waited,
                        "phase": "before session start",
                        "reason": (
                            f"1-minute load average {load_after['1min']:.2f} stayed "
                            f"above {RAMP_MAX_LOAD_AVERAGE:.2f} for {waited:.0f}s "
                            f"before starting session {session_number}"
                        ),
                    },
                    info,
                )
        projected = available_gib - footprint_gib * (inflight_count + 1)
        if projected < min_available_gib and inflight_count > 0:
            return False, None, info
        return True, None, info

    sessions, stopped = stack.start_sessions_guarded(
        prefix,
        total,
        KILL_RESOURCES,
        guard,
        KILL_SESSION_ENV,
        max_live_microvms=KILL_MAX_LIVE_MICROVMS,
    )
    if stopped is not None or len(sessions) < total:
        raise RuntimeError(
            f"could not start {total} kill sessions: reached {len(sessions)}; stopped: {stopped}"
        )
    return sessions


def wait_sessions_settled_stable(
    stack: Stack, session_ids: list[str], timeout: float = 600.0
) -> float:
    started = time.monotonic()
    while time.monotonic() - started < timeout:
        statuses = stack.session_statuses(session_ids)
        states = [statuses.get(session_id, "unknown") for session_id in session_ids]
        if all(state in ("idle", "failed", "completed", "cancelled") for state in states):
            time.sleep(0.5)
            again = stack.session_statuses(session_ids)
            states_again = [again.get(session_id, "unknown") for session_id in session_ids]
            if all(state in ("idle", "failed", "completed", "cancelled") for state in states_again):
                return time.monotonic() - started
        time.sleep(0.5)
    raise TimeoutError("sessions did not settle")


def snapshot_transcripts(stack: Stack, session_ids: list[str], label: str) -> dict:
    api = stack.api()

    def one(session_id: str):
        session = api.get_session(session_id)
        return session_id, {
            "status": session["status"],
            "computer_id": session.get("computer_id"),
            "transcript": stack.transcript_summary(session_id),
        }

    with concurrent.futures.ThreadPoolExecutor(max_workers=5) as pool:
        pairs = list(pool.map(one, session_ids))
    snapshot = {session_id: value for session_id, value in pairs}
    log(f"captured {label} snapshot for {len(session_ids)} sessions")
    return snapshot


def midturn_run_outcomes(stack: Stack, midturn_ids: list[str], prompt_responses: dict) -> dict:
    outcomes = {}
    for session_id in midturn_ids:
        response = prompt_responses.get(session_id, {})
        body = response.get("body") if isinstance(response, dict) else None
        run_id = body.get("run_id") if isinstance(body, dict) else None
        events = stack.all_events(session_id)
        run_events = [
            event for event in events if run_id is not None and event.get("run_id") == run_id
        ]
        terminals = [
            event for event in run_events if event["type"] in ("run.completed", "run.failed")
        ]
        assistant_texts = [
            event["payload"].get("text", "")
            for event in run_events
            if event["type"] == "message.completed" and event["payload"].get("role") == "assistant"
        ]
        outcomes[session_id] = {
            "run_id": run_id,
            "run_event_types": [event["type"] for event in run_events],
            "terminal_event": terminals[-1] if terminals else None,
            "terminal_types": [event["type"] for event in terminals],
            "run_failed_errors": [
                event["payload"].get("error", "")
                for event in run_events
                if event["type"] == "run.failed"
            ],
            "assistant_texts": assistant_texts,
            "slow_response_count": sum(
                1
                for text in assistant_texts
                if text.startswith("Slow response from the fake provider.")
            ),
        }
    return outcomes


def run_kill_scenario(
    args, paths: GuestPaths, output: dict, output_path: str, scenario: str
) -> dict:
    short = {
        "control_plane": "k-cp",
        "node": "k-node",
        "firecracker_idle": "k-fc-idle",
        "firecracker_midturn": "k-fc-mid",
    }[scenario]
    log(f"starting kill scenario {scenario}")
    stack = Stack(Path(args.run_dir) / short, args.db, args.start_port, paths)
    result = {
        "scenario": scenario,
        "config": {
            "model": MODEL,
            "idle_sessions": IDLE_COUNT,
            "midturn_sessions": MIDTURN_COUNT,
            "session_resources": KILL_RESOURCES,
            "session_env": KILL_SESSION_ENV,
            "max_start_concurrency": MAX_START_CONCURRENCY,
            "min_available_gib": args.min_available_gib,
            "max_load_average_before_measurement": MAX_LOAD_AVERAGE,
            "max_load_average_before_session_start": RAMP_MAX_LOAD_AVERAGE,
            "load_settle_wait_seconds": LOAD_SETTLE_WAIT_SECONDS,
            "max_live_microvms": KILL_MAX_LIVE_MICROVMS,
            "node_capacity": {
                "vcpus": NODE_VCPUS,
                "memory_mib": NODE_MEMORY_MIB,
                "disk_gib": NODE_DISK_GIB,
            },
            "midturn_prompt": SLOW_PROMPT,
            "probe_prompt": PROBE_PROMPT,
        },
    }
    try:
        result["load_average_before_start"] = wait_for_low_load(
            MAX_LOAD_AVERAGE, label=f"kill scenario {scenario}"
        )
        stack.start()
        api = stack.api()
        total_to_start = IDLE_COUNT + MIDTURN_COUNT
        started_sessions = wait_kill_sessions_started(
            stack, f"kill-{short}", total_to_start, args.min_available_gib
        )
        all_ids = [item["id"] for item in started_sessions]
        idle_ids = all_ids[:IDLE_COUNT]
        midturn_ids = all_ids[IDLE_COUNT:]
        result["sessions"] = {"idle": idle_ids, "midturn": midturn_ids}
        result["start_seconds"] = summarize([item["seconds"] for item in started_sessions])
        result["mem_available_after_start_gib"] = read_meminfo()["MemAvailableGiB"]
        result["pre_kill"] = snapshot_transcripts(stack, all_ids, "pre-kill")
        result["load_average_before_kill"] = wait_for_low_load(
            MAX_LOAD_AVERAGE, label=f"kill scenario {scenario} pre-kill"
        )
        prompt_statuses = {}
        with concurrent.futures.ThreadPoolExecutor(max_workers=MIDTURN_COUNT) as pool:
            futures = {
                session_id: pool.submit(stack.send_prompt, session_id, f"{SLOW_PROMPT} {index}")
                for index, session_id in enumerate(midturn_ids)
            }
            for session_id, future in futures.items():
                status, body = future.result()
                prompt_statuses[session_id] = {"status": status, "body": body}
        result["mid_turn_prompt_responses"] = prompt_statuses
        wait_until(
            lambda: all(api.session_status(session_id) == "running" for session_id in midturn_ids),
            60,
            0.1,
            "mid-turn sessions running",
        )
        wait_until(
            lambda: count_slow_provider_requests(stack.fake_log) >= MIDTURN_COUNT,
            60,
            0.1,
            "fake provider saw slow prompts",
        )
        result["mid_turn_statuses_at_kill"] = stack.session_statuses(midturn_ids)
        result["firecracker_pids_before_kill"] = {
            str(pid): computer_id for pid, computer_id in sorted(stack.firecracker_pids().items())
        }
        kill_at = time.monotonic()
        result["kill_time_utc"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
        if scenario == "control_plane":
            server_pid = stack.server_proc.pid
            os.kill(server_pid, signal.SIGKILL)
            stack.server_proc.wait(timeout=30)
            log(f"killed control plane pid {server_pid} with SIGKILL")
            result["killed_pid"] = server_pid
            initial_connect_count = log_count(stack.node_log, "node link connected")
            stack.server_seq += 1
            stack.server_log = stack.log_dir / f"server-{stack.server_seq}.log"
            stack.server_proc = stack.spawn(stack.server_command(), stack.server_log)
            wait_http(f"{stack.base_url}/healthz")
            result["server_ready_seconds_from_kill"] = time.monotonic() - kill_at
            log(
                f"control plane ready again at "
                f"{result['server_ready_seconds_from_kill']:.2f}s after kill"
            )
            wait_until(
                lambda: log_count(stack.node_log, "node link connected") > initial_connect_count,
                180,
                0.1,
                "node reconnect",
            )
            result["node_reconnected_seconds_from_kill"] = time.monotonic() - kill_at
            log(
                f"node reconnected at "
                f"{result['node_reconnected_seconds_from_kill']:.2f}s after kill"
            )
        elif scenario == "node":
            node_pid = stack.node_proc.pid
            old_firecrackers = stack.firecracker_pids()
            os.kill(node_pid, signal.SIGKILL)
            stack.node_proc.wait(timeout=30)
            log(f"killed node agent pid {node_pid} with SIGKILL")
            result["killed_pid"] = node_pid
            result["firecrackers_before_node_restart"] = len(old_firecrackers)
            time.sleep(0.3)
            result["firecrackers_after_node_kill_before_restart"] = len(stack.firecracker_pids())
            stack.node_seq += 1
            stack.node_log = stack.log_dir / f"node-{stack.node_seq}.log"
            stack.node_proc = stack.spawn(stack.node_command(), stack.node_log)
            wait_log(stack.node_log, "node link connected", 180)
            result["node_reconnected_seconds_from_kill"] = time.monotonic() - kill_at
            result["cleanup_log_lines"] = log_count(
                stack.node_log, "cleaned up computer left behind by a previous run"
            )
            result["adopted_log_lines"] = log_count(stack.node_log, "adopted running firecracker")
            result["firecrackers_after_node_restart"] = len(stack.firecracker_pids())
            log(
                f"node restarted and reconnected at "
                f"{result['node_reconnected_seconds_from_kill']:.2f}s after kill; "
                f"cleanup lines {result['cleanup_log_lines']}; "
                f"adopted lines {result['adopted_log_lines']}; "
                f"firecrackers alive {result['firecrackers_after_node_restart']}"
            )
        elif scenario in ("firecracker_idle", "firecracker_midturn"):
            kill_kind = "idle" if scenario == "firecracker_idle" else "mid-turn"
            target_session = idle_ids[0] if kill_kind == "idle" else midturn_ids[0]
            target_computer = api.get_session(target_session).get("computer_id")
            fc_map = stack.firecracker_pids()
            target_pid = None
            for pid, computer_id in fc_map.items():
                if computer_id == target_computer:
                    target_pid = pid
                    break
            if target_pid is None:
                raise RuntimeError(f"no firecracker process for {target_computer}")
            os.kill(target_pid, signal.SIGKILL)
            log(
                f"killed firecracker pid {target_pid} for {kill_kind} session "
                f"{target_session} computer {target_computer} with SIGKILL"
            )
            result["kill_kind"] = kill_kind
            result["killed_pid"] = target_pid
            result["killed_session"] = target_session
            result["killed_computer"] = target_computer
            result["firecrackers_after_kill"] = len(stack.firecracker_pids())

            def target_resumed():
                if api.session_status(target_session) != "idle":
                    return False
                events = stack.all_events(target_session)
                types = [event["type"] for event in events]
                return types.count("session.resumed") >= 1 and types.count("session.started") >= 2

            wait_until(target_resumed, 180, 0.1, "killed session resumed")
            result["target_session_resumed_seconds_from_kill"] = time.monotonic() - kill_at
            result["target_session_status_after_kill"] = api.session_status(target_session)
            log(
                f"killed session {target_session} resumed and became "
                f"{result['target_session_status_after_kill']} at "
                f"{result['target_session_resumed_seconds_from_kill']:.2f}s after kill"
            )
        else:
            raise ValueError(f"unknown scenario {scenario}")
        api = stack.api()
        pending = set(all_ids)
        probes: dict[str, dict] = {}
        all_sessions_settled_seconds = None
        probe_loop_deadline = time.monotonic() + 600.0
        while pending and time.monotonic() < probe_loop_deadline:
            statuses = stack.session_statuses(all_ids)
            if all_sessions_settled_seconds is None and all(
                statuses.get(session_id, "unknown") in ("idle", "failed", "completed", "cancelled")
                for session_id in all_ids
            ):
                all_sessions_settled_seconds = time.monotonic() - kill_at
            eligible = [
                session_id
                for session_id in all_ids
                if session_id in pending
                and statuses.get(session_id, "unknown")
                in ("idle", "failed", "completed", "cancelled")
            ]
            if eligible:
                with concurrent.futures.ThreadPoolExecutor(max_workers=5) as pool:
                    batch = list(
                        pool.map(
                            lambda session_id: stack.probe_prompt(session_id, kill_at),
                            eligible,
                        )
                    )
                for item in batch:
                    probes[item["session_id"]] = item
                    pending.remove(item["session_id"])
            if pending:
                time.sleep(0.2)
        if pending:
            for session_id in sorted(pending):
                probes[session_id] = {
                    "session_id": session_id,
                    "usable": False,
                    "error": "probe timed out waiting for session to settle",
                    "completed_seconds_from_kill": time.monotonic() - kill_at,
                }
        result["all_sessions_settled_seconds_from_kill"] = all_sessions_settled_seconds
        result["probes"] = [probes[session_id] for session_id in all_ids]
        usable_probes = [probe for probe in result["probes"] if probe.get("usable")]
        result["probe_summary"] = {
            "total": len(all_ids),
            "usable": len(usable_probes),
            "unusable": len(all_ids) - len(usable_probes),
            "idle_usable": sum(
                1
                for probe in result["probes"]
                if probe["session_id"] in idle_ids and probe.get("usable")
            ),
            "midturn_usable": sum(
                1
                for probe in result["probes"]
                if probe["session_id"] in midturn_ids and probe.get("usable")
            ),
            "usable_completed_seconds_from_kill": summarize(
                [
                    probe["completed_seconds_from_kill"]
                    for probe in usable_probes
                    if "completed_seconds_from_kill" in probe
                ]
            ),
            "idle_usable_completed_seconds_from_kill": summarize(
                [
                    probe["completed_seconds_from_kill"]
                    for probe in usable_probes
                    if probe["session_id"] in idle_ids and "completed_seconds_from_kill" in probe
                ]
            ),
            "midturn_usable_completed_seconds_from_kill": summarize(
                [
                    probe["completed_seconds_from_kill"]
                    for probe in usable_probes
                    if probe["session_id"] in midturn_ids and "completed_seconds_from_kill" in probe
                ]
            ),
        }
        result["post_probe"] = snapshot_transcripts(stack, all_ids, "post-probe")
        result["midturn_outcomes"] = midturn_run_outcomes(
            stack, midturn_ids, result["mid_turn_prompt_responses"]
        )
        post_transcripts = {
            session_id: value["transcript"] for session_id, value in result["post_probe"].items()
        }
        result["post_probe_continuity"] = {
            "all_contiguous": all(item["contiguous_from_1"] for item in post_transcripts.values()),
            "any_missing": {
                session_id: item["missing_seqs"]
                for session_id, item in post_transcripts.items()
                if item["missing_seqs"]
            },
            "any_duplicates": {
                session_id: item["duplicate_seqs"]
                for session_id, item in post_transcripts.items()
                if item["duplicate_seqs"]
            },
            "incomplete_runs": {
                session_id: item["incomplete_runs"]
                for session_id, item in post_transcripts.items()
                if item["incomplete_runs"]
            },
            "duplicate_run_terminals": {
                session_id: item["duplicate_run_terminals"]
                for session_id, item in post_transcripts.items()
                if item["duplicate_run_terminals"]
            },
            "resumed": {
                session_id: item["session_resumed_count"]
                for session_id, item in post_transcripts.items()
                if item["session_resumed_count"]
            },
            "duplicate_resumed": {
                session_id: item["session_resumed_count"]
                for session_id, item in post_transcripts.items()
                if item["session_resumed_count"] > 1
            },
            "failed_runs": {
                session_id: item["run_failed_errors"]
                for session_id, item in post_transcripts.items()
                if item["run_failed_errors"]
            },
        }
        killed_session_id = result.get("killed_session")
        kill_kind = result.get("kill_kind")
        survival = {}
        for session_id in all_ids:
            probe = probes[session_id]
            transcript = post_transcripts[session_id]
            killed_here = session_id == killed_session_id
            expected_slow = (
                1
                if session_id in midturn_ids and not (killed_here and kill_kind == "mid-turn")
                else 0
            )
            expected_resumed = 1 if killed_here else 0
            expected_run_failed = 1 if killed_here and kill_kind == "mid-turn" else 0
            survived = bool(
                probe.get("usable")
                and transcript["contiguous_from_1"]
                and not transcript["missing_seqs"]
                and not transcript["duplicate_seqs"]
                and transcript["probe_reply_count"] == 1
                and transcript["slow_response_count"] == expected_slow
                and transcript["session_resumed_count"] == expected_resumed
                and not transcript["incomplete_runs"]
                and not transcript["duplicate_run_terminals"]
                and len(transcript["run_failed_errors"]) == expected_run_failed
                and (
                    expected_run_failed == 0
                    or transcript["run_failed_errors"] == [CRASHED_RUN_ERROR]
                )
            )
            survival[session_id] = survived
        if killed_session_id is not None:
            killed_probe = probes[killed_session_id]
            killed_transcript = post_transcripts[killed_session_id]
            killed_run = result["midturn_outcomes"].get(killed_session_id)
            result["killed_session_result"] = {
                "session_id": killed_session_id,
                "computer_id": result["killed_computer"],
                "kill_kind": kill_kind,
                "usable": bool(killed_probe.get("usable")),
                "requested_seconds_from_kill": killed_probe.get("requested_seconds_from_kill"),
                "usable_completed_seconds_from_kill": killed_probe.get(
                    "completed_seconds_from_kill"
                ),
                "resumed_seconds_from_kill": result["target_session_resumed_seconds_from_kill"],
                "probe_http_status": killed_probe.get("http_status"),
                "probe_terminal_event": killed_probe.get("terminal_event"),
                "contiguous_from_1": killed_transcript["contiguous_from_1"],
                "missing_seqs": killed_transcript["missing_seqs"],
                "duplicate_seqs": killed_transcript["duplicate_seqs"],
                "session_resumed_count": killed_transcript["session_resumed_count"],
                "session_started_count": killed_transcript["session_started_count"],
                "run_failed_errors": killed_transcript["run_failed_errors"],
                "run_terminals": killed_transcript["run_terminals"],
                "incomplete_runs": killed_transcript["incomplete_runs"],
                "duplicate_run_terminals": killed_transcript["duplicate_run_terminals"],
                "slow_response_count": killed_transcript["slow_response_count"],
                "probe_reply_count": killed_transcript["probe_reply_count"],
                "midturn_run": killed_run,
            }
        result["survival"] = {
            "per_session": survival,
            "count": sum(1 for value in survival.values() if value),
            "idle_count": sum(1 for session_id in idle_ids if survival[session_id]),
            "midturn_count": sum(1 for session_id in midturn_ids if survival[session_id]),
        }
        result["fake_provider_requests"] = (
            log_count(stack.fake_log, '"path"') if stack.fake_log.exists() else 0
        )
        result["mem_available_after_probes_gib"] = read_meminfo()["MemAvailableGiB"]
        usable_times = result["probe_summary"]["usable_completed_seconds_from_kill"]
        log(
            f"{scenario}: usable probes {result['probe_summary']['usable']}/{len(all_ids)}; "
            f"survived {result['survival']['count']}/{len(all_ids)}; "
            f"usable p50={usable_times['p50']:.2f}s "
            f"max={usable_times['max']:.2f}s; "
            f"MemAvailable {result['mem_available_after_probes_gib']:.2f} GiB"
        )
        write_output(output_path, output)
    finally:
        stack.stop()
    return result


def run_kill(args, paths: GuestPaths, output: dict, output_path: str) -> dict:
    results = {"scenarios": []}
    output["kill"] = results
    for scenario in args.scenarios:
        results["scenarios"].append(run_kill_scenario(args, paths, output, output_path, scenario))
        write_output(output_path, output)
    return results


def wait_provider_quiet(stack: Stack, quiet_seconds: float = 2.0, timeout: float = 30.0) -> None:
    deadline = time.monotonic() + timeout
    last = log_count(stack.fake_log, '"path"')
    stable_since = time.monotonic()
    while time.monotonic() < deadline:
        time.sleep(0.5)
        current = log_count(stack.fake_log, '"path"')
        if current != last:
            last = current
            stable_since = time.monotonic()
        elif time.monotonic() - stable_since >= quiet_seconds:
            return


def prompt_group(
    stack: Stack,
    session_ids: list[str],
    prompt: str,
    expected_reply: str,
) -> dict:
    count = len(session_ids)
    barrier = threading.Barrier(count + 1)

    def worker(session_id: str):
        barrier.wait()
        return session_id, stack.prompt_round_trip(session_id, prompt, expected_reply)

    with concurrent.futures.ThreadPoolExecutor(max_workers=count) as pool:
        futures = [pool.submit(worker, session_id) for session_id in session_ids]
        fire_at = time.monotonic()
        barrier.wait()
        pairs = [future.result() for future in futures]
    cleaned = []
    usable_finished = []
    for _, result in pairs:
        started = result.pop("_started")
        finished = result.pop("_finished")
        result["started_after_fire_seconds"] = started - fire_at
        if result["usable"]:
            usable_finished.append(finished)
        cleaned.append(result)
    all_usable_seconds = (
        max(usable_finished) - fire_at
        if len(usable_finished) == count and usable_finished
        else None
    )
    usable_seconds = [result["seconds"] for result in cleaned if result["usable"]]
    return {
        "usable": len(usable_finished),
        "unusable": count - len(usable_finished),
        "seconds": summarize(usable_seconds),
        "all_usable_seconds": all_usable_seconds,
        "results": cleaned,
    }


def measure_idle_cpu(
    stack: Stack,
    computer_ids: list[str],
    session_ids: list[str],
    window_seconds: float,
) -> dict:
    firecrackers = stack.firecracker_pids()
    pids_by_computer: dict[str, list[int]] = {}
    for pid, computer_id in firecrackers.items():
        pids_by_computer.setdefault(computer_id, []).append(pid)
    before = {}
    for computer_id in computer_ids:
        pids = pids_by_computer.get(computer_id, [])
        if len(pids) != 1:
            raise RuntimeError(f"expected one firecracker process for {computer_id}, found {pids}")
        pid = pids[0]
        cpu_seconds = read_process_cpu_seconds(pid)
        if cpu_seconds is None:
            raise RuntimeError(f"could not read CPU time for firecracker pid {pid}")
        before[computer_id] = (pid, cpu_seconds)
    started = time.monotonic()
    while True:
        elapsed = time.monotonic() - started
        if elapsed >= window_seconds:
            break
        time.sleep(min(1.0, window_seconds - elapsed))
    finished = time.monotonic()
    window = finished - started
    per_computer = []
    for computer_id, session_id in zip(computer_ids, session_ids, strict=True):
        pid, before_seconds = before[computer_id]
        after_seconds = read_process_cpu_seconds(pid)
        if after_seconds is None:
            raise RuntimeError(f"firecracker pid {pid} exited during idle CPU measurement")
        delta = max(0.0, after_seconds - before_seconds)
        per_computer.append(
            {
                "computer_id": computer_id,
                "session_id": session_id,
                "pid": pid,
                "cpu_seconds": delta,
                "cpu_millis": delta * 1000.0,
                "cpu_millis_per_60s": delta * 1000.0 * 60.0 / window,
            }
        )
    per_60s = [item["cpu_millis_per_60s"] for item in per_computer]
    return {
        "window_seconds": window,
        "per_computer": per_computer,
        "cpu_millis_per_60s": summarize(per_60s),
        "cpu_millis": summarize([item["cpu_millis"] for item in per_computer]),
    }


def destroy_computers(stack: Stack, computer_ids: list[str]) -> dict:
    api = stack.api()
    statuses = {}
    for computer_id in computer_ids:
        status, body = api.request("DELETE", f"/v1/computers/{computer_id}", timeout=60)
        statuses[computer_id] = {"status": status, "body": body}
        log(f"destroyed computer {computer_id}: HTTP {status}")
    if computer_ids:
        wait_until(
            lambda: (
                len(stack.computer_states(computer_ids)) == len(computer_ids)
                and all(
                    row["state"] == "destroyed"
                    for row in stack.computer_states(computer_ids).values()
                )
            ),
            60,
            0.2,
            "computers destroyed",
        )
        wait_until(
            lambda: len(stack.firecracker_pids()) == 0,
            60,
            0.2,
            "no firecracker processes after destroying computers",
        )
    return statuses


def run_suspend_group(
    args,
    stack: Stack,
    label: str,
    count: int,
    resources: dict,
    measure_cpu: bool,
    require_memory_floor: bool,
    output: dict,
    output_path: str,
) -> dict:
    log(f"starting suspend group {label}: {count} computers with {resources}")
    computer_ids: list[str] = []
    session_ids: list[str] = []
    started_sessions: list[dict] = []
    result: dict = {
        "label": label,
        "skipped": False,
        "count": count,
        "resources": resources,
        "computers": computer_ids,
        "sessions": session_ids,
    }
    for index in range(count):
        required_available = args.min_available_gib
        if require_memory_floor:
            required_available = max(args.min_available_gib, args.min_available_gib + 1.0)
        try:
            wait_for_host_ready(
                RAMP_MAX_LOAD_AVERAGE,
                required_available,
                HOST_READY_TIMEOUT_SECONDS,
                f"suspend {label} start {index + 1}/{count}",
            )
        except TimeoutError as error:
            if require_memory_floor:
                result["skipped"] = True
                result["skip_reason"] = str(error)
                return result
            raise
        item = stack.start_session(
            f"suspend-{label}",
            index,
            resources,
            KILL_SESSION_ENV,
            persistent=True,
        )
        started_sessions.append(item)
        computer_ids.append(item["computer_id"])
        session_ids.append(item["id"])
        live = len(stack.firecracker_pids())
        if live > SUSPEND_MAX_LIVE_MICROVMS:
            raise RuntimeError(
                f"live microVM count {live} exceeded the {SUSPEND_MAX_LIVE_MICROVMS} cap"
            )
        available_after = read_meminfo()["MemAvailableGiB"]
        log(
            f"suspend {label}: started computer {index + 1}/{count} "
            f"{item['computer_id']} session {item['id']} in {item['seconds']:.2f}s; "
            f"MemAvailable {available_after:.2f} GiB, live microVMs {live}"
        )
        if require_memory_floor and available_after < args.min_available_gib:
            destroy_computers(stack, computer_ids)
            result["skipped"] = True
            result["skip_reason"] = (
                f"MemAvailable fell to {available_after:.2f} GiB with a "
                f"{resources['memory_mib']} MiB computer running"
            )
            result["mem_available_after_start_gib"] = available_after
            return result
        write_output(output_path, output)

    result["start_seconds"] = summarize([item["seconds"] for item in started_sessions])
    result["mem_available_after_start_gib"] = read_meminfo()["MemAvailableGiB"]
    running_mem_samples = [result["mem_available_after_start_gib"]]

    if measure_cpu:
        wait_provider_quiet(stack)
        time.sleep(1.0)
        ready = wait_for_host_ready(
            RAMP_MAX_LOAD_AVERAGE,
            args.min_available_gib,
            HOST_READY_TIMEOUT_SECONDS,
            f"suspend {label} idle CPU measurement",
        )
        result["load_average_before_idle_cpu"] = ready["load_average"]
        result["mem_available_before_idle_cpu_gib"] = ready["meminfo"]["MemAvailableGiB"]
        running_mem_samples.append(ready["meminfo"]["MemAvailableGiB"])
        log(f"suspend {label}: measuring idle CPU for {SUSPEND_IDLE_CPU_SECONDS:.0f}s")
        result["idle_cpu"] = measure_idle_cpu(
            stack, computer_ids, session_ids, SUSPEND_IDLE_CPU_SECONDS
        )
        result["idle_cpu_summary"] = result["idle_cpu"]["cpu_millis_per_60s"]
        log(
            f"suspend {label}: idle CPU per 60s "
            f"min={result['idle_cpu_summary']['min']:.1f}ms "
            f"p50={result['idle_cpu_summary']['p50']:.1f}ms "
            f"p95={result['idle_cpu_summary']['p95']:.1f}ms "
            f"max={result['idle_cpu_summary']['max']:.1f}ms"
        )
        write_output(output_path, output)

    log(f"suspend {label}: sending baseline prompts to {count} running sessions")
    result["baseline_prompt"] = prompt_group(stack, session_ids, SUSPEND_PROMPT, SUSPEND_REPLY)
    log(
        f"suspend {label}: baseline usable {result['baseline_prompt']['usable']}/{count}, "
        f"p50={result['baseline_prompt']['seconds']['p50']:.2f}s "
        f"max={result['baseline_prompt']['seconds']['max']:.2f}s"
    )
    write_output(output_path, output)

    time.sleep(1.0)
    before_mem = read_meminfo()
    before_load = read_loadavg()
    before_measurement = stack.measure_memory(count)
    running_mem_samples.append(before_mem["MemAvailableGiB"])
    for computer_id in computer_ids:
        stack.set_idle_suspend_secs(computer_id, SUSPEND_IDLE_LIMIT_SECS)
    limit_changed = time.monotonic()

    def all_suspended() -> bool:
        rows = stack.computer_states(computer_ids)
        return len(rows) == count and all(row["state"] == "suspended" for row in rows.values())

    log(
        f"suspend {label}: idle limit set to {SUSPEND_IDLE_LIMIT_SECS}s for "
        f"{count} computers; waiting for the control plane to suspend them"
    )
    wait_until(all_suspended, 180, 0.2, f"{label} computers suspended")
    suspend_wait_seconds = time.monotonic() - limit_changed
    target_set = set(computer_ids)

    def suspended_audits() -> list[dict]:
        return [
            audit
            for audit in stack.audit_details("computer.suspended")
            if audit["target"] in target_set
        ]

    wait_until(
        lambda: len(suspended_audits()) == count,
        60,
        0.2,
        f"{label} computer.suspended audits",
    )
    after_mem = read_meminfo()
    after_load = read_loadavg()
    after_measurement = stack.measure_memory(0)
    freed_bytes = after_mem["MemAvailable"] - before_mem["MemAvailable"]
    before_firecracker = {
        "count": before_measurement["firecracker"]["count"],
        "pss_sum": before_measurement["firecracker"]["pss_sum"],
        "rss_sum": before_measurement["firecracker"]["rss_sum"],
    }
    after_firecracker = {
        "count": after_measurement["firecracker"]["count"],
        "pss_sum": after_measurement["firecracker"]["pss_sum"],
        "rss_sum": after_measurement["firecracker"]["rss_sum"],
    }
    audit_by_target = {audit["target"]: audit["detail"] for audit in suspended_audits()}
    per_computer = []
    for computer_id, session_id in zip(computer_ids, session_ids, strict=True):
        files = snapshot_file_sizes(stack.node_dir / "vms", computer_id)
        detail = audit_by_target[computer_id]
        entry = {
            "computer_id": computer_id,
            "session_id": session_id,
            "suspend_audit_idle_secs": detail.get("idle_secs"),
            "suspend_duration_ms": detail.get("duration_ms"),
            **files,
        }
        per_computer.append(entry)
    result["suspend"] = {
        "limit_changed_at_utc": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
        "seconds_from_limit_change_to_all_suspended": suspend_wait_seconds,
        "load_average_before": before_load,
        "load_average_after": after_load,
        "meminfo_before": before_mem,
        "meminfo_after": after_mem,
        "mem_available_freed_bytes": freed_bytes,
        "mem_available_freed_bytes_per_computer": freed_bytes / count,
        "firecracker_before": before_firecracker,
        "firecracker_after": after_firecracker,
        "firecracker_pss_freed_bytes_per_computer": before_firecracker["pss_sum"] / count,
        "per_computer": per_computer,
        "duration_ms": summarize(
            [
                float(entry["suspend_duration_ms"])
                for entry in per_computer
                if entry["suspend_duration_ms"] is not None
            ]
        ),
        "mem_apparent_bytes": summarize(
            [float(entry["mem_apparent_bytes"]) for entry in per_computer]
        ),
        "mem_allocated_bytes": summarize(
            [float(entry["mem_allocated_bytes"]) for entry in per_computer]
        ),
        "vmstate_apparent_bytes": summarize(
            [float(entry["vmstate_apparent_bytes"]) for entry in per_computer]
        ),
        "vmstate_allocated_bytes": summarize(
            [float(entry["vmstate_allocated_bytes"]) for entry in per_computer]
        ),
    }
    log(
        f"suspend {label}: {count} computers suspended; duration p50="
        f"{result['suspend']['duration_ms']['p50']:.1f}ms "
        f"max={result['suspend']['duration_ms']['max']:.1f}ms; "
        f"mem apparent p50={result['suspend']['mem_apparent_bytes']['p50'] / MIB:.1f} MiB, "
        f"allocated p50={result['suspend']['mem_allocated_bytes']['p50'] / MIB:.1f} MiB; "
        f"MemAvailable freed per computer "
        f"{result['suspend']['mem_available_freed_bytes_per_computer'] / MIB:.1f} MiB"
    )
    write_output(output_path, output)

    for computer_id in computer_ids:
        stack.set_idle_suspend_secs(computer_id, SUSPEND_POST_WAKE_IDLE_LIMIT_SECS)
    before_wake_ready = wait_for_host_ready(
        RAMP_MAX_LOAD_AVERAGE,
        args.min_available_gib,
        HOST_READY_TIMEOUT_SECONDS,
        f"suspend {label} before wake",
    )
    result["load_average_before_wake"] = before_wake_ready["load_average"]
    result["mem_available_before_wake_gib"] = before_wake_ready["meminfo"]["MemAvailableGiB"]
    log(f"suspend {label}: waking {count} computers at once by prompts")
    result["wake_prompt"] = prompt_group(stack, session_ids, SUSPEND_PROMPT, SUSPEND_REPLY)
    wait_until(
        lambda: (
            len(
                [
                    audit
                    for audit in stack.audit_details("computer.resumed")
                    if audit["target"] in target_set
                ]
            )
            == count
        ),
        60,
        0.2,
        f"{label} computer.resumed audits",
    )
    resumed_audits = [
        audit for audit in stack.audit_details("computer.resumed") if audit["target"] in target_set
    ]
    resumed_entries = [
        {
            "computer_id": audit["target"],
            "duration_ms": audit["detail"].get("duration_ms"),
            "trigger": audit["detail"].get("trigger"),
        }
        for audit in resumed_audits
    ]
    resume_durations = [
        float(entry["duration_ms"]) for entry in resumed_entries if entry["duration_ms"] is not None
    ]
    after_wake_mem = read_meminfo()
    running_mem_samples.append(after_wake_mem["MemAvailableGiB"])
    states_after_wake = stack.computer_states(computer_ids)
    result["wake_prompt"]["mem_available_after_wake_gib"] = after_wake_mem["MemAvailableGiB"]
    result["wake_prompt"]["resumed_audits"] = resumed_entries
    result["wake_prompt"]["resumed_audit_count"] = len(resumed_entries)
    result["wake_prompt"]["resume_duration_ms"] = summarize(resume_durations)
    result["wake_prompt"]["computer_states_after_wake"] = {
        computer_id: states_after_wake[computer_id]["state"]
        for computer_id in computer_ids
        if computer_id in states_after_wake
    }
    result["mem_available_min_while_running_gib"] = min(running_mem_samples)
    log(
        f"suspend {label}: wake usable {result['wake_prompt']['usable']}/{count}, "
        f"time to usable p50={result['wake_prompt']['seconds']['p50']:.2f}s "
        f"max={result['wake_prompt']['seconds']['max']:.2f}s; "
        f"resume audit duration p50="
        f"{result['wake_prompt']['resume_duration_ms']['p50']:.1f}ms "
        f"max={result['wake_prompt']['resume_duration_ms']['max']:.1f}ms"
    )
    write_output(output_path, output)
    return result


def run_suspend(args, paths: GuestPaths, output: dict, output_path: str) -> dict:
    results = {
        "config": {
            "model": MODEL,
            "computers_2gib": SUSPEND_COMPUTER_COUNT,
            "computers_8gib": 1,
            "resources_2gib": SUSPEND_RESOURCES_2GIB,
            "resources_8gib": SUSPEND_RESOURCES_8GIB,
            "session_env": KILL_SESSION_ENV,
            "idle_suspend_secs": SUSPEND_IDLE_LIMIT_SECS,
            "post_wake_idle_suspend_secs": SUSPEND_POST_WAKE_IDLE_LIMIT_SECS,
            "suspend_busy_window_secs": SUSPEND_BUSY_WINDOW_SECS,
            "idle_cpu_window_seconds": SUSPEND_IDLE_CPU_SECONDS,
            "prompt": SUSPEND_PROMPT,
            "expected_reply": SUSPEND_REPLY,
            "poll_interval_seconds": POLL_INTERVAL,
            "max_live_microvms": SUSPEND_MAX_LIVE_MICROVMS,
            "max_start_concurrency": 1,
            "max_load_average": RAMP_MAX_LOAD_AVERAGE,
            "min_available_gib": args.min_available_gib,
            "host_ready_timeout_seconds": HOST_READY_TIMEOUT_SECONDS,
            "node_capacity": {
                "vcpus": NODE_VCPUS,
                "memory_mib": NODE_MEMORY_MIB,
                "disk_gib": NODE_DISK_GIB,
            },
        },
        "phases": {},
    }
    output["suspend"] = results
    stack = Stack(Path(args.run_dir) / "suspend", args.db, args.start_port, paths)
    stack.suspend_busy_window_secs = SUSPEND_BUSY_WINDOW_SECS
    try:
        ready = wait_for_host_ready(
            RAMP_MAX_LOAD_AVERAGE,
            args.min_available_gib,
            HOST_READY_TIMEOUT_SECONDS,
            "suspend benchmark",
        )
        results["load_average_before_start"] = ready["load_average"]
        results["mem_available_before_start_gib"] = ready["meminfo"]["MemAvailableGiB"]
        log("starting suspend benchmark stack")
        stack.start()
        two_gib = run_suspend_group(
            args,
            stack,
            "2gib",
            SUSPEND_COMPUTER_COUNT,
            SUSPEND_RESOURCES_2GIB,
            True,
            False,
            output,
            output_path,
        )
        results["phases"]["2gib"] = two_gib
        results["phases"]["2gib_destroy"] = destroy_computers(stack, list(two_gib["computers"]))
        write_output(output_path, output)
        results["phases"]["8gib"] = run_suspend_group(
            args,
            stack,
            "8gib",
            1,
            SUSPEND_RESOURCES_8GIB,
            False,
            True,
            output,
            output_path,
        )
        results["phases"]["8gib_destroy"] = destroy_computers(
            stack, list(results["phases"]["8gib"]["computers"])
        )
        write_output(output_path, output)
    finally:
        stack.stop()
    return results


def read_pss_bytes(pid: int, label: str) -> int:
    smaps = read_smaps_rollup(pid)
    value = smaps.get("Pss")
    if smaps.get("gone") or value is None:
        raise RuntimeError(f"could not read PSS for firecracker pid {pid} during {label}: {smaps}")
    return int(value)


def run_reclaim_computer(
    args,
    stack: Stack,
    label: str,
    run_index: int,
    drop_caches: bool,
) -> dict:
    workload_mode = getattr(args, "reclaim_workload", "short")
    drop_label = "drop_caches" if drop_caches else "no_drop_caches"
    if workload_mode == "long":
        context = f"reclaim {label} run {run_index} long"
    else:
        context = f"reclaim {label} run {run_index} {drop_label}"
    log(f"{context}: waiting for host ready before starting computer")
    ready = wait_for_host_ready(
        RAMP_MAX_LOAD_AVERAGE,
        args.min_available_gib,
        HOST_READY_TIMEOUT_SECONDS,
        context,
    )
    started_computer = stack.create_persistent_computer(RECLAIM_RESOURCES)
    computer_id = started_computer["id"]
    try:
        available_after = read_meminfo()["MemAvailableGiB"]
        live = stack.firecracker_pids()
        pids = [pid for pid, held in live.items() if held == computer_id]
        log(
            f"{context}: started computer {computer_id} in "
            f"{started_computer['seconds']:.2f}s; MemAvailable {available_after:.2f} GiB, "
            f"live microVMs {len(live)}"
        )
        if len(live) != 1 or len(pids) != 1:
            raise RuntimeError(
                f"{context}: expected one firecracker process for {computer_id}, found {live}"
            )
        if available_after < args.min_available_gib:
            raise RuntimeError(
                f"{context}: MemAvailable fell to {available_after:.2f} GiB with a "
                f"{RECLAIM_RESOURCES['memory_mib']} MiB computer running"
            )
        pid = pids[0]
        time.sleep(1.0)
        pss_idle = read_pss_bytes(pid, "idle after boot")
        cpu_before = read_process_cpu_seconds(pid)
        if cpu_before is None:
            raise RuntimeError(f"{context}: could not read CPU time for firecracker pid {pid}")
        workload_started = time.monotonic()
        if workload_mode == "long":
            long_output, long_code = stack.exec_computer(
                computer_id,
                ["sh", "-c", reclaim_long_command(RECLAIM_LONG_CYCLES)],
                timeout=RECLAIM_LONG_EXEC_TIMEOUT_SECONDS,
            )
            workload_finished = time.monotonic()
            if long_code != 0:
                raise RuntimeError(
                    f"{context}: long workload exited with {long_code}: "
                    f"{long_output.decode('utf-8', 'replace')}"
                )
            cpu_after = read_process_cpu_seconds(pid)
            if cpu_after is None:
                raise RuntimeError(f"{context}: firecracker pid {pid} exited during workload")
            workload_wall = workload_finished - workload_started
            cpu_seconds = max(0.0, cpu_after - cpu_before)
            pss_after_workload = read_pss_bytes(pid, "after workload")
            log(
                f"{context}: workload wall {workload_wall:.2f}s, firecracker CPU "
                f"{cpu_seconds:.3f}s; PSS idle {pss_idle / MIB:.1f} MiB, "
                f"after workload {pss_after_workload / MIB:.1f} MiB"
            )
            settle_started = time.monotonic()
            time.sleep(args.settle_secs)
            settle_elapsed = time.monotonic() - settle_started
            pss_settled = read_pss_bytes(pid, "after settle")
            log(f"{context}: settled after {settle_elapsed:.2f}s; PSS {pss_settled / MIB:.1f} MiB")
            return {
                "configuration": label,
                "run": run_index,
                "workload_mode": "long",
                "computer_id": computer_id,
                "resources": RECLAIM_RESOURCES,
                "load_average_before_start": ready["load_average"],
                "mem_available_before_start_gib": ready["meminfo"]["MemAvailableGiB"],
                "start_seconds": started_computer["seconds"],
                "mem_available_after_start_gib": available_after,
                "firecracker_pid": pid,
                "pss": {
                    "idle_after_boot_bytes": pss_idle,
                    "after_workload_bytes": pss_after_workload,
                    "settled_bytes": pss_settled,
                },
                "workload": {
                    "mode": "long",
                    "cycles": RECLAIM_LONG_CYCLES,
                    "wall_seconds": workload_wall,
                    "firecracker_cpu_seconds": cpu_seconds,
                    "exit_code": long_code,
                    "anonymous_tmpfs_mib": RECLAIM_ANON_MIB,
                    "file_count": RECLAIM_FILE_COUNT,
                    "file_mib": RECLAIM_FILE_MIB,
                },
                "settle_seconds": settle_elapsed,
            }
        phase1_started = time.monotonic()
        alloc_output, alloc_code = stack.exec_computer(
            computer_id,
            ["sh", "-c", RECLAIM_ANON_ALLOC_COMMAND],
            timeout=600,
        )
        phase1_alloc_seconds = time.monotonic() - phase1_started
        if alloc_code != 0:
            raise RuntimeError(
                f"{context}: anonymous tmpfs allocation exited with {alloc_code}: "
                f"{alloc_output.decode('utf-8', 'replace')}"
            )
        pss_holding = read_pss_bytes(pid, "while workload holds memory")
        phase1_free_started = time.monotonic()
        free_output, free_code = stack.exec_computer(
            computer_id,
            ["sh", "-c", RECLAIM_ANON_FREE_COMMAND],
            timeout=120,
        )
        phase1_free_seconds = time.monotonic() - phase1_free_started
        if free_code != 0:
            raise RuntimeError(
                f"{context}: anonymous tmpfs free exited with {free_code}: "
                f"{free_output.decode('utf-8', 'replace')}"
            )
        phase2_started = time.monotonic()
        file_output, file_code = stack.exec_computer(
            computer_id,
            ["sh", "-c", RECLAIM_FILE_COMMAND],
            timeout=900,
        )
        phase2_seconds = time.monotonic() - phase2_started
        if file_code != 0:
            raise RuntimeError(
                f"{context}: file-heavy phase exited with {file_code}: "
                f"{file_output.decode('utf-8', 'replace')}"
            )
        workload_finished = time.monotonic()
        cpu_after = read_process_cpu_seconds(pid)
        if cpu_after is None:
            raise RuntimeError(f"{context}: firecracker pid {pid} exited during workload")
        workload_wall = workload_finished - workload_started
        cpu_seconds = max(0.0, cpu_after - cpu_before)
        pss_after_workload = read_pss_bytes(pid, "after workload")
        log(
            f"{context}: workload wall {workload_wall:.2f}s, firecracker CPU "
            f"{cpu_seconds:.3f}s; PSS idle {pss_idle / MIB:.1f} MiB, holding "
            f"{pss_holding / MIB:.1f} MiB, after workload {pss_after_workload / MIB:.1f} MiB"
        )
        settle_started = time.monotonic()
        time.sleep(args.settle_secs)
        settle_elapsed = time.monotonic() - settle_started
        pss_settled = read_pss_bytes(pid, "after settle")
        log(f"{context}: settled after {settle_elapsed:.2f}s; PSS {pss_settled / MIB:.1f} MiB")
        drop_caches_code = None
        if drop_caches:
            drop_output, drop_caches_code = stack.exec_computer(
                computer_id,
                ["sh", "-c", RECLAIM_DROP_CACHES_COMMAND],
                timeout=120,
            )
            if drop_caches_code != 0:
                raise RuntimeError(
                    f"{context}: drop_caches exited with {drop_caches_code}: "
                    f"{drop_output.decode('utf-8', 'replace')}"
                )
        stack.set_idle_suspend_secs(computer_id, 1)
        suspend_limit_started = time.monotonic()

        def is_suspended() -> bool:
            rows = stack.computer_states([computer_id])
            return rows.get(computer_id, {}).get("state") == "suspended"

        wait_until(is_suspended, 120, 0.2, f"{context} computer suspended")
        seconds_to_suspend = time.monotonic() - suspend_limit_started

        def suspended_audits() -> list[dict]:
            return [
                audit
                for audit in stack.audit_details("computer.suspended")
                if audit["target"] == computer_id
            ]

        wait_until(
            lambda: len(suspended_audits()) >= 1,
            60,
            0.2,
            f"{context} computer.suspended audit",
        )
        audit = suspended_audits()[-1]
        files = snapshot_file_sizes(stack.node_dir / "vms", computer_id)
        log(
            f"{context}: suspended; snapshot mem apparent "
            f"{files['mem_apparent_bytes'] / MIB:.1f} MiB, allocated "
            f"{files['mem_allocated_bytes'] / MIB:.1f} MiB"
        )
        return {
            "configuration": label,
            "run": run_index,
            "drop_caches_before_suspend": drop_caches,
            "computer_id": computer_id,
            "resources": RECLAIM_RESOURCES,
            "load_average_before_start": ready["load_average"],
            "mem_available_before_start_gib": ready["meminfo"]["MemAvailableGiB"],
            "start_seconds": started_computer["seconds"],
            "mem_available_after_start_gib": available_after,
            "firecracker_pid": pid,
            "pss": {
                "idle_after_boot_bytes": pss_idle,
                "while_workload_holds_memory_bytes": pss_holding,
                "after_workload_bytes": pss_after_workload,
                "settled_bytes": pss_settled,
            },
            "workload": {
                "wall_seconds": workload_wall,
                "firecracker_cpu_seconds": cpu_seconds,
                "phase1_allocate_seconds": phase1_alloc_seconds,
                "phase1_free_seconds": phase1_free_seconds,
                "phase2_file_seconds": phase2_seconds,
                "phase1_allocate_exit_code": alloc_code,
                "phase1_free_exit_code": free_code,
                "phase2_file_exit_code": file_code,
                "anonymous_tmpfs_mib": RECLAIM_ANON_MIB,
                "file_count": RECLAIM_FILE_COUNT,
                "file_mib": RECLAIM_FILE_MIB,
            },
            "settle_seconds": settle_elapsed,
            "drop_caches_exit_code": drop_caches_code,
            "suspend": {
                "idle_suspend_secs": 1,
                "seconds_from_idle_limit_to_suspended": seconds_to_suspend,
                "duration_ms": audit["detail"].get("duration_ms"),
                "idle_secs": audit["detail"].get("idle_secs"),
                **files,
            },
        }
    finally:
        cleanup_error = None
        try:
            destroy_computers(stack, [computer_id])
        except Exception as error:
            cleanup_error = error
            log(f"{context}: failed to destroy computer {computer_id}: {error}")
        if cleanup_error is not None and sys.exc_info()[0] is None:
            raise cleanup_error


def summarize_reclaim_runs(runs: list[dict], workload: str = "short") -> dict:
    if workload == "long":
        return {
            "count": len(runs),
            "pss_idle_after_boot_bytes": summarize(
                [float(run["pss"]["idle_after_boot_bytes"]) for run in runs]
            ),
            "pss_after_workload_bytes": summarize(
                [float(run["pss"]["after_workload_bytes"]) for run in runs]
            ),
            "pss_settled_bytes": summarize([float(run["pss"]["settled_bytes"]) for run in runs]),
            "firecracker_cpu_seconds": summarize(
                [float(run["workload"]["firecracker_cpu_seconds"]) for run in runs]
            ),
            "workload_wall_seconds": summarize(
                [float(run["workload"]["wall_seconds"]) for run in runs]
            ),
        }
    summary = {}
    for drop_caches, key in [
        (False, "no_drop_caches"),
        (True, "drop_caches_before_suspend"),
    ]:
        selected = [run for run in runs if run["drop_caches_before_suspend"] == drop_caches]
        if not selected:
            continue
        summary[key] = {
            "count": len(selected),
            "pss_idle_after_boot_bytes": summarize(
                [float(run["pss"]["idle_after_boot_bytes"]) for run in selected]
            ),
            "pss_while_workload_holds_memory_bytes": summarize(
                [float(run["pss"]["while_workload_holds_memory_bytes"]) for run in selected]
            ),
            "pss_settled_bytes": summarize(
                [float(run["pss"]["settled_bytes"]) for run in selected]
            ),
            "firecracker_cpu_seconds": summarize(
                [float(run["workload"]["firecracker_cpu_seconds"]) for run in selected]
            ),
            "workload_wall_seconds": summarize(
                [float(run["workload"]["wall_seconds"]) for run in selected]
            ),
            "snapshot_mem_apparent_bytes": summarize(
                [float(run["suspend"]["mem_apparent_bytes"]) for run in selected]
            ),
            "snapshot_mem_allocated_bytes": summarize(
                [float(run["suspend"]["mem_allocated_bytes"]) for run in selected]
            ),
        }
    return summary


def compare_reclaim(configurations: dict, workload: str = "short") -> dict:
    without = configurations.get("without_free_page_reporting", {}).get("summary")
    with_reporting = configurations.get("with_free_page_reporting", {}).get("summary")
    if not without or not with_reporting:
        return {}
    if workload == "long":
        return evaluate_long_reclaim_rule(without, with_reporting)
    comparison = {}
    for key in ("no_drop_caches", "drop_caches_before_suspend"):
        if key not in without or key not in with_reporting:
            continue
        base = without[key]
        improved = with_reporting[key]
        base_settled = base["pss_settled_bytes"]["mean"]
        with_settled = improved["pss_settled_bytes"]["mean"]
        base_snapshot = base["snapshot_mem_allocated_bytes"]["mean"]
        with_snapshot = improved["snapshot_mem_allocated_bytes"]["mean"]
        base_cpu = base["firecracker_cpu_seconds"]["mean"]
        with_cpu = improved["firecracker_cpu_seconds"]["mean"]
        settled_reduction = (base_settled - with_settled) / base_settled if base_settled else 0.0
        snapshot_reduction = (
            (base_snapshot - with_snapshot) / base_snapshot if base_snapshot else 0.0
        )
        cpu_increase = (with_cpu - base_cpu) / base_cpu if base_cpu else 0.0
        comparison[key] = {
            "settled_pss_reduction_fraction": settled_reduction,
            "snapshot_allocated_reduction_fraction": snapshot_reduction,
            "firecracker_cpu_increase_fraction": cpu_increase,
            "meets_rule": (settled_reduction >= 0.25 or snapshot_reduction >= 0.25)
            and cpu_increase < 0.01,
        }
    return comparison


def run_reclaim(args, paths: GuestPaths, output: dict, output_path: str) -> dict:
    workload_mode = getattr(args, "reclaim_workload", "short")
    if workload_mode == "long":
        workload_config = {
            "mode": "long",
            "cycles": RECLAIM_LONG_CYCLES,
            "anonymous_tmpfs_mib": RECLAIM_ANON_MIB,
            "file_count": RECLAIM_FILE_COUNT,
            "file_mib": RECLAIM_FILE_MIB,
            "command": reclaim_long_command(RECLAIM_LONG_CYCLES),
        }
        computers_per_run = 1
    else:
        workload_config = {
            "mode": "short",
            "anonymous_tmpfs_mib": RECLAIM_ANON_MIB,
            "file_count": RECLAIM_FILE_COUNT,
            "file_mib": RECLAIM_FILE_MIB,
            "anonymous_allocate_command": RECLAIM_ANON_ALLOC_COMMAND,
            "anonymous_free_command": RECLAIM_ANON_FREE_COMMAND,
            "file_command": RECLAIM_FILE_COMMAND,
            "drop_caches_command": RECLAIM_DROP_CACHES_COMMAND,
        }
        computers_per_run = 2
    config = {
        "resources": RECLAIM_RESOURCES,
        "runs_per_configuration": RECLAIM_RUNS,
        "computers_per_run": computers_per_run,
        "settle_secs": args.settle_secs,
        "workload": workload_config,
        "poll_interval_seconds": POLL_INTERVAL,
        "max_load_average": RAMP_MAX_LOAD_AVERAGE,
        "min_available_gib": args.min_available_gib,
        "host_ready_timeout_seconds": HOST_READY_TIMEOUT_SECONDS,
        "node_capacity": {
            "vcpus": NODE_VCPUS,
            "memory_mib": NODE_MEMORY_MIB,
            "disk_gib": NODE_DISK_GIB,
        },
    }
    if workload_mode == "long":
        config["rule"] = {
            "text": RECLAIM_LONG_RULE,
            "max_increase_fraction": RECLAIM_LONG_MAX_INCREASE_FRACTION,
            "metrics": ["firecracker_cpu_seconds", "workload_wall_seconds"],
        }
    results = {
        "config": config,
        "configurations": {},
    }
    output["reclaim"] = results
    write_output(output_path, output)
    for label, enabled in [
        ("without_free_page_reporting", False),
        ("with_free_page_reporting", True),
    ]:
        stack = Stack(
            Path(args.run_dir) / f"reclaim-{label}",
            args.db,
            args.start_port,
            paths,
        )
        stack.free_page_reporting = enabled
        runs: list[dict] = []
        configuration_result = {
            "free_page_reporting": enabled,
            "runs": runs,
        }
        results["configurations"][label] = configuration_result
        try:
            ready = wait_for_host_ready(
                RAMP_MAX_LOAD_AVERAGE,
                args.min_available_gib,
                HOST_READY_TIMEOUT_SECONDS,
                f"reclaim {label}",
            )
            configuration_result["load_average_before_start"] = ready["load_average"]
            configuration_result["mem_available_before_start_gib"] = ready["meminfo"][
                "MemAvailableGiB"
            ]
            log(f"starting reclaim stack {label} (free_page_reporting={enabled})")
            stack.start()
            drop_caches_values = (False,) if workload_mode == "long" else (False, True)
            for run_index in range(1, RECLAIM_RUNS + 1):
                for drop_caches in drop_caches_values:
                    runs.append(run_reclaim_computer(args, stack, label, run_index, drop_caches))
                    write_output(output_path, output)
            configuration_result["summary"] = summarize_reclaim_runs(runs, workload_mode)
            write_output(output_path, output)
        finally:
            stack.stop()
    results["comparison"] = compare_reclaim(results["configurations"], workload_mode)
    write_output(output_path, output)
    return results


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--mode", choices=["memory", "kill", "suspend", "reclaim", "all"], default="all"
    )
    parser.add_argument("--run-dir", default="/tmp/sfs213")
    parser.add_argument("--db", default="sf_scale_213")
    parser.add_argument("--start-port", type=int, default=19180)
    parser.add_argument("--guest-dir", default=str(default_guest_dir()))
    parser.add_argument(
        "--targets",
        default=",".join(str(value) for value in DEFAULT_TARGETS),
    )
    parser.add_argument(
        "--min-available-gib",
        type=float,
        default=MIN_AVAILABLE_GIB,
    )
    parser.add_argument(
        "--scenarios",
        default=",".join(DEFAULT_SCENARIOS),
    )
    parser.add_argument("--output", default="")
    parser.add_argument("--settle-secs", type=float, default=RECLAIM_SETTLE_SECS)
    parser.add_argument("--reclaim-workload", choices=["short", "long"], default="short")
    args = parser.parse_args()
    args.targets = [int(part) for part in args.targets.split(",") if part]
    args.scenarios = [part for part in args.scenarios.split(",") if part]
    if any(target > MAX_LIVE_MICROVMS for target in args.targets):
        parser.error(f"targets must not exceed {MAX_LIVE_MICROVMS}")
    return args


def main() -> int:
    args = parse_args()
    lock_handle = os.open(LOCK_PATH, os.O_WRONLY | os.O_CREAT, 0o644)
    try:
        fcntl.flock(lock_handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(lock_handle)
        raise RuntimeError("another scale.py instance is already running") from None
    try:
        paths = GuestPaths(Path(args.guest_dir))
        output: dict = {
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            "arguments": {
                "mode": args.mode,
                "run_dir": args.run_dir,
                "db": args.db,
                "start_port": args.start_port,
                "guest_dir": str(paths.guest_dir),
                "targets": args.targets,
                "min_available_gib": args.min_available_gib,
                "scenarios": args.scenarios,
                "settle_secs": args.settle_secs,
                "reclaim_workload": args.reclaim_workload,
                "max_start_concurrency": MAX_START_CONCURRENCY,
                "max_live_microvms": MAX_LIVE_MICROVMS,
                "max_load_average_before_measurement": MAX_LOAD_AVERAGE,
                "max_load_average_before_session_start": RAMP_MAX_LOAD_AVERAGE,
                "load_settle_wait_seconds": LOAD_SETTLE_WAIT_SECONDS,
                "lock_path": LOCK_PATH.name,
            },
        }
        try:
            output["metadata"] = collect_host_info(paths)
            write_output(args.output, output)
            if args.mode in ("memory", "all"):
                output["memory"] = run_memory(args, paths, output, args.output)
                write_output(args.output, output)
            if args.mode in ("kill", "all"):
                output["kill"] = run_kill(args, paths, output, args.output)
                write_output(args.output, output)
            if args.mode in ("suspend", "all"):
                output["suspend"] = run_suspend(args, paths, output, args.output)
                write_output(args.output, output)
            if args.mode in ("reclaim", "all"):
                output["reclaim"] = run_reclaim(args, paths, output, args.output)
                write_output(args.output, output)
        finally:
            output["finished_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            write_output(args.output, output)
            if args.output:
                log(f"wrote results to {args.output}")
            shutil.rmtree(Path(args.run_dir), ignore_errors=True)
            log(f"removed run directory {args.run_dir}")
            with contextlib.suppress(FileNotFoundError):
                LOCK_PATH.unlink()
            fcntl.flock(lock_handle, fcntl.LOCK_UN)
            os.close(lock_handle)
        print(json.dumps(output, indent=2))
        return 0
    except Exception:
        try:
            fcntl.flock(lock_handle, fcntl.LOCK_UN)
            os.close(lock_handle)
        except OSError:
            pass
        raise


if __name__ == "__main__":
    sys.exit(main())
