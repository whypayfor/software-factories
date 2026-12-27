# Audit log

The control plane records security-relevant actions in an append-only `audit_events` table. Every event is attributable to a user, service account, agent (`agent`), the control plane itself (`system`) or an `sf server` command (`cli`), and carries the credential used (`api_key`, `login_token` or `cli`), the client IP and user agent for HTTP requests, and non-secret detail. An agent actor is identified by its session id and records the principal it acts for as `on_behalf_of`.

Events are written in the same database transaction as the change when the change is a database write. Failed and refused actions that matter for security are recorded with `"outcome": "failed"` or `"outcome": "denied"` in `detail`.

Audit detail never contains secrets, tokens, API keys, password hashes, prompt text, file contents or command output. It carries identifiers, names, sizes, counts and non-secret settings only.

## Reading

`GET /v1/audit` returns the caller's org's events newest first. It requires the `audit.view` permission (`sf_core::authz::Permission::AuditView`), held by Owners. Reading and exporting are themselves recorded as `audit.read` and `audit.exported`, once per request.

Filters are query parameters:

| Filter | Meaning |
|---|---|
| `actor` | A user, service account or session id, or an actor kind (`user`, `service_account`, `agent`, `system`, `cli`). |
| `actor_kind` | An actor kind such as `agent` or `user`. |
| `on_behalf_of` | A user or service account id the actor acted for. |
| `include_agents` | Include agent events in list results. |
| `action` | An exact action such as `provider.created`, or an area wildcard such as `provider.*`. |
| `target` | An exact target string. |
| `session` | A session id; matches events linked to that session. |
| `computer` | A computer id; matches events linked to that computer. |
| `since` | Earliest timestamp, inclusive, RFC 3339. |
| `until` | Latest timestamp, inclusive, RFC 3339. |
| `limit` | Page size, default 100, maximum 500. |
| `cursor` | `next_cursor` from the previous page. |

`GET /v1/audit` excludes agent events by default so the human trail stays readable. Agent events are included when `include_agents=true`, or when an agent-specific filter is given (`actor_kind=agent`, `on_behalf_of`, an `agent.*` action, `actor=agent`, or a session, computer or session-actor filter). `GET /v1/audit/export` includes every event unless a filter excludes them.

Each page is `{"events": [...], "next_cursor": "..."}`; `next_cursor` is `null` on the last page. Each event is:

```json
{
  "id": 42,
  "ts": "2026-01-01T00:00:00Z",
  "actor": {"kind": "user", "id": "usr_...", "display": "Owner"},
  "on_behalf_of": null,
  "credential": {"kind": "api_key", "id": "key_..."},
  "action": "provider.created",
  "target": "prov_...",
  "detail": {"name": "openrouter", "kind": "openai_compatible", "base_url": null, "enabled": true, "models": ["m1"], "api_key": "set"},
  "ip": "127.0.0.1",
  "user_agent": "sf/0.0.0"
}
```

Each event also carries its chain fields: `org_id`, `session_id`, `computer_id`, `chain_seq`, `prev_hash` and `hash`. Before an event is sealed, `chain_seq`, `prev_hash` and `hash` are `null`. Once sealed they hold the organisation's sequence number, the previous event's hash and this event's hash, with the hashes as lowercase hexadecimal strings.

`GET /v1/audit/export?format=jsonl` accepts the same filters and streams one JSON object per line with the same shape, including `chain_seq`, `prev_hash` and `hash`, so an exported file can be verified offline. It also requires `audit.view`.

## Append-only and hash chain

`audit_events` is append-only at the database level. A trigger refuses `DELETE` and refuses every `UPDATE` except the one that sets `chain_seq`, `prev_hash` and `hash` from `null`. There is no retention deletion. A control-plane sealer takes unsealed events whose inserting transaction has finished (`xmin` before `pg_snapshot_xmin(pg_current_snapshot())`, so an event from a still-open earlier transaction cannot be skipped and later appear behind sealed rows), in id order, and seals them into one hash chain per organisation (and one chain for events with no organisation). It uses an advisory lock so only one sealer writes at a time across processes. Writers take no lock and never write chain columns. The chain's order is the order of sealing, given by `chain_seq`; it usually follows event ids but need not, because two events whose transactions overlapped can be sealed in either order.

