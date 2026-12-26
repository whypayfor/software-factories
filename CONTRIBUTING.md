# Contributing

Read [AGENTS.md](AGENTS.md) before changing code, and [docs/architecture.md](docs/architecture.md)
for the crate boundaries and contracts. Issues list the files a change may touch
and its acceptance criteria. Open a pull request against `main` and keep it
focused on one issue.

## Development environment

Enter the development shell from the repository root:

```sh
nix develop
```

It provides Rust, Postgres 17, Firecracker, Node.js and pnpm. See
[docs/quickstart.md](docs/quickstart.md) for building and running the stack.

## Running tests

Run the Rust test suite from the repository root, inside `nix develop`:

```sh
cargo test --workspace
```

Some tests use Postgres. The development shell sets `SF_TEST_DATABASE_URL` to
`postgres:///sf_test?host=/tmp/sf-test-pg`; start the disposable test
server first:

```sh
scripts/test-db start
```

Tests that need Postgres skip when `SF_TEST_DATABASE_URL` is unset. To run the
full Rust check suite (formatting, Clippy, the repository linter and the tests)
in order, use:

```sh
scripts/check
```

Run the web UI checks from `web/`:

```sh
cd web
pnpm install
pnpm test
```

`pnpm lint`, `pnpm typecheck`, `pnpm build` and the Playwright end-to-end suite
(`pnpm e2e`) cover the remaining web checks; see [web/README.md](web/README.md)
for the end-to-end prerequisites.

Run the bench adapter tests from `bench/`:

```sh
cd bench
uv run pytest
```

CI runs the Rust, web and bench jobs defined in `.github/workflows/ci.yml`.

## Style

- Follow the Rust and testing rules in [AGENTS.md](AGENTS.md). `sf-lint`
  enforces the no ordinary comments rule across the repository, including
  `web/`.
- Before opening a pull request, run `cargo fmt --all`,
  `cargo clippy --workspace --all-targets -- -D warnings` and
  `cargo run -q -p sf-lint`, or run `scripts/check` to run them with the tests.
- Commit messages use the form `area: what changed (#issue)`.
- Contributions are licensed under Apache-2.0.
