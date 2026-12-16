# 06: How Factory sets up workstreams, profiles and settings

Research date: 2026-12-16. Source: Factory's public documentation at `docs.factory.com`, read page by page (workstreams overview, quickstart, steer, machines, shared folder, pull requests, tasks, automations, settings; agent profiles; identity and access; multiplayer sessions; app settings; enterprise controls; audit log; environments). Everything here is from those pages. Nothing was observed in the product itself, so behaviour the docs do not state is marked **(not documented)**.

Our names for the same things: workstream = **goal**, agent profile = **minion**, session = **chat**.

## 1. What a workstream consists of

| Part | What it is |
|---|---|
| Orchestrator | The one session you talk to. It coordinates and does not do the work itself: it splits the goal into areas, briefs an agent for each, sends follow-ups, can stop an agent's turn, and reports back. Agents do not see your conversation with it. |
| Agents | Ordinary sessions the orchestrator starts, each owning one area. They report to the orchestrator when done, blocked, or when something changes the plan, and ask you directly only when the question is yours alone. You can open any agent and message it. |
| Machines | Where the orchestrator and agents run (section 4). |
| Shared folder | Documents every agent and the orchestrator read and write: plans, notes, findings, handoffs, and the task records (section 6). Code does not go here; it ships as pull requests. |
| Pull requests | Everything the orchestrator or agents opened or pushed to, with checks (section 7). |

A regular session is recommended for quick one-off changes; a workstream costs more tokens because several agents run at once.

## 2. Creating one

**New Workstream** is the `+` next to Workstreams in the sidebar. Setup is a short sequence of questions:

1. **Goal.** Pick a starter under "Start with an Engineering template" (Core Engineering, Vulnerability Discovery & Remediation, Migration, Automated Research & Discovery; other work types such as Core Security or Core Data behind a menu), or **Custom**, which only asks for a name. The name shows in the sidebar and the orchestrator reads it as context.
2. **Who is it for?** **Private** (only you, running as you) or **Multiplayer** (shared with teammates, running as an agent profile).
3. **Where does it run?** Private: choose the machine: **Cloud** (an environment, giving a fresh cloud computer), **Droid Computers** (one of your own), or **Local** (desktop app only; also asks for working directory and branch, with a "run in a worktree" option). Multiplayer: instead choose **which agent profile it runs as**; it then runs on that profile's machine.
4. **Create workstream.** The machine is set up and the orchestrator starts. It waits for your first message; it does not start on its own.

There are no fields for repositories, model or autonomy in the creation flow. Those come from defaults, from the profile, or from the workstream's Settings tab afterwards.

The docs advise a first message covering the outcome and how success is judged, constraints, how to verify, and which decisions you want to make yourself.

A second entry point is `/migrate` in the orchestrator chat for large bounded jobs: agree outcome, scope and validation; approve the plan; run to completion; hand over with evidence. It adds a Migration tab with a progress bar and timeline.

## 3. The workstream screen

Orchestrator chat in the centre. A right pane of tabs, opened with `+`:

- **Agents**: grouped **Waiting on you**, **Working**, **Idle**; each row has name, latest activity and its PRs; searchable. Clicking an agent opens its session in a tab, where you can read, answer questions, approve or deny tool calls, message it, stop its turn, and rename it.
- **Tasks** (section 5). Opens automatically when the first task is created.
- **PRs** (section 7).
- **Files**: the shared folder (section 6).
- **Automations** (section 8).
- **Settings** (section 9). On the orchestrator only.

## 4. Machines

Three kinds: an **Environment** (a reusable snapshot; each use creates a fresh cloud computer, taking a minute or two; recommended), a **Droid Computer** (a registered persistent computer, Factory-managed or your own through Remote Control; agents sent to it share it), and **Local**.

Where agents run is set in **Settings → Workstream Defaults**, which applies to every workstream you start:

| Setting | Default | Meaning |
|---|---|---|
| Remote delegation | On | Agents may run on machines other than the orchestrator's. On an environment, each agent gets its own fresh computer. Off: every agent stays on the orchestrator's machine. |
| Default machine | None | Where orchestrators start and where agents run when the orchestrator names no machine. An environment or a computer, not Local. Needs a description of up to 2,000 characters. |
| Additional machines | None | Other machines agents may use, each with a description. **The orchestrator reads the descriptions to decide what work goes where.** |
| Orchestrator compaction budget | 500,000 tokens | How much context the orchestrator keeps before compacting. |

A running workstream keeps the machines it started with. Its owner can add, set default, or remove machines from the workstream's Settings tab; removal either **winds down** (agents finish their step and hand off; deadline 1 to 1,440 minutes, default 30) or **stops now**. Up to 50 agent machines per workstream.

Multiplayer workstreams ignore Workstream Defaults and run entirely on the profile's machine: fresh computers from the profile's environment, or its one Remote Control computer.

## 5. Tasks