`GET /v1/audit/verify` requires `audit.view` and walks the caller's organisation chain in pages, never loading the whole table. It returns:

```json
{
  "events": 120,
  "sealed": 120,
  "unsealed": 0,
  "first_break": null
}
```

`events` counts all events in the organisation, `sealed` and `unsealed` split them by whether they have been sealed, and `first_break` is `null` or the event id and stored `chain_seq` of the first event whose hash does not match the chain or whose sequence has a gap. An event whose `chain_seq` is not the next number, whose `prev_hash` is not the previous event's hash, or whose recomputed hash differs is a break.

`GET /v1/audit/head` requires `audit.view` and returns `{"chain_seq": N, "hash": "..."}` for the latest sealed event in the caller's organisation, or `{"chain_seq": null, "hash": null}` when nothing is sealed yet.

### Canonical event encoding, version 1

Each event's hash is:

```text
hash = SHA-256(prev_hash_bytes || canonical_event_bytes)
```

`prev_hash_bytes` is the 32 raw bytes of the previous event's `hash` in the same chain. The first event in a chain uses 32 zero bytes (`0000...0000` in hexadecimal) as its `prev_hash`.

`canonical_event_bytes` is the UTF-8 encoding of a compact JSON object with no insignificant whitespace and with object keys sorted recursively by UTF-8 byte order. Strings are JSON-escaped as usual; non-ASCII characters are written as UTF-8. Every stored event column is represented by these fields (chain columns are not part of the input; `prev_hash` is the prefix above):

| Field | Value |
|---|---|
| `v` | The integer `1`. |
| `id` | The event id as a JSON integer. |
| `ts` | UTC timestamp as `YYYY-MM-DDTHH:MM:SS.ffffffZ`, always six fractional digits, microsecond precision. |
| `org_id` | Typed org id (`org_...`) or `null`. |
| `actor` | Object with `kind` (string), `id` (typed id for users, service accounts or agent sessions, otherwise `null`) and `display` (string). |
| `on_behalf_of` | `null`, or an object with `kind` (`user` or `service_account`) and typed `id`. |
| `credential` | `null`, or an object with `kind` (`api_key`, `login_token` or `cli`) and typed `id` (`null` for login tokens and CLI). |
| `action` | Action string such as `session.created`. |
| `target` | Target string. |
| `detail` | The stored JSON detail value, with object keys sorted recursively by the same rule. |
| `ip` | Client IP string or `null`. |
| `user_agent` | Client user agent string or `null`. |
| `session_id` | Typed session id (`ses_...`) or `null`. |
| `computer_id` | Typed computer id (`cmp_...`) or `null`. |

To verify an export file offline, read each JSON line. Unsealed lines (`chain_seq` is `null`) are not part of the chain yet. For sealed lines, drop `chain_seq`, `prev_hash` and `hash`, add `"v": 1`, convert `ts` to the UTC six-microsecond form above, canonicalise the object, and check in `chain_seq` order starting at 1 that `chain_seq` has no gaps, `prev_hash` equals the previous event's `hash` (or 32 zero bytes for the first), and `hash` equals SHA-256 of the raw previous hash bytes followed by the canonical bytes.

Someone who controls the database can disable the trigger and rewrite the whole chain, recomputing every hash. Comparing against a `chain_seq` and `hash` head recorded somewhere outside the system is what detects that. `GET /v1/audit/head` exists so an Owner can record that head elsewhere.

## Activity

`GET /v1/activity?entity=<kind>:<id>` returns the same event shape and pagination as `GET /v1/audit`, restricted to events about one entity, newest first. It accepts `entity`, `include_agents`, `limit` and `cursor`. Agent events are included only with `include_agents=true`.

