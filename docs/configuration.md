# Configuration reference

This reference lists the flags and environment variables of `sf`, `sf-node` and the `sf server` subcommands. It is generated from the binaries' `--help` output and the code. `sf` client settings use flags over environment over config file; `sf server` commands read the database URL and secret key from flags or environment and do not use the client config file.

## `sf` client

### Global flags

These flags are accepted by every `sf` subcommand. `sf server` subcommands accept them but do not use them.

| Flag | Environment | Config file key | Description |
|---|---|---|---|
| `--url <URL>` | `SF_URL` | `url` | API base URL. A trailing `/` is removed. Required by client commands. |
| `--api-key <API_KEY>` | `SF_API_KEY` | `api_key` | API key or login token, sent as `Authorization: Bearer …`. Required by client commands. |
| `--project <PROJECT>` | `SF_PROJECT` | `project` | Default project slug. Required by `run`, `sessions list` and `computers` commands that take a project. |
| `--color` | — | — | Colourise output. Colour is only used when standard output is a terminal and `NO_COLOR` is unset. |
| `--verbose` | — | — | Print one usage line per model call and show the agent's thought channel. |

`-h, --help` prints help and `-V, --version` prints the version.

### Config file

The client config file is `$XDG_CONFIG_HOME/sf/config.json` when `XDG_CONFIG_HOME` is set and non-empty, otherwise `$HOME/.config/sf/config.json`. If neither variable is set, the client cannot determine the path.

The file is JSON with three optional string keys:

| Key | Description |
|---|---|
| `url` | API base URL. |
| `api_key` | API key or login token. |
| `project` | Default project slug. |

Example:

```json
{
  "url": "http://127.0.0.1:8080",
  "api_key": "sf_...",
  "project": "default"
}
```

Precedence is flag, then environment variable, then config file. Empty values are treated as unset. `sf login` checks the resolved settings against `GET /v1/whoami` and, on success, writes the file atomically with mode `0600`; it does not write the file if the check fails.

### Client environment variables

| Variable | Description |
|---|---|
| `SF_URL` | API base URL. |
| `SF_API_KEY` | API key or login token. |
| `SF_PROJECT` | Default project slug. |
| `SF_MODEL` | Model as `provider/model`, used by `sf run` when `--model` is not passed. |
| `NO_COLOR` | When set to any value, disables colour even with `--color`. |
| `XDG_CONFIG_HOME` | Base directory for the config file; the client uses `$XDG_CONFIG_HOME/sf/config.json`. |
| `HOME` | Used to find `$HOME/.config/sf/config.json` when `XDG_CONFIG_HOME` is unset. |

### `sf login`

Checks the API key with `GET /v1/whoami` and saves the resolved `url`, `api_key` and `project` to the config file. Takes no command-specific flags.

### `sf whoami`

Prints the authenticated principal, org, instance-admin flag and permissions. Takes no command-specific flags.

### `sf run <PROMPT>`

