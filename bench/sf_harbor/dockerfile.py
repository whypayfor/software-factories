"""Reads the small subset of Dockerfile syntax that can run without a builder.

SWE-bench Verified and hello-world tasks ship a Dockerfile of the form
FROM <image> / WORKDIR / RUN / ENV. Such a file is honoured by booting the
FROM image and replaying RUN as root inside the computer. Anything else
(COPY, ADD, multi-stage builds, build args) needs a real image builder.
"""

from __future__ import annotations

import json
import shlex
from dataclasses import dataclass, field
from pathlib import Path, PurePosixPath


class UnsupportedDockerfile(ValueError):
    """The Dockerfile uses an instruction that needs a real builder."""


@dataclass
class Step:
    """One RUN instruction with the working directory and env in effect."""

    command: str
    cwd: str
    env: dict[str, str]


@dataclass
class LiteBuild:
    """The base image plus the steps to replay on top of it."""

    image: str
    workdir: str | None = None
    env: dict[str, str] = field(default_factory=dict)
    steps: list[Step] = field(default_factory=list)


def _logical_lines(text: str) -> list[str]:
    lines: list[str] = []
    current = ""
    for raw in text.splitlines():
        stripped = raw.strip()
        if not current and (not stripped or stripped.startswith("#")):
            continue
        if stripped.endswith("\\"):
            current += stripped[:-1] + " "
            continue
        current += stripped
        lines.append(current)
        current = ""
    if current:
        lines.append(current)
    return lines


def _parse_env(args: str) -> dict[str, str]:
    tokens = args.split(None, 1)
    if not tokens:
        raise UnsupportedDockerfile("ENV needs a variable name")
    if "=" not in tokens[0]:
        key, _, value = args.partition(" ")
        return {key: value.strip()}
    return dict(token.split("=", 1) for token in shlex.split(args))


def _run_command(args: str) -> str:
    if args.startswith("["):
        return shlex.join(json.loads(args))
    return args


def parse_lite(dockerfile: Path) -> LiteBuild:
    """Parses a FROM/WORKDIR/ENV/RUN Dockerfile or raises UnsupportedDockerfile."""
    build: LiteBuild | None = None
    for line in _logical_lines(dockerfile.read_text()):
        instruction, _, args = line.partition(" ")
        instruction = instruction.upper()
        args = args.strip()
        if instruction == "FROM":
            if build is not None:
                raise UnsupportedDockerfile("multi-stage builds need an image builder")
            fields = args.split()
            if not fields:
                raise UnsupportedDockerfile("FROM needs an image")
            build = LiteBuild(image=fields[0])
            continue
        if build is None:
            raise UnsupportedDockerfile(f"{instruction} before FROM")
        if instruction == "WORKDIR":
            if not args:
                raise UnsupportedDockerfile("WORKDIR needs a path")
            base = PurePosixPath(build.workdir or "/")
            build.workdir = str(base / args)
        elif instruction == "ENV":
            build.env.update(_parse_env(args))
        elif instruction == "RUN":
            build.steps.append(
                Step(command=_run_command(args), cwd=build.workdir or "/", env=dict(build.env))
            )
        elif instruction in ("LABEL", "MAINTAINER", "CMD", "EXPOSE"):
            continue
        else:
            raise UnsupportedDockerfile(f"{instruction} needs an image builder")
    if build is None:
        raise UnsupportedDockerfile("no FROM instruction")
    return build


def final_workdir(dockerfile: Path) -> str | None:
    """Returns the last WORKDIR of the final stage of any Dockerfile."""
    if not dockerfile.exists():
        return None
    workdir: str | None = None
    for line in _logical_lines(dockerfile.read_text()):
        instruction, _, args = line.partition(" ")
        instruction = instruction.upper()
        if instruction == "FROM":
            workdir = None
        elif instruction == "WORKDIR" and args.strip():
            workdir = str(PurePosixPath(workdir or "/") / args.strip())
    return workdir