A task is the record of one deliverable: title (up to 300 characters), status, notes (Markdown, up to 10,000 characters), and links to agents, PRs, files and external pages (Linear and Jira issues, Sentry errors, Slack threads).

- **Who writes them.** The orchestrator creates one task per deliverable before handing work out, and only the orchestrator creates, deletes, retitles or relinks tasks. Agents can read and list them. You can change a task's status yourself; for scope or priority you ask the orchestrator. Viewers can see but not change.
- **Statuses.** `todo`, `in_progress`, `in_review` (ready for you: a plan to approve, a question, a PR to review or merge), `done`, `canceled`. Finished or dropped work is marked, not deleted, to keep the record.
- **"Waiting on you" is not a status.** A task appears in that group whenever one of its agents is blocked on you, whatever its status, and returns to its own group afterwards.
- **Tab.** List (groups in the order Waiting on you, In review, In progress, To do, Other, Done, Canceled; empty groups hidden; Done and Canceled collapsed; ten per group then "Show N more") or Board (one column per group). Rows show an ID such as `TASK-8`, title, and badges for agents, PRs, tickets and files. Drag between groups to change status. Search by ID and title; filter by status and agent; sort by created or updated. Clicking a task ID in chat jumps to it.
- **Storage.** Tasks live in the shared folder, one folder per task: `tasks/TASK-1/task.json`, with plans beside it. IDs are sequential and never reused.
- **Tools.** `CreateTask`, `UpdateTask`, `DeleteTask` (orchestrator only), `ReadTask`, `ListTasks` (everyone). `UpdateTask` replaces notes whole, so the orchestrator reads first.

The orchestrator updates tasks after every message from you or an agent.

## 6. Shared folder

One per workstream, synced across every machine in it, kept for the life of the workstream (archiving keeps it; deleting the workstream deletes it with its comments, earlier versions and agent transcripts).

- You can browse, search, open, download, copy and **add** files in the Files tab, but **not delete or rename** them.
- To make something persist, you ask the orchestrator to write it down (for example a standing rule that billing changes need a plan in `plans/` before any PR). Agents started later read the record and continue.
- Limits: text files 256 KB, images 10 MB, PDFs 25 MB, ZIPs 50 MB; 10,000 documents and 500 MB per folder; 200 files and 200 MB per upload.
- Uploads skip `.git`, `node_modules`, system files and secret-like files (`.env` and keys), and list each skipped file with the reason. Image location metadata is stripped.

## 7. Pull requests

The PRs tab groups **Open, Draft, Closed, Merged**; rows show title, checks, and comment and review-thread counts. A PR opens in a tab with Conversation, Files changed, Walkthrough and Validation views and Review and Merge buttons. **Fix** hands the work to the agent that owns the branch.

**Auto-fix** (on by default) sends three kinds of update back to the owning agent as a new turn: failed required checks (optionally non-required), new reviews and comments (bot comments included unless turned off), and merge conflicts with the base. It pauses after an update limit (default 250). It is configured at three levels, most specific winning: your defaults, the workstream, the single PR. A PR an agent pushed to but did not open starts with auto-fix off. **Auto-merge** per PR merges once requirements pass.

## 8. Automations

Created by describing recurring work to the orchestrator in plain language; the orchestrator can also propose one when it notices repetition and creates it only after you agree. Runs are delivered to the session that created the automation and execute on that session's machine. The Automations tab lists title, type (**Scheduled, Slack, GitHub, Webhook**) and where it runs; details show schedule, model, owner, last run, 7-day success rate, prompt and recent runs, with Edit, Run now, pause, resume and delete.

## 9. Settings, at three levels

**Per workstream** (Settings tab): Environment (machine, working directory, branch; edit machines), Models (orchestrator model and reasoning; orchestrator autonomy, capped by org policy; "use same model as orchestrator for agents" or a separate agent model), PRs (auto-fix overrides), Access (who can view; changed with **Share**), Usage (number of agents and sessions, and credits where shown). Model changes apply from the next turn and to new agents.

**Per person**: Session Defaults (default model, reasoning effort, mode, autonomy level; an ambient-mode switch for multiplayer), Workstream Defaults (section 4 and the PR auto-fix defaults), General → Preferences, Account → Secrets, Environments, Droid Computers, Usage.

**Per organisation**: Identity (API Keys, Service Accounts, Agent Profiles), Delegations, integrations, Enterprise Controls, Audit Log.

The rule that ties them together: **hard controls** are set by the organisation and cannot be weakened below it (model allow and block lists, maximum autonomy level, permission rules, sandbox, session retention, whether session contents are stored); **session defaults** are preferences where the most local level wins, always inside the hard-control ceiling. Example: if the org caps autonomy at medium, a personal default of high is clamped to medium.

