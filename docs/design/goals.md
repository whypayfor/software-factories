# Goals

How goals work behind the [goal page](frontend.md). Decisions 30 to 34 and 42 in [decisions.md](../decisions.md) are the short form.

## The shape

```text
People ── one shared thread ──► Orchestrator (a session)
                                     │ tools, each call checked by the server
                                     ▼
                          Board in the control plane
                 tasks · agents · pull requests · limits · spend
                                     │ starts and stops
                                     ▼
                         Agents (sessions, one task each)
```

The orchestrator is an agent that people talk to. It decides what to do, but it holds no state of its own: tasks, agents and pull requests are records in the control plane, and the orchestrator's tools are requests to change them. The server checks every request against the goal's limits and writes the audit log. A restarted orchestrator reads the board and carries on. People can change the board directly too.

A goal has at most one live orchestrator, a session with `goal_role = 'orchestrator'`. The first message to the goal thread creates it, and the next message after it ended or failed creates a new one. It runs as the goal runs, on the goal's shared computer in `/workspace/orchestrator`, with its own working directory. Its model is the goal's `orchestrator_model` when set, otherwise the minion's default model for a shared goal or the first available model for a private goal; if none can be resolved the message is refused with a reason. The server writes its standing brief and appends the minion's instructions. The orchestrator does not count towards `max_agents`, is not ended by the 30 minute idle rule, and its cost counts towards the goal's spend cap. When a goal becomes `done` or `archived`, the server ends its orchestrator and every live agent and discards undelivered wake-ups.

Every model named anywhere a session is created, or on a goal's orchestrator, must be one the organisation can use right now, matching `GET /v1/models`. Before checking, a leading `sf/` and a trailing `#variant` are dropped. An unknown model is refused with a message listing up to ten valid ids. A goal agent started without a model uses the minion's default model when there is one, then for the tool the calling orchestrator's model and for the HTTP route the goal's `orchestrator_model` or the default a plain chat gets. Goal agents get a short server-written brief before the minion's and caller's instructions: they work on one task (named by number and title when tied), push their branch, call `pull_request_open` and put the link in their `task_report` result, report `in_review` or `done` with a short result or `blocked` with a reason or question, and do not start other agents. The orchestrator's brief tells it that agents push a branch and call `pull_request_open`, that a task whose work is a code change is done when its pull request is merged or the people in the thread say so, to leave `model` out of `agent_start` unless there is a reason to choose another, and to wait for the `[board update]` after starting or messaging an agent instead of checking on it.

## Records

| Record | What it is |
|---|---|
| Goal | Name, project, private or shared, the minion it runs as (shared only), status, image, limits (agents at once, spend), default placement. |
| Member | A person on the goal. A private goal has exactly one, its creator. |
| Task | Numbered per goal (`T-1`). Title, description, status, the tasks it depends on, the agent working on it, and the result the agent handed back. |
| Run | One numbered firing of the goal's schedules. Title, schedule, trigger (`schedule`, `manual`, `webhook` or `github`), status (`running`, `done`, `needs_person`, `unfinished`, `limit_reached`), one-line summary, Markdown report, start and end cost, and the tasks created while it was open. |
| Agent | A session that belongs to the goal, as `orchestrator` or `agent`, optionally tied to one task. |
| Pull request | Repository, number, branch, state (`opening`, `unknown`, `open`, `closed`, `merged` or `failed`), draft flag, checks, review, the task, the agent that opened it, the request id and request kept for an unknown outcome, and an error sentence once failed. Created by the server on an agent's request. |
| File | An object in the goal's file store. |

Task status: `todo`, `in_progress`, `blocked`, `in_review`, `done`, `cancelled`.

Goal status: `active`, `paused` (no new agents start, running ones finish their turn), `done`, `archived`.

## Who it runs as

A private goal runs as its creator. A shared goal runs as its minion: every session and computer of the goal is created by the minion's service account, with the person who asked recorded next to it. The goal's creator must be allowed to use the minion.

## Where agents run

Chosen for each agent, by the person or the orchestrator that starts it; the goal sets the default.

| Placement | What happens | Good for |
|---|---|---|
| `fresh` | A new computer for this agent, destroyed when the agent ends. | Isolation, risky or heavy work, anything that changes system state. |
| `shared` | The goal's shared computer, created on first use and kept while the goal is active. The agent gets its own working directory. | Fast starts, small tasks, agents that read each other's work in progress. |

## Environment

A goal names a prebuilt image (the default image when it names none). There is no build step and no setup script. The orchestrator decides which repositories to work on and tells each agent; an agent clones what it needs. The repositories it can reach are those the organisation's GitHub App installation covers.

## Limits

Enforced by the server on every request, whoever makes it:

