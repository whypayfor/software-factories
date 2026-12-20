"""Summarises recorded guest memory per trial and job directory.

Run with: uv run python -m memory.summarise <job_dir> [...] [-o out.json]
"""

from __future__ import annotations

import argparse
import json
import math
from collections.abc import Sequence
from datetime import datetime
from pathlib import Path
from typing import Any

_PEAK_FRACTION_LIMIT = 0.75


def _load_json(path: Path) -> Any | None:
    """Loads a JSON file, returning None when it is missing or unreadable."""
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return None


def _is_trial_result(result: Any) -> bool:
    """Whether a parsed result.json looks like a Harbor trial result."""
    return (
        isinstance(result, dict)
        and isinstance(result.get("task_name"), str)
        and isinstance(result.get("trial_name"), str)
    )


def _trial_dirs(job_dirs: Sequence[Path]) -> list[Path]:
    """Finds trial directories containing memory.json or result.json under jobs."""
    candidates: set[Path] = set()
    for job_dir in job_dirs:
        if not job_dir.is_dir():
            continue
        for memory_path in job_dir.rglob("memory*.json"):
            candidates.add(memory_path.parent.resolve())
        for result_path in job_dir.rglob("result.json"):
            if _is_trial_result(_load_json(result_path)):
                candidates.add(result_path.parent.resolve())
    return sorted(candidates)


def _timing_seconds(timing: Any) -> float | None:
    """Returns a TimingInfo duration in seconds."""
    if not isinstance(timing, dict):
        return None
    started = timing.get("started_at")
    finished = timing.get("finished_at")
    if not isinstance(started, str) or not isinstance(finished, str):
        return None
    try:
        start = datetime.fromisoformat(started.replace("Z", "+00:00"))
        end = datetime.fromisoformat(finished.replace("Z", "+00:00"))
        return (end - start).total_seconds()
    except (TypeError, ValueError):
        return None


def _agent_wall_secs(result: Any) -> float | None:
    """Returns the agent execution wall time in seconds."""
    if not isinstance(result, dict):
        return None
    seconds = _timing_seconds(result.get("agent_execution"))
    if seconds is not None:
        return seconds
    steps = result.get("step_results")
    if not isinstance(steps, list):
        return None
    durations = [
        duration
        for step in steps
        if isinstance(step, dict)
        for duration in [_timing_seconds(step.get("agent_execution"))]
        if duration is not None
    ]
    return sum(durations) if durations else None


def _reward(result: Any) -> float | int | None:
    """Returns the trial reward from Harbor's verifier result."""
    if not isinstance(result, dict):
        return None
    verifier = result.get("verifier_result")
    if not isinstance(verifier, dict):
        return None
    rewards = verifier.get("rewards")
    if not isinstance(rewards, dict) or not rewards:
        return None
    if "reward" in rewards:
        return rewards["reward"]
    if len(rewards) == 1:
        value = next(iter(rewards.values()))
        return value if isinstance(value, (int, float)) else None
    return None


def _cost_usd(result: Any) -> float | None:
    """Returns the summed agent cost in USD when recorded."""
    if not isinstance(result, dict):
        return None
    agent_result = result.get("agent_result")
    if isinstance(agent_result, dict):
        cost = agent_result.get("cost_usd")
        if isinstance(cost, (int, float)):
            return float(cost)
    steps = result.get("step_results")
    if not isinstance(steps, list):
        return None
    total: float | None = None
    for step in steps:
        if not isinstance(step, dict):
            continue
        step_result = step.get("agent_result")
        if not isinstance(step_result, dict):
            continue
        cost = step_result.get("cost_usd")
        if isinstance(cost, (int, float)):
            total = (total or 0.0) + float(cost)
    return total


def _nearest_rank(values: Sequence[float], fraction: float) -> float | None:
    """Returns the nearest-rank percentile, or None for no values."""
    if not values:
        return None
    ordered = sorted(values)
    rank = max(1, math.ceil(fraction * len(ordered)))
    return ordered[min(rank, len(ordered)) - 1]


def _passed(reward: float | int | None) -> bool:
    """Whether a reward counts as a passed trial."""
    return isinstance(reward, (int, float)) and reward >= 1.0


def _memory_records(trial_dir: Path) -> list[Any] | None:
    """Loads every memory summary in a trial directory, or None when there is none."""
    paths = sorted(trial_dir.glob("memory*.json"))
    if not paths:
        return None
    return [_load_json(path) for path in paths]