Creates a session, sends `<PROMPT>` and streams the result until the run ends.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--model <MODEL>` | `SF_MODEL` | minion default model | Model as `provider/model`. Required unless `SF_MODEL` is set or `--minion` names a minion with a default model. |
| `--minion <ID>` | — | — | Run the session as this minion. The minion's default model is used when no model is named. |
| `--title <TITLE>` | — | first 80 characters of the prompt, or `Untitled session` | Session title. |
| `--detach` | — | off | Print the session id and exit without streaming. |
| `--keep` | — | off | Keep the session open for more prompts after the run instead of ending it when idle. |
| `--max-cost <USD>` | — | no cap | Stop the session once its model spend reaches this many US dollars. Accepts up to six decimal places, for example `0.25`. |

Exit codes: 0 when the run completes with `end_turn`; 2 for other stop reasons (including `budget_exhausted`), run failures and ended sessions; 130 if Ctrl-C is pressed a second time.

### `sf sessions`

| Command | Arguments and flags | Description |
|---|---|---|
| `sf sessions create` | `--model <MODEL>` (optional when `--minion` has a default), `--minion <ID>`, `--title <TITLE>`, `--prompt <TEXT>`, `--keep`, `--max-cost <USD>`, `--computer <ID>`, `--cwd <DIR>`, `--json` | Create a session without streaming it. |
| `sf sessions list` | `--json` | List up to 100 sessions in the project, newest first. |
| `sf sessions show <ID>` | `--json` | Show one session. |
| `sf sessions logs <ID>` | `--follow` | Render stored events for a session; `--follow` keeps streaming new events after the stored ones. |
| `sf sessions prompt <ID> <TEXT>` | — | Send a prompt to an existing session and stream until the run ends. |
| `sf sessions cancel <ID>` | — | Cancel the session's current run. |
| `sf sessions approve <ID> <APPROVAL_ID>` | — | Approve an approval request. |
| `sf sessions deny <ID> <APPROVAL_ID>` | — | Deny an approval request. |

### `sf computers`

| Command | Arguments and flags | Description |
|---|---|---|
| `sf computers list` | `--json` | List up to 100 computers in the project, newest first. |
| `sf computers show <ID>` | `--json` | Show one computer. |
| `sf computers create` | `--vcpus <VCPUS>` (optional), `--memory-mib <MEMORY_MIB>` (optional), `--disk-gib <DISK_GIB>` (optional), `--name <NAME>`, `--persistent`, `--image <IMAGE>`, `--env <KEY=VALUE>`, `--ttl-secs <SECS>`, `--egress-default <allow|deny>`, `--allow-host <HOST>`, `--deny-host <HOST>`, `--minion <ID>` | Create a computer. Valid ranges: 1–64 vCPUs, 128–262144 MiB memory, 1–1024 GiB disk. Fields left out use the minion's computer defaults when `--minion` is given, otherwise the service defaults. Without `--persistent` the computer is ephemeral. |
| `sf computers stop <ID>` | `--mode <MODE>` (default `shutdown`; values `pause`, `suspend`, `shutdown`, `kill`) | Stop a computer. |
| `sf computers start <ID>` | — | Start a stopped or suspended computer. |
| `sf computers rm <ID>` | — | Destroy a computer. |

### `sf minions`

Minions are non-human identities inside the organisation, each backed by a service account. `sf minions list` shows the minions the caller may use (or all minions for holders of `service_accounts.manage`). A minion's editors can change everything about it, including its access list, editors and secrets, without the admin permissions those actions otherwise require.

| Command | Arguments and flags | Description |
|---|---|---|
| `sf minions list` | `--json` | List visible minions. |
| `sf minions show <ID>` | `--json` | Show one minion with its access list, editors and whether the caller may edit it. |
| `sf minions create <NAME>` | `--description <TEXT>`, `--default-model <MODEL>`, `--instructions <TEXT>`, `--lock` | Create a minion and its backing service account. |
| `sf minions update <ID>` | `--name <NAME>`, `--description <TEXT>`, `--default-model <MODEL>`, `--clear-default-model`, `--instructions <TEXT>`, `--lock`, `--unlock` | Update the named fields of a minion. |
| `sf minions rm <ID>` | — | Delete a minion and its backing service account, revoking its keys. Refused while it has running sessions. |
| `sf minions grant <ID>` | `--kind <user|team>`, `--subject <SUBJECT_ID>` | Grant a user or team access to a minion. |
| `sf minions revoke <ID>` | `--kind <user|team>`, `--subject <SUBJECT_ID>` | Revoke a user or team's access to a minion. |

### `sf nodes`

Pools group nodes that run computers. `sf nodes list` shows the pools the caller's organisation can use and each node's status, version, capacity and live computer count. Join tokens are one-time secrets shown only when created.

| Command | Arguments and flags | Description |
|---|---|---|
| `sf nodes list` | `--json` | List the caller's usable pools and their nodes without node secrets. |
| `sf nodes join-token` | `--pool <POOL_ID>` (required), `--ttl-minutes <TTL_MINUTES>` (default `60`; 5 to 1440) | Issue a one-time join token for the pool and print it with its expiry. |

### `sf secrets`

Secrets never enter a computer; the node's egress proxy attaches them to requests for their bound hosts. Secret values are write-only: no API response or CLI command prints a value. `--owner` accepts `me` (personal, the default), `org` or `service_account:<id>`. Organisation secrets and service-account secrets require the `secrets.manage` permission, except that a minion's service-account secrets can also be managed by anyone who can edit that minion.

| Command | Arguments and flags | Description |
|---|---|---|
| `sf secrets list` | `--owner <OWNER>` (default `me`), `--json` | List the owner's secrets without values, including `last_used_at`. |
| `sf secrets set <NAME>` | `--owner <OWNER>` (default `me`), `--host <HOST>` (required, repeatable), one of `--bearer`, `--header <HEADER>` (with optional `--prefix <PREFIX>`) or `--basic-auth <USERNAME>`, and one of `--value-env <VALUE_ENV>` or `--stdin` | Create a secret. The value is read from the named environment variable or standard input, never from a command-line argument. |
| `sf secrets rm <ID>` | — | Delete a secret. |

### `sf audit`

| Command | Arguments and flags | Description |
|---|---|---|
| `sf audit list` | `--actor <ACTOR>`, `--action <ACTION>`, `--target <TARGET>`, `--session <SESSION>`, `--computer <COMPUTER>`, `--since <RFC3339>`, `--until <RFC3339>`, `--limit <LIMIT>`, `--cursor <CURSOR>`, `--json` | List audit events for the caller's org, newest first. `--action` accepts an exact action or an `area.*` wildcard. `--json` prints the raw page including `next_cursor`. |
| `sf audit export` | Same filters except `--json` | Stream audit events for the caller's org as JSON Lines. |

See [audit.md](audit.md) for the event shape and every recorded action.

### `sf members`

| Command | Arguments and flags | Description |
|---|---|---|
| `sf members list` | `--json` | List members of the caller's organisation with their org role, teams and last active time. |
| `sf members invite <EMAIL>` | `--role <ROLE>` (default `member`; values `owner`, `admin`, `member`, `viewer`), `--team <TEAM_ID>` (repeatable) | Create a single-use invite valid for seven days and print its token and accept URL. |
| `sf members remove <USER>` | — | Remove a member from the organisation, revoking their keys and login tokens for that org. |
| `sf members set-role <USER>` | `--role <ROLE>` (required) | Change a member's organisation role. |

### `sf teams`

| Command | Arguments and flags | Description |
|---|---|---|
| `sf teams list` | `--json` | List teams in the caller's organisation. |
| `sf teams create <NAME>` | — | Create a team. |
| `sf teams rename <ID> <NAME>` | — | Rename a team. |
| `sf teams delete <ID>` | — | Delete a team. |
| `sf teams add-member <TEAM_ID> <USER_ID>` | — | Add a user to a team. |
| `sf teams remove-member <TEAM_ID> <USER_ID>` | — | Remove a user from a team. |

### `sf goals`

| Command | Arguments and flags | Description |
|---|---|---|
| `sf goals create <NAME>` | `--visibility <private\|shared>`, `--minion <ID>`, `--image <IMAGE>`, `--default-placement <fresh\|shared>`, `--max-agents <N>`, `--max-cost <USD>`, `--max-run-cost <USD>`, `--json` | Create a goal. `--max-cost` caps the goal's total spend and `--max-run-cost` caps each run's spend, in US dollars up to six decimal places. |
| `sf goals update <ID>` | `--name <NAME>`, `--status <active\|paused\|done\|archived>`, `--default-placement <fresh\|shared>`, `--max-agents <N>`, `--max-cost <USD>`, `--max-run-cost <USD>`, `--image <IMAGE>`, `--orchestrator-model <MODEL>`, `--json` | Change the given fields of a goal. |
| `sf goals show <ID>` | `--json` | Show one goal, including its run count, open run and next scheduled firing. |

### `sf projects`

| Command | Arguments and flags | Description |
|---|---|---|
| `sf projects create <SLUG>` | `--name <NAME>` (defaults to the slug) | Create a project in the caller's organisation. |
| `sf projects archive <SLUG>` | — | Archive a project. Archived projects are hidden from lists and accept no new sessions or computers. |

## `sf server`

`sf server` subcommands run and set up the control plane. They do not need client configuration; the global client flags are accepted but ignored. `RUST_LOG` controls the tracing filter and defaults to `info`.

`--database-url <DATABASE_URL>` (environment `SF_DATABASE_URL`) is required by every subcommand except `voice-model` and connects to Postgres, running migrations first. `--secret-key <SECRET_KEY>` (environment `SF_SECRET_KEY`) is required by `run` and `add-provider`; it must be exactly 64 hexadecimal characters and encrypts provider credentials, secrets and the GitHub App's private key, client secret and webhook secret, and signs session tokens.

### `sf server run`

Runs the control plane: HTTP API, node link, inference gateway and scheduler.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--database-url <DATABASE_URL>` | `SF_DATABASE_URL` | — | Postgres connection URL. Required. |
| `--secret-key <SECRET_KEY>` | `SF_SECRET_KEY` | — | 64 hexadecimal characters; encrypts provider credentials, secrets and GitHub App secrets, and signs session tokens. Required. |
| `--listen <LISTEN>` | `SF_LISTEN` | `127.0.0.1:8080` | Address to listen on. |
| `--public-url <PUBLIC_URL>` | `SF_PUBLIC_URL` | `http://<listen>` | URL at which nodes reach this server. |
| `--data-dir <DATA_DIR>` | `SF_DATA_DIR` | `.sf/data` | Directory for artifacts and large tool output; blobs are stored under `<data-dir>/blobs` unless `--blob-store` is set. |
| `--blob-store <BLOB_STORE>` | `SF_BLOB_STORE` | `<data-dir>/blobs` | Blob store URL: `file:///abs/path` for a local directory, or `s3://bucket/prefix` (the prefix is optional) for an S3-compatible bucket. An invalid value stops the server at start-up. |
| `--s3-region <S3_REGION>` | `SF_S3_REGION` | `us-east-1` | AWS region for the S3 blob store. |
| `--s3-endpoint <S3_ENDPOINT>` | `SF_S3_ENDPOINT` | AWS S3 endpoint | Endpoint URL for an S3-compatible service such as MinIO or R2. With an endpoint, requests use path-style addressing; `http://` endpoints are allowed. |
| `--min-isolation <MIN_ISOLATION>` | `SF_MIN_ISOLATION` | `micro-vm` | Weakest isolation a session's computer may have: `container` (shared host kernel), `userspace-kernel` (userspace kernel such as gVisor) or `micro-vm` (hardware-virtualised guest such as Firecracker). |
| `--default-egress <DEFAULT_EGRESS>` | `SF_DEFAULT_EGRESS` | `allow` | Default outbound network policy for new computers: `allow` allows traffic unless a host is denied, `deny` denies traffic unless a host is allowed. |
| `--web-dir <WEB_DIR>` | `SF_WEB_DIR` | — | Directory containing the built web UI to serve, for example `web/dist`. |
| `--allow-private-providers` | `SF_ALLOW_PRIVATE_PROVIDERS` | off | Allow provider requests, including gateway upstream calls, to reach non-public addresses. By default provider requests are restricted to public addresses. |
| `--voice-model-dir <VOICE_MODEL_DIR>` | `SF_VOICE_MODEL_DIR` | `<data-dir>/voice` | Directory holding voice dictation model files. By default files live under `<voice-dir>/<model-id>/<revision>/`; with this flag or variable the manifest's files are read directly from the directory. |