- agents running at once (default 5), including idle agents;
- total spend of the goal's sessions, when set;
- spend of each run while it is open (`max_run_cost_micros`), when set;
- the minion's and organisation's budgets, as for any session.

A request over a limit is refused with a reason the orchestrator can read and act on.

## Runs

A repeating goal is a goal with schedules; each delivered firing is a run and the previous run's summary is the orchestrator's memory between runs. A delivered firing opens a numbered run unless one is open: if the open run still has work going on (a live non-orchestrator agent that is not idle, an orchestrator that is running, or an undelivered wake-up), a `schedule` or `manual` firing is skipped as `skipped_running` without counting as a miss while a `webhook` or `github` firing joins the open run; an open run with nothing going on is closed `unfinished` before the new run opens. Skipped and failed firings open and close nothing. Every task created while a run is open carries its run id and never changes later. The orchestrator calls `run_finish` with a one-line summary of 1–200 characters, a Markdown report of up to 20,000 characters and a `needs_person` flag, closing the run `done` or `needs_person`; credentials are refused in both texts. After its `[schedule "…"]` tag, the opening message says `Run <number>.` and, when an earlier finished run exists, `Previous run (<number>, <date>): <summary>`. A run's cost is the goal's total session cost minus its start cost, so it includes the orchestrator; when an open run reaches `max_run_cost_micros`, agent starts are refused and the 15-second schedule loop stops the goal's live agents, cancels the orchestrator's current turn and closes the run `limit_reached` with the summary `Stopped at the limit of $X`, leaving the goal active. Until the next run opens or a person writes in the thread, the orchestrator may not start or message agents. Setting the goal `done` or `archived` closes its open run `unfinished`; pausing leaves it open. `board_read` reports the open run with its cost and limit, up to five finished runs, and each task's run number. `GET /v1/goals/{id}/runs` pages runs newest first and `GET /v1/goals/{id}/runs/{number}` returns one with its report and tasks; goal responses carry `current_run`, `run_count` and `next_run_at`, and task responses carry `run_number`.

## Agent lifetime

A goal agent does not end when its turn finishes. It stays idle and keeps its slot until it is stopped (`agent_stop`, the session cancel route or another stop), fails, or has been idle for 30 minutes, when the server ends it as `completed`. A fresh computer is destroyed 12 hours after it was created even if its agent is still working. A task whose agent is stopped by the orchestrator or by a person with the cancel route keeps its status; only an agent that fails or ends on the idle limit moves an `in_progress` task, to `blocked` or `in_review`. `agent_stop` returns the task's current status. A fresh computer is destroyed when its agent ends. A turn whose model call fails is reported as failed, as is a turn that produced no assistant output and no tool call at all: the transcript gets an error event, the inbox item is `failed`, and the goal wake-up says `turn failed: <reason>`.

## Orchestrator tools

The orchestrator and the goal's agents reach the board through an MCP endpoint on the inference gateway at `<gateway_url origin and prefix>/goal/mcp`, authenticated with the session token they already hold. No new network path and no new credential. It uses JSON-RPC MCP over Streamable HTTP without SSE: `initialize`, `notifications/initialized`, `ping`, `tools/list` and `tools/call`. The guest adds the server to a goal session's OpenCode configuration only when `goal_tools` is set.

| Tool | Orchestrator | Agent |
|---|---|---|
| `board_read`: goal status and limits, tasks and agents | yes | yes |
| `task_create`, `task_update`: create, edit, reorder and cancel tasks | yes | no |
| `agent_start`: start an agent on a task (prompt, model, placement, instructions) | yes | no |
| `agent_message`, `agent_stop`: message or stop an agent | yes | no |
| `run_finish`: close the open run with a summary, Markdown report and `needs_person` flag | yes | no |
| `task_report`: update the status and result of its own task | no | yes |
| `ask_orchestrator`: ask the orchestrator a question | no | yes |
| `pull_request_open`: open a pull request for a pushed branch | yes | yes |
| Ask the people on the goal a question | yes | yes, through the orchestrator |

A tool failure is a successful JSON-RPC response with `isError: true` and a plain sentence the model can act on. Changes go through the same store methods and audit actions as the HTTP API, with the calling session as an `agent` actor; limit refusals are recorded as denied.

## Wake-ups

The server queues a wake-up row in `goal_wakeups` when a goal agent finishes a turn and becomes idle, ends (with how it ended), calls `task_report` or `ask_orchestrator`, when a person changes a task or the goal's status or limits through the HTTP API, when a person sends a message to the goal thread, or when the pull request poller sees a tracked pull request merge, close, change checks to success or failure, or change review to approved or changes requested. A wake-up for an agent the orchestrator itself stopped is not queued. After a successful turn the wake-up carries the agent's last message (truncated to 1,000 characters) after `Last message:`. The task status in a wake-up line is read when the prompt is built, not when the wake-up was queued, so it is never stale. A pull request wake-up says `T-3's pull request owner/repo#12: checks failed`; merging does not change the task's status by itself.