| Entity | Events included | Who may read |
|---|---|---|
| `user:<id>` | Where the user is the actor or the target. | Holders of `members.manage` and the user themselves. |
| `minion:<id>` | Events targeting the minion, plus events whose actor is its service account. | Anyone who can edit the minion. |
| `computer:<id>` | Events whose target or context computer is that computer. | Anyone who may manage that computer. |
| `session:<id>` | Events whose target or context session is that session. | Anyone who may view that session. |
| `goal:<id>` | Events targeting the goal. | Members of the goal and holders of `goals.manage_all`. |

Anything else, another organisation, or an entity the caller may not read returns 404. Reading activity is recorded as `audit.read` with the entity in the detail, at most once per caller and entity per minute.

The CLI exposes the same filters:

```sh
sf audit list [--actor ACTOR] [--actor-kind KIND]
              [--on-behalf-of PRINCIPAL] [--include-agents]
              [--action ACTION] [--target TARGET]
              [--session SESSION] [--computer COMPUTER] [--entity KIND:ID]
              [--since RFC3339] [--until RFC3339] [--limit N] [--cursor CURSOR]
              [--json]
sf audit export [same filters]
sf audit verify
```

`sf audit list` prints a table, or the raw JSON response with `--json`. `--entity KIND:ID` uses `GET /v1/activity` instead of the full audit log. `sf audit export` writes JSON Lines to standard output. `sf audit verify` prints the same counts and `first_break` as `GET /v1/audit/verify` and exits non-zero when the chain has a break.

## Actions

