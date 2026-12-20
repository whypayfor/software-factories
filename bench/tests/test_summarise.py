"""Tests for summarising recorded guest memory across Harbor job directories."""

from __future__ import annotations

import json
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

import pytest

from memory.summarise import main, summarise


def write_trial(
    job_dir: Path,
    trial_name: str,
    task: str,
    *,
    memory: dict[str, Any] | None,
    reward: float | None = 1.0,
    wall_secs: float = 10.0,
    cost: float | None = 0.25,
) -> None:
    """Writes one fake Harbor trial directory."""
    trial_dir = job_dir / trial_name
    trial_dir.mkdir(parents=True, exist_ok=True)
    if memory is not None:
        (trial_dir / "memory.json").write_text(json.dumps(memory))
    started = datetime(2026, 1, 1, tzinfo=UTC)
    finished = started + timedelta(seconds=wall_secs)
    result: dict[str, Any] = {
        "task_name": task,
        "trial_name": trial_name,
        "agent_execution": {
            "started_at": started.isoformat(),
            "finished_at": finished.isoformat(),
        },
    }
    if reward is not None:
        result["verifier_result"] = {"rewards": {"reward": reward}}
    if cost is not None:
        result["agent_result"] = {"cost_usd": cost}
    (trial_dir / "result.json").write_text(json.dumps(result))


def memory_record(
    memory_mib: int,
    peak_used_kb: int | None,
    *,
    final_used_kb: int | None = None,
    oom_kills: int | None = 0,
) -> dict[str, Any]:
    """Builds one memory.json payload."""
    return {
        "memory_mib": memory_mib,
        "samples": 10,
        "failed_samples": 0,
        "peak_used_kb": peak_used_kb,
        "final_used_kb": final_used_kb if final_used_kb is not None else peak_used_kb,
        "oom_kills": oom_kills,
    }