People post messages to `POST /v1/goals/{id}/messages`; the message is stored as a `message` wake-up with its author and limited to 32 KiB. `GET /v1/goals/{id}/thread` returns the goal's orchestrator sessions oldest first and the messages not yet delivered. `POST /v1/goals/{id}/thread/cancel` cancels the orchestrator's current turn without ending the session. Members can read and stream every orchestrator session.

A deliverer sends all undelivered wake-ups of a goal as one prompt to the goal's idle orchestrator session, oldest first. Messages from people arrive prefixed with their name, followed by a `[board update]` list of board wake-ups. They wait while the orchestrator is running a turn and while there is no orchestrator; board updates also wait while the goal is paused, but messages from people are still delivered. Results are truncated to 2,000 characters with a pointer to `board_read`. The wake-ups are marked delivered in the same transaction that records the prompt, so each is delivered once even across restarts and concurrent deliverers. The delivered prompt's stored event records the author of each part.

## GitHub

The instance holds a GitHub App (id and private key, stored encrypted). An organisation installs it on the repositories it wants agents to reach. For goal computers, the control plane mints a short-lived installation token with contents write and read-only metadata, pull requests, checks and statuses, and caches one token per installation in memory only; it is never stored or logged. The node receives it as two rules, the same way as any secret: basic auth with user name `x-access-token` for git over HTTPS on the App's web host, and a bearer `Authorization` header for its API host. The computer never holds the credential. Personal, organisation and minion secrets bound to either host are dropped for goal computers, and the names are recorded in the delivery audit detail.

The control plane refreshes the token when under fifteen minutes remain and re-sends `SetComputerSecrets` to every running goal computer of the organisation; after a restart the next delivery mints a token, and a failed mint is retried with backoff while computers keep their old rules. Unlinking or suspending the installation removes the rules from running goal computers. When a goal computer reaches `Running`, the server writes `/etc/gitconfig` with `user.name = <slug>[bot]`, `user.email = <bot_user_id>+<slug>[bot]@users.noreply.github.com` and an empty `credential.helper`; this is not a credential. Every process the guest starts has `GIT_TERMINAL_PROMPT=0`, so a repository outside the installation fails instead of prompting. `GET /v1/github/repositories` lists the repositories the installation covers in pages for `github.manage` holders and members of a goal.

Agents push branches with plain `git` and call the `pull_request_open` tool; people can call `POST /v1/goals/{id}/pull-requests`. The server checks in order that the organisation has a linked unsuspended installation, that it covers the repository, and that the head branch exists and is not the base (the repository default branch when absent), minting a token scoped to that repository with only `pull_requests: write` for the call. A second request for the same goal, repository and head returns the existing record, as does GitHub's 422 already-exists response after the server fetches the pull request. The body the server sends ends with one line naming the goal and task; agent text is escaped only as the JSON title and body fields.

Decision 35 applies to opening. The server writes the record as `opening` with a request id and what it will send before calling GitHub. A timeout, lost connection after the request was sent or a 5xx leaves it `unknown`; it is never retried, and a new request for the same head returns that record without calling GitHub. A reconciler looks for an open pull request with that head once a minute: found makes it `open` with its number; after two looks not found makes it `failed`, after which a new request may attempt it again. A definite GitHub 4xx refusal other than the 422 already-exists is `failed` at once with GitHub's message, and a refusal before the call records its reason code (`no_installation`, `installation_suspended`, `repository_not_covered`, `head_branch_missing` or `head_equals_base`). The request token is never stored, logged, put in audit detail or returned by any API, and is never given to a computer.

A control-plane poller per installation runs one GraphQL `nodes(ids:)` query every 60 seconds over that installation's tracked open pull requests, reading state, merged, draft, review decision, head commit and the status check rollup; it makes no query when there are none and backs off when `x-ratelimit-remaining` is under 10% of the limit and on errors. A change in merged, closed, checks to failure or success, or review to approved or changes requested updates the record, updates the task's displayed link and queues one wake-up for the orchestrator. `pull_request_open` and `board_read` both include pull requests; `GET /v1/goals/{id}/pull-requests` lists them, `POST /v1/goals/{id}/pull-requests/{pr}/refresh` polls one now, and `sf goals prs <goal>` lists them from the CLI. No webhooks are used.

