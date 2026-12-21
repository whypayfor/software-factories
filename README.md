# Software Factories

Software Factories runs AI agents on computers it provisions. A session is one agent doing work on one computer; a pull request is one possible outcome among files, reports and messages. The same code serves a self-hosted install and a hosted multi-tenant service.

**Status:** early development. The single-node path works end to end: API, CLI, web UI, Firecracker microVMs, OpenCode agent, inference gateway with metering and budgets, and the egress proxy.

Start with the [quickstart](docs/quickstart.md). Every flag and environment variable is listed in the [configuration reference](docs/configuration.md).

## Repository layout

- `crates/` — Rust workspace: `sf-core`, `sf-proto`, `sf-compute`, `sf-db`, `sf-gateway`, `sf-server`, `sf-firecracker`, `sf-node`, `sf-guest` and `sf-cli` (the `sf` binary).
- `web/` — React web UI.
- `scripts/` — development database and guest image scripts.
- `docs/` — [architecture](docs/architecture.md), [decisions](docs/decisions.md), [quickstart](docs/quickstart.md), [configuration](docs/configuration.md) and research notes.
- `flake.nix` — development shell with Rust, Postgres 17, Firecracker, e2fsprogs, Node and pnpm.

## Documentation

- [Architecture](docs/architecture.md)
- [Decisions](docs/decisions.md)
- [Quickstart](docs/quickstart.md)
- [Configuration reference](docs/configuration.md)
- [Research](docs/research/)
- [Third-party licences](THIRD_PARTY_LICENSES.md)

## Licence

Apache-2.0
