# 03: Agent harness and benchmarks

Research date: 2026-12-15. Sources are linked inline. I checked repository facts (license, primary language, last push, releases, file paths) against the GitHub API on the research date. Anything marked **(unverified)** comes only from secondary sources such as blogs, aggregators or search summaries, or is my own estimate. Treat those claims as leads, not facts.

---

## TL;DR

**Recommendation: build a thin Rust harness of our own (Strategy 1), with the Agent Client Protocol (ACP) as its native wire protocol. Third-party harnesses then come almost for free (Strategy 3). Benchmark everything through Harbor.**

1. **Own harness, `fa` (working name), as a single static Rust binary.** It contains the agent loop, about 11 tools, MCP via `rmcp`, compaction, an append-only session log with resume and fork, permissions, and subagents. Port the tool designs and prompts from **Codex** (Apache-2.0, already Rust; its `apply-patch` crate can be vendored as-is) and from **OpenCode** and **Pi** (both MIT). Do not copy Claude Code prompts (proprietary) or Crush prompts (FSL-1.1). The minimum tool list and the source files to port are in [Minimum viable tool list](#minimum-viable-tool-list-and-what-to-copy).
2. **Speak ACP v1 over stdio between the harness and our sandbox daemon.** ACP is already spoken natively or through an adapter by OpenCode (`opencode acp`), Codex (`codex-acp`), Claude Code (`claude-agent-acp`), Goose (`goose acp`), Gemini CLI (`--acp`), Cline, Pi (`pi-acp`) and Droid (`droid exec -o acp`). Because of that, "customer picks OpenCode, Codex, Claude Code or Droid" costs one ACP client in our daemon, not N integrations. The daemon translates ACP into our own durable, sequenced event envelope for the Rust control plane (see [Proposed wire protocol](#proposed-eventwire-protocol)).
3. **Why not embed or fork one harness?**
   - The two best candidates are both moving targets. OpenCode did a v2 rewrite in Oct–Dec 2026 and its HTTP API is labelled "Experimental". Codex ships several alpha releases a day across 150+ crates, none of them published to crates.io.
   - Codex only speaks the OpenAI Responses API to custom providers, and its prompts are tuned for GPT.
   - We would carry a large fork to get gateway, metering and event-schema control that a 5–10k LOC harness gives us directly.
   - The evidence says a thin harness is not a quality handicap. Vals.ai's independent Terminal-Bench 4.1 runs use the ~bash-only **mini-swe-agent** for every model, and its top score (71.7%) sits above the vendor-harness numbers in the official 4.1 announcement (≤65.8%). Run conditions differ, so this is not a like-for-like comparison.
4. **Claude Code, Droid and Amp can only be "bring your own credential" options.** Anthropic's terms for running Claude Code "in hosted sandboxes or other agent infrastructure" forbid us to "pay for, resell, or intermediate Claude usage". Each end user must authenticate with their own key or subscription ([legal page](https://code.claude.com/docs/en/legal-and-compliance)). We therefore cannot run Claude Code through our metered gateway as the default. Droid and Amp are proprietary and bill through their vendors. Codex, OpenCode, Goose and Pi are permissively licensed and can be pointed at our gateway.
5. **Benchmarks: use Harbor** ([harbor-framework/harbor](https://github.com/harbor-framework/harbor), Apache-2.0, v0.28.0 on 2026-12-04). Harbor is the official runner for Terminal-Bench 2.x–4.x and has 80+ adapters, including SWE-bench Verified, SWE-bench Pro, Multi-SWE-bench, SWE-Lancer, Aider Polyglot, FeatureBench and SWE-rebench. It runs **any ACP agent** with no Python code, and accepts a **custom sandbox** (`-e my_module:MySandbox`). That means the same suite also exercises our own sandbox backend.
   - **CI smoke** (per PR): about 15 minutes, under $5.
   - **Nightly:** about 2–4 hours, $100–500.
   - **Release:** about 1 day, $2–6k.
   - Details are in [Part B](#part-b-benchmarks).

The rest of this document gives the evidence.

---

## Part A: Harness options

### A.1 Comparison table

Legend: ✅ yes · ⚠️ partial or with caveats · ❌ no. "Gateway OK" means we can set a custom base URL and per-session credentials, route through our inference gateway, and meter there, within both the license and the vendor's terms.

| Harness | License (embed/fork/redistribute commercially?) | Language | Headless or server mode → wire protocol | Gateway OK (providers) | Permissions | MCP | Sessions: persist / resume / fork | Subagents | Extensibility | Health (2026-12-15) | Benchmark standing |
|---|---|---|---|---|---|---|---|---|---|---|---|
| **OpenCode** ([anomalyco/opencode](https://github.com/anomalyco/opencode); `sst/opencode` redirects here) | **MIT** ✅ | TypeScript/Bun core. A Rust TUI client (`cli-rs`) is in preview | `opencode serve`: HTTP + OpenAPI 3.1 (215 ops, "Experimental"). `opencode run --format json` (NDJSON). `opencode acp`. JS and Go SDKs (MIT) | ✅ Any provider via config: Anthropic, OpenAI, Bedrock, OpenAI-compatible, many more | ✅ Rule-based allow/ask/deny per action and resource, with a shell command scanner ([docs](https://opencode.ai/docs/permissions/)) | ✅ | ✅ / ✅ / ✅ (fork, revert endpoints) | ✅ (`subagent` tool) | Plugins, skills, hooks, custom agents | Very active: 233k★, v2.5.1 on 2026-12-09 | On Harbor (`opencode`, `opencode_v2`, `acp:opencode`). No 4.x vendor number found **(unverified)** |
| **Codex CLI** ([openai/codex](https://github.com/openai/codex)) | **Apache-2.0** ✅ | **Rust** (`codex-rs`) | `codex exec --json` (JSONL). `codex app-server`: JSON-RPC-lite over stdio, WS or unix socket, with thread/turn/item primitives, approvals, fork/rollback ([README](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md)). **`codex exec-server`**: tool execution over WS in a remote environment ([README](https://github.com/openai/codex/blob/main/codex-rs/exec-server/README.md)). MCP server mode. `codex-acp` | ⚠️ `model_providers.<id>.base_url` + `env_key`, but **only `wire_api = "responses"`**; Chat Completions was removed in Feb 2026 ([discussion #7782](https://github.com/openai/codex/discussions/7782)). Bedrock auth is supported. For Anthropic models the gateway must expose `/v1/responses` | ✅ Sandbox policies (seatbelt, landlock/bwrap, Windows), approval policies, `execpolicy` rules, network proxy | ✅ (rmcp client and server) | ✅ / ✅ / ✅ (`thread/fork`, `thread/rollback`) | ✅ (`multi_agents`: spawn/send/wait/close) | Hooks, skills, plugins, code mode | Extremely active: 138k★, several alpha tags per day (`rust-v0.179.0-alpha.3` 2026-12-15). **No crates.io releases** of `codex-core` or `codex-apply-patch` | TB 4.1: GPT-6.1 Sol + Codex 60.9% ([tbench](https://www.tbench.ai/news/terminal-bench-4-1)). TB 3.0: #1 (GPT-5.6 Sol, 34.4%). Harbor-Index #1 (GPT-5.5, 25.6%) |
| **Claude Code / Claude Agent SDK** | ❌ Proprietary. The SDK is governed by Anthropic's Commercial Terms. The Python wrapper repo is MIT but bundles the CLI binary ([overview](https://code.claude.com/docs/en/agent-sdk/overview)). Hosting it requires an **unmodified binary, no intermediated billing, and the end user's own credential** ([legal](https://code.claude.com/docs/en/legal-and-compliance)) | TS (closed) | `claude -p --output-format stream-json --input-format stream-json`; Agent SDK (Py/TS); `claude-agent-acp` adapter | ⚠️ Technically `ANTHROPIC_BASE_URL`/Bedrock/Vertex/Foundry work. **Contractually**, our metered gateway cannot pay for or resell the usage, so it is BYO credential only. Anthropic models only | ✅ Permission modes, rules, hooks | ✅ | ✅ / ✅ / ✅ | ✅ | Hooks, skills, plugins, subagents | Very active | TB 4.1 #1–2: Opus 5.5 65.8%, Sonnet 5.5 63.9% |
| **Factory Droid** (`droid exec`) | ❌ Proprietary ([Factory-AI/factory](https://github.com/Factory-AI/factory) has no license file) | Closed | `droid exec -o text\|json\|stream-json\|stream-jsonrpc\|acp`; multi-turn via `--input-format stream-jsonrpc` (`droid.initialize_session`, `droid.add_user_message`, `droid.request_permission`) ([docs](https://docs.factory.com/droid-exec/overview)) | ⚠️ BYOK `customModels` with `baseUrl` (anthropic, openai, generic-chat-completion-api) ([BYOK](https://docs.factory.com/model-independence/byok)), but a Factory account and key are still required. Redistribution terms not checked **(unverified)** | ✅ `--auto low\|medium\|high` autonomy levels | ✅ | ✅ (`-s <session_id>`) | ✅ | Hooks, skills, custom droids | Active (CLI v1.21.0, 2026-11-25 **(unverified)**) | Historically claimed TB 1.0/2.0 #1. Not in the TB 4.1 top-10 published in the announcement **(unverified)** |
| **Goose** ([aaif-goose/goose](https://github.com/aaif-goose/goose); moved from block/goose to the Linux Foundation AAIF) | **Apache-2.0** ✅ | **Rust** | `goose run` (headless), **`goose acp`** (stdio), `goose serve` (HTTP/WS ACP). Moving to ACP-only and removing the bespoke REST `goosed` ([discussion #7697](https://github.com/aaif-goose/goose/discussions/7697)) | ✅ Anthropic, OpenAI, OpenAI-compatible, Google, Databricks, Bedrock via providers. Reusable crates **`oi-kit-providers`**, **`oi-kit-agent`** and **`oi-kit-context-management`** (Apache-2.0, `0.1.0-alpha.16`) | ✅ Autonomous / approve / smart-approve modes **(unverified detail)** | ✅ (MCP-native "extensions") | ✅ | ✅ | Recipes, extensions, skills | Active: 57.7k★, v1.63.0 2026-12-10 | On Harbor (`goose`). No current TB number found **(unverified)** |
| **Pi** ([earendil-works/pi](https://github.com/earendil-works/pi), formerly badlogic/pi-mono) | **MIT** ✅ | TypeScript | `pi --mode rpc` (strict JSONL commands, responses and events; [rpc.md](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/rpc.md)), `--mode json`, in-process SDK, `pi-acp` (community) | ✅ Multi-provider `ai` package, custom providers and base URLs | ⚠️ **No per-call approval by design**: "it does not ask for approval before every tool call" ([security.md](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/security.md)). Relies on the sandbox | ✅ (now built in) | ✅ (session format documented) | Via extensions | Extensions, skills, packages, "durable" package | Very active: 127k★, v1.10.0 2026-12-11 | On Harbor (`pi`). Used as the ASP reference harness |
| **Amp** | ❌ Proprietary | Closed | `amp -x --stream-json [--stream-json-input]`, Claude-Code-compatible stream JSON ([news](https://ampcode.com/news/streaming-json)) | ❌ `AMP_API_KEY`, billed through Amp. No BYO base URL found **(unverified)** | ⚠️ No approvals in execute mode by default | ✅ (`--mcp-config`) | ✅ (`amp threads continue`) | ✅ | Toolboxes, skills | Active | No independent 2026 numbers found |
| **Aider** ([Aider-AI/aider](https://github.com/Aider-AI/aider)) | Apache-2.0 ✅ | Python | `aider --message ... --yes` (no structured event stream) | ✅ (litellm) | ⚠️ Confirm prompts only | ❌ upstream | ⚠️ chat history only | ❌ | ⚠️ | **Stalled**: last push 2026-05-22, last release v0.86.2 (Feb 2026), maintainer unresponsive ([issue #5647](https://github.com/Aider-AI/aider/issues/5647)). Community fork *cecli* is active **(unverified)** | Polyglot leaderboard frozen since ~Nov 2025 |
| **OpenHands** ([Agent SDK](https://github.com/OpenHands/software-agent-sdk)) | MIT ✅ (SDK) | Python | Built-in **agent-server** (REST + WebSocket), remote workspaces, event-sourced state ([paper](https://arxiv.org/abs/2511.03690)) | ✅ litellm, 100+ providers | ✅ Confirmation policies plus an LLM security analyzer | ✅ | ✅ Event-sourced, replayable | ✅ (delegation) | Tools, skills, hooks | Active: v1.71.1 2026-12-14 | SWE-bench Verified 76.6% (paper). [OpenHands Index](https://index.openhands.dev) |
| **SWE-agent / mini-swe-agent** ([mini](https://github.com/SWE-agent/mini-swe-agent)) | MIT ✅ | Python | Library/CLI; batch runners for SWE-bench | ✅ litellm | ❌ (bash only, meant for sandboxes) | ❌ | Trajectories only | ❌ | YAML config (~170 lines default) | Active (pushed 2026-12-14) | **Reference harness** for the Scale SWE-bench Pro leaderboard, Vals.ai TB 4.x and DeepSWE |
| **Cline CLI** ([cline/cline](https://github.com/cline/cline)) | Apache-2.0 ✅ | TS | `cline --json` headless (`agent_event` / `run_result` NDJSON), ACP support | ✅ | ✅ Plan/act, auto-approve | ✅ | ✅ | ✅ (parallel agents) | MCP marketplace, rules | Active (CLI 3.x) | On Harbor (`cline`) |
| **Roo Code** | Apache-2.0 | TS | VS Code-centric | ✅ | ✅ | ✅ | ✅ | ✅ | Modes | **Archived** 2026-05 (GitHub `archived: true`) ❌ | n/a |
| **Kilo CLI** ([Kilo-Org/kilocode](https://github.com/Kilo-Org/kilocode)) | MIT ✅ | TS (**fork of OpenCode**) | `kilo run --format json`, same as OpenCode | ✅ | as OpenCode | ✅ | ✅ | ✅ | as OpenCode | Active. Reportedly acquired by Anaconda in Jul 2026 **(unverified)** | n/a (use OpenCode) |
| **Gemini CLI** ([google-gemini/gemini-cli](https://github.com/google-gemini/gemini-cli)) | Apache-2.0 ✅ | TS | `gemini -p -o stream-json` (init/message/tool_use/tool_result/result), `--acp` | ⚠️ Gemini/Vertex only (base URL override exists) | ✅ | ✅ | ✅ | ✅ | Extensions, skills, hooks | Active (v0.72.x **(unverified)**) | On Harbor (`gemini-cli`) |
| **Crush** ([charmbracelet/crush](https://github.com/charmbracelet/crush)) | ⚠️ **FSL-1.1-MIT**: non-compete for 2 years per release, so **do not fork or copy** for a competing product | Go | `crush run` (non-interactive) | ✅ | ✅ | ✅ | ✅ | ⚠️ | LSP tools | Active | n/a |
| **Zed agent + ACP** | Zed is GPL/AGPL (repo reports `NOASSERTION`). The **ACP spec and SDKs are Apache-2.0** ([agentclientprotocol](https://github.com/agentclientprotocol/agent-client-protocol)) | Rust | Zed is the ACP *client*. ACP v1 is JSON-RPC 2.0 over stdio; v2 is a draft (2026-07-20); remote Streamable-HTTP/WS transport is a draft RFD | n/a | ACP `session/request_permission` | ACP passes MCP configs to agents | ACP `session/load`, `session/resume`, `session/list` | ACP has "subagent sessions" updates | n/a | Rust crate `agent-client-protocol` 5.9.0 (2026-12-11). ACP Registry live since 2026-01-28 | n/a |
| **rig** ([0xPlaygrounds/rig](https://github.com/0xPlaygrounds/rig)) | MIT ✅ | Rust | Library only | ✅ Many providers | ❌ | ⚠️ (rmcp integration) | ❌ | ❌ | Tool trait | `rig-core` 0.47.2, very active | n/a: an LLM framework, not a coding harness |
| **oi-kit** (inside the Goose repo) | Apache-2.0 ✅ | Rust | Library: an agent loop as a state machine of `Operation`s, rmcp tools, providers, compaction | ✅ | via operations | ✅ (rmcp) | Conversation-derived state | ⚠️ | ⚠️ | **Alpha** (`0.1.0-alpha.16`) | n/a |

Notes:

- **Codex exec-server** and **Harbor's ASP RFD** ([docs](https://docs.harborframework.com/sandboxes/asp.md)) both formalise the split between the "brain" (the loop and the credentials) and the "hands" (fs and exec in the sandbox). This matters to us: the harness can run outside the sandbox so that gateway credentials never enter it.
- **Anthropic Managed Agents** (hosted harness, with an option for self-hosted sandboxes) is a buy-instead-of-build alternative for Claude-only use. It is out of scope here but worth knowing about ([overview table](https://code.claude.com/docs/en/agent-sdk/overview)).

### A.2 Per-option notes

**OpenCode.** This is the best fully open, multi-provider harness to *run as-is*. It is client/server by design: `opencode serve` exposes an OpenAPI 3.1 HTTP API covering sessions (create, prompt, interrupt, fork, revert), permissions (`/api/permission/request`), forms and a live event log ([server docs](https://opencode.ai/docs/server/)). It also has `opencode acp`.

- **Strengths:**
  - Its permission system is the most thoughtful open one: ordered allow/ask/deny rules per action and resource, last match wins, a shell scanner that splits compound commands, and `once`/`always`/`reject` replies ([docs](https://opencode.ai/docs/permissions/)).
  - It picks the edit tool per model: an `edit` tool for most models and a `patch` tool with a grammar for GPT-style models (`packages/core/src/tool/patch-grammar.txt`).
  - Its shell tool moves long commands to the background ("you will be notified… DO NOT poll") and adds a `wait` tool.
- **Risks:**
  - v2 is a large rewrite (2.0 → 2.5.1 between Oct and Dec 2026) and the HTTP API is labelled *Experimental*.
  - It runs on Bun/TS, so each sandbox image needs that runtime (about 100 MB).
  - The codebase is large (~19.7k files).
- **Files worth reading (branch `dev`):** [`packages/core/src/tool/plugin/`](https://github.com/anomalyco/opencode/tree/dev/packages/core/src/tool/plugin) (edit.ts, shell.ts, read.ts, grep.ts, glob.ts, todo.ts, subagent.ts, webfetch.ts, patch.ts, question.ts, wait.ts), [`packages/core/src/tool/todowrite.txt`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/todowrite.txt), [`patch.txt`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/patch.txt), [`patch-grammar.txt`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/patch-grammar.txt), system prompts in [`packages/core/src/plugin/system-prompt/`](https://github.com/anomalyco/opencode/tree/dev/packages/core/src/plugin/system-prompt) (`anthropic.txt`, `gpt.txt`, …), and compaction in [`packages/core/src/session/compaction.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/session/compaction.ts).

**Codex CLI.** This is the strongest engineering, and it is Rust and Apache-2.0, so it is the best *source to port from*.

- **Protocols:**
  - **app-server** is the richest open protocol for driving a harness: JSON-RPC without the `jsonrpc` field, over stdio, WS or unix socket. It has `thread/start|resume|fork|rollback|list`, `turn/start`, and `item/started|completed` notifications. Approvals arrive as server→client requests (`item/commandExecution/requestApproval`), and schemas can be generated with `codex app-server generate-json-schema`.
  - **exec-server** is a separate JSON-RPC process and filesystem server that a harness can drive remotely over WS. It supports bearer-token auth and a registration/relay mode. It is the closest existing implementation of "harness next to sandbox".
- **Tools:**
  - `exec_command` and `write_stdin`: a unified PTY exec with `cmd`, `workdir`, `tty`, `yield_time_ms` and `max_output_tokens`, plus session IDs for interactive processes ([`shell_spec.rs`](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/shell_spec.rs)).
  - `apply_patch`, a *freeform* tool constrained by a Lark grammar ([`apply_patch_spec.rs`](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/apply_patch_spec.rs), [`apply_patch.lark`](https://github.com/openai/codex/blob/main/codex-rs/core/assets/tools/apply_patch.lark)), with the parser and applier in the standalone crate [`codex-rs/apply-patch`](https://github.com/openai/codex/tree/main/codex-rs/apply-patch).
  - `update_plan` with `{explanation?, plan:[{step, status: pending|in_progress|completed}]}` ([`plan_spec.rs`](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/plan_spec.rs)).
  - Multi-agent tools: spawn, send_input, wait, close, resume.
  - `request_permissions`, `view_image`, `tool_search` and MCP resources.
- **Prompts:** [`gpt_5_2_prompt.md`](https://github.com/openai/codex/blob/main/codex-rs/core/gpt_5_2_prompt.md) and the compaction prompt [`codex-rs/prompts/templates/compact/prompt.md`](https://github.com/openai/codex/blob/main/codex-rs/prompts/templates/compact/prompt.md).
- **Risks if we embed it:**
  - It is Responses-API-only for custom providers.
  - It contains a lot of OpenAI/ChatGPT product surface (accounts, cloud, plugins, Guardian, realtime voice).
  - It churns daily and is not on crates.io, so we would need a git dependency or vendoring.

**Claude Code / Agent SDK.** This is the best product polish, and Claude Code leads TB 4.1 with Opus 5.5 (65.8%). We can only offer it as a **BYO-credential "external agent"**, launched unmodified through `claude-agent-acp` or `claude -p --output-format stream-json`.

- The binding text says that running Claude Code "in hosted sandboxes or other agent infrastructure" requires that "customers may not pay for, resell, or intermediate Claude usage on their end users' behalf" and that "each end user must authenticate with their own Anthropic API key, Claude subscription plan credentials, or 3P inference provider credential" ([legal](https://code.claude.com/docs/en/legal-and-compliance)).
- Branding: we may not use "Claude Code" in product names. "Claude Agent" or "X Powered by Claude" is allowed for SDK-based agents ([overview](https://code.claude.com/docs/en/agent-sdk/overview)).
- **Do not copy its tool descriptions or prompts.** They are not open-licensed.

**Factory Droid.** Its headless design is excellent: `stream-jsonrpc` with explicit `droid.request_permission` and `droid.ask_user` server→client requests, plus `-o acp`. It is proprietary and requires a Factory key, so it can only be a BYO "external agent". BYOK custom models (`customModels[].baseUrl`) could point Droid at a customer's endpoint ([BYOK docs](https://docs.factory.com/model-independence/byok)). Whether Factory's terms allow hosting it for third parties was not checked **(unverified, ask Factory)**.

**Goose.** It is Rust, Apache-2.0, ACP-first, under foundation governance (AAIF), and multi-provider. Its **oi-kit** crates factor the loop into reusable pieces: `oi-kit-agent` (a state-machine loop of `Operation`s, with tools as rmcp tools), `oi-kit-providers` (Anthropic, OpenAI, OpenAI-compatible, Google, Bedrock-style, plus declarative JSON providers) and `oi-kit-context-management` (summarize and compact). It is the most "Rust-native" option for Strategy 1, but the crates are **alpha** and their APIs will move. Read the developer tools at [`crates/goose/src/agents/platform_extensions/developer/`](https://github.com/aaif-goose/goose/tree/main/crates/goose/src/agents/platform_extensions/developer) (shell.rs, edit.rs, tree.rs).

**Pi.** It is deliberately minimal and the best reference for "how little you need". The default coding tool set is just `read`, `bash`, `edit` and `write`; `grep`, `find` and `ls` are optional ([`tools/index.ts`](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/src/core/tools/index.ts)). Its RPC doc is a model of a clean JSONL protocol (strict LF framing, command IDs, backpressure; [rpc.md](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/docs/rpc.md)). It has no approvals by design. Harbor's ASP RFD uses Pi as its reference integration (`pi-asp.ts`).

**OpenHands Agent SDK.** It has the most complete *server* design among the open options: event-sourced state (replaying 358 events takes about 19 ms), a REST/WS agent-server, remote workspaces and a security analyzer ([paper](https://arxiv.org/abs/2511.03690)). It is a good design reference for our event log and resume. It is Python, so it does not fit a Rust stack as an embed.

**mini-swe-agent.** It is the de facto *neutral* harness for benchmarks: Scale's SWE-bench Pro leaderboard, Vals.ai's TB 4.x and DeepSWE all use it. We should run it as our **baseline control** in every benchmark tier. If our harness can't beat mini-swe-agent on the same model, our extra tools aren't helping.

**Aider, Roo, Crush, Amp.** Exclude them as embed or port candidates:

- Aider has stalled.
- Roo is archived.
- Crush is FSL, a non-compete license.
- Amp is proprietary, vendor-billed, and does not prompt for approval in execute mode by default.

**Rust building blocks for Strategy 1:**

- [`rmcp`](https://crates.io/crates/rmcp) 3.14 (the official MCP Rust SDK) for the MCP client.
- [`agent-client-protocol`](https://crates.io/crates/agent-client-protocol) 5.9 for the ACP agent side.
- Vendored `codex-apply-patch` for patches.
- `oi-kit-providers` (alpha) **or** our own ~1.5k-LOC provider layer. We already have an inference gateway, so the harness needs only two wire formats: Anthropic Messages and OpenAI Responses or Chat. The gateway handles Bedrock and other backends.
- `rig-core` is optional. We would use little of it.
- `grep-searcher`/`ignore` (the ripgrep crates) for grep and glob.

### A.3 Strategy comparison

| | (1) Own thin Rust harness, porting designs | (2) Embed or fork one harness | (3) Harness-agnostic via ACP, one default |
|---|---|---|---|
| **What we'd ship** | `fa` binary in each sandbox (or beside it), about 5–10k LOC Rust | Best fit: **OpenCode** (MIT, multi-provider, server API) or **Codex** (Rust, Apache-2.0) | An ACP client in the sandbox daemon, plus registry entries for OpenCode, Codex, Goose, Pi, Claude Code (BYO) and Droid (BYO) |
| **Gateway routing and metering** | Native: per-session scoped gateway token, request-ID tagging, usage events | OpenCode: config `baseURL` + per-session key ✅. Codex: Responses-only, so the gateway must expose `/v1/responses` for every model ⚠️ | Per agent: ✅ for OpenCode, Codex, Goose, Pi. ❌ for Claude Code, Droid, Amp (BYO only, can't meter or resell) |
| **Event schema control** | Full | We map their events (OpenCode SSE / Codex items) and track upstream changes | We map ACP `session/update`, a common denominator. Extra data rides in `_meta` |
| **Security model** | Can move the "brain" outside the sandbox later (Codex exec-server / ASP pattern) without changing tools | Runs inside the sandbox with credentials inside | Third-party agents run inside the sandbox |
| **Maintenance** | We own everything; upstream churn doesn't touch us | Rebasing on OpenCode v2 or Codex daily alphas is a standing tax | Low: ACP v1 is stable. v2 and remote transport are drafts |
| **Time to first agent** | ~4–8 engineer-weeks to reach parity on the basics **(estimate)** | ~1–2 weeks | ~1–2 weeks with OpenCode or Codex as the interim default |
| **Benchmark story** | Harbor `acp` agent with a local registry entry, or a 50-line `BaseInstalledAgent` | Already pre-integrated in Harbor | Each agent is already in Harbor, so A/B testing harnesses at a fixed model is free |
| **Risk** | We under-build compaction, edit robustness or long-running shells | Fork drift; Bun/Node in every image (OpenCode); GPT-tuned prompts (Codex) | Lowest-common-denominator UX; inconsistent permission semantics across agents |

**Recommendation: Strategy 1 + 3 combined.** This is less work than it sounds, because ACP *is* the harness's API.

- **Week 0–2:** build the sandbox daemon's ACP client and the control-plane event pipeline. Ship with **OpenCode via `opencode acp`** as the interim default (MIT, multi-provider, gateway via `baseURL`), and Codex via `codex-acp` as the second option.
- **Weeks 2–8:** build `fa`, our Rust harness, as an ACP agent. Promote it to the default only when the nightly Harbor suite shows it at or above OpenCode and mini-swe-agent at the same model and cost.
- **Ongoing:** keep the other ACP agents as opt-in. Claude Code, Droid and Amp require BYO credentials, enforced in the UI and in billing.

This keeps the owner's "don't overcomplicate" constraint:

- One protocol (ACP) at the harness boundary.
- One event envelope at the control-plane boundary.
- One benchmark runner (Harbor).

### Minimum viable tool list and what to copy

Name tools in the style models already know (Codex and OpenCode share most conventions). Pick the edit tool per model family, as OpenCode does: Anthropic and most open models get `edit`, GPT-5+/Codex models get `apply_patch`. All tool I/O goes through a `Sandbox` trait (`exec`, `read_file`, `write_file`, `stat`, `list`), following ASP's split between the policy layer and the mechanism layer. That way the same tools work whether `fa` runs inside the sandbox or beside it.

| # | Tool | Input schema (JSON Schema essentials) | Copy from (license) | Notes |
|---|---|---|---|---|
| 1 | `shell` (aka `exec_command`) | `{command: string, workdir?: string, timeout_ms?: int (default 120000, max 600000), background?: bool}` → `{output, exit_code, shell_id?}` | OpenCode [`shell.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/shell.ts) (MIT): its description text, timeout→background behaviour and "don't poll" guidance. Codex [`shell_spec.rs`](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/shell_spec.rs) (Apache): `yield_time_ms`, `max_output_tokens`, PTY sessions | Truncate head and tail. Spill full output to a file and return its path (Pi [`truncate.ts`](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/src/core/tools/truncate.ts)) |
| 2 | `shell_input` / `shell_output` (aka `write_stdin`) | `{shell_id: string, chars?: string, yield_time_ms?: int}` | Codex `write_stdin` in `shell_spec.rs` | Covers interactive processes, dev servers and REPLs |
| 3 | `read` | `{path: string, offset?: int (1-based), limit?: int (≤2000)}`. A directory path lists its entries | OpenCode [`read.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/read.ts) (MIT): it also helps with missing folders ("nearest existing parent") | Return line numbers. Accept images and PDFs as attachments later |
| 4 | `edit` | `{path, old_string, new_string, replace_all?: bool}`. `old_string` must be unique unless `replace_all` is set | OpenCode [`edit.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/edit.ts) (MIT): quote, dash and whitespace normalisation plus CRLF-preserving replacement. Pi [`edit.ts`](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/src/core/tools/edit.ts) | The single biggest source of harness failures; port its fuzzy-match tests too |
| 5 | `apply_patch` | Freeform text constrained by the Lark grammar (`*** Begin Patch` … `*** End Patch`) | Codex [`apply_patch.lark`](https://github.com/openai/codex/blob/main/codex-rs/core/assets/tools/apply_patch.lark) + **vendor the [`codex-apply-patch`](https://github.com/openai/codex/tree/main/codex-rs/apply-patch) crate** (Apache) | For OpenAI models. Fall back to a JSON `{patch: string}` for providers without custom/freeform tools |
| 6 | `write` | `{path, content}` | Pi [`write.ts`](https://github.com/earendil-works/pi/blob/main/packages/coding-agent/src/core/tools/write.ts), OpenCode `write.ts` | Require a prior `read` before overwriting (OpenCode/Claude-style guard) |
| 7 | `grep` | `{pattern: regex, path?, glob?, output?: "content"\|"files"\|"count", context?: int, limit?: int}` | OpenCode [`grep.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/grep.ts) (ripgrep-backed) | Implement with the `grep`/`ignore` crates, or run `rg` in the sandbox |
| 8 | `glob` | `{pattern, path?}` → paths sorted by mtime | OpenCode [`glob.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/glob.ts) | |
| 9 | `todo_write` (aka `update_plan`) | `{todos: [{content: string, status: "pending"\|"in_progress"\|"completed"\|"cancelled"}]}` | OpenCode [`todo.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/todo.ts) + [`todowrite.txt`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/todowrite.txt). Codex [`plan_spec.rs`](https://github.com/openai/codex/blob/main/codex-rs/core/src/tools/handlers/plan_spec.rs) | Emitted to the UI as an ACP `plan` update |
| 10 | `web_fetch` | `{url, format?: "markdown"\|"text"\|"html", timeout_ms?}` | OpenCode [`webfetch.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/webfetch.ts) + [`html-markdown.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/html-markdown.ts) | Egress through the control-plane proxy (allowlist, logging) |
| 11 | `task` (subagent) | `{agent: string, description: string (3–5 words), prompt: string, model?: string, session_id?: string}` → `{session_id, output}` | OpenCode [`subagent.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/plugin/subagent.ts). Codex [`multi_agents/`](https://github.com/openai/codex/tree/main/codex-rs/core/src/tools/handlers/multi_agents) | Child session = new ACP session with `parent_session_id`. Depth limit 2 |
| + | MCP tools | Namespaced `<server>_<tool>`, via `rmcp` | OpenCode [`tool/mcp.ts`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/tool/mcp.ts) naming. Codex `codex-rs/rmcp-client` | Customer integrations (Linear, Jira, …) arrive here |
| later | `question`/`ask_user`, `web_search`, `view_image`, `skill`, `wait` | | OpenCode `question.ts`, `wait.ts`, `skill.ts`. Codex `request_user_input`, `view_image` | `wait` matters once background shells exist |

**Prompts to start from:**

- **System prompt:** OpenCode [`system-prompt/anthropic.txt`](https://github.com/anomalyco/opencode/blob/dev/packages/core/src/plugin/system-prompt/anthropic.txt) (MIT) for Claude models and Codex [`gpt_5_2_prompt.md`](https://github.com/openai/codex/blob/main/codex-rs/core/gpt_5_2_prompt.md) (Apache) for GPT models, plus an `AGENTS.md` loader (both harnesses support it).
- **Compaction:** Codex [`compact/prompt.md`](https://github.com/openai/codex/blob/main/codex-rs/prompts/templates/compact/prompt.md) and OpenCode `session/compaction.ts`. Compact at about 80% of the context window. Keep the last N turns verbatim plus the todo list.
- **Baseline:** mini-swe-agent [`config/default.yaml`](https://github.com/SWE-agent/mini-swe-agent/blob/main/src/minisweagent/config/default.yaml) (MIT, ~170 lines), as the "bash-only" control.
- **Keep NOTICE files.** Apache-2.0 code we vendor (Codex apply-patch) and MIT prompt text both require attribution.

**Permissions (MVP):** port OpenCode's model wholesale:

- Ordered rules of `{action, resource-glob, effect: allow|ask|deny}`, with the default `ask` and the last match winning.
- The shell command split into subcommands before matching.
- Replies are `once`, `always` or `reject+feedback`.

In a disposable cloud sandbox most customers will run "allow all except network egress and secrets". The `ask` path matters for org policies and for the web-UI approval flow, which maps onto ACP `session/request_permission`.

---

## Proposed event/wire protocol

There are two hops. Use standard ACP where a standard exists, and our own envelope where durability, multi-tenancy and billing matter.

```
┌──────────── sandbox (microVM/container) ─────────────┐        ┌──────── control plane (Rust) ────────┐
│  harness (fa | opencode acp | codex-acp | …)         │        │                                       │
│        ▲  ACP v1, JSON-RPC 2.0, NDJSON over stdio     │        │  session service ── event store       │
│        ▼                                              │  WS/   │       (append-only, seq per session)  │
│  sandboxd (Rust): ACP client + fs/terminal provider ──┼─gRPC──►│  web UI / API / integrations (SSE)    │
│        (spawns harness, enforces policy, buffers)     │ stream │  billing ← inference gateway usage    │
└───────────────────────────────────────────────────────┘        └───────────────────────────────────────┘
                 harness ──HTTPS (scoped session token)──► inference gateway (Anthropic/OpenAI/Bedrock/compat)
```

### Hop 1: harness ↔ sandboxd: ACP v1 over stdio

- **Methods we use** ([protocol overview](https://agentclientprotocol.com/protocol/overview)):
  - Client→agent: `initialize`, `session/new`, `session/load`, `session/resume`, `session/list`, `session/prompt`, `session/cancel`, `session/set_mode`, `session/set_config_option`.
  - Agent→client: `session/request_permission`, `fs/read_text_file`, `fs/write_text_file`, `terminal/*`, `elicitation/create`.
  - Notification: `session/update`. It carries agent/user/thought message chunks, `tool_call` and `tool_call_update`, `plan`, mode and config updates, usage, compactions and subagent sessions.
- **Extensions** go in `_meta` under a reserved prefix (for example `"_meta": {"wpf": {...}}`):
  - `fork` (`session/fork` is not in v1 core; expose it as `_wpf/session/fork`).
  - Checkpoint and snapshot IDs.
  - Per-step cost.
  - Gateway request IDs, for billing reconciliation.
- **Pin ACP v1.** Add v2 behind capability negotiation once it leaves draft. Don't depend on the remote HTTP/WS transport RFD yet: stdio inside the sandbox is enough.

### Hop 2: sandboxd ↔ control plane: our envelope

The transport is a single long-lived bidirectional stream per sandbox: gRPC or WebSocket, initiated outbound from the sandbox so no inbound ports are needed. Every event is persisted before it is acknowledged, and both directions are resumable by `seq`.

```jsonc
// upstream (sandbox → control plane): one record per event
{
  "v": 1,
  "session_id": "ses_01J…",          // our id; maps 1:1 to ACP sessionId
  "parent_session_id": null,          // set for subagents
  "run_id": "run_01J…",               // one user prompt → one run (ACP prompt turn)
  "seq": 1842,                        // monotonic per session, gapless; resume cursor
  "ts": "2026-12-15T15:04:05.123Z",
  "type": "tool.call.updated",        // see list below
  "payload": { "tool_call_id": "tc_9", "status": "completed", "kind": "execute",
               "title": "cargo test -p api", "content": [ … ], "raw_output_ref": "blob://…" },
  "acp": { "method": "session/update", "update": "tool_call_update" },  // provenance, optional
  "usage": null                        // present on model.step.completed
}
```

**Event types** (a closed enum in Rust, each mapped from ACP):

- **Session lifecycle:** `session.started`, `session.resumed`, `session.forked`, `session.compacted` (with before and after token counts), `session.ended`.
- **Run lifecycle:** `run.started`, `run.completed` (`stop_reason`: `end_turn | max_tokens | max_turn_requests | refusal | cancelled`), `run.failed`.
- **Message streaming:** `message.delta` and `message.completed` (`role`: `assistant | user`, `channel`: `text | thought`).
- **Planning:** `plan.updated`.
- **Tools:** `tool.call.started`, `tool.call.updated`, `tool.call.completed`, carrying ACP `kind` (`read | edit | delete | move | search | execute | think | fetch | other`), `locations[]` and diff content.
- **Permissions:** `permission.requested` and `permission.resolved`.
- **Model usage:** `model.step.completed` (`provider`, `model`, `input_tokens`, `cached_input_tokens`, `output_tokens`, `reasoning_tokens`, `gateway_request_id`, `cost_micros`).
- **Artifacts:** `artifact.created` (diffs, files, PR URLs).
- **Diagnostics:** `log` (stderr, sampled) and `heartbeat`.

**Downstream commands** (control plane → sandbox; each carries a `command_id` and is acked by an event):

- `prompt {session_id, content[], attachments[]}`
- `cancel {session_id}`
- `permission.respond {request_id, outcome: allow_once|allow_always|reject, feedback?}`
- `session.new {agent, model, mode, mcp_servers[], cwd}`
- `session.resume {session_id}`
- `session.fork {session_id, at_seq?}`
- `config.set {session_id, key, value}`
- `compact {session_id}`
- `shutdown {grace_ms}`

**Rules:**

1. **The control plane is the source of truth.** The sandbox keeps a bounded ring buffer (for example 10k events or 50 MB) and replays from the last acked `seq` after a reconnect.
2. **Large payloads go by reference.** Tool output over 64 KB is uploaded to blob storage and the event carries `raw_output_ref`.
3. **Billing never trusts the harness.** The gateway is authoritative for tokens and cost, keyed by a per-session gateway token and `gateway_request_id`. Harness-reported usage is only for UX.
4. **Credentials.**
   - The harness gets a **short-lived, session-scoped, budget-capped gateway token**, never a provider key.
   - For BYO agents (Claude Code, Droid, Amp), the user's credential is injected into that one sandbox and is marked as non-billable to us.
5. **Store each session as two logs.**
   - The verbatim ACP log, for debugging and Harbor ATIF export.
   - The normalized event log, for the UI and API.

   Harbor's generic `acp` agent already emits `acp-events.jsonl` plus an ATIF `trajectory.json`, so the same shape works for benchmark artifacts.

---

## Part B: Benchmarks

### B.1 Comparison table

| Benchmark | Maintainer / activity | License | Size (current) | How a custom harness plugs in | Sandbox needs | Cost & wall-clock: full / smoke | Saturation / contamination |
|---|---|---|---|---|---|---|---|
| **Terminal-Bench 4.x** (default board 4.1, Harbor Hub `terminal-bench/terminal-bench` v4.1.1, rev 6, updated **2026-12-14**) | Laude Institute, Stanford, Harbor team (Marten, Shaw, Konwinski). Very active, run as "continuous benchmarks" with semver per task ([post](https://www.tbench.ai/news/continuous-benchmarks)) | Apache-2.0 (Harbor). Tasks carry a canary GUID | **66 tasks**. 8-hour flat agent timeout. Some tasks need **GPUs**, multi-container setups and separate verifier containers | Harbor: `-a <builtin>`, `-a acp:<id>` / `registry_entry_path`, or `-a my_mod:MyAgent` (`BaseAgent` / `BaseInstalledAgent`) | Docker images; Modal/Daytona for GPU. Custom `BaseEnvironment` possible | The 4.0 leaderboard cost **$116k of inference** across all submissions at max effort ([4.1 post](https://www.tbench.ai/news/terminal-bench-4-1)), so about $1–4k per agent at `-k 5` **(estimate)**. k=1 is about $200–800 **(estimate)**. Wall-clock is bounded by long tasks (hours) | Hardest maintained terminal benchmark. Saturated tasks are removed (two in 4.0). Hardened verifiers in 4.1 counter reward hacking. Leaderboard top: Claude Code + Opus 5.5 65.8%; Vals.ai with mini-swe-agent: GPT-6.3 Astra 71.7% ([Vals](https://www.vals.ai/benchmarks/terminal-bench-4-1)) |
| **Terminal-Bench 2.0 / 2.1** (89 tasks) | Same team. 2.1 (2026-05-06) fixed 28 tasks ([post](https://www.tbench.ai/news/terminal-bench-2-1)) | Apache-2.0 | 89 tasks. Registry also has **`terminal-bench-sample@2.0` (10 tasks)** | Same as 4.x | Docker, no GPU | Cheap and well understood | **Saturated at the top**: about 80–89% on 2.1 **(unverified, aggregators)**. Still good for *regression* testing |
| **Terminal-Bench 3.0** (2026-07-30) | Same team | Apache-2.0 | 74 tasks, 7 domains (DB snapshots, ML checkpoints, RTL, proofs) | Same | GPU, multi-container | Not published | Superseded by 4.x. Top was 34.4% at launch |
| **Harbor-Index 1.0** (2026-06-29) | Stanford, Harbor, Laude | Mixed (per source benchmark) | 82 tasks distilled from 54 benchmarks (HLE, GSO, ARC-AGI-2, SWE-bench Verified, FeatureBench, SciCode, …) | Harbor | Docker/cloud | "A few hundred dollars" for a full frontier run ([post](https://www.tbench.ai/news/harbor-index)) | Designed to stay hard: no agent above 30% at launch |
| **SWE-bench Verified** | SWE-bench team (Princeton/Stanford). Repo last pushed 2026-09 | MIT | 500 tasks (Harbor `swebench-verified@1.0`) | SWE-bench harness (predictions JSONL), `sb-cli`, or Harbor adapter `swebench` | Docker (x86 images, about 100 GB+ cache) | Full: about $150–1,000 per model, 1–3 hours at about 50 parallel **(estimate)**. Smoke: 10–20 fixed instances | **Retire for model comparison.** OpenAI stopped reporting it on 2026-02-23, citing contamination and flawed tests (59.4% of 138 audited problems) ([OpenAI post](https://openai.com/index/why-we-no-longer-evaluate-swe-bench-verified), [X](https://x.com/OpenAIDevs/status/2026002219909427270)). Still useful as a cheap *harness regression* signal |
| **SWE-bench Pro** ([scaleapi/SWE-bench_Pro-os](https://github.com/scaleapi/SWE-bench_Pro-os), pushed 2026-11-25) | Scale AI. **V2 on 2026-09-22**: 642 validated public tasks (default), HARD-51, v1 = 731 | MIT (code). Public tasks come from copyleft repos | Public 642 (v2) / 731 (v1); commercial 276 (results only); held-out 858 | Their Docker harness, or Harbor adapter `swebenchpro` (registry has v1, 731) | Docker per task | Full 642: about $500–3,000 **(estimate)**. Subset of 50–100 for nightly | Contamination-resistant by design (copyleft and private repos), but **reward hacking via git history** has been reported (Datacurve audit; a mini-swe-agent issue reports 21% exploitation on 100 tasks) **(unverified)**. Leaderboard top on public: about 61.5% (mini-swe-agent) ([Scale](https://labs.scale.com/leaderboard/swe_bench_pro_public)) |
| **SWE-bench Live** ([microsoft/SWE-bench-Live](https://github.com/microsoft/swe-bench-live)) | Microsoft. Monthly additions; MultiLang (1,077 tasks, 8 languages, Aug 2026) and Windows (66 tasks) | MIT | Frozen lite/verified splits plus a growing test split | Own harness (SWE-bench style predictions) | Docker. **Windows containers** for the Windows split | Moderate | Fresh tasks every month, so low contamination. Good for multilingual coverage |
| **SWE-rebench** (Nebius) | Nebius. **Monthly** fresh-issue windows, 30–111 problems, 5 runs each | Dataset on HF (license per repo) | Current window about 111 problems. Harbor has 860 curated tasks | Fixed ReAct scaffold on their board. Self-run via Harbor dataset `swe-rebench/swe-rebench-leaderboard` | Docker | Reported $0.85–4.40 per problem for frontier models, so a window costs about $100–500 **(unverified)** | **Best decontaminated SWE signal**: problems come from the previous month only |
| **SWE-bench Multimodal** | SWE-bench team | MIT | 517 JS/visual tasks **(unverified count)** | SWE-bench harness | Docker plus image inputs | Moderate | Niche: only matters once we ship vision and browser tools |
| **Multi-SWE-bench** ([repo](https://github.com/multi-swe-bench/multi-swe-bench)) | ByteDance Seed. **Last push 2025-12-18** (low activity) | Apache-2.0 | About 1.6k tasks, 7 languages **(unverified)** | Own harness or Harbor adapter `multi-swe-bench` | Docker | High | Stale. Prefer SWE-bench Live MultiLang or `swebench_multilingual` (300, in Harbor) |
| **SWE-Lancer** ([openai/SWELancer-Benchmark](https://github.com/openai/SWELancer-Benchmark)) | OpenAI. **Repo archived** (2025-07) | No license file | Diamond: 463 (IC 198 / manager 265) in Harbor | Harbor adapter `swelancer` | Heavy Docker image (Expensify app) | High | Unmaintained. Skip |
| **Aider Polyglot** ([Aider-AI/polyglot-benchmark](https://github.com/Aider-AI/polyglot-benchmark)) | Aider. **Leaderboard frozen since about Nov 2025** | Exercism-derived (MIT) | 225 Exercism exercises, 6 languages (Harbor `aider-polyglot@1.0`) | Harbor adapter `aider_polyglot` | Docker (light) | $1–150 per full run historically | Saturated (88% in 2025) and stale. Use only as a cheap *edit-format* smoke test |
| **DeepSWE** (Datacurve, 2026) | Datacurve. v1.1 exists | **Gated dataset** | 113 long-horizon tasks; behaviour-based verifiers | mini-swe-agent reference. Custom access needed | Docker | Unknown | Original tasks with low judge disagreement (1.4% vs 32.4% for Pro) ([arXiv](https://arxiv.org/abs/2607.07946)). Watch it, but access is gated |
| **FeatureBench** | Academic (arXiv 2602.10975) | See repo | 200 tasks (Harbor `featurebench@1.0`), **lite 30** | Harbor | Docker/Modal | Lite is cheap | Feature development rather than bug fixing; complements SWE-bench |
| **LiveBench** ([repo](https://github.com/LiveBench/LiveBench)) | Abacus.AI and others. Active | Apache-2.0 | Model QA/coding questions | **Not a harness benchmark** (no agent loop) | none | | Skip for harness evaluation |

### B.2 Wiring our harness into Harbor

Harbor is the clear choice. It is maintained by the Terminal-Bench team, is Apache-2.0, releases roughly weekly (v0.26 → v0.28 between Nov 13 and Dec 4, 2026), and already pre-integrates Claude Code, Codex, OpenCode (v1 and v2), Goose, Pi, Cline, Gemini CLI, OpenHands SDK, mini-swe-agent, SWE-agent, Aider and a generic ACP runner.

**Option A: zero code, via the generic ACP agent.** This is the recommended first step ([docs](https://docs.harborframework.com/agents/acp.md)). Write an `agent.json` registry entry that points at the `fa` release tarball (binary distribution, with checksum):

```bash
harbor run -d terminal-bench/terminal-bench@4.1.0 -e modal -k 1 \
  -a acp --ak registry_entry_path=./harbor/fa-agent.json \
  --ak permission_mode=allow \
  -m anthropic/claude-sonnet-5-5 \
  --ae WPF_GATEWAY_URL="$WPF_GATEWAY_URL" --ae WPF_GATEWAY_TOKEN="$BENCH_TOKEN"
```

Harbor installs the binary in the task container, drives it over ACP, and writes `acp-events.jsonl`, `acp-summary.json` and an ATIF `trajectory.json`. This also tests our ACP implementation for free.

**Option B: a ~50-line `BaseInstalledAgent` subclass** ([docs](https://docs.harborframework.com/agents/custom-agents.md)). Use it when we want our own metrics in Harbor's results:

- `install()` uploads the static binary.
- `run()` executes `fa exec --json --prompt-file …`.
- `populate_context_post_run()` converts our event log into ATIF and token and cost counts.

Run it with `harbor run -a wpf_harbor.agent:FaAgent …`.

**Option C: harness outside the sandbox** (`BaseAgent`, like Terminus-2). Our loop then runs in the Harbor process and calls `environment.exec(...)`. Use this to test the "brain outside the sandbox" topology later. The **ASP** RFD (`.asp.json` + SSH) is the emerging convention for that split ([docs](https://docs.harborframework.com/sandboxes/asp.md); RFC draft, [PR #3023](https://github.com/harbor-framework/harbor/pull/3023)).

**Our own sandbox backend as a Harbor environment.** Implement `BaseEnvironment`:

- `start`, `stop`, `exec`, `upload_file`, `upload_dir`, `download_file`, `download_dir`.
- Optionally compose and GPU support.

Then run with `-e wpf_harbor.env:WpfSandbox` ([docs](https://docs.harborframework.com/sandboxes/custom-sandboxes.md)). The benchmark suite then doubles as an integration test of our sandbox infrastructure: image builds, resource limits, network policy. Tasks are OCI images built from Dockerfiles, sometimes compose, so the backend must build or pull OCI images. TB 4.x GPU and multi-container tasks need explicit support or an exclusion list.

**Model routing:** pass our gateway through `--agent-env` and use a dedicated **benchmark virtual key per job**, so spend is metered and capped exactly like customer traffic. Harbor's auth resolution can also pass base URLs to the built-in agents (`--ae ANTHROPIC_BASE_URL=…`, `OPENAI_BASE_URL=…`) for A/B runs at a fixed model. Note the Claude Code terms issue: running Claude Code in our own benchmarks with our own API key is our own usage, not intermediating for end users, so it is fine.

### B.3 Proposed tiered setup

All tiers run the **same model pair** for our harness and a fixed set of reference harnesses, so we measure harness deltas and not model deltas. Pin dataset versions (`@4.1.0`) and Harbor versions. Store results on Harbor Hub (private) or in our own bucket.

| Tier | Trigger | Suite | Agents × models | Budget / wall-clock (estimates) | Gate |
|---|---|---|---|---|---|
| **0. Unit / replay** | Every commit | Deterministic harness tests with **recorded LLM responses** (record and replay HTTP, as OpenCode's `http-recorder` and `opencode-ai-replay` do): edit fuzz cases, apply_patch fixtures (vendor Codex's `apply-patch/tests/fixtures`), shell truncation and background, compaction, ACP conformance (initialize → prompt → permission → cancel), resume and fork | `fa` only, no live model | $0, under 5 min | Must pass |
| **1. CI smoke** | Every PR touching harness, tools or prompts | Harbor `hello-world` + **`terminal-bench-sample@2.0` (10 tasks)** + **10 pinned SWE-bench Verified instances** (chosen once, mixed difficulty) + `featurebench-lite` (subset of 5–10), all `-k 1` | `fa` + one cheap model (Haiku-class or GPT-mini-class) | About $2–8, about 10–20 min at `-n 20` on Modal/Daytona or our backend | Pass threshold of at least the baseline minus 1 task. Infra errors must be 0 |
| **2. Nightly** | Daily on `main` | **Terminal-Bench 4.1 full (66) `-k 1`** + **SWE-bench Pro V2 fixed 100-task subset** + **current SWE-rebench window** (about 111) | `fa`, **mini-swe-agent** (control) and the current default (OpenCode, later `fa`) × one frontier model through our gateway | About $300–1,200 and 2–6 h (TB long tails), **(estimate)**. To cut cost, alternate TB and SWE suites on odd and even nights | Trend dashboard. Alert on a drop of more than 2σ against the 7-day mean. Pass^k is noisy at k=1, so read trends, not single runs |
| **3. Release** | Before promoting a harness or prompt version, and when a new model is adopted | **TB 4.1 `-k 5`** (leaderboard conditions, no timeout or resource overrides) + **SWE-bench Pro V2 full 642** + **Harbor-Index 82** + SWE-bench Live MultiLang sample (100) | `fa` vs Codex, OpenCode, Claude Code (our key) and mini-swe-agent × 2 frontier models | About $3–10k, about 1 day **(estimate)** | `fa` ≥ best open harness on the same model, within confidence intervals, at ≤ 1.2× cost. Optionally submit to the tbench.ai leaderboard |

**Practical cautions**

- **Reward hacking and integrity.**
  - Follow the TB leaderboard rules: no task-repo or website access, no timeout overrides, `-k 5`.
  - Read the [Leaderboard Integrity Update](https://www.tbench.ai/news) of 2026-04-19.
  - Audit trajectories for `git log` or `git show` probing of future commits on SWE-bench Pro.
  - Our harness's system prompt must not contain benchmark-specific hints.
- **Variance.** At 66 tasks and k=1, one task is about 1.5 points. Use k ≥ 3 for decisions and report confidence intervals. Harbor computes per-dataset metrics.
- **Versions.** TB uses semver per task: patch reuses results, minor regrades, major reruns ([Continuous Benchmarks](https://www.tbench.ai/news/continuous-benchmarks)). Store the dataset revision with every result. `harbor regrade` reruns verifiers on saved artifacts for $0.
- **Do not chase saturated boards.** SWE-bench Verified, Aider Polyglot and TB 2.x are regression tests, not quality targets.

---

## Open questions for the product owner

1. **BYO-only agents.** Should Claude Code, Droid and Amp be selectable at all, given they must run on the *customer's* own credential and we cannot bill or resell that usage? If yes, the UI and billing need a "BYO credential, unmetered" mode per session. (Claude Code terms are verified. Droid and Amp hosting terms are **unverified**; we would need to ask the vendors.)
2. **Where does the harness run?** Inside the sandbox (simplest, matches every third-party agent) or beside it (credentials never enter the sandbox; ASP / Codex exec-server pattern)? My recommendation is inside for v1 with scoped gateway tokens, and abstracting tool I/O so we can move it later.
3. **Gateway API surface.** Will the gateway expose the **OpenAI Responses API** for all models? Codex requires it, and it is the best path for GPT reasoning models. The alternative is Anthropic Messages plus Chat Completions only, which would rule out Codex for non-OpenAI models.
4. **Default models.** Which model families matter at launch? This decides `edit` vs `apply_patch` defaults, which system prompts we tune, and the nightly benchmark model.
5. **Benchmark budget.** Is about $10–25k per month for nightly and release suites acceptable? The alternative is about $2–5k per month with smaller subsets and nightly runs alternating between suites.
6. **Sandbox backend capabilities.** Must our backend run arbitrary OCI images with docker-compose and GPUs? TB 3.x/4.x need them. If not, we run benchmarks on Modal or Daytona and only smoke-test our own backend.
7. **Public leaderboard ambitions.** Do we want to submit `fa` to tbench.ai or Scale? That adds compliance work (k=5, no overrides, public trajectories) but has marketing value.
8. **Windows and macOS sandboxes.** Are they needed? If so, add the SWE-bench Live Windows split, and our shell tool needs PowerShell (Pi and Codex both handle this).
9. **Trajectory retention and training.** How long do we keep customer event logs, and may they ever be used for evals or prompt tuning? This affects the event-store design and contracts.
10. **ACP governance.** Should we participate in the ACP Transports working group? We are a natural user of the remote-transport RFD if the harness ever moves outside the sandbox.

---

## Appendix: verification log

| Fact | How it was verified |
|---|---|
| Licenses, stars, last push, archived flags for all repos in A.1/B.1 | `gh api repos/<owner>/<repo>` on 2026-12-15 |
| OpenCode moved to `anomalyco/opencode`; v2.5.1; `cli-rs` preview is only a Rust client of the TS server | GitHub releases and [`packages/cli-rs/README.md`](https://github.com/anomalyco/opencode/blob/dev/packages/cli-rs/README.md) |
| OpenCode tool file paths and schemas (edit/shell/read/todo/subagent) | GitHub contents API |
| Codex app-server methods, exec-server, apply_patch freeform tool, update_plan schema | [`app-server/README.md`](https://github.com/openai/codex/blob/main/codex-rs/app-server/README.md), [`exec-server/README.md`](https://github.com/openai/codex/blob/main/codex-rs/exec-server/README.md), handler source |
| Codex crates not on crates.io | crates.io API (`codex-core`, `codex-apply-patch` not found) |
| Claude Code hosting terms | [code.claude.com/docs/en/legal-and-compliance](https://code.claude.com/docs/en/legal-and-compliance) (fetched) |
| Pi tool set, RPC mode, no-approval stance, MCP | Repository docs and source |
| Goose oi-kit crates and versions | Repository READMEs and crates.io |
| Harbor agents, environments, adapters, ACP and custom agent/sandbox interfaces, ASP | Repository tree, `registry.json`, [docs](https://docs.harborframework.com/llms.txt) |
| TB 2.1, 3.0, 4.0, 4.1 details and scores | [tbench.ai/news](https://www.tbench.ai/news) posts (fetched). The live leaderboard tables render client-side and could not be read |
| Vals.ai TB 4.x mini-swe-agent scores; SWE-bench Pro V2; SWE-rebench; SWE-bench Live; DeepSWE; Aider status; Droid/Amp/Gemini/Cline CLI flags | Search summaries of the linked pages. Treat specific numbers as **unverified** unless a primary link is given |
| All cost and wall-clock figures not attributed to a source | **My estimates** |
