# Working in this repository

Read [docs/architecture.md](docs/architecture.md) before writing code. It defines the crates, what each may depend on, and the contracts between them.

## Your task

You are working on one GitHub issue. The issue lists the files you may create or change and the acceptance criteria.

- Change only the files the issue allows. If you need a change elsewhere (a new shared type, a contract change in `sf-core` or `sf-proto`), stop and say so in your final message instead of making it.
- Do not change public types or traits in `sf-core`, `sf-proto` or `sf-compute` unless the issue says to.
- Do not add a dependency that is not already in the root `Cargo.toml` `[workspace.dependencies]` unless the issue names it. When it does, add it there and reference it with `dep.workspace = true`.
- Finish the whole issue. Do not leave `todo!()`, `unimplemented!()`, placeholder functions or commented-out code.

## While you work

- Work in a worktree. Never build or run tests in the main checkout.
- In a new worktree, run `scripts/seed-target` first. It takes compiled dependencies from the main checkout, so your first build is shorter and writes less.
- Check your work with `scripts/check --affected`. It checks and tests only the crates your change can affect.

## Keep disk writes low

- Benchmarks start with two or three repetitions. If you need more, write down why next to the results.
- Before work that will write more than 100 GB in total, estimate the figure and ask the user before it starts. The total covers every measurement and repetition of the same task, by you and by your subagents, and what the machine swaps to disk meanwhile.
- Never push memory into swap on purpose, for example with `memory.reclaim` or `memory.high`, unless zram has room for all of it. Otherwise it lands on the system disk; ask the user first.
- `scripts/measure-writes` shows what a command writes.
- Run tests by hand through `scripts/with-tmpdir`, so their temporary files are deleted even when they fail. `scripts/check` does it for you, and `scripts/measure-tests` shows which tests write most.
- Delete the images, snapshots and temporary directories you created when you finish.
- Remove a finished worktree with `scripts/remove-worktree`, which also deletes its build output.

## Before you finish

`scripts/check --affected` must pass on your last commit. Do not run the full suite; exactly one role does:

| Who | Runs |
|---|---|
| Agent working on the issue | `scripts/check --affected` |
| Reviewer | only the tests a finding needs |
| Orchestrator | the full `scripts/check`, once, on the commit that will be merged |

Nothing is merged without that full run. It is repeated only when the code changes afterwards or a failure needs investigating. Only a change for which `scripts/check --affected` reports that no crate is affected needs no full run. When `Cargo.lock`, `flake.lock` or the build profiles changed, the orchestrator then runs `scripts/seed-target --save`.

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
