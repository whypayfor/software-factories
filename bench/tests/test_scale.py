"""Tests for the scale benchmark reclaim helpers."""

from __future__ import annotations

import importlib.util
from pathlib import Path

SCALE_PATH = Path(__file__).resolve().parents[1] / "scale" / "scale.py"
SPEC = importlib.util.spec_from_file_location("scale_bench", SCALE_PATH)
assert SPEC is not None and SPEC.loader is not None
scale = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(scale)


def test_node_command_passes_free_page_reporting_explicitly() -> None:
    stack = scale.Stack(
        Path("/tmp/sf-scale-test"),
        "sf_test",
        20000,
        scale.GuestPaths(Path("/tmp/sf-guest")),
    )
    stack.join_token = "token"

    stack.free_page_reporting = False
    command = stack.node_command()
    index = command.index("--free-page-reporting")
    assert command[index + 1] == "false"

    stack.free_page_reporting = True
    command = stack.node_command()
    index = command.index("--free-page-reporting")
    assert command[index + 1] == "true"


def summary(
    cpu_mean: float,
    cpu_min: float,
    cpu_max: float,
    wall_mean: float,
    wall_min: float,
    wall_max: float,
) -> dict:
    """Builds a long-workload configuration summary with known ranges."""
    return {
        "firecracker_cpu_seconds": {"mean": cpu_mean, "min": cpu_min, "max": cpu_max},
        "workload_wall_seconds": {"mean": wall_mean, "min": wall_min, "max": wall_max},
    }


def test_long_reclaim_rule_passes_when_both_metrics_are_within_three_percent() -> None:
    without = summary(100.0, 90.0, 110.0, 300.0, 280.0, 320.0)
    with_reporting = summary(102.0, 95.0, 109.0, 303.0, 290.0, 315.0)

    result = scale.evaluate_long_reclaim_rule(without, with_reporting)

    assert result["default_on"] is True
    assert result["metrics"]["firecracker_cpu_seconds"]["within_max_increase"] is True
    assert result["metrics"]["workload_wall_seconds"]["within_max_increase"] is True
    assert result["metrics"]["firecracker_cpu_seconds"]["increase_fraction"] == 0.02


def test_long_reclaim_rule_rejects_metric_above_three_percent_and_outside_off_range() -> None:
    without = summary(100.0, 97.0, 102.0, 300.0, 290.0, 310.0)
    with_reporting = summary(106.0, 95.0, 115.0, 302.0, 295.0, 308.0)

    result = scale.evaluate_long_reclaim_rule(without, with_reporting)

    cpu = result["metrics"]["firecracker_cpu_seconds"]
    wall = result["metrics"]["workload_wall_seconds"]
    assert result["default_on"] is False
    assert cpu["within_max_increase"] is False
    assert cpu["difference_smaller_than_without_range"] is False
    assert cpu["acceptable"] is False
    assert wall["acceptable"] is True


def test_long_reclaim_rule_passes_when_difference_is_smaller_than_off_range() -> None:
    without = summary(100.0, 90.0, 120.0, 300.0, 250.0, 340.0)
    with_reporting = summary(110.0, 100.0, 118.0, 330.0, 300.0, 350.0)

    result = scale.evaluate_long_reclaim_rule(without, with_reporting)

    cpu = result["metrics"]["firecracker_cpu_seconds"]
    wall = result["metrics"]["workload_wall_seconds"]
    assert cpu["within_max_increase"] is False
    assert cpu["difference_smaller_than_without_range"] is True
    assert wall["within_max_increase"] is False
    assert wall["difference_smaller_than_without_range"] is True
    assert result["default_on"] is True


def test_long_reclaim_command_uses_fixed_cycle_count_and_gzip_round_trip() -> None:
    command = scale.reclaim_long_command(7)

    assert 'while [ "$cycle" -lt 7 ]; do' in command
    assert 'gzip -c "$file" > "$file.gz"' in command
    assert 'gzip -dc "$file.gz" > "$file.out"' in command
    assert "rm -f /tmp/sf-reclaim-anon.bin" in command


def test_summarize_long_reclaim_runs_uses_long_workload_fields() -> None:
    runs = [
        {
            "pss": {
                "idle_after_boot_bytes": 100,
                "after_workload_bytes": 400,
                "settled_bytes": 900,
            },
            "workload": {"wall_seconds": 300.0, "firecracker_cpu_seconds": 60.0},
        },
        {
            "pss": {
                "idle_after_boot_bytes": 300,
                "after_workload_bytes": 600,
                "settled_bytes": 700,
            },
            "workload": {"wall_seconds": 320.0, "firecracker_cpu_seconds": 64.0},
        },
    ]

    result = scale.summarize_reclaim_runs(runs, "long")

    assert result["count"] == 2
    assert result["pss_idle_after_boot_bytes"]["mean"] == 200.0
    assert result["pss_after_workload_bytes"]["mean"] == 500.0
    assert result["pss_settled_bytes"]["mean"] == 800.0
    assert result["firecracker_cpu_seconds"]["mean"] == 62.0
    assert result["workload_wall_seconds"]["min"] == 300.0
    assert result["workload_wall_seconds"]["max"] == 320.0