| Action | Target | Detail fields |
|---|---|---|
| `auth.login` | user id | `org` (slug). |
| `auth.login_failed` | user id, or the email when no user matches | `outcome` (`failed`), `reason` (`invalid_credentials`, `org_required` or `too_many_attempts`). |
| `auth.logout` | user or service account id | none. |
| `auth.password_set` | user id | `email`. |
| `api_key.created` | API key id | `name`, `owner_kind`, `owner_id`, `scopes`, `expires_at`. Never the key string. |
| `api_key.revoked` | API key id | `name`. |
| `provider.created` | provider id | `name`, `kind`, `base_url`, `enabled`, `models`, `api_key` (`set`). Never the credential. |
| `provider.updated` | provider id | Only the changed fields: `enabled`, `api_key` (`changed`), `models`. |
| `provider.deleted` | provider id | `name`, `kind`. |
| `provider.access_updated` | provider id | `before` and `after`, each with `all_orgs` and `orgs` (`org_id`, `models`: null for every model). Recorded on the instance chain. |
| `provider.tested` | provider id | `ok`; on failure also `outcome` (`failed`). |
| `price.set` | model name | `kind`, `model`, `input_micros_per_mtok`, `cached_input_micros_per_mtok`, `output_micros_per_mtok`. |
| `secret.created` | secret id | `name`, `owner_kind`, `owner_id`, `hosts`, `injection`. Never the value. |
| `secret.updated` | secret id | `changed`: the changed fields among `value`, `hosts` and `injection`. Never the value. |
| `secret.deleted` | secret id | `name`, `owner_kind`, `owner_id`. |
| `secret.delivered` | computer id | `computer_id`, `secrets` (delivered rule names), `node_id`, and `dropped` (secret names dropped because a GitHub App token replaces them on a goal computer, when any). Never values. |
| `secret.used` | secret id | `computer_id`, `session_id` (string or null), `name`, `host`, `count`. Never values. |
| `memory.created` | memory id | `memory_id`, `scope`. Never the memory text. |
| `memory.updated` | memory id | `memory_id`, `scope`. Never the memory text. |
| `memory.deleted` | memory id | `memory_id`, `scope`. Never the memory text. |
| `memories.exported` | user id for personal memories, org id for organisation memories | `scope` (`user` or `organisation`), `count`. Never the memory text. |
| `memories.deleted_all` | user id for personal memories, org id for organisation memories | `scope` (`user` or `organisation`), `count`. Never the memory text. |
| `memories.organisation_setting_updated` | org id | `enabled`. Written only when the value changes. |
| `memories.digest_setting_updated` | org id | `enabled`, `model`. Written only when the value changes, including when three consecutive failed runs turn the digest off. |
| `memories.digest_run_started` | org id | `run_id`, `trigger` (`schedule` or `manual`). |
| `memories.digest_published` | org id | `run_id`, `count`. Never the memory text. |
| `credit.granted` | org id | `delta_micros`, `before_micros`, `after_micros`. |
| `session.created` | session id | `model`, `computer_id`, `spend_cap_micros`, `existing_computer`, `manifest_requested_sha256`, and `requested_by` when it runs as a minion. Never the instructions text. |
| `session.cancelled` | session id | none. |
| `session.ended` | session id | `status`, `reason` (string or null). |
| `session.environment_changed` | session id | `keys`: sorted names of the resolved manifest fields that differed on a later start. |
| `approval.decided` | approval id | `allowed`, `decision` (`allowed` or `denied`). |
| `agent.run_started` | computer id | `run_id`, `seq`. |
| `agent.run_ended` | computer id | `run_id`, `seq`, `stop_reason`, `cost_micros`, `input_tokens`, `cached_input_tokens`, `output_tokens`. Totals cover the run's model calls. |
| `agent.tool_call` | computer id | `kind` (`execute`, `edit`, `read`, …), `title` (truncated to 2 KiB), `status`, `tool_call_id`, `seq`, `run_id`; for edits also `path`, `added_lines`, `removed_lines` computed from the diff. Never the tool output, file contents or diff text. |
| `computer.created` | computer id | `image`, `resources` (`vcpus`, `memory_mib`, `disk_gib`), `lifetime`, `egress_default`, `allow_hosts_count`, `deny_hosts_count`, `env_names` (names only, never values), and `requested_by` when it runs as a minion. |
| `computer.started` | computer id | none. |
| `computer.resumed` | computer id | `duration_ms`, `trigger` (`prompt`, `tunnel`, `files` or `goal_agent_start`). |
| `computer.suspended` | computer id | `idle_secs`, `duration_ms`. |
| `computer.stopped` | computer id | `mode` (`pause`, `suspend`, `shutdown` or `kill`). |
| `computer.deleted` | computer id | none, or `reason` (`ttl_expired` or `session_ended`) when reaped. |
| `computer.failed` | computer id | `reason`. |
| `computer.exec_opened` | computer id | `argv`: each argument truncated to 200 characters and the whole argv to 2 KiB. Standard input is never recorded. |
| `computer.terminal_opened` | computer id | `argv` for the terminal command, truncated like exec. Nothing typed into the terminal is recorded. |
| `computer.file_read` | computer id | `path`, `size`. Never file contents. |
| `computer.file_written` | computer id | `path`, `size`. Never file contents. |
| `computer.file_deleted` | computer id | `path`. |
| `computer.files_listed` | computer id | `path`. |
| `node.join_token_created` | pool id | `pool_id`, `org_id`, `ttl_seconds`. Never the token. |
| `node.registered` | node id | `pool_id`, `agent_version`. |
| `node.connected` | node id | none. |
| `node.disconnected` | node id | none. |
| `node.computers_reconciled` | node id | `reported`, `failed`, `destroyed`, `updated` counts. |
| `personal_node.join_token_created` | user id | `pool_id`, `ttl_seconds`. Never the token. |
| `personal_node.preference_updated` | user id | `pool_id`, `preferred`. Written only when the value changes. |
| `personal_node.removed` | user id | `pool_id`, `nodes_removed`. |
| `instance.bootstrapped` | org id | `admin_email`, `org`, `project`. Never the API key or join token. |
| `instance.voice_updated` | `instance` | `enabled`. Written only when the value changes. |
| `instance.memories_updated` | `instance` | `enabled`. Written only when the value changes. |
| `instance.personal_nodes_updated` | `instance` | `enabled`. Written only when the value changes. |
| `audit.read` | org id | `filters`, `count`; for activity reads, `entity`. |
| `audit.exported` | org id | `filters`, `format` (`jsonl`). |
| `member.invited` | invite id | `email`, `role`. Never the invite token. |
| `member.invite_revoked` | invite id | none. |
| `member.joined` | user id | `invite`, `role`. |
| `member.role_changed` | user id | `previous`, `role`. |
| `member.removed` | user id | none. |
| `team.created` | team id | `name`. |
| `team.renamed` | team id | `name`. |
| `team.deleted` | team id | none. |
| `team.member_added` | team id | `user`. |
| `team.member_removed` | team id | `user`. |
| `role_binding.set` | role binding id | `subject` (`kind`, `id`), `scope` (`kind`, `id`), `role`. |
| `role_binding.removed` | role binding id | `subject` (`kind`, `id`), `scope` (`kind`, `id`), `role`. |
| `service_account.created` | service account id | `name`. |
| `service_account.updated` | service account id | `name`, or `change` (`api_key.created` or `api_key.revoked`) with `api_key` and, on creation, `name`. Never the key. |
| `service_account.deleted` | service account id | none. |
| `minion.created` | minion id | `name`, `description`, `default_model`, `computer`, `locked`, `service_account_id`. Never the instructions text. |
| `minion.updated` | minion id | `changed` (changed field names among `name`, `description`, `default_model`, `instructions`, `computer`, `locked`), plus `before` and `after` values for `name`, `default_model` and `locked` when they changed. Never the instructions text. |
| `minion.deleted` | minion id | none. |
| `minion.access_granted` | minion id | `subject_kind`, `subject_id`. |
| `minion.access_revoked` | minion id | `subject_kind`, `subject_id`. |
| `minion.editor_added` | minion id | `user`. |
| `minion.editor_removed` | minion id | `user`. |
| `project.created` | project id | `slug`, `name`. |
| `project.renamed` | project id | `slug`, `name`. |
| `project.archived` | project id | `slug`. |
| `goal.created` | goal id | `name`, `visibility`, `minion_id`, `image`, `orchestrator_model`, `default_placement`, `max_agents`, `max_cost_micros`. Never the instructions text. |
| `goal.updated` | goal id | `changed` (changed field names among `name`, `status`, `default_placement`, `max_agents`, `max_cost_micros`, `image`, `orchestrator_model`), plus `before` and `after` values for the changed fields. |
| `goal.member_added` | goal id | `user`. |
| `goal.member_removed` | goal id | `user`. |
| `goal.task_created` | goal id | `task_id`, `number`, `title`. |
| `goal.task_updated` | goal id | `task_id`, `number`, `changed` (changed field names among `title`, `description`, `status`, `result`, `depends_on`, `position`). |
| `goal.agent_started` | goal id | `session_id`, `model`, `placement`, `task_number`. Never the prompt or instructions text. |
| `goal_file.written` | goal id | `path`, `size`, `version`. Never file contents. High-volume: agent events are hidden unless `include_agents=true`. |
| `goal_file.deleted` | goal id | `path`. High-volume: agent events are hidden unless `include_agents=true`. |
| `goal_file.renamed` | goal id | `from`, `to`. High-volume: agent events are hidden unless `include_agents=true`. |
| `goal_file.downloaded` | goal id | `path`, `size`. People through the web API only; agent reads are not recorded. |
| `github.app_created` | GitHub App id | `app_id`, `slug`, `web_url`, `api_url`. Never the private key, client secret or webhook secret. |
| `github.app_removed` | GitHub App id | `app_id`, `slug`. Never the private key, client secret or webhook secret. |
| `github.installation_linked` | installation id | `org_id`, `account_id`, `account_login`, `account_kind`. |
| `github.installation_unlinked` | installation id | `account_id`, `account_login`, `account_kind`. |
| `github.link_refused` | org id, or `github` when no org is known | `reason`, `org_id`, `installation_id`. Never user tokens or installation tokens. |
| `goal.message_posted` | goal id | `author`, `length`. Never the message text. |
| `goal.orchestrator_started` | goal id | `session_id`, `model`. |
| `goal.run_started` | goal id | `run_id`, `number`, `schedule_id`, `trigger`. Never the summary or report. |
| `goal.run_ended` | goal id | `run_id`, `number`, `status`, `cost_micros`. Never the summary or report. |
| `goal.schedule_created` | goal id | `schedule_id`, `title`, `cron`, `github` (the `repository` and `events` object, or null), `created_via` (`person` or `orchestrator`), `webhook_enabled`. Never the prompt text or webhook token. |
| `goal.schedule_updated` | goal id | `schedule_id`, `changed` (changed field names among `title`, `cron`, `prompt`, `enabled`, `webhook`, `github`), `github` (the `repository` and `events` object, or null), `webhook_enabled`. Never the prompt text or webhook token. |
| `goal.schedule_deleted` | goal id | `schedule_id`. |
| `goal.schedule_disabled` | goal id | `schedule_id`, `reason` (`user`, `goal_archived`, `repeated_failures` or `owner_inactive`). |
| `goal.schedule_webhook_rotated` | goal id | `schedule_id`. Never the webhook token. |
| `github.token_issued` | installation id | `installation_id`, `permissions`, `expires_at`, and `repositories` for a repository-scoped pull request or issue token. Never the token. |
| `pull_request.opened` | goal id | `pull_request_id`, `repository`, `number`, `head`, `base`, `task`, `url`, `existing`. Never the token or body. |
| `pull_request.open_refused` | goal id | `reason` (a refusal code, or GitHub's refusal message), `repository`, `head`, `task`; when a GitHub call refused after recording, also `pull_request_id`; when `reason` is `protected_paths`, also `head_sha` and `files` (`path`, `previous_path`, `removed`, `additions`, `deletions`). Never the token or diff contents. |
| `pull_request.protected_paths_hit` | goal id | `pull_request_id` and `number` when known, `repository`, `head`, `head_sha`, `on_match`, `outcome` (`draft`, `denied`, `commented` or `unchanged`), `task`, `files` (each with `path`, `previous_path`, `removed`, `additions`, `deletions`). Never diff contents. |
| `github.protected_paths_updated` | org id | `rules` (`pattern`, `allow_additions`), `on_match`, `is_default`. Written only when the organisation's setting changes. |
| `pull_request.outcome_unknown` | goal id | `pull_request_id`, `request_id`, `repository`, `head`, `task`, `error`. Never the token or body. |
| `pull_request.reconciled` | goal id | `pull_request_id`, `request_id`, `repository`, `task`, `outcome` (`found` or `not_found`), plus `number` when found and `reason` when not found. |
| `github.issue_created` | goal id | `repository`, `number`, `url`, `goal`, and `task` when known. Never the token or body. |
| `github.issue_commented` | goal id | `repository`, `number`, `url`, `goal`, and `task` when known. Never the token or body. |
| `github.issue_refused` | goal id | `reason`, `repository`. Never the token. |

Schedule firing outcomes are recorded in `goal_schedule_runs`; each run opened and ended by a firing or goal change is recorded as `goal.run_started` and `goal.run_ended`, never with the run's summary or report. Schedule creation, updates, deletion and disabling are recorded in `audit_events`.

Agent audit events use actor kind `agent`, actor id set to the session id, `on_behalf_of` set to the principal the session runs as, and target set to the computer. `agent.tool_call` is written once per tool call id when its status first becomes terminal (`completed` or `failed`), in the same transaction as the event append. `agent.model_call` is not recorded per call because usage is already in the usage ledger and summarised on `agent.run_ended`. Earlier transcript events are not backfilled.

Goal board tool calls that change state use the same actions as the HTTP API (`goal.task_created`, `goal.task_updated`, `goal.agent_started`, `session.cancelled`) with actor kind `agent`, the calling session id as actor and its session and computer in the context. Limit and policy refusals from `agent_start` are recorded as denied with the same actor. A `tools/call` itself is visible through the `agent.tool_call` event already written by the guest.

Permission refusals on audited routes record the same action with `detail.outcome = "denied"` and `detail.reason`. `provider.tested` failures and failed sign-ins record `outcome = "failed"`. `sf server` commands that change state (`bootstrap`, `create-join-token`, `add-provider`, `set-price`, `grant-credit`, `set-password`) record with actor `cli` and credential `cli`.
