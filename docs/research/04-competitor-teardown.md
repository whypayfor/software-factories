# 04 — Competitor teardown: the "tooling around" cloud coding agents

*Research date: 2026-12-15. Scope: Cognition Devin, Factory, OpenAI Codex cloud, Claude Code cloud sessions + Claude Managed Agents, Cursor/Grok Build Cloud Agents, GitHub Copilot cloud agent, Google Jules, Amp, Warp Oz, Ona, PR bots (Charlie/Sweep/Linear agent), and OSS (OpenHands, Open‑Inspect, Open SWE, Kilo). It also covers the Ramp Inspect and Stripe Minions write-ups.*

**Confidence legend.**
- No tag: read on the vendor's own docs, pricing page or API reference on or around 2026‑12‑15.
- **[3P]**: comes only from third-party coverage (reviews, news, blogs, Wikipedia via search). Treat as plausible, but verify before you depend on it.
- **[unverified]**: my inference, or memory I couldn't confirm against a 2026 source.

Vendors rename and re-price things every few weeks. Every number here is a snapshot.

---

## 0. TL;DR

1. **Every vendor now ships the same architecture.** A hosted **control plane** holds the agent loop, inference, transcripts, queueing and UI. An **execution plane** of "computers" runs either on the vendor's VMs or on **customer workers that poll the control plane over outbound HTTPS** (no inbound ports, a lease plus a heartbeat, and an optional autoscaling "orchestrator/controller" that creates one machine per session). The pattern appears as:
   - Devin **Outposts**
   - Claude Code **self-hosted environments**
   - Cursor/Grok Build **Self‑Hosted Machines / Pools**
   - Factory **OpenCompute**
   - Warp Oz **managed workers**
   - Amp **self‑hosted orbs/runners**
   - Copilot on **self-hosted ARC runners**
   - Ona **runners in your VPC**

2. **Almost nobody lets you self-host the control plane.** Three partial exceptions:
   - Anthropic's **self‑hosted Claude Managed Agents** (`cma-server` + Postgres + workers). Access is by request under a proprietary licence.
   - **OpenHands Enterprise**, whose server is source-available but licensed; the rest is MIT.
   - Air-gapped *desktop/CLI* builds (Devin Federal, Factory air-gapped) for local agents, which are not a cloud fleet.

   A fully open, self-hostable control plane that is neutral on providers is the open spot in the market.

3. **The "tooling around it" sits on the same eight pillars everywhere:**
   1. org → (sub-org/team) → member hierarchy with RBAC and service accounts
   2. SSO/SCIM
   3. environments (setup script → snapshot) plus secrets plus an egress allowlist
   4. triggers (Slack/Linear/Jira/GitHub/schedule/webhook/API)
   5. PR loop (open PR → react to review and CI → auto-fix)
   6. policy (model allowlist, command/MCP allow/deny, autonomy ceiling), with hierarchical "can only tighten" semantics
   7. budgets/limits per org/group/user, enforced at the inference gateway
   8. audit log plus usage analytics

4. **Billing is converging on "tokens at (near) list price + compute time + sometimes a platform fee".** Opaque units are being pushed to enterprise contracts (Devin ACUs) or dropped:
   - Claude Managed Agents: tokens + $0.08 per session-hour [3P quoting Anthropic]
   - Warp: $3–3.50 per agent-hour platform fee plus inference plus compute
   - Amp: per-minute orbs
   - Copilot: AI credits plus Actions minutes
   - Linear agent: tokens + $0.25 per 20 min sandbox [3P]

5. **The market is consolidating and vendors are disappearing.** This is our sales pitch:
   - Google **Jules shuts down 2026‑12‑31** (read-only from 11 Nov) [3P, multiple]
   - **OpenAI acquired Ona** (closed 2026‑08‑10); Ona Cloud wound down 2026‑10‑31; Anthropic cut Ona's managed Claude access [3P]
   - **Cursor's docs now redirect to `docs.grok.com/build`**, and the product is "Grok Build" after a reported SpaceX/xAI acquisition. The redirect is verified; the acquisition details are [3P].
   - Devin absorbed Windsurf as "Devin Desktop" ("Legacy Windsurf Auth" page) [unverified on the details]

---

## 1. Product teardowns

### 1.1 Cognition — Devin (Cloud, CLI, Desktop, API)

Devin has the most complete "factory tooling" of anything reviewed. Docs index: <https://docs.devin.ai/llms.txt>.

**(1) User-facing surface**

- **Session starts:**
  - Web app
  - Slack (start sessions from channels; thread sync; "Auto‑triage" persistent channel watcher) and Microsoft Teams
  - Linear (assign a ticket), Jira (Rovo agent app or OAuth service user)
  - GitHub/GitLab/Bitbucket PR comments
  - Devin CLI (`devin`, with hand-off to cloud, SSH into cloud sessions, and **Local Hands**, where a cloud session runs commands on your laptop with approval)
  - Devin Desktop
  - Devin MCP server, so other agents can create and manage sessions
  - API v3
  - **Automations**
  - **Devin Bots**

  Automation triggers:
  - Slack (message, reaction, user-group mention)
  - Teams
  - GitHub (issues, comments, PRs, reviews, check runs, push)
  - GitLab (MRs, issues, pushes, pipelines)
  - Linear, Jira
  - Pylon, Incident.io, PagerDuty
  - Schedule (RRULE or run-once)
  - Generic **webhook** (secret in `X-Webhook-Secret`)
  - Security/code-scan findings

  Each automation has:
  - optional **preflight**: an LLM filter or script that can skip events or fan out "work items"
  - action: start session, message session, triage, or email
  - per-session spend/ACU limit
  - **rate limit** (default 50 runs/h)
  - **queueing** with a concurrency cap and queue depth
  - a narrowing network policy

  Automations are manageable through a **Terraform provider**. Source: <https://docs.devin.ai/product-guides/automations.md>
- **Session UI:**
  - chat plus a live "Progress"/Activity tab (shell and progress merged)
  - IDE, Browser, Shell and Side-Chat tools
  - full-desktop **Computer Use**
  - **private browser previews** of apps running on the VM
  - **visual editing / Design Mode** of previews
  - **video recordings** of tests as proof
  - an Artifacts rail
  - voice mode
  - Session Insights (post-hoc analysis plus improved prompts)
  - session sharing / multiplayer
  - "Mark done" (replaced Archive)
  - "Needs you" cards that can merge all PRs
- **PR workflow:**
  - opens PRs and responds to review comments
  - configurable list of which bot comments it reacts to
  - **Stacked PRs**
  - org-wide draft-PR setting
  - PR templates (custom filename)
  - **Devin Review**: PR reviewer with auto-review, an auto-fix triage view, and starts from GitHub reviewer requests
- **Fleet / parallel:**
  - up to 150 concurrent sessions per user on Pro/Max/Teams
  - "Advanced capabilities" (parallel orchestration)
  - **Dynamic Workflows** (a Python script coordinating many sessions, resumable)
  - **Devin Bots**: always-on agents with their own identity, memory, Slack handle and secrets, plus **Outcomes** (measurable goals with approved budgets), templates, and a canvas/list/gallery fleet view
- **Templates / knowledge:**
  - **Playbooks** (procedure / specifications / advice / forbidden actions / required-from-user; `!macro`; org and enterprise scope) are being replaced by **Skills** (`SKILL.md`). New accounts get Skills only from 2026‑10‑24.
  - **Knowledge** (org context notes)
  - **Memory & "Dreaming"** (persistent lessons, reorganised offline)
  - `AGENTS.md`
  - Slash commands (org prompt templates)
  - Plugins plus a marketplace (enterprise can push plugins to chosen orgs)
  - **DeepWiki** (auto repo wiki, `wiki.json`)
  - **Ask Devin** (codebase Q&A → session)
  - Code Scans and Devin Security (scan → assign fix), a Data Analyst agent, Oncall

**(2) Environment model**

- **Blueprints** are YAML, like a Dockerfile. Source: <https://docs.devin.ai/onboard-devin/environment/blueprints.md>
  - Sections:
    - `initialize`: one-time toolchain, baked into the snapshot
    - `maintenance`: dependency installs; re-surfaced to the agent at session start
    - `knowledge`: lint/test/build commands loaded into context, not executed
    - `post-build`: validation; org/enterprise only
    - `clone`: `ref`, `path`, `filter`
  - Steps support `run` and also `uses:` (GitHub Actions).
  - Three **additive scopes**: enterprise → org → repo. Lower scopes cannot override higher ones.
  - `runs-on` selects the base image, with **Linux, Windows, macOS (Xcode/iOS sim), GPU (T4), Android emulator** options.
- **Build → snapshot:**
  - The build runs the enterprise and org blueprints, clones up to 10 repos in parallel, runs the repo blueprints, then post-build, then a health check.
  - Status values: Success / Partial / Failed / ….
  - **One active snapshot per org.** You can pin a build.
  - Rebuild triggers: blueprint save, repo add/remove, new repo secret, manual, agent-suggested change, a ~24h periodic refresh, and optionally a push to the default branch.
  - Differential builds are optional.
  - Secrets are stripped before the snapshot is saved.