When the blob store is S3-compatible, credentials are read only from the standard `AWS_ACCESS_KEY_ID` and `AWS_SECRET_ACCESS_KEY` environment variables, with an optional `AWS_SESSION_TOKEN`. Credentials are never accepted on the command line and are never logged. Presigned GET and PUT URLs are produced by the S3 signer.

### `sf server bootstrap`

First-run setup: creates the instance-admin user, the first org and project, an API key, the default pool and a join token for it. Fails if the instance is already bootstrapped. The API key and join token are printed once; the join token expires after 24 hours.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--database-url <DATABASE_URL>` | `SF_DATABASE_URL` | — | Postgres connection URL. Required. |
| `--admin-email <ADMIN_EMAIL>` | — | — | Email of the instance admin. Required. |
| `--org <ORG>` | — | `default` | Slug of the first org. |
| `--project <PROJECT>` | — | `default` | Slug of the first project. |

### `sf server create-join-token`

Issues a one-time node join token. Each token registers one node once.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--database-url <DATABASE_URL>` | `SF_DATABASE_URL` | — | Postgres connection URL. Required. |
| `--pool <POOL>` | — | `default` | Name of the pool nodes join. |
| `--org <ORG>` | — | — | Slug of the org that owns the pool; omit for an instance pool. |
| `--ttl-hours <TTL_HOURS>` | — | `24` | Hours until the token expires. |

