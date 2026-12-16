"""Tests for the Dockerfile-lite parser."""

from __future__ import annotations

from pathlib import Path

import pytest

from sf_harbor.dockerfile import (
    LiteBuild,
    Step,
    UnsupportedDockerfile,
    final_workdir,
    parse_lite,
)


def test_parse_lite_reads_from_workdir_env_and_run_with_continuations(tmp_path: Path) -> None:
    dockerfile = tmp_path / "Dockerfile"
    dockerfile.write_text(
        "\n".join(
            [
                "FROM ubuntu:24.04",
                "WORKDIR /app",
                "ENV DEBIAN_FRONTEND=noninteractive LANG=C.UTF-8",
                "ENV LEGACY value with spaces",
                "RUN apt-get update && \\",
                "    apt-get install -y curl",
                'RUN ["echo", "hello world"]',
                "LABEL org.opencontainers.image.title=test",
                "EXPOSE 8080",
                'CMD ["bash"]',
            ]
        )
    )

    build = parse_lite(dockerfile)

    assert build == LiteBuild(
        image="ubuntu:24.04",
        workdir="/app",
        env={
            "DEBIAN_FRONTEND": "noninteractive",
            "LANG": "C.UTF-8",
            "LEGACY": "value with spaces",
        },
        steps=[
            Step(
                command="apt-get update &&  apt-get install -y curl",
                cwd="/app",
                env={
                    "DEBIAN_FRONTEND": "noninteractive",
                    "LANG": "C.UTF-8",
                    "LEGACY": "value with spaces",
                },
            ),
            Step(
                command="echo 'hello world'",
                cwd="/app",
                env={
                    "DEBIAN_FRONTEND": "noninteractive",
                    "LANG": "C.UTF-8",
                    "LEGACY": "value with spaces",
                },
            ),
        ],
    )


def test_parse_lite_snapshot_env_for_each_run_and_absolute_workdir(tmp_path: Path) -> None:
    dockerfile = tmp_path / "Dockerfile"
    dockerfile.write_text(
        "\n".join(
            [
                "FROM python:3.12-slim",
                "ENV A=1",
                "RUN echo one",
                "ENV A=2 B=3",
                "WORKDIR /srv",
                "RUN echo two",
                "WORKDIR /var/lib/app",
                "RUN echo three",
            ]
        )
    )

    build = parse_lite(dockerfile)

    assert build.workdir == "/var/lib/app"
    assert build.env == {"A": "2", "B": "3"}
    assert [(step.command, step.cwd, step.env) for step in build.steps] == [
        ("echo one", "/", {"A": "1"}),
        ("echo two", "/srv", {"A": "2", "B": "3"}),
        ("echo three", "/var/lib/app", {"A": "2", "B": "3"}),
    ]


def test_parse_lite_rejects_builder_instructions_and_multi_stage(tmp_path: Path) -> None:
    cases = {
        "copy": "FROM ubuntu:24.04\nCOPY data /app/data\n",
        "add": "FROM ubuntu:24.04\nADD https://example.com/a /a\n",
        "multi": "FROM ubuntu:24.04\nFROM debian:12\n",
        "no-from": "RUN echo hi\n",
        "empty": "",
        "user": "FROM ubuntu:24.04\nUSER nobody\n",
    }
    for name, text in cases.items():
        dockerfile = tmp_path / f"Dockerfile.{name}"
        dockerfile.write_text(text)
        with pytest.raises(UnsupportedDockerfile):
            parse_lite(dockerfile)


def test_final_workdir_uses_last_stage(tmp_path: Path) -> None:
    dockerfile = tmp_path / "Dockerfile"
    dockerfile.write_text(
        "\n".join(
            [
                "FROM ubuntu:24.04",
                "WORKDIR /first",
                "WORKDIR nested",
                "FROM python:3.12-slim",
                "WORKDIR /second",
                "RUN echo ignored",
            ]
        )
    )

    assert final_workdir(dockerfile) == "/second"


def test_final_workdir_returns_none_when_missing(tmp_path: Path) -> None:
    assert final_workdir(tmp_path / "missing") is None
