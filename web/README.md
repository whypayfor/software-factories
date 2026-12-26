# Web UI

Single-page React app for Software Factories. It talks to the REST API on the
same origin.

## Run

```sh
nix develop
cd web
pnpm install
pnpm dev
```

`pnpm dev` proxies `/v1` to `SF_URL` (default `http://127.0.0.1:18080`). Sign in
with an API key.

## Checks

```sh
pnpm lint
pnpm typecheck
pnpm test
pnpm build
pnpm e2e
```

The repository linter (`cargo run -q -p sf-lint` from the repository root) also covers `web/`.

`pnpm build` writes `web/dist`.

## End-to-end tests

`pnpm e2e` builds the web UI and runs the Playwright suite in Chromium against
the real stack: a fresh Postgres database, `sf server run` serving `web/dist`,
`sf-node` with the Firecracker backend and guest image, and a fake OpenAI
Chat Completions provider in `web/e2e/fake-provider.mjs`. Nothing is mocked in
the browser and no real model or API key is used.

Run it inside `nix develop`, which provides Chromium through
`playwright-driver.browsers` and sets `PLAYWRIGHT_BROWSERS_PATH` and
`PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD`. Before running it, build the binaries and
guest image from the repository root:

```sh
cargo build -p sf-cli -p sf-node
cargo build -p sf-desktop-core --example serve
scripts/build-guest-image
```

The tests need a Postgres server on the Unix socket `/tmp/sf-test-pg`
(`scripts/test-db start`); they create
and drop their own database and never start, stop or reset Postgres. The stack
uses free ports in 19400-19499 and state under `/tmp/sfn-e2e`, and leaves port
18080 and the `sf_demo` database alone. Everything it starts is stopped by pid
and its database is dropped afterwards.

The fake provider in `web/e2e/fake-provider.mjs` speaks the streaming chat
completions format the gateway forwards to, never calls a real model and never
uses a real API key. Behaviour is chosen from the latest user prompt: a prompt
containing `run-shell` makes it request a shell tool call on the first model
call and then answer once a tool result is present; any other prompt gets a
plain text answer. Requests are appended as JSON lines to `FAKE_PROVIDER_LOG`
when it is set.

The suite is skipped with a clear message when `/dev/kvm` is not usable or the
guest image is missing. Traces and screenshots from failures are written to
`web/test-results` (git-ignored). To run the stack by hand for debugging, use:

```sh
web/e2e/stack.sh start
web/e2e/stack.sh stop
```

`start` starts the fake provider, server and node and writes `stack.env`; `stop`
stops only the pids the script started and drops the database. All state lives
under `/tmp/sfn-e2e`. Postgres must already be running on `/tmp/sf-test-pg`; the
script never starts, stops or resets it.