### `sf server add-provider`

Stores a model provider credential, encrypted with the instance secret key. The provider name is used as the prefix in model ids: `<name>/<model>`.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--database-url <DATABASE_URL>` | `SF_DATABASE_URL` | — | Postgres connection URL. Required. |
| `--secret-key <SECRET_KEY>` | `SF_SECRET_KEY` | — | 64 hexadecimal characters used to encrypt the credential. Also the key used to encrypt stored secrets and GitHub App secrets. Required. |
| `--name <NAME>` | — | — | Name used in model ids. Required. |
| `--kind <KIND>` | — | — | Wire protocol: `anthropic` (Anthropic Messages API), `openai` (OpenAI Chat Completions API) or `openai-compatible` (any OpenAI-compatible endpoint). Required. |
| `--base-url <BASE_URL>` | — | provider default | Base URL override. Required for `openai-compatible`. |
| `--org <ORG>` | — | every organisation | Slug of the one organisation allowed to use the provider; omit to share it with every organisation. Providers belong to the instance; access can be changed later under Settings → Instance → Model providers. |
| `--api-key-env <API_KEY_ENV>` | — | — | Name of the environment variable holding the provider's API key. Required; the key is never taken from the command line. |

### `sf server set-price`

Sets the price of a model, used to turn token counts into cost. Prices are in US dollars per million tokens.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--database-url <DATABASE_URL>` | `SF_DATABASE_URL` | — | Postgres connection URL. Required. |
| `--kind <KIND>` | — | — | Wire protocol of the provider: `anthropic`, `openai` or `openai-compatible`. Required. |
| `--model <MODEL>` | — | — | Model name as the provider knows it. Required. |
| `--input <INPUT>` | — | — | Dollars per million uncached input tokens. Required, non-negative. |
| `--cached-input <CACHED_INPUT>` | — | `0` | Dollars per million cached input tokens. Non-negative. |
| `--output <OUTPUT>` | — | — | Dollars per million output tokens. Required, non-negative. |

