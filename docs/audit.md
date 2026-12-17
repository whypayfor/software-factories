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

`GET /v1/audit/export?format=jsonl` accepts the same filters and streams one JSON object per line with the same shape. It also requires `audit.view`.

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
```

`sf audit list` prints a table, or the raw JSON response with `--json`. `--entity KIND:ID` uses `GET /v1/activity` instead of the full audit log. `sf audit export` writes JSON Lines to standard output.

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
| `provider.tested` | provider id | `ok`; on failure also `outcome` (`failed`). |
| `price.set` | model name | `kind`, `model`, `input_micros_per_mtok`, `cached_input_micros_per_mtok`, `output_micros_per_mtok`. |
| `secret.created` | secret id | `name`, `owner_kind`, `owner_id`, `hosts`, `injection`. Never the value. |
| `secret.updated` | secret id | `changed`: the changed fields among `value`, `hosts` and `injection`. Never the value. |
| `secret.deleted` | secret id | `name`, `owner_kind`, `owner_id`. |
| `secret.delivered` | computer id | `computer_id`, `secrets` (delivered rule names), `node_id`, and `dropped` (secret names dropped because a GitHub App token replaces them on a goal computer, when any). Never values. |
| `secret.used` | secret id | `computer_id`, `session_id` (string or null), `name`, `host`, `count`. Never values. |
| `credit.granted` | org id | `delta_micros`, `before_micros`, `after_micros`. |
| `session.created` | session id | `model`, `computer_id`, `spend_cap_micros`, `existing_computer`, and `requested_by` when it runs as a minion. Never the instructions text. |
| `session.cancelled` | session id | none. |
| `session.ended` | session id | `status`, `reason` (string or null). |
| `approval.decided` | approval id | `allowed`, `decision` (`allowed` or `denied`). |
| `agent.run_started` | computer id | `run_id`, `seq`. |
| `agent.run_ended` | computer id | `run_id`, `seq`, `stop_reason`, `cost_micros`, `input_tokens`, `cached_input_tokens`, `output_tokens`. Totals cover the run's model calls. |
| `agent.tool_call` | computer id | `kind` (`execute`, `edit`, `read`, …), `title` (truncated to 2 KiB), `status`, `tool_call_id`, `seq`, `run_id`; for edits also `path`, `added_lines`, `removed_lines` computed from the diff. Never the tool output, file contents or diff text. |
| `computer.created` | computer id | `image`, `resources` (`vcpus`, `memory_mib`, `disk_gib`), `lifetime`, `egress_default`, `allow_hosts_count`, `deny_hosts_count`, `env_names` (names only, never values), and `requested_by` when it runs as a minion. |
| `computer.started` | computer id | none. |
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
| `instance.bootstrapped` | org id | `admin_email`, `org`, `project`. Never the API key or join token. |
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
| `github.installation_linked` | installation id | `org_id`, `account_id`, `account_login`, `account_kind`. |
| `github.installation_unlinked` | installation id | `account_id`, `account_login`, `account_kind`. |
| `github.link_refused` | org id, or `github` when no org is known | `reason`, `org_id`, `installation_id`. Never user tokens or installation tokens. |
| `goal.message_posted` | goal id | `author`, `length`. Never the message text. |
| `goal.orchestrator_started` | goal id | `session_id`, `model`. |
| `github.token_issued` | installation id | `installation_id`, `permissions`, `expires_at`. Never the token. |

Agent audit events use actor kind `agent`, actor id set to the session id, `on_behalf_of` set to the principal the session runs as, and target set to the computer. `agent.tool_call` is written once per tool call id when its status first becomes terminal (`completed` or `failed`), in the same transaction as the event append. `agent.model_call` is not recorded per call because usage is already in the usage ledger and summarised on `agent.run_ended`. Earlier transcript events are not backfilled.

Goal board tool calls that change state use the same actions as the HTTP API (`goal.task_created`, `goal.task_updated`, `goal.agent_started`, `session.cancelled`) with actor kind `agent`, the calling session id as actor and its session and computer in the context. Limit and policy refusals from `agent_start` are recorded as denied with the same actor. A `tools/call` itself is visible through the `agent.tool_call` event already written by the guest.

Permission refusals on audited routes record the same action with `detail.outcome = "denied"` and `detail.reason`. `provider.tested` failures and failed sign-ins record `outcome = "failed"`. `sf server` commands that change state (`bootstrap`, `create-join-token`, `add-provider`, `set-price`, `grant-credit`, `set-password`) record with actor `cli` and credential `cli`.
