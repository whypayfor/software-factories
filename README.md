# Software Factories

An open-source platform for running AI agents on computers it provisions: an inference gateway, an infrastructure layer (your own Linux hosts or AWS), an agent harness, and the organisation, permission and budget tooling around them. Self-host it or run it as a multi-tenant service from the same code.

**Status:** early development. Nothing is usable yet.

- [Architecture](docs/architecture.md)
- [Decisions](docs/decisions.md)
- [Research](docs/research/)

## Development

```sh
nix develop                     # Rust, Postgres 17, Firecracker
scripts/dev-db start            # throwaway Postgres under ./.sf/pg
cargo test --workspace
```

Contributor and agent rules are in [AGENTS.md](AGENTS.md).

## License

Apache-2.0