### `sf server grant-credit`

Adds or removes prepaid credit for an org. Usage on a platform-wide provider deducts credit; an org with its own enabled provider is not blocked by a zero balance.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--database-url <DATABASE_URL>` | `SF_DATABASE_URL` | — | Postgres connection URL. Required. |
| `--org <ORG>` | — | — | Org slug. Required. |
| `--dollars <DOLLARS>` | — | — | Amount in US dollars; negative values remove credit. Required. |

### `sf server set-password`

Sets a user's sign-in password for email/password authentication (`POST /v1/auth/login`). Passwords must be at least 10 characters long. The web UI signs in with an API key.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--database-url <DATABASE_URL>` | `SF_DATABASE_URL` | — | Postgres connection URL. Required. |
| `--email <EMAIL>` | — | — | Email of the user whose password to set. Required. |
| `--password-env <PASSWORD_ENV>` | — | — | Name of the environment variable holding the password. Required; the password is never taken from the command line. |

### `sf server voice-model`

Downloads and verifies the pinned speech model files used for browser voice dictation. Neither command needs the database or secret key. By default files live under `<data-dir>/voice/<model-id>/<revision>/`; with `--voice-model-dir` or `SF_VOICE_MODEL_DIR` the manifest's files are read directly from that directory.

#### `sf server voice-model fetch`

Downloads each manifest file that is missing or invalid, checking its size and SHA-256. Each file is streamed to a `.part` file in the destination directory and renamed on success; redirects are followed, the connect timeout is 30 seconds, and a failed run exits non-zero leaving already verified files in place. Ends with `speech model installed in <directory>`.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--data-dir <DATA_DIR>` | `SF_DATA_DIR` | `.sf/data` | Directory for artifacts and large tool output; the voice model lives under `<data-dir>/voice` unless `--voice-model-dir` is set. |
| `--voice-model-dir <VOICE_MODEL_DIR>` | `SF_VOICE_MODEL_DIR` | `<data-dir>/voice` | Directory holding voice model files. With this flag or variable the manifest's files are downloaded directly into the directory. |
| `--source <SOURCE>` | `SF_VOICE_MODEL_SOURCE` | `https://huggingface.co/<repository>/resolve/<revision>` | Base URL to download from; each file is fetched from `<source>/<file name>`. Only `http://` and `https://` are accepted. |

#### `sf server voice-model verify`