- **Sessions** boot a fresh copy of the snapshot and **discard everything at the end** (ephemeral). They **sleep after 5 min idle** (30 min for Windows/GPU; enterprise can choose 5–120 min).
- **Secrets** (<https://docs.devin.ai/product-guides/secrets.md>):
  - Scopes: org, personal, repo (bound in the blueprint editor), session, Bot.
  - Types: key-value, **site cookies**, **TOTP**.
  - "Redact value" is on by default. An optional **"Require approval before each use"** flag exists.
  - Secrets are bound as env vars on demand rather than exported globally.
  - Also available: **OIDC keyless cloud auth**, saved **browser auth profiles**, and VPN configuration.
- **Security Profiles** (<https://docs.devin.ai/product-guides/security-profiles.md>) are named bundles with:
  - an egress allowlist (hostnames with wildcards plus CIDRs; the agent can *request* a new host, and approval adds it for the session)
  - an MCP allowlist
  - Devin-MCP read-only mode
  - git access Read-only/Full
  - removal of the `gh` token
  - Local Hands on/off

  The binding chain is **enterprise default → org default → automations default → automation → session**. A **Recommended** binding can be overridden. A **Mandatory** binding is a floor: lower profiles are *intersected*. Snapshot builds can have their own network profile.
- **Previews:** private preview links; "Devin Apps" are web apps served from a stable URL.

**(3) Management surface**

- **Hierarchy:** Enterprise → Organizations (with org tags) → members. Also user groups, per-session sharing and shareable environments (Nov 2026).
- **RBAC:** custom roles over **23 enterprise permissions and 17 org permissions**. Source: <https://docs.devin.ai/api-reference/v3/overview>
  - Examples: `ManageOrgSecrets`, `ManageSecureModeProfiles`, `ManageOrgSchedules`, `ManageOrgAutomations`, `UsePersonalAutomations`, `ViewOrgConsumption`, `ViewOrgSessions`, `ManageOrgSessions`, `UseDevinSessions`, `ImpersonateOrgSessions`, `ManageBilling`, `ViewAccountAuditLogs`, `ViewEnterpriseInfraDetails`, `ManageRepoPermissions`, `ManageGitIntegrations`.
  - Enterprise permissions are inherited by every org.
- **Identity:**
  - SSO (SAML, OIDC, Okta, Entra), self-serve on Teams
  - SCIM and IdP-group → role mapping (Enterprise only)
  - IP access lists
  - personal access tokens (approval required by default since Oct 2026)
  - "log out all devices"
- **Audit and analytics:**
  - audit-log API
  - consumption cycles, a daily per-session consumption API, usage metrics and queue status
  - Personal Analytics
  - "Devin Coach", which flags wasteful prompts
- **Budgets** (<https://docs.devin.ai/admin/billing/budgets.md>):
  - a **budget tree** with sub-budgets
  - `cycle_acu_limit` per monthly window, covering a node and its descendants (`null` = unlimited)
  - budgets can be shared with a team admin for self-management
  - **temporary overrides** expire at the end of the window
  - per-member monthly caps (usage policies / 3 usage tiers on Teams)
  - when an org hits its limit, *all* activity in that org stops
- **Policy:**
  - Security Profiles (above)
  - "trigger policies" (which sources may start automations)
  - MCP allowlist (Federal)
  - Local-agent and CLI controls
  - AI guardrails and attribution filtering
  - approval required for Bots' automations
- **Deployment** (<https://docs.devin.ai/enterprise/deployment/overview.md>):
  - **Enterprise Cloud**: multi-tenant
  - **Customer Dedicated**: single-tenant VPC *hosted by Cognition*, with PrivateLink/IPSec
  - **Enterprise Assured**: adds **CMK**
  - **Devin Connect**: a gateway into the customer network
  - **Outposts** (<https://docs.devin.ai/cloud/outposts/overview.md>):
    - an *outpost* is a named queue
    - a worker runs `devin worker start --outpost=<name>`; N workers give N concurrent sessions
    - an optional orchestrator creates one VM/container per session
    - an **open-source `devin-outpost-k8s` operator** exists
    - workers need outbound HTTPS only
    - outposts can be shared or personal
    - "spawn contract" and fleet API (detail is on the reference page)
  - **Federal** and **air-gapped Desktop/CLI**
  - The "brain" always runs in Cognition cloud.
  - **No third-party LLM API keys (no BYOK)**. Self-serve users can link a ChatGPT plan to pay for GPT usage.

**(4) Pricing / metering**

- Self-serve:
  - Free $0
  - Pro $20/mo (daily+weekly quota)
  - Max $200/mo
  - Teams $80/mo (shared on-demand credit pool, up to 100 users)
  - Credits roll over and never expire.
- Enterprise is billed in **ACUs** at the order-form rate (no public price).
- **What is metered:** planning, context gathering, execution, browser, code execution. **VM time is "a small fraction"**. Waiting for the user or for tests, setup/cloning, and sleeping are *not* billed. Windows uses about +9%.
- Sources: <https://docs.devin.ai/admin/billing/usage.md>, <https://devin.ai/pricing>

**(5) Integrations**

- GitHub (incl. GHES), GitLab (incl. self-managed), Bitbucket Cloud/DC, Azure DevOps (incl. service principal), Gerrit (permission sync)
- Slack, Teams, Linear, Jira, PagerDuty, Incident.io, Pylon
- Databricks, MongoDB, AWS Transform
- artifact repositories
- MCP marketplace plus custom MCP

**(6) API / SDK**

- REST v3 has two scopes: `/v3/organizations/{org_id}/*` and `/v3/enterprise/*`.
- Auth: **service users** with `cog_` tokens and role-gated permissions. Only `GET /v3/self` is ungated.
- Sessions: `POST/GET /sessions`, `GET /sessions/{id}`, `POST …/messages`, `…/archive`, `DELETE`. Pagination is cursor-based.
- Create-session fields: `prompt`, `repos`, `playbook_id`, `knowledge_ids`, `secret_ids`, `session_secrets`, `max_acu_limit`, `structured_output_schema`, `bypass_approval`, `create_as_user_id` (needs `ImpersonateOrgSessions`), `memory_enabled`, `attachment_urls`.
- Further endpoint groups: secrets, knowledge, playbooks, schedules, automations, ACU limits, audit logs, consumption, hypervisors, security profiles, code scans.
- Other surfaces: Terraform provider, outgoing webhooks, plugin upload API, Devin MCP, Federal Python SDK.
- Sources: <https://docs.devin.ai/api-reference/getting-started/migration-guide>, <https://docs.devin.ai/api-reference/v3/sessions/post-organizations-sessions>

---

### 1.2 Factory — Droids (App, CLI, `droid exec`, SDK, Workstreams, Missions)

Factory has the best **policy engine** and **BYOK** story. Docs index: <https://docs.factory.com/llms.txt>.

**(1) User-facing surface**

- **Session starts:**
  - Factory App (desktop, incl. Linux; worktrees; multiplayer sessions)
  - Droid CLI and IDE terminals
  - **`droid exec`** headless mode for CI, with a stream **JSON-RPC protocol**
  - the **Execute API** (one call = one headless turn)
  - **Droid SDK** (Python/TS; can be served as an **OpenAI-compatible endpoint**)
  - **Delegations** from Slack, Linear, Jira, Microsoft Teams and Google Chat
  - **Automations**: scheduled, Slack-, GitHub- and webhook-triggered, with packaged flows for triage, PR/MR code review, security review (STRIDE/OWASP), CVE remediation (with a Tasks tab for approvals), automated QA, "Droid Control" (terminal/browser/desktop automation), incident response
  - **Remote Control**, to drive a local Droid from web or phone
- **Orchestration:**
  - **Workstreams**: an orchestrator that splits a goal among agents and returns PRs, with PRs/checks/reviews tab, Tasks ("needs your input"), shared folder, workstream automations, and machine choice per orchestrator/agent
  - **Missions**: multi-feature projects with planning, validation cadence and cost estimation, a "Mission Control" UI, and a headless mode
  - interaction modes Normal / **Spec** / Mission
- **Knowledge:** `AGENTS.md`, skills, custom slash commands, custom droids (subagents with their own model/tool policy), hooks, plugins plus **internal plugin marketplaces**, **AutoWiki** (repo wiki regenerated on push), connectors (managed-auth third-party apps).
- **Measurement:** Agent Readiness reports/dashboard; **Agent Effectiveness** (throughput/output/attribution of spend to output).

**(2) Environment model**

- **Environments** are reusable cloud environments with repos and tools preconfigured. They have builds, status, repair and defaults, and produce snapshot baselines. Environments API: <https://docs.factory.com/api-reference/environments.md>. "Machine Templates" API. Cloud Templates are deprecated.
- **Droid Computers** (<https://docs.factory.com/droid-computers/overview.md>):
  - **persistent** Factory-hosted machines (packages, files, services survive across sessions)
  - can start from an Environment snapshot, then diverge
  - auto-pause when idle and auto-resume when targeted
  - `droid computer ssh` through a relay (no public port)
  - VS Code Remote-SSH ProxyCommand
  - `droid computer port-forward`
  - commit signing
  - Computers API for create/inspect/refresh/restart/delete
- **Delegation pools**: per-request clean computers built from an Environment. An idle session holds its slot for 30 min.
- **Remote Control / "BYOM computers"**: attach your own VPS or workstation. It can share a pool with managed computers.
- **OpenCompute** (<https://docs.factory.com/opencompute/overview.md>): a self-hosted sandbox orchestrator in your cloud or k8s that connects *outbound* to Factory. The control plane asks it for sandboxes. This is "Factory Private" (private preview).
- **Safety:**
  - OS-level **sandbox** (filesystem + network)
  - **Droid Shield** (secret scanning before commit/push)
  - **Autonomy levels** Off/Low/Medium/High
  - **permission rules** (allow/ask/block on shell commands)
  - **Agent Profiles** (a dedicated IdP identity and credentials for Droid)

**(3) Management surface**

- **Organisation model** (<https://docs.factory.com/enterprise/organization-model.md>):
  - **Enterprise root** holds the contract, SSO, Directory Sync and billing.
  - **Nested organisations** (2–3 levels, slash paths, stable IDs) each have their own members, roles, local admins, controls, limits, service accounts and **region** (Global or EU).
  - "Active organisation" per client.
  - Roles: **Owner / Manager / User**.
  - Root can make controls read-only for local admins.
  - Usage rolls up to the root.
- **Hierarchical settings** (<https://docs.factory.com/enterprise/hierarchical-settings-and-org-control.md>):
  - Precedence: Org > Runtime > Folder > Project > User > Dynamic > BuiltIn.
  - **Hard controls** (highest wins; lower levels can only extend or tighten) vs **session defaults** (most-local wins within the ceilings).
  - Merge rules:
    - scalars: first wins
    - arrays: union
    - named arrays: locked by id
    - objects: locked keys
    - allowlists: the ceiling
    - blocklists: union, "once blocked, always blocked"
  - Permission rules resolve by id; block > ask > allow.
  - Keys include:
    - models and routing: `modelPolicy.{allowedModelIds,blockedModelIds,allowCustomModels,allowedBaseUrls}`, `customModels`, `factoryRouter*`
    - commands, MCP, autonomy: `permissionRules`, `mcpPolicy.allowlist`, `maxAutonomyLevel`
    - sandbox and network: `sandbox`, `networkPolicy.allowedIps`
    - retention and sync: `sessionRetentionDays` (14–365), `cloudSessionSync`
    - telemetry: `telemetry` (OTEL endpoint, `logMessageContent`)
    - plugins and hooks: `enabledPlugins`/`strictEnabledPlugins`, `allowManagedHooksOnly`
    - feature gates and admin: `enableDroidShield`, `managedComputersEnabled`, `byomComputersEnabled`, `restrictApiKeyCreationToManagers`, `apiKeyMaxLifetimeDays`
  - Delivery: a managed-settings endpoint (cached last-known-good) or an MDM file at `/etc/factory/settings.json`.
- **Identity:** SSO, Directory Sync (SCIM), **User Groups** (usage limits plus model overrides by IdP group), service accounts (rotate/revoke API), Personas.
- **Limits:** global, group and per-user monthly credit caps ("shared user usage limits" via API).
- **Audit log** (<https://docs.factory.com/enterprise/audit-log.md>):
  - Records usage limits, membership, API keys, service accounts and Agent Profiles, computer secrets (never values), integrations, delegation sessions (`intent`, `surface`, `triggerKind`, `runAsPrincipalId`), managed settings.
  - Fields: actor/source/target/payload/timestamp.
  - Visible to enterprise owners only.
- **Telemetry:** OpenTelemetry export plus a hosted Analytics API (credits, tools, productivity, cost attribution).
- **Deployment:**
  - Factory Managed (control plane hosted; Droid runs on laptops, CI and Droid Computers)
  - **Factory Private** (sandboxes in your VPC via OpenCompute)
  - **Air-gapped** Droid
  - EU region with EU-only inference endpoints
- **BYOK:** `customModels` entries of type anthropic/openai/openrouter with a `baseUrl`, plus Bedrock and Azure AI Foundry. Static keys are rejected for org-managed models; use `${VAR}` or `apiKeyHelper`. Also "Link Anthropic billing" and the Factory Router (automatic model choice). Source: <https://docs.factory.com/enterprise/network-and-deployment.md>

**(4) Pricing**

From <https://factory.com/pricing>:

| Plan | Price | Notes |
|---|---|---|
| Free | $0 | **BYOK / bring your own inference** (ChatGPT, Copilot, OpenRouter, Vercel AI Gateway, keys) |
| Pro | $20 | |
| Plus | $100 | ~5× Pro |
| Max | $200 | ~10× Pro |
| Teams | $60/team + $40/seat | ≤10 seats |
| Business / Enterprise | custom | SSO/SCIM, audit, ZDR, admin controls; Enterprise adds sub-orgs, dedicated compute, on-prem, data residency |

- Metered in **"Factory Standard Credits" (model usage + compute for cloud environments)** with rolling **5h/7d/30d** rate-limit windows.
- Extra usage is prepaid in USD ($10 minimum, rolls over).
- "**Droid Core**" is a free open-weight model pool with separate limits.
- Source: <https://docs.factory.com/pricing/individuals.md>

**(5) Integrations**

- GitHub/GitLab (incl. GHES / self-managed)
- Slack, Teams, Google Chat, Linear, Jira
- MCP, connectors, OTEL

**(6) API**

- `api.factory.ai`: `/api/v0/sessions` (create needs `computerId`, `cwd`, `sessionSettings{model, reasoningEffort, interactionMode, autonomyLevel, systemPrompt, tags, worktree, tool include/exclude}`), workstreams, computers, environments, machine templates, automations, AutoWiki, readiness reports, analytics, org management, service accounts.
- `X-Factory-Org-Id` selects a sub-org.
- OpenAPI: <https://docs.factory.com/openapi.json>

---

### 1.3 OpenAI — Codex cloud (now inside ChatGPT)

**(1) Surface**

- ChatGPT web/desktop ("Work in > Cloud") and mobile. [3P] says the Codex app merged into the ChatGPT desktop app on 2026‑07‑09.
- Slack, Linear (Plus+), **GitHub code review (`@codex`)**, Codex CLI, Codex SDK, GitHub Action.
- Each task gets its own workspace and keeps running while your machine sleeps. Multiple tasks can run in parallel per environment.
- Diff review → follow-ups → commit/PR.
- "Sites" hosting exists [details unverified].
- Source: <https://learn.chatgpt.com/docs/cloud>

**(2) Environment**

- An environment has repo selection, an **install script**, a "**start skill**", an access setting ("Everyone at X" / "Only me"), and network settings (public internet toggle, package-manager domains, extra allowed domains).
- **HTTP secrets**: saving one also allows its domain.
- Env vars, **OIDC connections**, **VPN**.
- You **publish** an environment for reuse.
- Legacy Codex Cloud behaviour:
  - setup phase had internet; agent phase was off by default, with an allowlist plus presets
  - container state cached up to 12 h
  - all egress went through an HTTP proxy

  Source: <https://developers.openai.com/codex/cloud/internet-access>
- [3P/unverified]: since the Ona acquisition, persistent sandboxes may run on Ona tech.

**(3) Management** (<https://learn.chatgpt.com/docs/enterprise/admin-setup>)

- RBAC inside ChatGPT Enterprise custom roles:
  - "**Use Codex in the cloud**"
  - "**Manage workspace environments**"
  - "Allow members to use Codex locally"
  - "Allow local computer access"
- Cloud is **off by default** for Enterprise.
- **`requirements.toml`** managed configuration: permission profiles (`:read-only`, `:workspace`), disabling `computer_use`/`browser_use`, network policy precedence where a global restriction beats an environment allow.
- Plugin/skill controls.
- **Compliance API** (audit) and **Analytics API**.
- Access-token lifetime limits.
- Workspace credit spend controls.
- Cloud environments do **not** inherit local device policy.

**(4) Pricing**

- Included in ChatGPT plans with a rolling 5-hour window plus a weekly cap. Credits are charged per token past the cap.
- [3P] ≈ 25 credits/$, a typical cloud task 2–15 credits (≈$0.08–0.60).
- API-key users get CLI/SDK only, no cloud.

**(5) Integrations:** GitHub, GitLab (checkout), Slack, Linear.

**(6) API:** Codex SDK and GitHub Action. A public "cloud task" REST API was **not found** [unverified].

---

### 1.4 Anthropic — Claude Code cloud sessions (claude.ai/code) and Claude Managed Agents

**Claude Code cloud sessions** — <https://code.claude.com/docs/en/claude-code-on-the-web>

**(1) Surface**

- **Session starts:**
  - browser, mobile Code tab, Desktop app
  - terminal `claude --cloud` (and `--teleport` to pull a cloud session into the terminal)
  - **cloud scheduled tasks ("routines")**: schedule, API call or GitHub event
  - **Claude Tag** (org-managed @Claude in Slack)
  - **Projects**: one conversation that starts and tracks parallel cloud sessions across repos
  - Ultrareview (multi-agent review)
  - Code Review, PR Steward, Claude Security
- **Session UI:** chat, diff "Changes" card, share, archive, permission modes, Remote Control.
- **Auto-fix PRs:**
  - receives GitHub review-comment and CI-failure events
  - pushes clear fixes
  - asks when a comment is ambiguous
  - replies on threads under the user's GitHub identity, labelled as Claude
  - warns that comment-triggered CI (e.g. Atlantis) can be set off by these replies
  - GitHub sends no webhook for merge conflicts, so those need a manual rebase request

**(2) Environment** (<https://code.claude.com/docs/en/cloud-environments>)

- Configuration: setup script (root on Ubuntu 24.04, ≤64 KB, must exit 0), env vars, network access **None / Limited (default allowlist + custom domains) / Full**.
- **Network secrets**: stored outside the VM and attached by Anthropic's **egress agent proxy** to requests for the hosts listed. Credentials **never enter the VM**.
- **GitHub proxy**: git credentials stay server-side.
- **Environment caching**: if setup finishes in under ~5 min, the filesystem is snapshotted. The cache is rebuilt when the script or allowed hosts change, and expires after ~2 days. Running processes are not kept; use a SessionStart hook for those.
- Resource limits: ~4 vCPU / 16 GB / 30 GB.
- Idle VMs pause with files saved and may be reclaimed later.
- **Org-shared environments** (Owner-managed). The org can **turn off personal environments**.
- **Self-hosted environments** (public beta, Team/Enterprise; <https://code.claude.com/docs/en/self-hosted-environments>):
  - Environment = a named group of **runners**.
  - A runner polls the queue over outbound HTTPS, claims a session with a **lease** (~60 s heartbeat), clones the repo, and spawns a Claude Code child process.
  - **Runner locks to one owner** (user or Claude Tag agent) to isolate checkouts. `--capacity`, `--drain-grace-sec`, `--retire-at` (for spot instances / sandbox lifetime caps).
  - Optional **autoscaling orchestrator**; k8s/Compose recipes.
  - Inference defaults to the Anthropic API or **Bedrock / Google Agent Platform** per runner.
  - Session token identity verification for your own services.
  - Transcript still goes to Anthropic. No network secrets in self-hosted environments.

**(3) Management:** Owners/Admins/Users, custom roles with a "cloud sessions" permission, server-managed settings, quick setup, ZDR/CMK/HIPAA orgs can't use (most) cloud features, GHES support.

**(4) Pricing:** counts toward plan usage limits. **"No separate charge for the cloud VM."**

**(5) Integrations:** GitHub (App or `gh` token via `/web-setup`), GHES. GitLab/Bitbucket can be sent as a bundle but cannot push back. Slack (Claude Tag), MCP/connectors.

**Claude Managed Agents** (API product) — <https://platform.claude.com/docs/en/managed-agents/overview>

- **Objects:**
  - **Agent** (model, system prompt, tools, MCP servers, skills)
  - **Environment** (Anthropic cloud sandbox *or* **self-hosted sandbox**)
  - **Session** (stateful; persistent filesystem plus history)
  - **Events** (user turns, tool results, status; streamed over **SSE**; steer or interrupt mid-run)
- Endpoints `/v1/agents`, `/v1/environments`, `/v1/sessions`, beta header `managed-agents-2026-04-01`.
- Scheduled deployments (cron). MCP tunnels and "dreaming" (memory) are in research preview.
- Also on Bedrock and Google Cloud.
- **Not ZDR/HIPAA eligible** (except self-hosted).
- **Self-hosted Managed Agents** (<https://platform.claude.com/docs/en/managed-agents/self-hosted>):
  - you run **`cma-server`** (API, agent loop, storage) + **PostgreSQL ≥16**
  - **workers** (`ant beta:worker`) run tools in your sandboxes (Docker Compose stack, `cma-sandboxes` Helm chart)
  - a **console** with IdP sign-in and an admin CLI
  - three credentials: server API key, inference credential, environment key
  - inference can go to Claude API, Bedrock, Google, Microsoft Foundry or **your own gateway**
  - **proprietary licence, access by request**
  - one deployment per trust level (no multi-tenancy)
- Pricing: tokens at API rates + **$0.08 per session-hour while running** [3P quoting Anthropic's pricing page].

---

### 1.5 Cursor → "Grok Build" Cloud Agents (formerly Background Agents)

`cursor.com/docs/*` now 308-redirects to `docs.grok.com/build/*` (verified). [3P] says SpaceX/xAI acquired Anysphere (closed 2026‑08‑14) and renamed the app on 2026‑11‑30.

**(1) Surface** (<https://docs.grok.com/build/agents-window/cloud-agent>)

- Starts from Desktop ("Cloud" dropdown), web/PWA, iOS, Slack and Linear (`@Build`), GitHub PR/issue comment `@cursor`, Bitbucket `@build`, and the API.
- Agents **control a desktop and browser** and produce screenshots, video and log **artifacts**.
- **Remote-desktop takeover**, then hand control back.
- Branch per agent, merge-ready PRs, **multi-repo workspaces with a PR per repo**, unlimited parallel agents.
- Slack-started runs use a **team service account**, but each message uses the *sender's* MCP connections, approvals and billing.
- Bugbot (PR review/autofix) exists [unverified for 2026 details].

**(2) Environment**

- `.cursor/environment.json` has `build`, `install`, `start`, `terminals`, `snapshot`, `repositoryDependencies`. The base can be the default image + baseInstall, a Dockerfile, a custom image, or a snapshot.
- Precedence: personal saved env > team saved env > repo file.
- A **Build** stores disk state + env version + the commit SHA per repo. Snapshots are kept 30 days.
- Secrets are team-scoped and injected at start. Egress domains can be restricted. Tailscale for private networks.
- Source: <https://cursor.com/docs/cloud-agent/setup> (redirects)
- **Self-Hosted Machines** (<https://docs.grok.com/build/agents-window/cloud-agent/self-hosted.md>):
  - worker (`cursor-agent worker start`)
  - **pools** (`--pool`, one agent per machine, service-account auth)
  - **worker controller** (`cursor-agent worker controller --spawn`; k8s template `anysphere/k8s-workers`; warm workers)
  - ≤10,000 workers
  - secret sync (`--sync-dashboard-secrets`)
  - opt-in "live workspace" for teammates
  - the agent loop and inference stay in vendor cloud
  - admin toggles: enable self-hosted, **require self-hosted**, allow personal machines, allow VM sharing

**(3) Management:** team admin connects SCM, team-scoped secrets, enterprise-managed hooks, privacy mode, spend limit set on first use, Admin API, Analytics API, AI Code Tracking API.

**(4) Pricing:** usage at the selected model's rate from included usage, then on-demand. Cloud Agents need Premium+/Teams/Enterprise. [3P] Plan names are Free/Plus/Premium ($30)/Super/Ultra; a $0.25 per M token "Cursor Token Rate" applies on Teams/Enterprise. Builds and VM time are not separately charged [3P, older].

**(6) API:** Cloud Agents API and a TypeScript SDK (usage reporting per run added Nov 2026 [3P]).

---

### 1.6 GitHub — Copilot cloud agent (formerly "coding agent")

Source: <https://docs.github.com/en/copilot/concepts/agents/coding-agent/about-coding-agent>

**(1) Surface**

- Copilot home, the Copilot panel on file/issue/PR, the dashboard, the repo **Agents tab**, assigning an issue to Copilot [unverified for 2026 UI], Teams/Slack delegation, Copilot CLI.
- Renamed and "no longer limited to PR workflows" in Mar 2026 [3P].
- **Agent HQ**: third-party agents (Claude, Codex, …) inside GitHub on Copilot Pro+/Enterprise [3P].
- Custom agents and agent skills. Agentic Workflows.

**(2) Environment** — three execution modes:

- **Cloud sandbox**: honours repo/org **firewall allowlists**; personal MCP; dotfiles repo
- **GitHub Actions-based**: `.github/workflows/copilot-setup-steps.yml` with job `copilot-setup-steps`; only `steps/permissions/runs-on/services/snapshot/timeout-minutes` are honoured; **59-min cap**; larger runners; **self-hosted ephemeral ARC runners** (firewall must be disabled); Windows via larger or self-hosted runners
- **Remote** (custom environment)

Branch protections and rulesets apply; admins can grant Copilot a bypass. Source: <https://docs.github.com/en/copilot/how-tos/use-copilot-agents/coding-agent/customize-the-agent-environment>

**(3) Management:** enterprise → org → repo policies (a single "Copilot in the cloud" policy), per-repo opt-out, SSO enforcement, chat retention (28 days Actions-based; account lifetime for cloud sandbox).

**(4) Pricing:** moved from premium requests to **usage-based "AI Credits" (token-based) on 2026‑06‑01**, plus **Actions minutes** / cloud compute allowance. Code review also consumes Actions minutes. Cloud-sandbox billing started around 2026‑11‑23 [3P, conflicting].

**(5–6) Integrations / API:** GitHub-native; MCP; Teams/Slack; Jira/Linear [unverified]; REST via issues/PRs.

---

### 1.7 Google — Jules (shutting down)

- **API v1alpha**: `jules.googleapis.com` with **Sources** (GitHub repos), **Sessions** (prompt + optional **plan approval**, `approvePlan`, `sendMessage`), **Activities**. Auth is an API key (max 3).
- Repoless sessions and patch outputs (Jan 2026) [3P].
- Short-lived VM per task. Environment **setup script → "Run and Snapshot"** per repo (no dev servers).
- Critic agent, Scheduled Tasks, CI Fixer, memories, MCP, Jules Tools CLI.
- Quotas, not money: 15 / 100 / 300 tasks per 24h and 3 / 15 / 60 concurrent (Free / AI Pro / AI Ultra) [3P].
- **Shuts down 2026‑12‑31** (read-only from 11 Nov) [3P, several outlets].
- Sources: <https://developers.google.com/jules/api>, <https://jules.google/docs/changelog/>
- **Lesson:** a big-vendor agent can vanish and take memories, schedules and environments with it. Export and portability are a feature.

---

### 1.8 Amp (spun out of Sourcegraph)

All points below are [3P]. <https://ampcode.com> was not fetched directly.

- **Threads** (persistent, shareable) across the CLI, web, macOS/iOS and Windows apps.
- **Orbs**: a machine per thread, billed per minute, paused when idle. **Self-hosted orbs and runners are free** for individuals and teams; Enterprise pays standard orb pricing since 2026‑10‑29.
- "Free Agent" (Sep 2026): free with your own compute, subscriptions or keys. Tokens at provider list price with no markup for non-enterprise users.
- Plans: Megawatt $20 (45k orb-minutes), Gigawatt, Enterprise.
- Teams: shared threads, SSO, pooled credits, **shared BYOK and model routing**.
- Enterprise: SCIM (WorkOS), spend limits, audit logs, **MCP allowlist**, network controls, IP allowlist, per-member quotas, restrict orb creation, admin viewing of private threads (**passkey re-auth required**, fully logged).

---

### 1.9 Warp — Oz (cloud agents platform, "Factories")

- Two modes: **Factories** (standing team workflows: agents + automations + evaluation; Runs page) and **standalone agents** (Warp app, Oz web app, `oz` CLI, SDKs).
- **Triggers:** events (integration/API), schedules, or direct start.
- **Environment** = repositories + container image + setup commands. Harnesses are pluggable. MCP servers.
- **Execution:** Warp-hosted, a **managed self-hosted worker** (Enterprise), or **unmanaged** `oz agent run` in CI/k8s.
- Session sharing and follow-ups. Factory definition files plus factory secrets. "Which user/team funds a run" is explicit.
- Pricing: inference + hosted compute (by machine shape and lifetime) + a **platform fee of $3–3.50 per agent-hour** [3P quoting warp.dev/pricing and a docs PR].
- Source: <https://docs.warp.dev/platform/>

---

### 1.10 Ona (ex-Gitpod) — now part of OpenAI

All points below are [3P].

- **Environments**: devcontainer-defined, **prebuilds** (≈ warm pools), isolated VM per environment, hibernate/resume, timeouts.
- **Background Agents** (task → PR).
- **Automations**: PR events, webhooks, cron, **fleet runs across hundreds of repos with progress tracking**.
- **Guardrails**: ephemeral **OIDC tokens per session**, RBAC, kernel-level restrictions, **command deny lists**, audit logs.
- **Runners in the customer's AWS VPC (ECS) or GCP**, with environments on EC2/GCE. The management plane never sees code or secrets. Models come via Bedrock/Vertex.
- OpenAI deal closed 2026‑08‑10; Ona Cloud wound down 2026‑10‑31; Anthropic ended Ona's managed Claude access 2026‑08‑05.
- Sources: <https://ona.com/stories/ramp-stripe-background-agent-infrastructure>, <https://www.forbes.com/sites/janakirammsv/2026/06/13/openai-buys-ona-to-run-codex-agents-inside-enterprise-clouds/>

---

### 1.11 PR bots and adjacent products

- **Charlie Labs → "Daemons"** [3P]: always-on agents defined by a **`DAEMON.md` policy file** with *watch* triggers (merged PRs, Linear mentions, GitHub checks, Sentry incidents) and *schedule* triggers. Threaded Slack updates and approvals. Upkeep jobs: keep PRs mergeable, lockfile drift, docs. Free tier; paid plans from $50/mo.
- **Sweep**: pivoted to a JetBrains autocomplete model. The original OSS GitHub "junior dev" bot is effectively legacy [3P].
- **Linear's own agent**: coding sessions bill model tokens at provider rates plus **$0.25 per 20 min sandbox** [3P]. Issue trackers are becoming agent hosts themselves, which matters for our integration strategy.

---

### 1.12 Open-source / self-hostable

**OpenHands** (MIT core, licensed Enterprise server) — <https://docs.openhands.dev>

- Architecture (<https://docs.openhands.dev/enterprise/architecture.md>):
  - Enterprise Server (UI, REST v1, orchestration, Git/chat webhooks, billing, org/user management)
  - **Keycloak** (SSO broker)
  - **PostgreSQL**, **Redis**
  - **Runtime API**: a warm pool of **k8s sandbox pods**, one per conversation, with an image-loader DaemonSet
  - S3/GCS conversation bucket
  - **LiteLLM** gateway (per-team keys and usage)
  - Traefik plus wildcard DNS for per-sandbox hostnames
- Licensing: OSS = UI, agent SDK/server, automation, extensions. Commercial = enterprise server, runtime-api, Helm/installer.
- Roles **Member / Admin / Owner** (Owner can claim Git orgs for resolver routing). Source: <https://docs.openhands.dev/openhands/usage/cloud/organizations/roles-permissions.md>
- **Budgets** (<https://docs.openhands.dev/openhands/usage/cloud/organizations/budgets.md>):
  - org monthly cap + default user budget + per-user overrides or exemptions
  - **enforced by the LLM gateway per request**, blocking even live conversations
  - alerts at 80/90/100% by email or Slack
  - reset day 1st or 15th
  - the dashboard warns that gateway accounting and conversation-record estimates can differ
- Automations (event/GitHub/Jira/Bitbucket DC), **service accounts**.
- Integrations: GitHub, GitLab, Bitbucket (Cloud/DC), Azure DevOps, Jira (Cloud/DC), Slack.
- IdP group → org mapping. Custom sandbox images and sandbox specs. External MCP server.
- Pricing [3P]: self-hosted **Teams $500/mo for 10 users** (5k sessions/mo); Enterprise custom.

**Open-Inspect / `background-agents`** — <https://github.com/open-inspect/background-agents>

- Ramp-Inspect clone.
- Control plane on **Cloudflare Workers + Durable Objects**, Next.js UI, sandboxes on **Modal/Daytona/E2B**.
- Harnesses: OpenCode and the Claude Agent SDK.
- Slack/GitHub/Linear/webhook/cron/Sentry triggers, multiplayer, PRs attributed to the prompting user, ≤10 repos per session, parallel sub-tasks.
- **Explicitly single-tenant: shared GitHub App creds and no per-user repo permission check.** This is exactly the gap a real "factory" product must close.

**Open SWE (LangChain)** — <https://www.langchain.com/blog/open-swe-an-open-source-framework-for-internal-coding-agents>

- MIT. Rebuilt on **Deep Agents/LangGraph** (2026).
- **Persistent sandbox per thread**; pluggable `SandboxBackendProtocol` (LangSmith, Modal, Daytona, Runloop, E2B, local).
- Middleware for deterministic PR creation. `AGENTS.md` injection.
- GitHub App token injection via a proxy.
- CI babysitting, scheduled tasks, Slack/Linear/GitHub entry points [3P].

**Kilo Code** [3P]: open-source core shared by the extension, CLI and Cloud Agents (rebuilt Apr 2026). Hosted "KiloClaw" cloud agent. 500+ models via BYOK. A self-hosted cloud-agent control plane was **not found**.

**Practitioner designs** — what in-house teams built:

- **Ramp Inspect** (<https://modal.com/blog/how-ramp-built-a-full-context-background-coding-agent-on-modal>):
  - Modal sandbox per session with the full stack (Postgres, Redis, Temporal, RabbitMQ, services), OpenCode, VS Code server, web terminal, VNC + Chromium
  - **every 30 min a cron rebuilds snapshots of every repo** and sessions restore the latest, then sync to HEAD (seconds to start)
  - Cloudflare Durable Objects for session state
  - a queue that multiplexes 4 clients into one session
  - claims ≥50% of merged PRs
- **Stripe Minions** (<https://stripe.dev/blog/minions-stripes-one-shot-end-to-end-coding-agents>):
  - **pre-warmed EC2 "devboxes"** (≈10 s) identical to human devboxes
  - full permissions inside the devbox as the blast radius, so no approval prompts
  - fork of goose
  - **400+ internal MCP tools via a central "Toolshed"**
  - deterministic steps (git, lint, tests) interleaved with the agent loop
  - **at most 2 CI rounds**
  - Slack → CI-passing PR
  - 1,300+ PRs/week, later reported ~9k/week [3P]

---

## 2. Feature matrix

Legend: ✅ = has it (primary-doc verified). ◐ = partial, beta or limited. ❌ = not offered. ? = not found or unverified. "SH" = self-hosted.

| Capability | Devin | Factory | Codex cloud | Claude Code cloud / CMA | Cursor / Grok Build | Copilot | Jules | Amp | Warp Oz | Ona | OpenHands | Open‑Inspect |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| Web UI sessions | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |
| CLI → cloud hand-off | ✅ | ✅ | ✅ | ✅ (`--cloud/--teleport`) | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ◐ | ❌ |
| Slack | ✅ | ✅ | ✅ | ✅ (Claude Tag) | ✅ | ✅ | ? | ? | ✅ | ✅ | ✅ | ✅ |
| Teams / Google Chat | ✅ / ❌ | ✅ / ✅ | ? | ? | ? | ✅ | ❌ | ? | ? | ? | ? | ❌ |
| Linear / Jira | ✅ / ✅ | ✅ / ✅ | ✅ / ? | ? | ✅ / ? | ? | ❌ | ? | ✅? | ? | ◐ / ✅ | ✅ / ❌ |
| GitHub comment trigger | ✅ | ✅ | ✅ (`@codex`) | ✅ (routines/auto-fix) | ✅ (`@cursor`) | ✅ | ◐ | ? | ✅ | ✅ | ✅ | ✅ |
| Schedules / cron | ✅ | ✅ | ? | ✅ | ? | ◐ (Actions) | ✅ | ? | ✅ | ✅ | ✅ | ✅ |
| Generic webhook trigger | ✅ | ✅ | ? | ✅ (API trigger) | ? | ❌ | ❌ | ? | ✅ | ✅ | ✅ | ✅ |
| Public REST API + service accounts | ✅ | ✅ | ◐ (SDK) | ✅ (CMA) | ✅ | ◐ | ✅ (alpha) | ? | ✅ | ? | ✅ | ◐ |
| Desktop / computer use / video | ✅ | ✅ | ◐ | ◐ | ✅ | ? | ❌ | ? | ? | ? | ◐ | ✅ (VNC) |
| Human takeover / IDE / SSH | ✅ | ✅ (SSH) | ❌ | ◐ (teleport) | ✅ (remote desktop) | ◐ | ❌ | ? | ? | ✅ | ✅ | ✅ |
| Preview URLs | ✅ | ✅ (port-fwd) | ? | ❌ | ✅ | ❌ | ❌ | ? | ? | ✅ | ✅ | ? |
| PR auto-fix on CI / review | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ (CI fixer) | ? | ? | ✅ | ✅ | ? |
| PR review bot | ✅ | ✅ | ✅ | ✅ | ✅ (Bugbot?) | ✅ | ✅ (critic) | ? | ? | ? | ✅ | ? |
| Multi-agent orchestration | ✅ (Bots, workflows) | ✅ (Workstreams, Missions) | ◐ | ✅ (Projects) | ✅ | ◐ | ❌ | ? | ✅ (Factories) | ✅ (fleet) | ◐ | ✅ |
| Playbooks / skills / knowledge | ✅ | ✅ | ✅ (skills) | ✅ | ✅ | ✅ | ✅ (memory) | ? | ✅ | ? | ✅ | ◐ |
| Setup script → snapshot | ✅ (Blueprints) | ✅ | ✅ | ✅ | ✅ | ✅ (Actions) | ✅ | ✅ | ✅ (image) | ✅ (prebuilds) | ✅ (images) | ✅ |
| Persistent computers | ❌ (ephemeral) | ✅ | ? | ◐ (paused VM) | ◐ | ❌ | ❌ | ✅ (orbs) | ? | ✅ | ◐ | ◐ |
| Egress allowlist | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ | ? | ✅ (Ent) | ? | ✅ | ? | ❌ |
| Credential-injecting proxy | ◐ (approval) | ❌ | ✅ (HTTP secrets) | ✅ (network secrets) | ❌ | ? | ❌ | ? | ? | ✅ (OIDC) | ❌ | ❌ |
| Self-hosted workers (outbound) | ✅ (Outposts) | ✅ (OpenCompute, BYOM) | ? (Ona) | ✅ | ✅ (pools) | ✅ (ARC) | ❌ | ✅ | ✅ | ✅ | ✅ | ◐ |
| Self-hosted control plane | ❌ | ◐ (air-gap CLI) | ❌ | ◐ (CMA licence) | ❌ | ◐ (GHES) | ❌ | ❌ | ❌ | ❌ | ✅ (licensed) | ✅ (single-tenant) |
| BYOK / any model | ❌ | ✅ | ❌ | ◐ (Bedrock/Vertex) | ◐ | ◐ | ❌ | ✅ | ? | ◐ | ✅ | ✅ |
| Org hierarchy | Ent → Org | Root → nested orgs | Workspace | Org | Team | Ent → Org → Repo | ❌ | Workspace | Team | Org | Org | ❌ |
| Custom roles / RBAC | ✅ (40 perms) | ◐ (3 roles) | ✅ | ✅ | ◐ | ✅ | ❌ | ◐ | ? | ✅ | ◐ (3 roles) | ❌ |
| SSO / SCIM | ✅ / ✅ | ✅ / ✅ | ✅ / ✅ | ✅ / ✅ | ✅ / ? | ✅ / ✅ | ❌ | ✅ / ✅ | ✅ / ? | ✅ | ✅ / ◐ | ❌ |
| Audit log | ✅ (API) | ✅ | ✅ (Compliance API) | ✅ | ? | ✅ | ❌ | ✅ | ? | ✅ | ? | ❌ |
| Model allowlist policy | ◐ | ✅ | ✅ | ✅ | ? | ✅ | ❌ | ✅ | ? | ? | ✅ | ❌ |
| Command / MCP policy | ✅ (MCP, profiles) | ✅ (rules, MCP) | ✅ | ✅ | ✅ (hooks) | ◐ | ❌ | ✅ (MCP) | ? | ✅ (deny list) | ? | ❌ |
| Hierarchical "only-tighten" policy | ✅ (mandatory profiles) | ✅ (best) | ✅ | ✅ (managed settings) | ◐ | ✅ | ❌ | ? | ? | ? | ❌ | ❌ |
| Budgets per org / group / user | ✅ (tree) | ✅ | ✅ | ◐ | ✅ (spend limit) | ✅ | ❌ | ✅ | ? | ? | ✅ | ❌ |
| Usage analytics API | ✅ | ✅ (+OTEL) | ✅ | ✅ | ✅ | ✅ | ❌ | ✅ | ? | ✅ | ◐ | ❌ |
| Pricing unit | ACU / credits | credits (tokens + compute) | credits per token | plan limits; tokens + $/session-hr | tokens at model rate | AI credits + Actions min | tasks/day | tokens + orb-minutes | $ usage + agent-hr | ? | $ via gateway | your bills |

---

## 3. The common core = our MVP

Every serious product has all of the items below. Nobody pays without them, so we must ship them.

### 3.1 Tenancy and access

- **Org → Project (repo group) → Member**, plus **service accounts** with API tokens.
- Built-in roles **Owner / Admin / Member / Viewer**, backed by permission strings so custom roles are a later UI addition, not a migration.
- **OIDC SSO** in the MVP (SAML and SCIM in v1.1; every enterprise competitor has them).
- **Audit log** of every admin mutation and every session start, with actor, source, target, payload and timestamp, run-as principal and trigger kind (copy Factory's fields). Queryable by API.

### 3.2 Environment → Computer

- **Environment/Blueprint**: repo(s), base image, setup script (one-time, baked) plus a maintenance script (run at session start), env vars, secret bindings, network policy.
- **Build → Snapshot**: versioned, pinnable, rebuilt on change plus periodically.
- **Computer**: an ephemeral VM/container from the snapshot per session (default). Sleeps when idle with disk state preserved. Hard TTL.
- **Worker protocol** (we copy everyone's shape): workers run `factory-worker` and **poll over outbound HTTPS**, claim from a **Pool** queue with a **lease + heartbeat (~60 s)**, run the harness, and stream events back. An optional **orchestrator** creates one machine per session (AWS EC2/Firecracker + k8s + bare Linux hosts).
- **Owner-lock / per-session wipe** for isolation (Claude's "runner locks to one owner" rule is simple and good).

### 3.3 Session (end-user surface)

- Start from **web, CLI, API, GitHub issue/PR comment, Slack** (MVP). **Linear/Jira and schedules** follow.
- Session view: chat, live event stream (tool calls), terminal output, **diff**, artifacts. Follow-up messages, interrupt/stop.
- **PR workflow**: branch per session, open PR attributed to the requesting user, **react to review comments and failed CI (bounded rounds, e.g. Stripe's 2)**.
- Repo instructions: honour **`AGENTS.md`** and **skills (`SKILL.md`)**; org-level prompt templates.

### 3.4 Inference layer

- **ModelProvider** connections (Anthropic, OpenAI, Bedrock, Vertex, Azure, OpenAI-compatible) with org/project **model allowlists**.
- A single internal **gateway** that meters tokens per session/user/project and **enforces budgets per request** (OpenHands-style, so a limit stops a running session).

### 3.5 Policy, secrets and limits

- **Secrets**: org / project / personal / session scope. Write-only (redacted). Injected as env vars on demand. Never baked into snapshots.
- **Network egress allowlist** per environment (None / Limited+domains / Full).
- **MCP server allowlist**; command allow/ask/block rules; autonomy/approval mode.
- **Policy inheritance that can only tighten** downward (org → project → session).
- **Budgets**: monthly caps at org, project and user level. Per-session hard caps (Devin's `max_acu_limit`). Concurrency limits per org/user.

### 3.6 Metering and billing primitives

- Meter **tokens (by model) + computer-seconds (by size)** per session. Expose them as cost in $.
- Usage dashboard and usage API. Alerts at thresholds.

### 3.7 API

- REST + **SSE event stream**: `POST /sessions` (prompt, repos, environment, model, budget, `structured_output_schema`, `run_as`), `POST /sessions/{id}/messages`, `/interrupt`, `GET /sessions/{id}/events`.
- Outgoing **webhooks** on session state changes.
- Service-account auth; `create_as_user` impersonation gated by a permission.

---

## 4. Differentiators worth copying (ranked by value ÷ cost)

1. **Credential-injecting egress proxy.** Claude "network secrets" and the GitHub proxy keep secrets out of the VM entirely and attach them to matching outbound requests by host. Devin and Codex offer partial versions. It kills the biggest agent-security risk (prompt-injection exfiltration of tokens). In Rust this is a natural component: a per-computer MITM proxy with a host → credential map, which also enforces the egress allowlist. **High value; do it in v1.**
2. **Hierarchical policy with explicit merge semantics** (Factory). Allowlists are ceilings, blocklists are unions, scalars are first-wins, rules resolve by id with block > ask > allow. Devin's **Mandatory vs Recommended** profiles with *intersection*. Write this as a pure function in Rust and test it with properties.
3. **Budget tree** (Devin): nested budgets with a cycle limit over descendants, delegated budget admins, and temporary overrides. Combine it with **gateway enforcement** (OpenHands) and **automation-level per-run caps and rate limits** (Devin's 50 runs/h default, queue depth).
4. **Automation object** (Devin): many triggers (OR) → optional **preflight** (LLM filter or script that can drop events or fan out work items) → action (start/message session) with run-as identity, security profile, limits and queueing. This one abstraction covers Slack, GitHub, Linear, PagerDuty, cron and webhooks. Manage it as code (Terraform / YAML in repo).
5. **Snapshot freshness**: Ramp's "rebuild every repo every 30 min" and Devin's push-triggered builds. Combine with **warm pools** (Stripe's 10 s devboxes, OpenHands' Runtime API warm pods, Cursor's warm workers). Time-to-first-token on a session is a felt metric.
6. **Persistent computers as an option** (Factory Droid Computers, Amp orbs): auto-pause/resume, SSH through a relay, port-forward. This is cheap once the worker protocol exists, and important for "agent's own computer" positioning.
7. **Human takeover**: SSH/VS Code Remote via relay (Factory), remote desktop (Cursor), Local Hands (Devin), `--teleport` (Claude). At minimum: SSH relay plus web terminal plus "pull session to my laptop".
8. **Run-as identity and attribution**: PRs attributed to the requester. Slack-triggered runs execute as a service account but bill and authorise against the *sender* (Cursor). `ImpersonateOrgSessions` (Devin). Without this, Open-Inspect's "anyone can touch any repo" flaw appears.
9. **Security profile bound to automations/bots** (Devin): unattended runs get a narrower profile than interactive ones.
10. **OTEL export + Analytics API** (Factory) instead of building a BI product. Ship metrics and spans; let customers use Grafana.
11. **Structured output sessions** (Devin `structured_output_schema`): turns the agent into an API primitive for pipelines (triage, classification, migrations at fleet scale).
12. **Fleet runs across N repos with progress tracking** (Ona, Devin Dynamic Workflows, Factory Workstreams). Implement as a "Batch" that fans out sessions from a template plus a repo list. This is the bridge to "software factory".
13. **Portable export** of sessions, memories, schedules and environments, since Jules users are scrambling to export. Cheap, and a trust signal for an open product.

---

## 5. Hype — skip or defer

- **Voice mode, iMessage bots, Personas, "Dreaming", Devin Coach, Design Mode visual editing**: demo features with no bearing on whether an enterprise buys.
- **Proprietary compute units (ACUs)**: buyers distrust them and the market is moving to tokens + compute. Show dollars.
- **Agent Readiness scores / "Agent Effectiveness" dashboards / Session Insights**: nice later. Emit the data (OTEL) now; dashboards later.
- **Auto-generated repo wikis (DeepWiki/AutoWiki)** and **Ask-the-codebase**: commodity, and many OSS options exist. Optional plugin.
- **Missions / Workstreams / Bots with goals and "Outcomes"**: high-level orchestration on top of sessions. Build sessions + automations + batches first; orchestration is then a harness feature (or a user's script against our API, like Devin's Dynamic Workflows).
- **Red-teaming, security scanners, CVE programmes, Data-analyst agents**: verticals built on top. Not platform.
- **macOS/Windows/GPU/Android computers** in the MVP: valuable but expensive. Design the worker protocol so a Mac mini can be a BYO host (Devin Outposts already supports this) and let customers bring them.
- **Custom-role editor UI** at MVP: ship permission strings plus 4 built-in roles; the editor comes later.

---

## 6. Proposed domain model

### 6.1 Entities

```
Instance (a self-hosted deployment; "enterprise root")
 ├─ IdentityProvider (OIDC/SAML config, SCIM endpoint)              [instance-scoped]
 ├─ Org                                                             (tenant boundary: billing, policy, region)
 │   ├─ Team            (group of Members; IdP-group mapped)        → used for policy/budget/role targeting
 │   ├─ Member          (User × Org, roles[])
 │   ├─ ServiceAccount  (non-human principal; ApiTokens)
 │   ├─ Role            (name, permissions[], builtin|custom)
 │   ├─ RoleBinding     (principal: Member|Team|ServiceAccount, role, scope: Org|Project)
 │   ├─ Project         (≈ repo group / product area; the default scope for envs, secrets, automations)
 │   │    ├─ Repository        (IntegrationRef + full_name + default_branch)
 │   │    ├─ Environment       (blueprint: base_image, setup, maintenance, knowledge_cmds, env_vars,
 │   │    │                     secret_bindings[], network_policy_ref, resources, ttl, persistent: bool)
 │   │    │    └─ Build → Snapshot (immutable, versioned, pinned?, per-pool artifact refs)
 │   │    ├─ Automation        (triggers[], preflight?, action, template_ref, run_as, policy_ref,
 │   │    │                     limits{per_run_budget, rate, concurrency, queue_depth}, enabled)
 │   │    └─ Template / Skill  (prompt template | SKILL.md bundle; scope Org|Project|Personal)
 │   ├─ ModelProvider   (kind: anthropic|openai|bedrock|vertex|azure|openai_compat, base_url, credential→Secret,
 │   │                    region, models[] with prices)                [Instance or Org scope]
 │   ├─ Policy          (scope: Instance|Org|Team|Project|Automation|Session, mode: mandatory|recommended,
 │   │                    model_allow/block, tool_rules[{id, pattern, decision allow|ask|block}],
 │   │                    mcp_allowlist, egress{level, domains, cidrs}, autonomy_max, git_access,
 │   │                    retention_days, feature_flags)
 │   ├─ Budget          (scope node: Org|Team|Project|Member|ServiceAccount|Automation, parent_budget,
 │   │                    period, limit_usd, alert_thresholds[], overrides[{amount, expires_at}])
 │   ├─ Secret          (scope: Org|Project|Environment|Personal|Session, kind: env|http_header|basic|file|totp|cookie,
 │   │                    hosts[] (for proxy injection), redact, require_approval, version)
 │   ├─ Integration     (kind: github_app|gitlab|bitbucket|slack|linear|jira|webhook|pagerduty…, install/creds,
 │   │                    repo/channel scope, automation_scope)
 │   ├─ McpServer       (url|command, auth→Secret, scope, approved: bool)
 │   └─ Pool            (execution target: aws|k8s|byo_hosts|managed; labels; capacity; orchestrator config;
 │        │               registration Secret; shared|personal; region)
 │        └─ Worker/Host (registered machine; status; capacity; labels; version; owner-lock)
 │
 ├─ Computer   (instance of a Snapshot on a Worker: state provisioning|running|paused|terminated;
 │              persistent?: bool; size; ssh_relay; preview_ports[]; ttl; cost meter)
 ├─ Session    (org, project, creator principal, run_as principal, trigger_ref, environment+snapshot,
 │              computer, model, policy (resolved & frozen at start), budget_cap, status,
 │              structured_output_schema?, parent_session? (subagents / batches))
 │    ├─ Run / Turn   (one agent turn: input, model calls, tool calls, tokens, duration, outcome)
 │    ├─ Event        (append-only stream: message, tool_call, tool_result, approval_request, status, cost…)
 │    ├─ Approval     (tool/egress/secret-use request → decision by principal)
 │    └─ Artifact     (diff, PR link, file, screenshot, video, log, structured_output, preview URL)
 ├─ Batch      (template + repo list / work items → child Sessions; progress)
 ├─ Trigger    (materialised inbound event: source, payload, dedupe key → Automation → Session)
 ├─ UsageRecord (session, principal, project, model|compute_size, quantity, unit, cost_usd, ts)  ← gateway + workers
 └─ AuditEvent (actor, actor_kind, source surface, action, target, payload (no secrets), ip, ts, request_id)
```

### 6.2 Key relationships and rules

- **Policy resolution** happens at session start and is frozen on the session; long-lived sessions re-check on wake.
  - Allowlists intersect.
  - Blocklists union.
  - Mandatory policies can't be relaxed below them.
  - Recommended policies can be overridden only by principals with `policy.override`.
  - Tool rules resolve by id; block > ask > allow.
- **Budget check** runs in the inference gateway per model call and in the scheduler per computer-minute. It walks Session cap → Automation → Member/ServiceAccount → Team/Project → Org; every ancestor must have headroom.
- **Run-as**: `creator` is who or what started the session (a user, or a service account for a trigger). `run_as` is the identity whose repo permissions, secrets (personal), budget and attribution apply. Starting a session `run_as` someone else needs `sessions.impersonate`. Trigger-originated sessions map the external user (Slack/GitHub login) to a Member through an identity "phonebook" (Devin has one), else fall back to the automation's service account.
- **Repo access** is checked against the SCM's own permissions for `run_as` (fixing Open-Inspect's flaw), not just "the GitHub App can see it".
- **Secrets** are never written to snapshots or events. Proxy-injected (`http_header` kinds) where possible; env-bound otherwise. Every use emits an audit event; `require_approval` creates an Approval.
- **Pools** let one deployment mix AWS autoscaled microVMs, k8s, and BYO Linux hosts or Mac minis. Environments declare `runs_on` labels and the scheduler matches them to pools allowed by policy.

### 6.3 Permission scopes

Format: `resource.action`, checked against RoleBindings at Org or Project scope.

| Area | Scopes |
|---|---|
| Instance (super-admin) | `instance.manage`, `orgs.create`, `orgs.manage`, `idp.manage`, `providers.manage_global`, `pools.manage_global`, `audit.view_global` |
| Org admin | `org.settings.manage`, `members.view`, `members.manage`, `roles.manage`, `teams.manage`, `service_accounts.manage`, `api_tokens.manage_own`, `api_tokens.manage_all` |
| Projects / repos | `projects.create`, `projects.manage`, `repos.connect`, `integrations.manage` |
| Environments | `environments.view`, `environments.manage`, `builds.trigger`, `snapshots.pin` |
| Execution | `pools.view`, `pools.manage`, `pools.use:<pool>` (who may route to BYO hosts), `computers.view`, `computers.manage`, `computers.ssh`, `computers.persistent.create` |
| Sessions | `sessions.create`, `sessions.view_own`, `sessions.view_all`, `sessions.message_all` (steer others' sessions), `sessions.terminate_all`, `sessions.impersonate`, `sessions.share`, `sessions.export` |
| Automations | `automations.view`, `automations.manage`, `automations.personal`, `triggers.policy.manage` (which sources may trigger) |
| Templates / skills | `templates.manage_org`, `templates.manage_project` |
| Secrets | `secrets.manage_org`, `secrets.manage_project`, `secrets.manage_personal`, `secrets.approve_use` |
| Models | `models.providers.manage`, `models.policy.manage` |
| Policy | `policy.view`, `policy.manage`, `policy.override` (recommended only) |
| Money | `budgets.view_own`, `budgets.view_all`, `budgets.manage`, `budgets.grant_override`, `usage.view_own`, `usage.view_all`, `billing.manage` |
| Compliance | `audit.view`, `audit.export`, `retention.manage` |
| Approvals | `approvals.decide` (egress/secret/tool asks for others' sessions) |

**Default roles:**

- **Owner**: everything at org scope.
- **Admin**: everything except `billing.manage`, `roles.manage` and `org delete`.
- **Member**: `sessions.create`, `sessions.view_own`, `automations.personal`, `secrets.manage_personal`, `environments.view`, `usage.view_own`, `budgets.view_own`, `pools.use:<default>`.
- **Viewer**: `*.view_own` + `sessions.view_all` (read-only).
- **Automation service account**: `sessions.create` + `pools.use:<x>` + optionally `sessions.impersonate`.

---

## 7. Where open-source + AWS + bring-your-own-Linux is a real wedge

1. **Control-plane sovereignty, not just execution sovereignty.**
   - Even "self-hosted" Devin, Claude, Cursor, Factory and Warp send prompts, tool outputs, file contents and transcripts to the vendor (Claude: "session content still goes to `api.anthropic.com`"; Cursor sends file contents, terminal output and diffs).
   - The only full-stack self-host options are **licence-gated** (Anthropic CMA server, by request; OpenHands Enterprise server, commercial) or **single-tenant hobby** (Open-Inspect).
   - Regulated buyers (finance, defence, health, EU public sector) are told no: Claude cloud sessions are unavailable with ZDR/CMK/HIPAA, Managed Agents are not ZDR, and Devin has no BYOK.
   - An **Apache/MIT multi-tenant control plane with real RBAC, policy and budgets** that runs entirely in the customer's AWS account or on-prem is unclaimed.
2. **Model neutrality is now a risk-management argument, not a preference.**
   - Anthropic cut Ona's Claude access after the OpenAI deal.
   - Cursor is now xAI's Grok Build.
   - Copilot, Codex and Claude Code each favour their parent's models.
   - Devin has no BYOK.
   - Our ModelProvider + gateway (Bedrock/Vertex/Azure/OpenAI-compatible/vLLM) with per-org allowlists makes "your contract, your keys, your rates, swap any time" the default.
3. **Vendor-death insurance.** Jules is shutting down, Ona Cloud wound down and Cursor was renamed in 2026. Open source plus export means environments, skills, automations and transcripts outlive any vendor.
4. **Heterogeneous fleets in one scheduler.** Competitors bolt self-hosting onto one execution style (Copilot: Actions runners; Claude: runners pinned to one owner; Cursor: worker per chat). A first-class **Pool** abstraction that mixes AWS (EC2/Firecracker autoscale, spot with `retire-at` semantics), k8s and **existing Linux boxes or Mac minis/GPU hosts** under the same policy and budget engine fits how platform teams actually own compute (Stripe's devboxes, Ramp's Modal). Persistent computers on BYO hosts are close to free for the customer.
5. **Transparent cost.** Pass-through tokens at the customer's own provider rates plus their own compute, with no ACU or credit abstraction and no per-agent-hour platform fee (Warp $3/h; Claude $0.08/session-h; Amp enterprise orb pricing). Monetise support, the hosted edition and enterprise add-ons instead.
6. **Security that is auditable because it is open.** The egress proxy, credential injection, policy merge engine and audit log can be read and verified by the customer's security team. Closed vendors ask for trust; we can show code. Rust helps here (memory-safe proxy and worker).
7. **Internal-platform builders are the beachhead.**
   - Ramp, Stripe, Coinbase and others built Inspect/Minions-style systems in-house; LangChain's Open SWE and Open-Inspect exist because others want the same.
   - Those projects lack multi-tenancy, RBAC, budgets, policy and audit (Open-Inspect explicitly).
   - We are "the platform team's Inspect, with enterprise controls, self-hosted": a better fit than buying Devin and then fighting its network model.

**Where we should *not* fight:**

- Desktop/IDE polish (Cursor, Factory App, Devin Desktop).
- Vertical agents (security scanning, oncall, data analyst).
- Proprietary-model quality.

Integrate harnesses (Claude Agent SDK / Codex / OpenCode / goose / OpenHands SDK) behind a harness interface instead of competing on the agent loop.

---

## 8. Sources

### Primary

**Devin**

- docs index <https://docs.devin.ai/llms.txt>
- API v3 permissions <https://docs.devin.ai/api-reference/v3/overview>
- create session <https://docs.devin.ai/api-reference/v3/sessions/post-organizations-sessions>
- migration guide <https://docs.devin.ai/api-reference/getting-started/migration-guide>
- blueprints <https://docs.devin.ai/onboard-devin/environment/blueprints.md>
- outposts <https://docs.devin.ai/cloud/outposts/overview.md>
- security profiles <https://docs.devin.ai/product-guides/security-profiles.md>
- secrets <https://docs.devin.ai/product-guides/secrets.md>
- automations <https://docs.devin.ai/product-guides/automations.md>
- playbooks <https://docs.devin.ai/product-guides/creating-playbooks.md>
- usage <https://docs.devin.ai/admin/billing/usage.md>
- self-serve plans <https://docs.devin.ai/admin/billing/self-serve.md>
- budgets <https://docs.devin.ai/admin/billing/budgets>
- deployment <https://docs.devin.ai/enterprise/deployment/overview.md>
- 2026 release notes <https://docs.devin.ai/release-notes/2026.md>
- pricing <https://devin.ai/pricing>

**Factory**

- docs index <https://docs.factory.com/llms.txt>
- organisation model <https://docs.factory.com/enterprise/organization-model.md>
- hierarchical settings <https://docs.factory.com/enterprise/hierarchical-settings-and-org-control.md>
- identity <https://docs.factory.ai/enterprise/identity-and-access>
- audit log <https://docs.factory.com/enterprise/audit-log.md>
- deployment <https://docs.factory.com/enterprise/network-and-deployment.md>
- OpenCompute <https://docs.factory.com/opencompute/overview.md>
- Droid Computers <https://docs.factory.com/droid-computers/overview.md>
- sessions API <https://docs.factory.com/api-reference/sessions.md>
- individual pricing <https://docs.factory.com/pricing/individuals.md>
- organisation pricing <https://docs.factory.com/pricing/organizations.md>
- pricing page <https://factory.com/pricing>

**OpenAI Codex**

- cloud <https://learn.chatgpt.com/docs/cloud>
- admin setup <https://learn.chatgpt.com/docs/enterprise/admin-setup>
- legacy internet access <https://developers.openai.com/codex/cloud/internet-access>

**Anthropic**

- cloud sessions <https://code.claude.com/docs/en/claude-code-on-the-web>
- cloud environments <https://code.claude.com/docs/en/cloud-environments>
- self-hosted environments <https://code.claude.com/docs/en/self-hosted-environments>
- Managed Agents <https://platform.claude.com/docs/en/managed-agents/overview>
- self-hosted Managed Agents <https://platform.claude.com/docs/en/managed-agents/self-hosted>

**Cursor / Grok Build**

- cloud agents <https://docs.grok.com/build/agents-window/cloud-agent>
- self-hosted machines <https://docs.grok.com/build/agents-window/cloud-agent/self-hosted.md>
- setup (redirects) <https://cursor.com/docs/cloud-agent/setup>

**GitHub Copilot**

- about the agent <https://docs.github.com/en/copilot/concepts/agents/coding-agent/about-coding-agent>
- customise the environment <https://docs.github.com/en/copilot/how-tos/use-copilot-agents/coding-agent/customize-the-agent-environment>
- billing changelog <https://github.blog/changelog/2026/04/27/github-copilot-is-moving-to-usage-based-billing/>

**Others**

- Jules API <https://developers.google.com/jules/api>
- Jules changelog <https://jules.google/docs/changelog/>
- Warp Oz <https://docs.warp.dev/platform/>
- Warp pricing <https://www.warp.dev/pricing>

**OpenHands**

- docs <https://docs.openhands.dev/llms.txt>
- architecture <https://docs.openhands.dev/enterprise/architecture.md>
- roles <https://docs.openhands.dev/openhands/usage/cloud/organizations/roles-permissions.md>
- budgets <https://docs.openhands.dev/openhands/usage/cloud/organizations/budgets.md>

**OSS and practitioners**

- Open-Inspect <https://github.com/open-inspect/background-agents>
- Open SWE <https://www.langchain.com/blog/open-swe-an-open-source-framework-for-internal-coding-agents>, <https://github.com/langchain-ai/open-swe/issues/885>
- Ramp Inspect <https://modal.com/blog/how-ramp-built-a-full-context-background-coding-agent-on-modal>, <https://newsletter.pragmaticengineer.com/p/why-ramp-built-inspect>
- Stripe Minions <https://stripe.dev/blog/minions-stripes-one-shot-end-to-end-coding-agents>, <https://stripe.dev/blog/minions-stripes-one-shot-end-to-end-coding-agents-part-2>
- Ona's write-up <https://ona.com/stories/ramp-stripe-background-agent-infrastructure>

### Third-party (used only where marked [3P])

**Market events**

- Ona/OpenAI <https://www.forbes.com/sites/janakirammsv/2026/06/13/openai-buys-ona-to-run-codex-agents-inside-enterprise-clouds/>, <https://agentsandboxes.org/sandboxes/ona-gitpod/>
- Cursor/SpaceX <https://en.wikipedia.org/wiki/Cursor_(company)>
- Jules shutdown <https://www.softwr.com/news/google-jules-shutdown-2026>, <https://wetheflywheel.com/en/radar/google-jules-review/>

**Pricing and plans**

- Claude Managed Agents <https://fastero.com/blog/claude-managed-agents>, <https://www.truefoundry.com/blog/claude-managed-agents-pricing>
- Codex <https://replicas.dev/resources/codex-pricing>, <https://www.sinatra.dev/blog/openai-codex-cloud-pricing-explained>
- Copilot <https://www.sinatra.dev/blog/github-copilot-coding-agent-pricing>
- Cursor <https://www.sinatra.dev/blog/cursor-cloud-agents-explained>
- Amp <https://codetoolpilot.com/amp-review/>, <https://wetheflywheel.com/en/radar/amp-review/>
- OpenHands <https://vibecoding.app/blog/openhands-review>
- Charlie Daemons <https://inite.ai/en/atlas/charlielabs.ai>
- Linear agent <https://atrix.dev/en/blog/linear-ai-credits-explained>

**Other**

- Kilo <https://kilo.ai/docs/code-with-ai/platforms/vscode/whats-new>
- Codex enterprise guide <https://codex.danielvaughan.com/2026/03/27/codex-enterprise-admin-guide/>