def test_summarise_reports_trials_sizes_p95_and_recommendation_with_oom(
    tmp_path: Path,
) -> None:
    job = tmp_path / "job-oom"
    write_trial(
        job,
        "task-a__1",
        "task-a",
        memory=memory_record(1024, 786432, final_used_kb=524288, oom_kills=1),
        reward=0.0,
        wall_secs=12.5,
        cost=0.5,
    )
    write_trial(
        job,
        "task-b__1",
        "task-b",
        memory=memory_record(1024, 524288, final_used_kb=262144, oom_kills=0),
        reward=1.0,
        wall_secs=20.0,
        cost=0.3,
    )
    size_2048_kb = 2048 * 1024
    for index in range(18):
        write_trial(
            job,
            f"task-fit__{index}",
            "task-fit",
            memory=memory_record(2048, 209715, oom_kills=0),
            reward=1.0,
        )
    write_trial(
        job,
        "task-fit__edge",
        "task-fit",
        memory=memory_record(2048, size_2048_kb // 2, oom_kills=0),
        reward=1.0,
    )
    write_trial(
        job,
        "task-fit__high",
        "task-fit",
        memory=memory_record(2048, 1677722, oom_kills=0),
        reward=0.0,
        wall_secs=33.0,
        cost=None,
    )

    summary = summarise([job])

    assert len(summary["trials"]) == 22
    first = next(
        trial
        for trial in summary["trials"]
        if trial["task"] == "task-a" and trial["memory_mib"] == 1024
    )
    assert first == {
        "task": "task-a",
        "memory_mib": 1024,
        "peak_used_kb": 786432,
        "peak_fraction": 0.75,
        "final_used_kb": 524288,
        "oom_kills": 1,
        "computers": 1,
        "samples": 10,
        "reward": 0.0,
        "agent_wall_secs": 12.5,
        "cost_usd": 0.5,
    }
    no_cost = next(trial for trial in summary["trials"] if trial["agent_wall_secs"] == 33.0)
    assert no_cost["cost_usd"] is None
    assert summary["sizes"]["1024"] == {
        "trials": 2,
        "oom_trials": 1,
        "p95_peak_fraction": pytest.approx(0.75),
        "max_peak_kb": 786432,
        "passed": 1,
    }
    assert summary["sizes"]["2048"]["trials"] == 20
    assert summary["sizes"]["2048"]["oom_trials"] == 0
    assert summary["sizes"]["2048"]["p95_peak_fraction"] == pytest.approx(0.5)
    assert summary["sizes"]["2048"]["max_peak_kb"] == 1677722
    assert summary["sizes"]["2048"]["passed"] == 19
    assert summary["recommended_memory_mib"] == 2048
    assert summary["skipped"] == []


def test_summarise_recommends_smallest_size_when_all_fit(tmp_path: Path) -> None:
    job = tmp_path / "job-fit"
    write_trial(
        job,
        "task-small__1",
        "task-small",
        memory=memory_record(1024, 262144, oom_kills=0),
        reward=1.0,
    )
    write_trial(
        job,
        "task-large__1",
        "task-large",
        memory=memory_record(2048, 524288, oom_kills=0),
        reward=1.0,
    )

    summary = summarise([job])

    assert summary["recommended_memory_mib"] == 1024
    assert summary["sizes"]["1024"]["oom_trials"] == 0
    assert summary["sizes"]["1024"]["passed"] == 1


def test_summarise_returns_null_when_none_qualifies_and_lists_skipped(
    tmp_path: Path,
) -> None:
    job = tmp_path / "job-none"
    job.mkdir()
    (job / "result.json").write_text(json.dumps({"name": "job-none", "n_trials": 3}))
    write_trial(
        job,
        "task-oom__1",
        "task-oom",
        memory=memory_record(1024, 524288, oom_kills=2),
        reward=1.0,
    )
    write_trial(
        job,
        "task-peak__1",
        "task-peak",
        memory=memory_record(2048, 1887437, oom_kills=0),
        reward=1.0,
    )
    write_trial(job, "task-missing__1", "task-missing", memory=None, reward=1.0)

    summary = summarise([job])

    assert summary["recommended_memory_mib"] is None
    assert summary["sizes"]["1024"]["oom_trials"] == 1
    assert summary["sizes"]["2048"]["oom_trials"] == 0
    assert summary["sizes"]["2048"]["p95_peak_fraction"] > 0.75
    assert summary["skipped"] == [{"task": "task-missing", "reason": "missing memory.json"}]


def test_summarise_cli_prints_json_and_writes_output_file(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    job = tmp_path / "job-cli"
    write_trial(
        job,
        "task-cli__1",
        "task-cli",
        memory=memory_record(1024, 262144, oom_kills=0),
        reward=1.0,
    )
    output = tmp_path / "out" / "summary.json"

    assert main([str(job), "-o", str(output)]) == 0

    captured = capsys.readouterr()
    printed = json.loads(captured.out)
    written = json.loads(output.read_text())
    assert printed == written == summarise([job])
    assert printed["recommended_memory_mib"] == 1024


def test_summarise_combines_the_computers_of_one_trial(tmp_path: Path) -> None:
    job = tmp_path / "job-two-computers"
    write_trial(job, "task-a__1", "task-a", memory=None)
    trial_dir = job / "task-a__1"
    agent = memory_record(1024, 700000, final_used_kb=400000, oom_kills=2)
    agent["samples"] = 120
    verifier = memory_record(1024, 100000, final_used_kb=100000, oom_kills=0)
    verifier["samples"] = 2
    (trial_dir / "memory-cmp_agent.json").write_text(json.dumps(agent))
    (trial_dir / "memory-cmp_verifier.json").write_text(json.dumps(verifier))

    summary = summarise([job])

    assert summary["skipped"] == []
    trial = summary["trials"][0]
    assert trial["peak_used_kb"] == 700000
    assert trial["final_used_kb"] == 400000
    assert trial["oom_kills"] == 2
    assert trial["computers"] == 2
    assert trial["samples"] == 122
    assert summary["sizes"]["1024"]["oom_trials"] == 1