Hashes every manifest file in place and prints one line per file: `<name>: ok`, `<name>: missing`, `<name>: wrong size` or `<name>: wrong hash`. Exits non-zero unless all files are `ok`.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--data-dir <DATA_DIR>` | `SF_DATA_DIR` | `.sf/data` | Directory for artifacts and large tool output; the voice model lives under `<data-dir>/voice` unless `--voice-model-dir` is set. |
| `--voice-model-dir <VOICE_MODEL_DIR>` | `SF_VOICE_MODEL_DIR` | `<data-dir>/voice` | Directory holding voice model files. With this flag or variable the manifest's files are read directly from the directory. |

## `sf-node`

Runs computers for a control plane. The node dials out to the control plane; it never accepts inbound connections.

| Flag | Environment | Default | Description |
|---|---|---|---|
| `--url <URL>` | `SF_NODE_URL` | — | WebSocket URL of the control plane node link, for example `ws://127.0.0.1:8080/v1/node/connect`. Required. |
| `--join-token <JOIN_TOKEN>` | `SF_NODE_JOIN_TOKEN` | — | One-time join token for first registration. After the first registration the node uses the identity saved in `--state-dir`; the token is single-use. |
| `--state-dir <STATE_DIR>` | `SF_NODE_STATE_DIR` | — | Directory for persistent node state: `identity.json` and per-computer state under `vms/`. Required. Keep it short: Firecracker's Unix sockets are created under this directory and Unix socket paths are limited to about 108 bytes. |
| `--label <KEY=VALUE>` | — | — | Label advertised to the scheduler, as `key=value`. Repeatable. |
| `--backend <BACKEND>` | `SF_NODE_BACKEND` | `firecracker` | Compute backend: `firecracker` or `fake`. `fake` is the in-memory test backend and does not boot microVMs or run guests. |
| `--firecracker-bin <FIRECRACKER_BIN>` | `SF_NODE_FIRECRACKER_BIN` | `firecracker` | Path to the `firecracker` binary; resolved on `PATH` when it has no directory. |
| `--kernel <KERNEL>` | `SF_NODE_KERNEL` | — | Path to the guest kernel image. Required for the `firecracker` backend. |
| `--rootfs <ROOTFS>` | `SF_NODE_ROOTFS` | — | Path to the base root filesystem image. Required for the `firecracker` backend. |
| `--resize2fs-bin <RESIZE2FS_BIN>` | `SF_NODE_RESIZE2FS_BIN` | `PATH` lookup | Path to the `resize2fs` binary. |
| `--e2fsck-bin <E2FSCK_BIN>` | `SF_NODE_E2FSCK_BIN` | `PATH` lookup | Path to the `e2fsck` binary. |
| `--vcpus <VCPUS>` | `SF_NODE_VCPUS` | host CPU count | Total vCPUs advertised to the scheduler. |
| `--memory-mib <MEMORY_MIB>` | `SF_NODE_MEMORY_MIB` | 75% of `MemTotal` | Total memory in MiB advertised to the scheduler. |
| `--disk-gib <DISK_GIB>` | `SF_NODE_DISK_GIB` | `50` | Total disk in GiB advertised to the scheduler. |
| `--suspend-busy-window-secs <SECS>` | `SF_NODE_SUSPEND_BUSY_WINDOW_SECS` | `60` | Seconds of background Firecracker CPU samples compared before allowing a suspend; `0` skips the check. |
| `--suspend-busy-cpu-millis <MILLIS>` | `SF_NODE_SUSPEND_BUSY_CPU_MILLIS` | `3000` | Maximum Firecracker CPU milliseconds allowed over the busy window of background samples before a suspend is refused as `computer busy`. |
| `--free-page-reporting <true\|false>` | `SF_NODE_FREE_PAGE_REPORTING` | `true` | Configure the virtio-balloon device with free page reporting on every cold boot, so freed guest pages are returned to the host. On by default; pass `false` or set `SF_NODE_FREE_PAGE_REPORTING=false` to turn it off. The device state is restored from snapshots, so resume does not make a balloon call and keeps the setting the computer booted with. |
| `--stop-computers-on-exit` | `SF_NODE_STOP_COMPUTERS_ON_EXIT` | off | Stop every computer when the node exits on Ctrl-C or `SIGTERM` instead of leaving its microVMs running for the next node process to adopt. Development and test stacks pass it; services use the default. |

`RUST_LOG` controls the tracing filter and defaults to `info`. `sf-node` stops cleanly on Ctrl-C or `SIGTERM`. With `--stop-computers-on-exit` set, it stops every microVM before exiting. Without it, it flushes pending secret use counts, writes its inventory, detaches from its computers and exits, leaving the Firecracker microVMs running so the next `sf-node` process on the same state directory adopts them. A service uses the default; a development or test stack passes `--stop-computers-on-exit`.

A systemd unit for the node sets `KillMode=process`:

```ini
[Unit]
Description=Software Factories node agent
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/sf-node --url ws://127.0.0.1:8080/v1/node/connect --state-dir /var/lib/sf-node
Restart=always
KillMode=process

[Install]
WantedBy=multi-user.target
```

The unit sets `KillMode=process` because systemd's default `KillMode=control-group` kills every process in the unit's cgroup when the service stops or restarts, including the microVMs the node leaves running.