def _combine_records(records: Sequence[Any]) -> dict[str, Any] | None:
    """Combines the summaries of every computer a trial used.

    The peak is the highest of any computer, out-of-memory kills are summed,
    and the final use is that of the computer with the most samples, which is
    the one the agent worked in.
    """
    valid = [
        record
        for record in records
        if isinstance(record, dict) and isinstance(record.get("memory_mib"), int)
    ]
    if not valid:
        return None
    peaks = [
        record["peak_used_kb"]
        for record in valid
        if isinstance(record.get("peak_used_kb"), (int, float))
    ]
    kills = [
        record["oom_kills"] for record in valid if isinstance(record.get("oom_kills"), (int, float))
    ]

    def samples(record: dict[str, Any]) -> int:
        count = record.get("samples")
        return count if isinstance(count, int) else 0

    longest = max(valid, key=samples)
    return {
        "memory_mib": longest["memory_mib"],
        "peak_used_kb": max(peaks) if peaks else None,
        "final_used_kb": longest.get("final_used_kb"),
        "oom_kills": sum(kills) if kills else None,
        "computers": len(valid),
        "samples": sum(samples(record) for record in valid),
    }


def summarise(job_dirs: Sequence[Path]) -> dict[str, Any]:
    """Builds the memory summary for every trial under the job directories."""
    trials: list[dict[str, Any]] = []
    skipped: list[dict[str, Any]] = []
    for trial_dir in _trial_dirs(job_dirs):
        result_path = trial_dir / "result.json"
        result = _load_json(result_path) if result_path.exists() else None
        if _is_trial_result(result):
            task = result["task_name"]
        else:
            result = None
            task = trial_dir.name
        records = _memory_records(trial_dir)
        if records is None:
            skipped.append({"task": task, "reason": "missing memory.json"})
            continue
        memory = _combine_records(records)
        if memory is None:
            skipped.append({"task": task, "reason": "invalid memory.json"})
            continue
        memory_mib = memory["memory_mib"]
        peak_used_kb = memory["peak_used_kb"]
        peak_fraction = (
            peak_used_kb / (memory_mib * 1024) if peak_used_kb is not None and memory_mib else None
        )
        reward = _reward(result)
        trials.append(
            {
                "task": task,
                "memory_mib": memory_mib,
                "peak_used_kb": peak_used_kb,
                "peak_fraction": peak_fraction,
                "final_used_kb": memory["final_used_kb"],
                "oom_kills": memory["oom_kills"],
                "computers": memory["computers"],
                "samples": memory["samples"],
                "reward": reward,
                "agent_wall_secs": _agent_wall_secs(result),
                "cost_usd": _cost_usd(result),
            }
        )
    by_size: dict[int, list[dict[str, Any]]] = {}
    for trial in trials:
        by_size.setdefault(trial["memory_mib"], []).append(trial)
    sizes: dict[str, dict[str, Any]] = {}
    recommended: int | None = None
    for memory_mib in sorted(by_size):
        entries = by_size[memory_mib]
        peaks = [entry["peak_used_kb"] for entry in entries if entry["peak_used_kb"] is not None]
        fractions = [
            entry["peak_fraction"] for entry in entries if entry["peak_fraction"] is not None
        ]
        stats = {
            "trials": len(entries),
            "oom_trials": sum(
                1
                for entry in entries
                if isinstance(entry["oom_kills"], (int, float)) and entry["oom_kills"] > 0
            ),
            "p95_peak_fraction": _nearest_rank(fractions, 0.95),
            "max_peak_kb": max(peaks) if peaks else None,
            "passed": sum(1 for entry in entries if _passed(entry["reward"])),
        }
        sizes[str(memory_mib)] = stats
        p95 = stats["p95_peak_fraction"]
        if (
            recommended is None
            and stats["oom_trials"] == 0
            and p95 is not None
            and p95 <= _PEAK_FRACTION_LIMIT
        ):
            recommended = memory_mib
    return {
        "trials": trials,
        "sizes": sizes,
        "recommended_memory_mib": recommended,
        "skipped": skipped,
    }


def main(argv: Sequence[str] | None = None) -> int:
    """Runs the summary command."""
    parser = argparse.ArgumentParser(description="Summarise recorded guest memory per trial.")
    parser.add_argument("job_dirs", nargs="+", type=Path, help="Harbor job directories to read.")
    parser.add_argument("-o", "--output", type=Path, help="Optional path to write JSON output.")
    args = parser.parse_args(argv)
    summary = summarise(args.job_dirs)
    text = json.dumps(summary, indent=2)
    if args.output is not None:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(text + "\n")
    print(text)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