Protected paths live under `protected_paths` in the organisation's document in `policies`, narrowed by the instance's document when there is one, and are read when a pull request is opened or polled rather than frozen in the session. `ProtectedPaths::recommended()` protects tests by allowing additions only and lint and CI configuration by allowing no change. `GET /v1/github/protected-paths` returns the effective rules, `on_match` and `is_default`; `PUT` replaces the organisation's rules (at most 100 patterns of 1 to 200 characters, no empty pattern or leading `/`) and `DELETE` returns to the recommended rules. Reading needs what `GET /v1/github` needs and writing needs `github.manage`. Before a pull request is recorded as `opening`, after the existing refusals and unless `on_match` is `allow`, the server mints a repository-scoped `contents: read` token and compares `base...head`, encoding branch names. A GitHub error fails the request with a clear message and creates nothing; a file list cut off at 300 files counts as a hit. Under `ask` the server adds a notice with up to 20 hit files, their added and deleted lines and how many more to the body before the footer, opens the pull request as a draft and tells the agent; under `deny` an agent's request is refused with the list and nothing is created, while a person's request through `POST /v1/goals/{id}/pull-requests` becomes a draft instead of being refused. The poller compares again only for open pull requests when the head commit differs from `protected_checked_sha`, and stores the new sha only after a successful comparison, so a failed comparison is retried on the next poll without stopping other pull requests. A new set of hit files gets one comment and one orchestrator wake-up, followed by the stored check; a crash between comment and record at worst repeats one comment. Hits and refusals are audited with paths, line counts and the head commit, never diff contents. Goal pull request responses include `protected_files`.

## Files

Every goal has a file store that outlives its computers, kept in the `BlobStore` (S3-compatible in production). It is mounted in every computer of the goal at `/goal`, and is what the Files tab shows. Agents hand work to each other and to people by writing there.

Metadata lives in Postgres; contents are immutable objects at `goals/{goal_id}/objects/{object_id}`. The same store is reachable through the web API and through the node routes used by the mount. A node only reaches computers it hosts and that belong to a goal, and only the control plane holds bucket credentials.

- **Paths.** Paths are absolute within the goal and `/`-separated, normalised and compared bytewise, so they are case-sensitive. Segments are at most 255 bytes and the whole path at most 4,096 bytes. Empty, `.` and `..` segments and NUL bytes are refused. Parents must already exist and be directories; only a web upload creates missing parents.
- **Consistency.** New contents become visible when the writer commits, never part-way. `create` writes an empty file at once, so `exclusive` create is atomic across computers and claim files work. A reader sees the version it opened. Concurrent writers to one path use last commit wins; nothing merges. File and directory renames are atomic, and a directory cannot be moved into itself. `remove` only deletes a file or an empty directory; files and directories are not deleted recursively.
- **Versions.** Every goal has a version counter. Each create, commit, mkdir, rename and remove takes the next value. A commit may carry a `base_version`, which is recorded but not enforced.
- **Uploads.** Uploads are capped at 5 GiB. Starting an upload checks the declared size against both quotas and returns an upload id with a five-minute presigned PUT URL when the store supports presigning, or a route that streams the bytes to the control plane. Committing verifies the stored object's size (and its SHA-256 when the bytes passed through the server), checks both quotas again, and is idempotent on the upload id: retrying returns the same version. A partial write is never visible; never-committed uploads are garbage-collected after 24 hours.
- **Quotas.** Each goal has a byte quota (default 10 GiB) and an entry quota (default 50,000), changeable through `PATCH /v1/goals/{id}`. Both are checked when an upload begins and again when it commits. Replacing or deleting a file frees its bytes, and deleting an entry frees its entry count. An operation that would exceed a quota is refused.
- **Garbage collection.** Replaced or removed file objects are released and deleted from the blob store after 1 hour, so readers can finish. The row is removed only after the blob is gone.
- **Audit and access.** Members can read and write the goal's files; holders of `goals.view_all` can read and holders of `goals.manage_all` can write; hidden goals answer 404. Changes record `goal_file.written`, `goal_file.deleted` and `goal_file.renamed`; people downloading through the web API also record `goal_file.downloaded`. Agent reads are not recorded. On node writes the caller's session id is recorded as the author only when that session is live on the computer; otherwise the computer is recorded. A web download always streams through the control plane, never redirecting the browser to the bucket. Content is served as an attachment with `X-Content-Type-Options: nosniff` and a safe type, never inline HTML or SVG.
- **Working in `/goal`.** A git checkout must not live in `/goal`: Git writes thousands of small files, rewrites `index` constantly, assumes single-machine lock files, and two computers on one tree would corrupt it. Code moves as pushed branches; `/goal` holds reports, data, artifacts, patches and tarballs.
- **Deleting a goal.** Archiving or deleting a goal does not delete its files in this part of the build.

## Build order

1. The board: goals, members, tasks, agents started by hand, limits, audit.
2. The goal page on the board.
3. The orchestrator: the tool endpoint, the orchestrator session, wake-ups.
4. GitHub App: installation, tokens, pull requests.
5. Goal files: the store and the mount.