Organisation controls that bear on workstreams: **Workstream Access** (restrict to specific users; blocked members do not see Workstreams at all), **Shared Sessions and Multiplayer** (whether shared sessions and multiplayer workstreams may be created; off by default on Enterprise), session contents sync and "store shared folders", and whether members' own computers may be used.

Usage: workstreams have no separate fee. At 90% of a usage limit a banner suggests cheaper models; when standard usage is exhausted the orchestrator and agents can fall back to a cheaper built-in model and keep working, or stop until reset, by org preference.

## 10. Agent profiles

Managed at **Settings → Identity → Agent Profiles**, on the same page as API keys and service accounts. A profile is "the identity Droid works as when it runs on behalf of your organization instead of a single person, together with how it works".

- **Editor sections:** General (name; default model and reasoning; custom instructions up to 10,000 characters), Access, Plugins (up to 20), Computers, Git Credentials, Secrets, Connectors.
- **Computers:** **Dynamic** (a fresh computer per session from one org environment) or **Persistent** (a pool the profile owns, with a per-machine parallel worker limit of 1 to 50, default 3).
- **Access:** Everyone, or specific people and directory groups (up to 200 people and 50 groups).
- **Editors** (up to 50 named members) can change everything about a profile without being managers. **Lock** stops other managers changing it; only editors and owners can.
- **Org Default** is built in: it cannot be renamed or deleted, is always available to everyone, and serves every shared request that names no profile. It must be set up before integrations can be connected.
- **Duplicate** copies instructions, model, compute settings, plugins, access and editors, and deliberately not the lock, keys, computers, git credentials, secrets or connectors.
- Each profile is backed by a service account, whose ID the audit log records. Up to 500 custom profiles.
- Multiplayer sessions and workstreams always run as a profile, at High autonomy, and members cannot change model (owner only), autonomy, connectors or compute. A teammate's personal credentials are never passed to a shared session. Direct messages run as the sender.

## 11. Roles, secrets, environments, audit

- **Roles:** three, each including the one below: **Owner** (billing, SSO, audit log, everything), **Manager** (members, integrations, org settings and controls, usage limits, service accounts, creating profiles), **User**. Plus two resource-level roles that are not org roles: service account **owner** and profile **editor**. Role mapping can come from identity-provider groups.
- **Secrets:** environment variables for managed computers, write-only after saving, at three levels: personal (Account → Secrets), organisation, and per profile or service account, where a same-named profile secret overrides the organisation's. Names are uppercase with underscores, up to 128 characters; values up to 10,000. Runtime secrets are not available to environment build steps.
- **Environments** (Settings → Environments): name; **Only me** or **Everyone in my organization** (the latter needs manager access; one can be the org-wide default); repositories to clone (up to 200); a global setup script and one per repository (each up to 10,000 characters, run with Bash, stopping on failure); then a build that must reach **Ready** before use. Starters exist ("Ship a web app", "Test in a real browser", "Analyze data"), and an agent can write and test the setup scripts for you, with an explicit **Approve and build** step.
- **Audit log** (Settings → Audit Log, owners only): actor, source surface, target, structured payload, timestamp. Categories: usage limits and alerts, membership, API keys, service accounts, agent profiles (each changed field with before and after; custom instructions never copied, only that they changed), computer secrets (names and values never recorded), integrations, delegations (which identity a session ran as, on which computer, triggered by a human or an automation), shared folder deletion, managed settings (with revisions), organisation lifecycle. Filters, export and retention are **(not documented)** on that page.

## 12. What this changes for us

Differences from what we had decided or assumed, for the owner to rule on:

1. **Profiles live in Settings, not the main sidebar.** Factory treats them as identity plumbing under Settings → Identity, next to API keys and service accounts. We had put Minions in the main sidebar.
2. **"Run as" is not a separate choice.** It follows from Private or Multiplayer: private work always runs as you, shared work always runs as a profile. Our composer has a run-as chip.
3. **Creating a workstream is a short guided sequence**, not one box: goal or template, private or shared, where it runs or which profile. Our design has a Chat / Goal switch on the composer.
4. **There are organisation-level secrets** as well as per-profile and personal ones, with the profile overriding the organisation. I had assumed no organisation-wide secrets page.
5. **Three roles plus resource editors**, where we decided four roles (Owner, Admin, Member, Viewer). Factory has no read-only org role; viewing is granted per workstream through Share.
6. **Tasks are files in the shared folder** that only the orchestrator writes, and "waiting on you" is derived, not a status. This is a clean design to copy outright.
7. **Agents are routed to machines by prose descriptions** the orchestrator reads. Cheap to build and worth copying.
8. **Environments are a prerequisite** for everything cloud-side in Factory (fresh computer per agent, dynamic profiles). We have OCI boot and a development image but no environments yet; goals will need them.
9. **PR auto-fix** is most of what makes a workstream finish work unattended, and it depends on a GitHub App we have not started.
10. **Per-workstream settings** exist as a tab: machines, models for orchestrator and agents, autonomy, PR behaviour, access, usage.
