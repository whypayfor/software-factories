# Working in this repository

Read [docs/architecture.md](docs/architecture.md) before writing code. It defines the crates, what each may depend on, and the contracts between them.

## Your task

You are working on one GitHub issue. The issue lists the files you may create or change and the acceptance criteria.

- Change only the files the issue allows. If you need a change elsewhere (a new shared type, a contract change in `sf-core` or `sf-proto`), stop and say so in your final message instead of making it.
- Do not change public types or traits in `sf-core`, `sf-proto` or `sf-compute` unless the issue says to.
- Do not add a dependency that is not already in the root `Cargo.toml` `[workspace.dependencies]` unless the issue names it. When it does, add it there and reference it with `dep.workspace = true`.
- Finish the whole issue. Do not leave `todo!()`, `unimplemented!()`, placeholder functions or commented-out code.

## While you work

- In a new worktree, run `scripts/seed-target` first. It copies compiled dependencies from the main checkout, so your first build is much shorter.
- `scripts/check --affected` checks and tests only the crates your change can affect.

## Before you finish

All of these must pass, from the repository root:

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo run -q -p sf-lint
cargo test --workspace
```

For tests that need Postgres, run `scripts/test-db start` inside `nix develop`, which already sets `SF_TEST_DATABASE_URL`; `scripts/check` starts it for you. It is a disposable server that only holds test databases. Never run tests against `/tmp/sf-pg`, the development server: it can hold databases people use. Tests must skip, not fail, when that variable is unset.

Commit your work on your branch with a message of the form `area: what changed (#issue)`. Do not push and do not open a pull request; the orchestrator does that.

## Rust rules

- Edition 2024. No `unsafe` (the workspace denies it).
- Library crates define their own error enum with `thiserror`; binaries use `anyhow` with `.context(...)`. Error messages are lowercase with no trailing full stop.
- No `unwrap()` or `expect()` outside tests, except `expect("reason")` on something that can only fail because of a bug.
- Ids are the typed ids from `sf_core::ids`, never bare `Uuid` or `String`. Fixed sets of values are enums, never strings.
- Every public item has a `///` doc comment; the first line is one short sentence.
- No ordinary comments (`//`, `/* */`, `#`, `--`); doc comments only. `sf-lint` enforces this.
- Use `tracing` for logs, with structured fields (`tracing::info!(session_id = %id, "session started")`). Never log secrets, tokens or prompt contents.
- Never hold a lock across an `.await`. Use bounded channels.
- Database access uses `sqlx::query` / `sqlx::query_as` (runtime-checked), never the `query!` macros. Migrations are plain SQL files in `crates/sf-db/migrations`, named `NNNN_description.sql`, and are never edited once merged.
- Tests live in a `#[cfg(test)] mod tests` block in the same file, or in `tests/` for tests that cross modules. Name tests for the behaviour they check. Test real behaviour with known expected values; do not write tests that restate the implementation.

## What not to build

Only build what the issue asks for. No extra configuration options, no speculative abstractions, no compatibility layers, no features "for later".
