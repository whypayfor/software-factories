# 10: Personal subscriptions

This document researches and designs "personal subscriptions". With this feature a person connects a coding subscription they already pay for, and their own sessions run the vendor's official CLI with it, driven over ACP. The model is how Zed and T3 Code do it. Already decided by the owner:

- The feature is per user: a person's subscription is used only for that person's own sessions.
- An instance admin must be able to switch it off for the whole instance.
- The product never extracts a subscription token in order to call the vendor's API from its own code.

It was written against revision `c6f4090`.

**What was run.** The CLIs and adapters were installed with `npm install` into an empty scratch directory on the development host. OpenCode and the Antigravity CLI were the Nix builds already on the host. Each was started with `HOME` set to an empty directory, no credentials, and `HTTPS_PROXY=http://127.0.0.1:9` so that it could not reach the network. Each was sent one ACP `initialize` request. Nothing was logged in to, no credential on the host was used, no prompt was sent to a model, and no microVM was started.

**How claims are marked.**

- **Verified (read):** a web page read on 2026-12-19. The URL is given, and the page's own date when it shows one.
- **Verified (run):** a command run on 2026-12-19. The command is given.
- **Inferred:** a conclusion not checked against a source.

The fetch tool passes pages through a summariser and shortens long sentences. Quotes are verbatim pieces, and "…" marks a cut. Pages marked † were fetched a second time to confirm the quotes, because the verdicts depend on them.

## Summary

- **Verdicts.**

  | Vendor | Verdict |
  |---|---|
  | GitHub Copilot through Copilot CLI | **Build.** |
  | OpenCode Go / Console through OpenCode | **Build.** |
  | OpenAI ChatGPT plans through Codex | **Build with limits.** Self-hosted only. OpenAI says app-server authentication "has never been permitted for commercial or hosted services". |
  | Anthropic Claude plans through Claude Code | **Build with limits, after the owner decides on one question.** Anthropic allows "an end user … signing in to the unmodified Claude Code binary with their own Claude subscription", including where a platform hosts Claude Code. It forbids developers to "collect, store, or intermediate Claude.ai credentials or session tokens". It also forbids "agents built on the Claude Agent SDK" to offer claude.ai login "unless previously approved", and the only ACP adapter is built on that SDK. |
  | Google through Gemini CLI | **Do not build.** Google switched off "Login with Google" for Gemini CLI on June 18, 2026. |
  | Google through Antigravity CLI | **Build with limits, last.** This is Google's replacement, and its terms explicitly allow wrapping it over ACP and running it headless. |

- **The credential stays where the vendor's own login puts it, inside the person's own computer.**
  - The person signs in by running the vendor's login command in a terminal the product opens into their own persistent "subscription computer".
  - The product never reads, copies, stores, logs or forwards the credential.
  - The node's egress proxy never terminates TLS for the vendor's hosts on that computer.

  This is the only approach that every vendor's terms allow:
  - Anthropic forbids storing or intermediating its tokens.
  - Google forbids using Antigravity tokens outside its runtime.
  - OpenAI says one `auth.json` per machine.

  It needs a narrow, written **exception to decision 29**, stated in full in [section 4](#4-where-the-credential-lives).
- **Bypassing the gateway removes three things for these sessions: per-call usage records, budgets and the model allow-list.** In their place:
  - the vendor and the account label go in the manifest;
  - the agent's own `usage_update` reports are recorded as untrusted events, never as spend;
  - the UI marks the session "personal subscription, not metered".
- **The admin switches.**
  - Per vendor, an instance switch (default off) and an organisation switch (default blocked), as explained under the next point.
  - Switching off ends the affected sessions.
  - The instance switch also signs the person out on their subscription computers, using the vendor's own logout command.
- **I recommend against the proposed default.** The proposal was "on for a single-organisation install, off with more than one organisation". The number of organisations does not tell whether the operator is the subscriber, which is what the terms turn on. A setting that changes by itself when a second organisation is created would also end sessions without anyone asking. Recommended instead: every vendor off, and the setup of a fresh install offers to switch chosen vendors on, after showing what their terms require.
- **First vendor: OpenCode Go.** It needs no new CLI in the image, and its terms are clean, so it proves the whole path at low cost. Copilot comes next, then Codex, then Claude Code once the owner has decided, then Antigravity.

## Decisions needed

1. **The exception to decision 29.** Allow a vendor credential created by the vendor's own login to live on the disk of the person's own subscription computer, under the limits in section 4. **Recommendation: yes.** It is what the vendors' terms require, and the limits keep the credential away from everyone but its owner and that computer. The residual risk is a prompt-injected agent reading the file and sending it out through egress. That risk is stated, not solved.
2. **Defaults.** **Recommendation:**
   - Every vendor is off for the instance.
   - Every vendor is blocked for each organisation until its admin allows it.
   - The setup of a fresh install offers one step that switches on chosen vendors and allows them in the first organisation.
   - The proposed rule based on the number of organisations is not used (see the summary).
3. **Anthropic and the Agent SDK-based adapter.** Claude Code over ACP runs through `@agentclientprotocol/claude-agent-acp`, which uses the Claude Agent SDK. Anthropic's Agent SDK page says it does not allow such agents to offer claude.ai login "unless previously approved". Its legal page separately permits a person signing in to the unmodified Claude Code binary on a hosting platform. **Recommendation: ask Anthropic in writing before building the Claude Code issue** (the legal page links to a contact form for exactly this question). Build the other vendors meanwhile. If Anthropic does not answer, do not ship Claude subscription login.
4. **Google.** **Recommendation:** drop Gemini CLI from scope, because its subscription login no longer exists. Put the Antigravity CLI in scope as the last vendor.
5. **The hosted multi-tenant service (decision 1).** **Recommendation:** keep OpenAI off there; OpenAI forbids app-server authentication for hosted services. Keep Anthropic off there until the operator has agreed to Anthropic's Commercial Terms, which "running Claude Code in your products or services (e.g. in hosted sandboxes …)" requires.
6. **Agent kinds as an enum in `sf-core`.** Replacing `Session.agent: String` is a contract change for the orchestrator to write. **Recommendation: yes.** It serialises to today's strings.
7. **Goals.** **Recommendation: not in the first version, not even private goals.** Goal agents run unattended. Only Antigravity's and GitHub's texts address automation favourably, and the goal spend cap cannot see subscription use.
8. **Distribution of proprietary CLIs.** Claude Code (npm licence "SEE LICENSE IN README.md") and Copilot CLI ("SEE LICENSE IN LICENSE.md") are not open source. **Recommendation:**
   - The operator's own image build downloads each CLI from the vendor's registry at a pinned version.
   - The project never publishes prebuilt images that contain them.
   - I did not read either licence. That they may not allow redistribution is an inference from the npm licence fields.

## 1. Terms, per vendor

Each subsection gives quotes with URL, what is allowed, forbidden and unclear, and a verdict. The question each time is the same:

> May a self-hosted, open-source product run the vendor's official CLI in a remote microVM on the person's own server, signed in with that person's own subscription, for that person's own sessions?

### Anthropic: Claude Pro, Max and Ultra through Claude Code

Quotes:

- † <https://code.claude.com/docs/en/legal-and-compliance> (no date shown):
  - "Consumer Terms of Service - for Free, Pro, Max, and Ultra users".
  - Under "Can customers offer Claude Code in their products?": "Unless we've mutually agreed otherwise, preinstalling or running Claude Code in your products or services (e.g. in hosted sandboxes or other agent infrastructure) requires agreeing to our Commercial Terms of Service and complying with the conditions below:"
  - "**The Claude Code binary must not be modified.** Claude Code must be installed and run as published by Anthropic, and customers may not remove, disable, or restrict any authentication method built into it (including methods that permit signing in with a Claude account or the user's own API key)."
  - "**Customers may not pay for, resell, or intermediate Claude usage on their end users' behalf.** Each end user must authenticate with their own Anthropic API key, Claude subscription plan credentials, or 3P inference provider credential …"
  - Under "Acceptable use": "Advertised usage limits for Pro, Max, and Ultra plans assume ordinary, individual usage of Claude Code and the Agent SDK."
  - Under "Authentication and credential use":
    - "**OAuth authentication** is intended exclusively for purchasers of Claude Free, Pro, Max, Ultra, Team, and Enterprise subscription plans and is designed to support ordinary use of Claude Code and other native Anthropic applications."
    - "Anthropic does not permit third-party developers to offer Claude.ai login into their own applications, or to route requests through Free, Pro, Max, or Ultra plan credentials on behalf of their users. Moreover, developers may not collect, store, or intermediate Claude.ai credentials or session tokens — sign-in to a Claude account must complete through Anthropic's own flow."
    - "Nor does it prevent an end user from signing in to the unmodified Claude Code binary with their own Claude subscription, including where a platform hosts Claude Code as described under *Can customers offer Claude Code in their products?* above."
  - "Anthropic reserves the right to take measures to enforce these restrictions and may do so without prior notice."
- <https://code.claude.com/docs/en/agent-sdk/overview> (no date shown): "Unless previously approved, Anthropic does not allow third party developers to offer claude.ai login or rate limits for their products, including agents built on the Claude Agent SDK. Use the API key authentication methods described in the Quickstart instead."
- <https://www.anthropic.com/legal/consumer-terms> (effective Oct 8, 2025):
  - "You may not share your Account login information, Anthropic API key, or Account credentials with anyone else … or make your Account available to anyone else."
  - It forbids "to access the Services through automated or non-human means, whether through a bot, script, or otherwise", "Except when you are accessing our Services via an Anthropic API Key or where we otherwise explicitly permit it".
- <https://www.anthropic.com/legal/aup> (effective Dec 8, 2026): "Resell, proxy, or otherwise provide access to Claude through unauthorized means, including services that route requests … through consumer subscriptions or misrepresent the product or client being used".
- <https://code.claude.com/docs/en/authentication> (no date shown):
  - `claude setup-token` makes "a one-year OAuth token", "For CI pipelines, scripts, or other environments where interactive browser login isn't available".
  - It also discusses "sessions that run unattended".
- <https://support.claude.com/en/articles/13189465-logging-in-to-your-claude-account> (only a relative "updated" date shown):
  - "The preferred way to access Anthropic services using third-party software, tools, or services … including open-source projects, is through API key authentication".
  - Anthropic "reserves the right to draw use of such third-party tools from usage credits rather than subscription limits".
- Verified (run): the adapter's own source, `@agentclientprotocol/claude-agent-acp` 0.118.1, `dist/hide-claude-auth.js`, has a `--hide-claude-auth` flag. Its comment reads "this integration must never bill a claude.ai subscription, except a Claude Enterprise plan" and "Anthropic allows an Enterprise plan in third-party integrations". This is the adapter maintainers' reading, not Anthropic's text.

**Allowed:**
- A person signing in to the unmodified Claude Code binary with their own subscription, through Anthropic's own sign-in flow, on a platform that hosts Claude Code.
- Remote and headless machines. The authentication page documents copying the login URL and pasting the code.

**Forbidden:**
- Modifying the binary, or removing or restricting any of its sign-in methods.
- The product collecting, storing or intermediating Claude credentials or session tokens. This rules out `setup-token` pasted into the product, and the egress proxy swapping in a token.
- Paying for, reselling or intermediating usage.
- Sharing an account between people.

**Unclear:**
- Whether driving the binary through an Agent SDK-based adapter counts as "the unmodified Claude Code binary" (allowed) or as "agents built on the Claude Agent SDK" offering claude.ai login (needs approval). Decisions needed, item 3.
- Who must agree to the Commercial Terms on a self-hosted install. Inferred: the operator who runs it, because the condition attaches to whoever runs Claude Code "in your products or services".
- Whether long unattended runs are "ordinary, individual usage". The text is silent beyond that phrase.

**Remote, unattended, multi-user:**
- Remote and headless: does not matter in the text.
- Unattended: not addressed except through "ordinary, individual usage". The consumer terms' ban on "automated or non-human means" has an exception for what Anthropic "explicitly permit[s]", and Claude Code is Anthropic's own product.
- Multi-user: allowed only as each person using their own login. Never one login for several people.

**Is the product "offering claude.ai login"?**
- If the person runs `claude auth login` themselves in a terminal, and the sign-in completes on Anthropic's pages, the legal page's last paragraph describes this case and permits it.
- The Agent SDK sentence is the part that remains uncertain.

**Verdict: build with limits, after Decisions needed item 3.** The limits:
1. Run Claude Code as published.
2. Keep every sign-in method available in the terminal.
3. Sign-in only through the CLI's own command.
4. The credential never leaves the computer.
5. One person per login.
6. No goals.
7. The instance admin's switch states that the operator must accept Anthropic's Commercial Terms.

### OpenAI: ChatGPT plans through Codex CLI

Quotes:

- † <https://learn.chatgpt.com/docs/app-server> (no date shown; this is where developers.openai.com/codex now redirects):
  - "If you've built a local or open-source application using Codex app-server authentication, you can continue using it"
  - "we recommend migrating to Sign in with ChatGPT so users have greater control over and visibility into their usage."
  - "App-server authentication has never been permitted for commercial or hosted services."
  - "Codex owns the ChatGPT OAuth flow, persists tokens, and refreshes them automatically."
  - The external-token mode `chatgptAuthTokens` is "experimental and intended for host apps that already own the user's ChatGPT auth lifecycle".
- <https://learn.chatgpt.com/docs/auth> (no date shown):
  - "In these situations, prefer device code authentication (beta)."
  - "Treat `~/.codex/auth.json` like a password: it contains access tokens."
  - "API keys are still the recommended default for automation."
  - "Don't expose Codex execution in untrusted or public environments."
- <https://learn.chatgpt.com/docs/auth/ci-cd-auth> (no date shown):
  - "Use this guide only if you specifically need to run the workflow as your Codex account."
  - "Do not use this workflow for public or open-source repositories."
  - "Use one `auth.json` per runner or per serialized workflow stream." "Do not share the same file across concurrent jobs or multiple machines."
- <https://openai.com/policies/terms-of-use/> (updated January 16, 2026):
  - "You may not share your account credentials or make your account available to anyone else"
  - It forbids "circumventing any rate limits or restrictions".
- <https://learn.chatgpt.com/docs/sign-in-with-chatgpt> (no date shown): lists under "Open-source integrations:" "OpenClaw", "OpenCode", "Pi", "T3".
- † <https://developers.openai.com/siwc/token-sharing-open-source/self-hosted-vms> (no date shown):
  - "Use this guide when you run an open-source app on a remote virtual machine (VM)."
  - Sign-in is completed locally and "the protected credential file" is transferred to the VM.
  - "Host-specific usage attribution and revocation of ChatGPT plan access for transferred sessions are not yet available."
- <https://learn.chatgpt.com/docs/enterprise/access-tokens>: Codex access tokens exist only for ChatGPT Business and Enterprise workspaces, and must expire within 7 to 90 days.

**Allowed:**
- Open-source, self-hosted use of app-server authentication.
- Device-code sign-in on a headless machine.
- Running as your own account on trusted private machines, with one `auth.json` per machine.

**Forbidden:**
- Commercial or hosted services using app-server authentication.
- Sharing credentials.
- One `auth.json` shared across machines or concurrent jobs.
- Circumventing rate limits.

**Unclear:**
- Whether a self-hosted instance that one person runs for colleagues is a "hosted service". Inferred: an instance run by an employer for employees, with no charge, is closer to "local or open-source" than to "commercial or hosted". This is a judgement for the operator, and the instance switch is where it is made.
- Unattended runs: OpenAI recommends API keys "for automation" but does not forbid subscription use.

The `codex-acp` adapter drives Codex through its app server (verified (run): README and `package.json`), so app-server authentication is exactly what would be used.

**Verdict: build with limits.**
1. Self-hosted only; never on the hosted service.
2. Device-code sign-in inside the person's own computer; one sign-in per computer, never copied.
3. Not for goals.
4. Show OpenAI's warning about public repositories when connecting.

### Google: Gemini CLI and Antigravity CLI

Quotes:

- † <https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals> (no date shown):
  - "Starting June 18, 2026, Gemini Code Assist IDE extensions stopped serving requests" for the individuals, AI Pro and AI Ultra tiers. "This also applies to usage of Gemini CLI."
  - "you can no longer use the Login with Google option to access the IDE extensions or Gemini CLI."
  - "Gemini Code Assist Standard and Enterprise subscriptions are subject to a separate deprecation schedule."
- <https://github.com/google-gemini/gemini-cli/blob/main/docs/resources/tos-privacy.md>: "Directly accessing the services powering Gemini CLI … using third-party software, tools, or services (for example, using OpenClaw with Gemini CLI OAuth) … is a violation of applicable terms and policies."
- † <https://antigravity.google/terms>, section 6 (no date shown):
  - Forbidden: using credentials "such as OAuth tokens" "outside the official Antigravity runtime"; "modifying or bypassing the Antigravity runtime"; "repurposing the Antigravity harness to act as a raw model proxy for an external agent loop or inference backend"; "sharing, pooling, or reselling individual entitlements across multiple users".
  - Permitted: "wrapping it with a third-party user interface (e.g., via agent client protocol)", "using the Antigravity CLI in headless mode" and "calling it as a tool or subagent from another harness".
  - Section 4 makes the user "solely responsible" for agents acting "in a supervised or autonomous manner".
- Verified (run): the Antigravity CLI 1.5.26 (`agy acp`, Nix build on the host) answered ACP `initialize` (section 2).

**Gemini CLI.** There is nothing to permit: the subscription login is gone. Gemini CLI with an API key is ordinary metered API use, not this feature.

**Antigravity CLI:**
- Allowed: ACP wrapping and headless use are explicitly allowed.
- Forbidden: tokens must not leave the runtime, and entitlements must not be pooled.
- Unclear: multi-user hosts (silent).

**Verdict:**
- Gemini CLI: **do not build.**
- Antigravity CLI: **build with limits, last.** Its sign-in flow inside a headless microVM, and its credential path, were not verified.

### GitHub: Copilot through Copilot CLI

Quotes:

- <https://docs.github.com/en/site-policy/github-terms/github-terms-of-service> (effective April 27, 2026): "Your login may only be used by one person — i.e., a single login may not be shared by multiple people."
- <https://docs.github.com/en/site-policy/acceptable-use-policies/github-acceptable-use-policies>: forbids "using our servers for any form of excessive automated bulk activity".
- <https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/authenticate-copilot-cli>:
  - "The device code flow displays a one-time code that you enter in your browser."
  - "For non-interactive environments, you can authenticate by setting an environment variable with a supported token. This is ideal for CI/CD pipelines, containers, or headless servers."
- <https://blog.github.com/changelog/2026-01-28-acp-support-in-copilot-cli-is-now-in-public-preview/> (January 28, 2026): ACP mode lets "third-party tools, IDEs, and automation systems" integrate.
- <https://docs.github.com/en/copilot/reference/copilot-cli-reference/acp-server>:
  - "Build Copilot support into any editor or development environment."
  - "Orchestrate agentic coding tasks in automated workflows."
  - "ACP support in GitHub Copilot CLI is in public preview and subject to change."
- Verified (run): `copilot login --help` (1.0.129) says remote environments "default to the OAuth device code flow".

**Allowed:**
- Third-party ACP clients.
- Headless servers and automation.
- Device-code sign-in.

**Forbidden:**
- One login shared by several people.
- Excessive automated bulk activity.

**Silent:** whether an operator may hold a person's token.

**Verdict: build.** Limits:
- One person per login.
- No goals in the first version. GitHub does not forbid unattended use, but rate limits apply to it.

### OpenCode: Go and Console (formerly Zen) through OpenCode

Quotes:

- <https://opencode.ai/docs/go> (no date shown):
  - "OpenCode Go is designed for OpenCode and other coding agents that produce similar types of requests."
  - "Traffic is monitored for abuse that degrades the experience for other users."
- <https://opencode.ai/docs/zen> (the page is now titled Console): "Console is an AI gateway that gives you access to these models."
- <https://opencode.ai/legal/terms-of-service> (effective November 25, 2026):
  - Forbids anyone who "resells, sublicenses, or otherwise makes the Services, or any account, API key, credentials, or Credits, … available to any third party, except as expressly approved by OpenCode in writing".
  - "You will only use the Services for your own internal use, and not on behalf of or for the benefit of any third party".

**Allowed:** a person's own key or login, used from OpenCode on any machine.

**Forbidden:** making it available to anyone else.

**Silent:** servers and automation, apart from abuse monitoring.

**Verdict: build.** OpenCode is already the default agent. It is open source (MIT), and its own login can run inside the computer.

### Verdict table

| Vendor | CLI | Verdict | Remote and headless | Unattended (goals) | Multi-user instance |
|---|---|---|---|---|---|
| GitHub | Copilot CLI | Build | Documented | Not forbidden. Kept out of version 1. | One person per login |
| OpenCode | OpenCode | Build | Works (device code) | Silent | Own use only |
| OpenAI | Codex via `codex-acp` | Build with limits | Device code documented | API keys "recommended" for automation | Self-hosted only. Never hosted or commercial. |
| Anthropic | Claude Code via `claude-agent-acp` | Build with limits after decision 3 | Paste-code sign-in documented | Silent beyond "ordinary, individual usage" | Commercial Terms for the operator. Each person their own login. |
| Google | Gemini CLI | Do not build | (n/a) | (n/a) | (n/a) |
| Google | Antigravity CLI | Build with limits, last | Headless explicitly permitted | User "solely responsible" | Silent. No pooling. |

What my brief assumed, tested against the sources:

- **"Anthropic restricts subscription OAuth to its own applications and tells third-party products to use API keys."** True for products that offer the login themselves, and for Agent SDK agents without approval.
- **"Running the official Claude Code CLI under the user's own login is ordinary use."** True, and now explicit even where a platform hosts Claude Code. Three conditions apply that the brief did not mention:
  - Commercial Terms for whoever runs it.
  - No storing or intermediating of tokens, which rules out the proxy approach.
  - The open question about the SDK-based adapter.

## 2. ACP support per CLI

### What `sf-guest` relies on today

Read from `crates/sf-guest/src/sessions.rs` and `launch.rs` at `c6f4090`:

- **`initialize`.** Sent with `protocolVersion: 1`, and any other answer is refused (`sessions.rs:571`). The `agentInfo` name and version go into the manifest.
- **`session/new`.** Sent with `cwd` and `mcpServers: []`. The goal board MCP server is not passed over ACP: it is written into OpenCode's own configuration (`launch.rs:121`).
- **Model.** `session/set_config_option` with `configId: "model"` and the value `sf/<model>` (`sessions.rs:643`). That value only fits OpenCode's `sf` gateway provider.
- **Prompt, cancel and permissions.** `session/prompt` with one text block. `session/cancel` as a notification. Answers to `session/request_permission` choose by option kind (`allow_once`, `reject_once`).
- **Updates handled.** `session/update` kinds `agent_message_chunk`, `agent_thought_chunk`, `tool_call`, `tool_call_update` and `plan`. Every other kind, `usage_update` included, is ignored (`sessions.rs:1269`).
- **Restart.**
  - `session/resume` is used when `agentCapabilities.sessionCapabilities.resume` is advertised.
  - Otherwise `session/load` is used, discarding the replay.
  - The id comes from `/.sf/sessions/<session_id>/acp.json` (`sessions.rs:586`).
  - Resume passes `mcpServers: []`.
- **Standing instructions.** They reach OpenCode only through its configuration (`launch.rs:118`).

### What each agent answered

Verified (run): `initialize` as described at the top. The request was `protocolVersion: 1`, with no `fs` or `terminal` capability, as `sf-guest` sends it. Versions and dates come from the npm registry (`https://registry.npmjs.org/<package>`, read 2026-12-19).

| Agent | How ACP is provided | Version (published) | Licence | ACP version | `loadSession` | `resume` | MCP from client | Auth methods advertised |
|---|---|---|---|---|---|---|---|---|
| Claude Code | Adapter `@agentclientprotocol/claude-agent-acp`, repository `agentclientprotocol/claude-agent-acp`. It runs Claude Code through the Claude Agent SDK, whose npm package bundles its own `claude` (2.1.347 here). | 0.118.1 (2026-12-16) | Apache-2.0 adapter. Claude Code is proprietary. | 1 | true | yes | http, sse, acp | none (it lists terminal logins only to clients that say they can run them) |
| Codex | Adapter `@agentclientprotocol/codex-acp`, repository `agentclientprotocol/codex-acp`. TypeScript; starts `codex app-server`; depends on `@openai/codex` ^0.178.0. | 2.16.1 (2026-12-16) | Apache-2.0 | 1 | true | yes | http, acp (no sse) | `api-key`, `chat-gpt` |
| Copilot CLI | Native, `copilot --acp --stdio`, public preview | 1.0.129 (2026-12-18) | Proprietary | 1 | true | **no** (only `close`, `list`) | http, sse | `copilot-login` |
| OpenCode | Native, `opencode acp` | 2.4.6 (Nix build in use) | MIT | 1 | true | yes | http | `opencode-login` |
| Antigravity CLI | Native, `agy acp` | 1.5.26 (Nix build on host) | not checked | 1 | true | yes | http | `oauth-personal`, `oauth-business`, `gemini-api-key`, `agent-platform` |
| Gemini CLI (out of scope) | Native, `gemini --acp` | 0.74.1 (2026-12-17) | Apache-2.0 | 1 | true | no (only `close`) | http, sse | `oauth-personal`, `gemini-api-key`, `vertex-ai`, `gateway` |

Who maintains the adapters:

- The Zed packages are deprecated on npm as renamed or replaced:
  - `@zed-industries/claude-code-acp`: last version 0.16.2, 2026-02-17.
  - `@zed-industries/claude-agent-acp`: last version 0.23.1, 2026-03-26.
  - `@zed-industries/codex-acp`: last version 0.16.0, 2026-06-08.
- The `zed-industries/codex-acp` repository is archived and says "Development has moved to agentclientprotocol/codex-acp". This was read on GitHub by the research helper and not re-read by me.
- The ACP organisation's lead maintainers are named as Ben Brandt (Zed) and Sergey Ignatov (JetBrains). That too was read on GitHub by the helper and not re-read by me.

ACP itself:

- Stable `protocolVersion` is 1.
- v2 is in preview. `@agentclientprotocol/sdk` 2.15.0 defines both versions (verified (run): `dist/v1/schema/index.d.ts` and `dist/v2/schema/index.d.ts`).
- `session/resume` became stable on 2026-04-22, `usage_update` on 2026-06-05, and session config options on 2026-02-04.
- `session/set_model` was removed on 2026-06-01.

Source: the ACP repository's v1.26.0 release notes and spec pages <https://agentclientprotocol.com/protocol/v1/session-setup#resuming-sessions>, <https://agentclientprotocol.com/protocol/v1/prompt-turn#session-usage-updates> and <https://agentclientprotocol.com/protocol/v1/session-config-options>. These were read by the research helper on 2026-12-19.

### Beyond `initialize`

These columns come from searching the shipped JavaScript of the two adapters (verified (run)). For the compiled binaries (Copilot, OpenCode, Antigravity), the entries are taken from their documentation or changelogs, as noted.

| Agent | Permission requests | Model selection | Usage | Instructions without a config file |
|---|---|---|---|---|
| Claude Code adapter | yes (README) | `configOptions` model, mode, effort, via `session/set_config_option` | `usage_update`; `PromptResponse.usage` | `sessionCapabilities.systemPrompt` |
| Codex adapter | yes | `configOptions` model, reasoning effort, approval and sandbox | `usage_update`; `PromptResponse.usage` | `sessionCapabilities.systemPrompt` |
| Copilot CLI | yes (docs) | model `configOptions` since 1.0.48 (changelog) | `usage_update` since 1.0.78 (changelog) | not advertised |
| OpenCode | yes (used today) | `configOptions` (used today) | `usage_update` with cost (docs) | config file (used today) |
| Antigravity CLI | not verified | not verified | not verified | `_meta.antigravity.systemPrompt.append` advertised |

In ACP v1 (verified (run): `@agentclientprotocol/sdk` 2.15.0, `dist/v1/schema/types.gen.d.ts`):

- `usage_update` is a stable session update. It carries `used` (tokens in context), `size` (context window) and an optional cumulative `cost` with `amount` and `currency`.
- Per-turn token counts (`PromptResponse.usage`) are only in the unstable schema.

So all usage a CLI reports is optional, partly unstable, and self-reported.

### What the guest must change

1. **Goal MCP server.** Pass it in `mcpServers` on `session/new` and again on resume or load, for every agent except OpenCode. This is only needed if goals are ever allowed (decision 7). All five advertise `http`.
2. **Model.** Set it from the agent's own option list, using the vendor's model id. If there is no matching value, the start fails, listing the values offered.
3. **Permission prompts.** Turn off the CLI's own prompts inside the computer (decision 25): Claude Code's permission mode, Codex's approval policy and sandbox, Copilot's `COPILOT_ALLOW_ALL` (documented in `copilot help environment`, verified (run)), and Antigravity's equivalent.
   - **Not verified:** the exact option ids each one exposes over ACP.
   - **Not verified:** whether Claude Code accepts its bypass mode as root, which is how the guest runs by default (`/init` sets `HOME=/root`).
   - Each vendor's issue must settle both with a test.
4. **Self-update.** Turn it off: `COPILOT_AUTO_UPDATE=false` (verified (run), `copilot help environment`), and Claude Code's `DISABLE_AUTOUPDATER` (string present in the binary, verified (run)). The agent image is read-only, so an update attempt would fail anyway, but it must fail quietly.
5. **Standing instructions.** Deliver them through `systemPrompt` where it is advertised. Elsewhere, through the CLI's documented instructions file, chosen and tested per vendor.
6. **Usage.** Record `usage_update` as an untrusted event (section 5).
7. **Authentication errors.** A `session/new` that fails with ACP `auth_required` ends the start with "not signed in to <vendor> on your subscription computer". It never falls back to anything else.

## 3. Sign-in inside a headless microVM

The microVM has no browser and no inbound network; all traffic goes through the node's proxy. For each CLI:

| CLI | Sign-in flows | Works with no browser in the VM | Where the credential is stored | Refreshed and rewritten in place | Lifetime | Several machines at once |
|---|---|---|---|---|---|---|
| Claude Code | `claude auth login` (or `/login`): browser OAuth. The URL can be copied and the code pasted back. Also `claude setup-token` (one-year token, for `CLAUDE_CODE_OAUTH_TOKEN`). | Yes: copy the URL, paste the code. Docs, and the adapter source comment "since Claude Code 2.1.126 `auth login` accepts the OAuth code pasted into the terminal when the localhost callback can't be reached" (verified (run)). | `~/.claude/.credentials.json`, mode 0600 (verified (read): <https://code.claude.com/docs/en/authentication>). Fields not documented. | Yes. The refresh host is `platform.claude.com` (verified (read): <https://code.claude.com/docs/en/network-config>; `https://platform.claude.com/v1/oauth/token` is in the binary, verified (run)). | Not documented. The docs say a login has an end date that use does not extend. | "A refresh token works once, because the exchange replaces it" (<https://code.claude.com/docs/en/env-vars>, about `CLAUDE_CODE_OAUTH_REFRESH_TOKEN`). Inferred: two computers sharing one file would break each other. |
| Codex | `codex login` (browser, localhost:1455), `codex login --device-auth` (beta, must be enabled in ChatGPT security settings), copying `auth.json`, API key. Codex access tokens are for Business and Enterprise only. | Yes, with device auth. Verified (run): `codex login --help` lists `--device-auth` and `--with-access-token`. | `$CODEX_HOME/auth.json` or the OS keyring (`cli_auth_credentials_store`). Fields `tokens{id_token, access_token, refresh_token, account_id}` and `last_refresh` (codex-rs source, read by the helper). | Yes. Refreshes when the access token is within 5 minutes of expiry, or when `last_refresh` is more than 8 days old, against `auth.openai.com/oauth/token`, then rewrites the file (source, helper). | Not documented. | Single-use refresh tokens (`refresh_token_reused` error in source). OpenAI: "Do not share the same file across concurrent jobs or multiple machines." |
| Copilot CLI | `copilot login`: browser loopback, or device code, which is the default "in remote environments" and in "a non-interactive Linux process with no display". `--with-token`; `COPILOT_GITHUB_TOKEN` (a fine-grained PAT with "Copilot Requests"). | Yes, device code (verified (run): `copilot login --help`). | System credential store. Without one, it "asks before storing the token in a plain text config file under ~/.copilot/", and "If it cannot ask (no terminal), the token is not saved" (verified (run)). | Not documented. | "depend[s] on how the token was created" (docs). | Not documented. One person per login (terms). |
| OpenCode | `opencode auth login`: device code against `opencode.ai/console/auth/device/code`; or an API key (`OPENCODE_API_KEY`, never saved). | Yes, device code (source, helper). | v2: `~/.local/share/opencode/opencode.db` (SQLite, together with sessions); v1: `auth.json` (docs, helper). | Yes; "Persist rotated tokens" (source, helper). | Not documented. | Not documented. |
| Antigravity CLI | `oauth-personal` and `oauth-business` advertised over ACP (verified (run)). | **Not verified.** | **Not verified.** | Not verified. | Not verified. | Terms forbid pooling across users. |

**How sign-in works in this design.** The person opens a terminal, in the browser, into their own subscription computer. The terminal is the existing xterm.js page (`/computers/$computerId/terminal`). In it they run the vendor's own login command, which the product types for them as the terminal's start command:

- Claude Code prints a URL. The person opens it on their own machine and pastes the code back.
- Codex, Copilot and OpenCode print a device code and URL. The person enters the code on their own machine.

The sign-in completes on the vendor's own pages, which is what Anthropic requires. Bytes pass through the terminal relay exactly as they would through SSH, and the product does not parse them.

**How the product learns the sign-in state without reading the credential.** It runs the vendor's own status command through exec and keeps only the non-secret fields:

- `claude auth status` (verified (run): the command exists in `claude auth --help`).
- `codex login status` (verified (run): listed in `codex login --help`).
- `opencode auth list` (verified (run): listed in `opencode auth --help`).
- Copilot and Antigravity status commands: **not verified**. Their issues must find one, or fall back to the ACP `auth_required` error at session start.

## 4. Where the credential lives

### Two ways to do it

**A. Credential outside the computer (decision 29 as written).**
1. The CLI holds a placeholder.
2. The node's egress proxy terminates TLS for the vendor's hosts and swaps in the real token.
3. For refreshing OAuth credentials, the proxy would also have to rewrite the CLI's refresh requests and responses, or the control plane would refresh the token itself.

**B. Credential inside the computer.**
1. The vendor's own login writes the credential file on the computer's disk.
2. The CLI uses and refreshes it as it would on a laptop.
3. The product never reads it.

### Per CLI

| CLI | A is technically possible? | A is allowed by the terms? | B works? |
|---|---|---|---|
| Claude Code | Only with `setup-token` (static, sent as `Authorization: Bearer`). Refreshing OAuth would need the proxy to rewrite refresh traffic. | **No.** "developers may not collect, store, or intermediate Claude.ai credentials or session tokens". | Yes |
| Codex | Hard. `id_token` must decode as a JWT, because Codex reads plan and account claims from it. The access token's `exp` is read locally. A `ChatGPT-Account-ID` header is sent. Refresh tokens are single-use (source, helper). The app-server `chatgptAuthTokens` mode is marked "[UNSTABLE] FOR OPENAI INTERNAL USE ONLY - DO NOT USE" in source (helper). | Not addressed. OpenAI's own path for VMs is to transfer the credential file to the VM and "Let the VM own later refreshes" (self-hosted VMs page). | Yes |
| Copilot CLI | Yes, with a fine-grained PAT. Inferred: the CLI may exchange it at `api.github.com/copilot_internal` for a short-lived Copilot token, which would then reach the computer in a response body. | Silent | Yes, if the person agrees to plaintext storage in the terminal prompt |
| OpenCode | Yes, with an API key sent as `Authorization: Bearer` to `opencode.ai` (docs, helper) | Silent. Own use only. | Yes |
| Antigravity CLI | Not verified | **No.** Tokens may not be used "outside the official Antigravity runtime". Inferred: a proxy swapping tokens is at least arguably outside the runtime. | Not verified |

### Recommendation: B, with a written exception and these limits

B is the only approach the terms allow for Anthropic and Google, and the approach OpenAI documents for VMs. Using one mechanism for every vendor keeps the code and the explanation simple. A could later remove the exception for OpenCode and Copilot alone (see "Deliberately not built").

**The exception, to be added to decision 29 in `docs/decisions.md`:**

> A personal subscription credential created by the vendor's own login command, run by its owner in a terminal on the owner's own subscription computer, may stay on that computer's disk at the path the vendor's CLI uses. The control plane, the node and the guest agent never read, copy, store, log or transmit it, and the node's egress proxy never terminates TLS for that vendor's hosts on that computer. Every other secret still never enters a computer.

**The limits that contain it** (each is enforced in code and tested):

1. **Owner only.** A subscription computer is a persistent computer created by one person, marked with that person and the vendors they signed in to. Only that person's sessions run on it. Other sessions are refused with `409 computer_has_personal_subscription`.
2. **Nothing shared.**
   - No minion, goal or automation sessions run on a subscription computer.
   - No goal file mount is attached to it.
   - No environment snapshot or image is built from its disk.
3. **No attach by anyone else.** Exec, terminals, port forwards and the Files API on it are refused to everyone except the owner, and refusals are audited. Holders of `computers.attach` and `sessions.manage_all` are refused too.
4. **Never through the Files API.** The vendor's credential paths are refused by the Files API, for the owner too, so the product never carries them:
   - `~/.claude/.credentials.json`
   - `~/.codex/auth.json`
   - `~/.copilot/config.json`
   - `~/.local/share/opencode/opencode.db` and `auth.json`
   - Antigravity's path, once known

   This extends the existing protected-path check in `sf-server/src/http/files.rs`. A person who wants to see their own file can use their own terminal.
5. **No interception.** No secret rule may match the vendor's hosts on a subscription computer: personal and organisation secrets bound to them are dropped at delivery and recorded in the delivery audit detail. This is the same pattern as for the GitHub App's hosts on goal computers. So the proxy tunnels the vendor's TLS untouched.
6. **Removed on disconnect and on switch-off.** Disconnecting, or an admin switching the vendor off, does two things on the subscription computer:
   - runs the vendor's own logout command, which revokes where the vendor supports it (verified (run): the Codex binary contains `https://auth.openai.com/oauth/revoke`; inferred for the others);
   - then deletes the credential paths above.

   If the computer is not running, it is marked `signout_pending`, and the job runs at its next start, before any session.
7. **Destroyed with the computer.** Deleting the computer deletes its disk, as today.
8. **Audited.** Sign-in terminal opened, signed in (from the status command), used by session, signed out, and every refusal under limits 1 to 4 (section 6).

**What these limits do not solve.** The agent runs as the same user as the CLI, so it can read the credential file. A prompt-injected agent can therefore read it and send it out through any host the computer's egress policy allows. The person can narrow that with a deny-by-default egress policy on their subscription computer. The vendors' own CLIs keep the file away from tool processes only in their sandbox modes (verified (run): Copilot's `sandbox` settings say "The sandbox proxy substitutes the real credential only for requests to that HTTPS origin, so the command never sees it"; Gemini CLI's macOS sandbox profiles deny reading `~/.gemini/oauth_creds.json`). Turning those sandboxes on inside our computers is not designed here. The settings page states this risk when connecting.

## 5. What bypassing the inference gateway costs

The model calls of a subscription session go from the CLI, through the node's egress proxy (tunnelled), to the vendor. They never reach `sf-gateway`. So none of the per-call work the gateway does (architecture.md, "Inference gateway", steps 1 to 4) happens for these sessions.

| Today, through the gateway | For a subscription session | What replaces it |
|---|---|---|
| A session-scoped token, refused after the session ends | The vendor credential outlives sessions. | It lives only on the owner's subscription computer (section 4). |
| Model checked against the frozen policy and the organisation's provider access (decision 36) | The vendor decides the models. The CLI can switch model mid-session, for example when the prompt contains a `/model` slash command. | At start, check the requested model against the agent's own option list. Do **not** apply the instance's provider allow-list: it governs instance-paid keys, and this spend is the person's own. Record each model change the agent reports (`config_option_update` for `model`) as a session event. |
| Budget chain session → principal → project → org; `budget_exhausted` | No cost reaches our ledger. | Budgets do not apply to inference. They still apply to computer time and resources, which the instance pays for. A vendor's plan-limit error ends the run `failed` with the vendor's message, never `budget_exhausted`. |
| `UsageRecord` and a `model.usage` event per call, "the only trusted source of token counts and cost" (architecture.md) | No per-call record | Store each `usage_update` as a new event `agent.usage_reported`, holding context used, context size, and cumulative cost and currency if given, marked as reported by the agent. Never write it to `usage_records`. Never add it to `sessions.cost_micros`. Never show it as spend. |
| Goal spend caps | Cannot see it. | No goals (decision 7). |
| Manifest records model and agent (decision 35) | The model actually served may differ from the one requested. | The requested half adds `inference: "personal_subscription"`, the vendor and the subscription computer id. The resolved half adds the CLI's version (from its `--version`) and the adapter's (from `agentInfo`), and the agent image digest. A later model switch is an event, never a manifest change. |
| Provider changes audited on the instance chain | (n/a) | The new audit actions in section 6. |
| Code goes only to providers the instance admin chose | Code goes to the vendor under the person's **consumer** account and its data terms | The organisation switch (section 6), and a sentence in the connect dialog. |

**How the UI marks these sessions:**
- The session header and the session list show "Personal subscription: <vendor> (<account label>)" in place of the provider.
- Cost shows "not metered", never "$0.00", which reads as free.
- Spend and budget pages leave these sessions out, and say how many were left out.
- `agent.usage_reported` appears in the transcript's details as "Reported by <agent>".
- An organisation admin can filter the session list by inference source.

## 6. Design

### Who may use a subscription, and where

`POST /v1/sessions` with `inference: "subscription"` is accepted only when every one of these holds. Each failure has its own error message.

1. The session runs as a person: `created_by` is `Principal::User(u)`, with no minion. A minion session runs as a service account, uses the minion's secrets and is visible to everyone who may use the minion, so it is never "that person's own session".
2. The vendor is switched on for the instance and allowed in the session's organisation.
3. `u` has a subscription computer in the session's project that is signed in to the vendor, according to the last status check.
4. It is not a goal session (decision 7).
5. The session runs on that subscription computer, with its own working directory, as goal agents do on a shared computer (`goals/start.rs:525`). A request for a different `computer_id` is refused.

### Agent kinds and how one is chosen

Today:
- `Session.agent` is a `String` (`sf-core/src/session.rs:60`).
- `"opencode"` is hard-coded in `http/sessions.rs:521` and `goals/start.rs:284` and `:449`.
- `Policy.allowed_agents` exists, and `Policy::narrow` intersects it, but nothing enforces it.

The contract change (Decisions needed, item 6), for the orchestrator to write:

```rust
/// The ACP agent a session runs.
pub enum AgentKind { Opencode, ClaudeCode, Codex, CopilotCli, Antigravity }

/// Where a session's model calls go.
pub enum Inference {
    /// Through the instance's inference gateway, with a session token.
    Gateway,
    /// To the vendor, signed in on the person's own subscription computer.
    PersonalSubscription { vendor: SubscriptionVendor },
}

/// A vendor whose coding subscription a person can sign in to.
pub enum SubscriptionVendor { OpenCode, GitHub, OpenAi, Anthropic, Google }
```

How it fits together:

- **Serialisation.** `AgentKind` serialises to `opencode`, `claude_code`, `codex`, `copilot_cli` and `antigravity`. Existing rows and clients keep working.
- **Vendor to agent kind.** Each vendor maps to one agent kind: OpenCode to `Opencode` (with OpenCode's own provider instead of the `sf` gateway provider), GitHub to `CopilotCli`, OpenAI to `Codex`, Anthropic to `ClaudeCode`, Google to `Antigravity`.
- **Policy.** Session creation starts enforcing `allowed_agents`. That policy is independent of the subscription switches: excluding `codex` in policy refuses Codex in any form.
- **Per session.** `POST /v1/sessions` keeps `agent`, and gains `inference: "gateway" | "subscription"` (default `gateway`). With `subscription`, `model` is the vendor's model id, for example `opencode-go/<model>` for OpenCode Go.
  - The web model picker lists the organisation's gateway models, then one group per vendor the person is signed in to on this project's subscription computer.
  - `sf run` gains `--subscription <vendor>`.
- **Per minion.** Not possible. A minion's default model and agent stay gateway-only. `inference: "subscription"` with a minion is refused with `400 subscriptions are personal and cannot be used by a minion`.

### Data model

Migration `0023_personal_subscriptions.sql`:

```sql
CREATE TABLE subscription_vendor_settings (
    vendor     text PRIMARY KEY
               CHECK (vendor IN ('opencode', 'github', 'openai', 'anthropic', 'google')),
    enabled    boolean NOT NULL DEFAULT false,
    updated_by uuid REFERENCES users ON DELETE SET NULL,
    updated_at timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE org_subscription_settings (
    org_id     uuid NOT NULL REFERENCES orgs ON DELETE CASCADE,
    vendor     text NOT NULL
               CHECK (vendor IN ('opencode', 'github', 'openai', 'anthropic', 'google')),
    allowed    boolean NOT NULL,
    updated_by uuid REFERENCES users ON DELETE SET NULL,
    updated_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (org_id, vendor)
);

ALTER TABLE computers
    ADD COLUMN subscription_owner_user_id uuid REFERENCES users;
CREATE UNIQUE INDEX computers_subscription_owner
    ON computers (project_id, subscription_owner_user_id)
    WHERE subscription_owner_user_id IS NOT NULL AND state NOT IN ('destroyed', 'failed');

CREATE TABLE subscription_signins (
    computer_id   uuid NOT NULL REFERENCES computers ON DELETE CASCADE,
    vendor        text NOT NULL
                  CHECK (vendor IN ('opencode', 'github', 'openai', 'anthropic', 'google')),
    state         text NOT NULL
                  CHECK (state IN ('signed_in', 'signed_out', 'signout_pending', 'unknown')),
    account_label text,
    checked_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (computer_id, vendor)
);

ALTER TABLE sessions
    ADD COLUMN inference text NOT NULL DEFAULT 'gateway'
        CHECK (inference IN ('gateway', 'personal_subscription')),
    ADD COLUMN subscription_vendor text
        CHECK (subscription_vendor IN ('opencode', 'github', 'openai', 'anthropic', 'google')),
    ADD CHECK ((inference = 'gateway') = (subscription_vendor IS NULL));
```

Notes:

- **No credential is stored anywhere in the database.** `account_label` is the non-secret identity that the vendor's status command prints, such as an email address or a login.
- **No cascade on the owner.** Removing a person must first run the sign-out job and destroy their subscription computers through the normal lifecycle, rather than deleting computer rows under a running VM.
- **One subscription computer per person per project.** Computers belong to projects (`computers.project_id`). A person working in two projects signs in twice. That matches OpenAI's "one `auth.json` per runner", because every sign-in is a separate token family.
- **The organisation's decision** is the `allowed` row. A missing row means blocked.

### The admin off-switch

**Instance switch.**
- **Route.** An instance admin switches each vendor on or off with `PUT /v1/instance/subscription-vendors/{vendor}`, body `{"enabled": bool}`.
- **Where it is shown.** A "Personal subscriptions" section on the instance Providers page (`/settings/providers`), one row per vendor. Each row shows the vendor's conditions from section 1. Anthropic's row says that running Claude Code requires the operator to accept Anthropic's Commercial Terms. OpenAI's row says it is not permitted on a hosted or commercial service.
- **Confirmation.** Turning a vendor on requires ticking that condition.
- **Default.** Off.
- **Where the setting lives.** It is a database setting changed through the API, like providers. There is no `sf server` flag.

**When an instance admin switches a vendor off:**
1. In one transaction: the row becomes `enabled = false`, and `subscription_vendor.disabled` is recorded on the instance chain.
2. New subscription sessions for the vendor are refused with `403 personal_subscriptions_disabled`.
3. Every active session using the vendor:
   - has its running turn cancelled (`session/cancel`);
   - has its agent stopped;
   - ends `failed` with reason `personal subscriptions for <vendor> were switched off by an instance administrator`.

   The transcript stays readable.
4. On every subscription computer signed in to the vendor, the sign-out job runs (section 4, limit 6): the vendor's logout command, then deletion of the credential paths. Computers that are not running are marked `signout_pending`.
5. Each affected person gets an inbox notice.
6. The audit event's detail records how many sessions were ended and how many computers were signed out.

Switching back on changes nothing else: people sign in again. Signing everyone out, rather than leaving the credentials in place, is deliberate. An instance admin switches a vendor off because the instance should stop using it, and a credential left on a disk nobody uses is only a liability.

**Organisation switch.**
- **Route.** A holder of a new permission `subscriptions.manage` (in the Owner and Admin roles) allows or blocks each vendor with `PUT /v1/orgs/{org}/subscription-vendors/{vendor}`, body `{"allowed": bool}`.
- **Where it is shown.** A "Personal subscriptions" section on the organisation's Models page (`/settings/models`).
- **It can only narrow.** A vendor that is off for the instance shows as "switched off by the instance" and cannot be allowed.
- **Default.** Blocked.
- **Why organisations need it.** Organisation code goes to the vendor under the member's consumer terms, which an organisation may not accept.

When an organisation admin blocks a vendor:
- Steps 2, 3 and 4 run, limited to that organisation's sessions and subscription computers, with reason `… switched off by an organisation administrator`.
- `subscription_vendor.org_blocked` is recorded on the organisation chain.
- Sign-out also applies here, because subscription computers belong to the organisation's projects.

**First-run setup.** The setup of a fresh install (`/v1/setup`, which creates the first admin and organisation) gains an optional step. It lists the vendors with their conditions, and for each one the admin ticks, it switches the vendor on for the instance and allows it in the first organisation.

### The subscription computer

- **Creation.** A persistent computer (`Retention::Persistent`) is created on first use by `POST /v1/projects/{project}/subscription-computer`. It is placed like any computer, with the project's default image, and gets the agent images of the vendors switched on (below).
- **Egress.** If the instance default egress policy is `deny`, the vendor's hosts are added to its allow list at creation. On a computer someone else configured, they would be refused instead, but no one else configures this one.
- **Visibility.** It appears in the person's computer list marked "Subscription computer". It can be stopped and started. Suspend, once Part 3 of [09](09-recovery-and-suspend.md) ships, works as for any persistent computer.
- **Concurrency.** Several sessions run on it at once, each in `/workspace/sessions/<session_id>`. Running several instances of a CLI on one machine against one credential file is how these CLIs are used on a laptop.
  - Inferred: each CLI serialises its own refresh across processes on one machine.
  - Not verified: the Codex issue must test two concurrent Codex sessions across a forced refresh.

### Guest image

Today `scripts/build-guest-image` builds one agent image (`agent.ext4`, mounted at `/nix`) holding OpenCode and the tools, and `agent.json` names one binary.

The sizes below were measured on the host with `du` after `npm install` or from the Nix store (verified (run)). Codex's npm `dist.unpackedSize` and the helper's figure agree within 5%.

| Agent | Main files | Addition |
|---|---|---|
| OpenCode | already present | 0 |
| Copilot CLI | `copilot` binary 258 MB | about 260 MB |
| Codex via adapter | `codex` 314 MB, `codex-code-mode-host` 59 MB, `codex-voice-host` 42 MB, adapter about 2.5 MB. The adapter nests its own Codex unless deduplicated. | about 420 MB |
| Claude Code via adapter | the Agent SDK's bundled `claude` 313 MB (the separate `@anthropic-ai/claude-code` package is not needed), JavaScript about 50 MB | about 360 MB |
| Antigravity CLI | Nix closure | about 390 MB |

All of them in every computer would add about 1.4 GB. Instead:

- **Images.** `build-guest-image` builds one extra image per enabled vendor (`agent-copilot.ext4`, …), from versions pinned in the repository, through a Nix fixed-output derivation that downloads from npm. Decisions needed, item 8: no prebuilt image containing proprietary CLIs is published.
- **Manifest file.** `agent.json` becomes `{"agents": {"opencode": "/nix/store/…/bin/opencode", "copilot_cli": "…"}}`. The old `{"path": …}` form is read as OpenCode.
- **Node.** `sf-node` takes `--agent-image <kind>=<path>`, repeatable, and attaches the images listed in the computer's spec as extra read-only drives. Only subscription computers ask for them.
- **Session manifest.** The resolved half records each attached image's SHA-256 digest.

The images are read-only and shared, so the disk cost is paid once per node. Memory per computer is the CLI's resident size, **not measured**. Each vendor's image issue measures it at the 2 GiB default.

### API routes

| Route | Who | What |
|---|---|---|
| `POST /v1/projects/{project}/subscription-computer` | a person with `sessions.create` | Create or return their subscription computer for the project. |
| `GET /v1/me/subscriptions` | a signed-in person | Per project and vendor: computer, state, account label, last checked, and whether the vendor is on and allowed. |
| `POST /v1/me/subscriptions/{vendor}/sign-in?project=…` | the person | Starts the computer if needed. Opens a terminal whose start command is the vendor's login command, and returns the terminal URL. Records `personal_subscription.signin_started`. |
| `POST /v1/me/subscriptions/{vendor}/check?project=…` | the person | Runs the vendor's status command and updates `subscription_signins`. Also run automatically when the sign-in terminal closes. |
| `DELETE /v1/me/subscriptions/{vendor}?project=…` | the person | Sign-out job (section 4, limit 6). Ends the person's active sessions for that vendor `cancelled` with reason `signed out`. |
| `GET /v1/instance/subscription-vendors` | instance admin | Per vendor: enabled, signed-in computers, active sessions. |
| `PUT /v1/instance/subscription-vendors/{vendor}` | instance admin | Instance switch. |
| `GET /v1/orgs/{org}/subscription-vendors` | members read; `subscriptions.manage` writes | Per vendor: instance state, allowed. |
| `PUT /v1/orgs/{org}/subscription-vendors/{vendor}` | `subscriptions.manage` | Organisation switch. |
| `POST /v1/sessions` | as today | Adds `inference`. |

No route accepts or returns a credential, and there is no route that calls a vendor from the control plane.

### Settings pages

- **Person: `/settings/subscriptions`.** One card per vendor that is on and allowed:
  - a project selector;
  - "Sign in" (opens the terminal), "Check" and "Sign out";
  - the state and account label;
  - the vendor's conditions from section 1;
  - two notices: the code goes to the vendor under the person's own account terms, and the agent on that computer can read the credential (section 4).
- **Organisation admin.** The "Personal subscriptions" section on `/settings/models`: one switch per vendor, and the number of members signed in.
- **Instance admin.** The "Personal subscriptions" section on `/settings/providers`: one switch per vendor with its conditions and counts. The confirmation for switching off names the consequences: N sessions end, M computers are signed out.

### Audit events

New actions, following `docs/audit.md`. No detail ever holds a credential or terminal output.

| Action | Chain | Detail |
|---|---|---|
| `subscription_computer.created` | organisation | project, computer |
| `personal_subscription.signin_started` | organisation | vendor, computer |
| `personal_subscription.signed_in` | organisation | vendor, computer, account label (from the status command) |
| `personal_subscription.signed_out` | organisation | vendor, computer, reason `user`, `instance_disabled` or `org_blocked` |
| `personal_subscription.signout_failed` | organisation | vendor, computer, exit status |
| `subscription_vendor.enabled` / `.disabled` | instance | vendor; sessions ended and computers signed out (on disable) |
| `subscription_vendor.org_allowed` / `.org_blocked` | organisation | vendor; sessions ended and computers signed out (on block) |
| `session.created` | organisation | gains `inference` and `vendor` |
| `computer.exec_opened`, `computer.terminal_opened`, `computer.file_read`, … | organisation | existing actions; refusals on subscription computers carry `"outcome": "denied"` and reason `subscription_computer` |

### Session resume after a computer restart

The guest's resume path (`sessions.rs:586`) applies unchanged. Three conditions must hold:

1. **The agent's own session store survives.** It is on the root disk under `HOME=/root`, which Part 2 of [09](09-recovery-and-suspend.md) keeps across a crash. The credential file is on the same disk, so nothing needs delivering again. This is simpler than for gateway sessions, which need their secrets redelivered.
2. **A resume method exists.**
   - The Claude Code adapter, the Codex adapter, OpenCode and Antigravity advertise `session/resume`.
   - Copilot CLI advertises only `loadSession`, so the guest uses `session/load` and discards the replay, as today.
   - Where each CLI keeps its sessions must be confirmed in that vendor's issue with a gated restart test: Claude under `~/.claude/projects` (inferred), Codex under `~/.codex/sessions` (inferred), Copilot under `~/.copilot` (`COPILOT_HOME`, documented in `copilot help environment`), OpenCode in `opencode.db` (09 Sources).
3. **The same `mcpServers` are passed again.** Not needed while goals are excluded.

A credential that expired, or was revoked during the outage, shows up as `auth_required` on resume. The session then ends `failed` with "signed out of <vendor>; sign in again", and nothing falls back to the gateway.

### Deliberately not built

- The product's own sign-in flow: no device-code relay, no browser redirect, no token pasting. Sign-in is always the vendor's command in the person's terminal.
- Credentials outside the computer (approach A). It could later remove the decision 29 exception for OpenCode and Copilot only, at the cost of a second mechanism.
- Subscriptions in goals, minions, automations, or on any computer other than the person's subscription computer.
- Testing a credential by calling the vendor from the control plane.
- Showing subscription usage as spend, or budgets on it.
- Team or organisation-owned subscriptions.
- Gemini CLI. Codex access tokens, which are Business and Enterprise only and need a separate decision.
- Running the vendors' own sandboxes inside the computer.
- Using a vendor's subscription through OpenCode's own integrations with that vendor. The brief asks for the vendor's own CLI, and section 1 is per CLI.

## 7. Issues

They are ordered so that the shared path is built and proved with OpenCode Go first. OpenCode is the safest vendor: it is open source, its terms are clean, and it is already in the image. Copilot follows, as the most useful of the clean vendors.

Issues 1 and 2 change contracts (`sf-core`, `sf-proto`, a migration), so the orchestrator writes them (AGENTS.md).

1. **core: agent kinds, inference source and subscription vendors.**
   - Files: `crates/sf-core/src/session.rs`, `crates/sf-core/src/authz.rs`, `crates/sf-db/migrations/0023_personal_subscriptions.sql`.
   - Work:
     - Add `AgentKind`, `Inference` and `SubscriptionVendor`. `Session.agent` becomes `AgentKind`, serialised as today's strings.
     - Add the event `EventBody::AgentUsageReported` (`agent.usage_reported`).
     - Add `Session.inference`.
     - Add the permission `subscriptions.manage` to Owner and Admin.
     - Add the migration above.
   - Acceptance:
     - Round-trip serde tests show `"opencode"` still deserialises.
     - The migration applies on a database with existing sessions, and they read back as `gateway`.
   - Depends on: Decisions needed, items 1, 2 and 6.
2. **proto: subscription fields on session start.**
   - Files: `crates/sf-proto/src/node.rs`, `crates/sf-proto/src/guest.rs`.
   - Work: `StartSession` and `SessionStart` gain `inference` (default `Gateway`) and `agent: AgentKind`.
   - Acceptance: legacy messages without the fields deserialise as gateway and OpenCode (test like the existing `legacy` one).
   - Depends on: 1.
3. **db: vendor settings, subscription computers and sign-ins.**
   - Files: `crates/sf-db/src/subscriptions.rs` (new), `crates/sf-db/src/lib.rs`, `crates/sf-db/src/audit.rs`.
   - Work:
     - Accessors for both settings tables, for the subscription computer of a person and project, and for `subscription_signins`.
     - The new `AuditAction`s.
   - Acceptance: Postgres tests (skipped without `SF_TEST_DATABASE_URL`) for:
     - the default blocked and off;
     - the unique subscription computer per person and project;
     - state transitions.
   - Depends on: 1.
4. **server: instance and organisation switches with their effects.**
   - Files: `crates/sf-server/src/http/subscriptions.rs` (new), `routes.rs`, `crates/sf-server/src/control/subscriptions.rs` (new).
   - Work:
     - The four admin routes.
     - The effects of switching off: cancel and end sessions; enqueue sign-out jobs.
     - Audit events, and inbox notices.
   - Acceptance:
     - A test with a fake node shows that switching off ends an active subscription session with the stated reason.
     - The audit event records the counts.
     - An organisation cannot allow a vendor the instance has off.
   - Depends on: 3.
5. **server: the subscription computer and its access rules.**
   - Files: `crates/sf-server/src/http/computers.rs`, `exec.rs`, `files.rs`, `sessions.rs`, `crates/sf-server/src/control/secrets.rs`.
   - Work:
     - The creation route.
     - Refuse exec, terminal, files, port forwards and sessions by anyone but the owner, with audited denials.
     - Protected credential paths in the Files API.
     - Drop secret rules matching the vendors' hosts at delivery.
     - Add the vendors' hosts to a deny-by-default egress policy.
   - Acceptance: tests for each refusal, including a holder of `sessions.manage_all`, and for the dropped rule appearing in the delivery audit detail.
   - Depends on: 3.
6. **server: sign-in, status and sign-out for OpenCode.**
   - Files: `crates/sf-server/src/subscriptions/vendors.rs` (new: per vendor, the login, status and logout commands and the credential paths), `http/subscriptions.rs`.
   - Work:
     - The person's routes.
     - Sign-in opens a terminal running `opencode auth login`.
     - The status check runs `opencode auth list` and keeps only the provider and account label.
     - Sign-out runs `opencode auth logout`, then deletes the paths.
     - `signout_pending` runs at the next start.
   - Acceptance: tests with the fake exec backend for each transition. The status parser has a fixture taken from real `opencode auth list` output with the secret parts removed.
   - Depends on: 5.
7. **guest: launch OpenCode on its own provider for subscription sessions.**
   - Files: `crates/sf-guest/src/launch.rs`, `sessions.rs`.
   - Work:
     - For `PersonalSubscription { vendor: OpenCode }`, launch with no `sf` provider and no gateway token in the configuration.
     - Set the model from the agent's `model` options using the vendor id.
     - Map `auth_required` to the stated error.
     - Record `usage_update` as `agent.usage_reported`.
   - Acceptance: fake-agent tests for the model option, `auth_required`, and `usage_update` becoming one event with the reported values.
   - Depends on: 2.
8. **server: create subscription sessions.**
   - Files: `crates/sf-server/src/http/sessions.rs`, `crates/sf-server/src/control/orchestrator.rs`, `crates/sf-db/src/sessions.rs`.
   - Work:
     - `inference` on `POST /v1/sessions`, with the five checks and their errors.
     - Placement on the subscription computer with a per-session working directory.
     - The manifest fields.
     - Enforce `allowed_agents`.
   - Acceptance: Postgres tests for each refusal (minion, goal, vendor off, blocked, not signed in, other computer) and for the manifest contents.
   - Depends on: 4, 5, 6, 7.
9. **web: subscription settings, admin switches and session markers.**
   - Files: `web/src/pages/SubscriptionsPage.tsx` (new), `ProvidersPage.tsx`, `ModelsPage.tsx`, `SessionPage.tsx`, `ChatsPage.tsx`, `router.tsx`, `web/src/api.ts` (generated).
   - Work: the pages in section 6, "not metered", and the model picker groups.
   - Acceptance: `pnpm e2e` covers sign-in to an OpenCode terminal against a fake, and a switch-off with a confirmation that names the counts.
   - Depends on: 8.
10. **docs and gated end-to-end for OpenCode Go.**
    - Files: `docs/decisions.md` (decision 37 and the decision 29 exception), `docs/architecture.md`, `docs/configuration.md`, `docs/audit.md`, `crates/sf-server/tests/firecracker_e2e.rs`.
    - Gated test with a real OpenCode and no login: a subscription session fails with "not signed in to OpenCode on your subscription computer", and the Files API refuses the credential path.
    - A manual check with a real OpenCode Go account on the demo instance is recorded in the pull request, not in CI.
    - Depends on: 8.
11. **image: one agent image per agent kind.**
    - Files: `scripts/build-guest-image`, `crates/sf-guest/src/config.rs`, `crates/sf-node/src/main.rs`, `crates/sf-node/src/dispatch.rs`, `crates/sf-firecracker/src/vm.rs`.
    - Work:
      - `agent.json` v2, still reading v1.
      - `--agent-image kind=path`.
      - Extra read-only drives for subscription computers.
      - Digests in the manifest.
    - Acceptance:
      - A unit test that the v1 manifest is still read.
      - A gated test that boots with two agent images and finds both binaries.
    - Depends on: 2.
12. **vendor: GitHub Copilot CLI.**
    - Files: `vendors.rs`, `launch.rs`, a pinned version in `scripts/build-guest-image`.
    - Work:
      - Launch `copilot --acp --stdio` with `COPILOT_AUTO_UPDATE=false` and auto-approval.
      - Sign-in with `copilot login --device-code`.
      - Find a status command, and the credential path when plaintext storage is chosen.
    - Acceptance:
      - A gated restart test proves `session/load` after a microVM kill.
      - Measured idle memory is recorded.
    - Depends on: 10, 11.
13. **vendor: OpenAI Codex.**
    - Same shape as 12, with `codex-acp`, `codex login --device-auth`, `codex login status` and `codex logout`.
    - Acceptance:
      - The OpenAI row's conditions are shown in the instance switch.
      - A gated test runs two concurrent sessions on one computer.
    - Depends on: 10, 11.
14. **vendor: Anthropic Claude Code.**
    - Same shape, with `claude-agent-acp`, `claude auth login` (paste-code), `claude auth status` and `claude auth logout`.
    - Every Claude Code sign-in method must stay available in the terminal.
    - Settle the permission mode as root.
    - Depends on: 10, 11, and Decisions needed item 3 answered yes.
15. **vendor: Google Antigravity CLI.**
    - Same shape, with `agy acp`.
    - First find its headless sign-in, its credential path and a status command.
    - Depends on: 10, 11, Decisions needed item 4.

| # | Title | Depends on |
|---|---|---|
| 1 | core: agent kinds, inference source and subscription vendors | decisions 1, 2, 6 |
| 2 | proto: subscription fields on session start | 1 |
| 3 | db: vendor settings, subscription computers and sign-ins | 1 |
| 4 | server: instance and organisation switches with their effects | 3 |
| 5 | server: the subscription computer and its access rules | 3 |
| 6 | server: sign-in, status and sign-out for OpenCode | 5 |
| 7 | guest: launch OpenCode on its own provider for subscription sessions | 2 |
| 8 | server: create subscription sessions | 4, 5, 6, 7 |
| 9 | web: subscription settings, admin switches and session markers | 8 |
| 10 | docs and gated end-to-end for OpenCode Go | 8 |
| 11 | image: one agent image per agent kind | 2 |
| 12 | vendor: GitHub Copilot CLI | 10, 11 |
| 13 | vendor: OpenAI Codex | 10, 11 |
| 14 | vendor: Anthropic Claude Code | 10, 11, decision 3 |
| 15 | vendor: Google Antigravity CLI | 10, 11, decision 4 |

## What could not be verified

- **Antigravity CLI:** its headless sign-in, credential path and status command.
- **Copilot CLI:**
  - its status command;
  - whether it exchanges a token for a short-lived Copilot token;
  - its plaintext credential file's exact name;
  - whether it reports usage and models over ACP (taken from its changelog, not observed).
- **The exact ACP config option ids** that turn off each CLI's own permission prompts. Whether Claude Code accepts its bypass mode as root.
- **Where each CLI keeps its session history,** except OpenCode.
- **Concurrent sessions sharing one credential file on one computer** across a refresh, for every vendor.
- **Resident memory** of each CLI in a 2 GiB guest.
- **Whether Anthropic regards the Agent SDK-based adapter as "the unmodified Claude Code binary".** Only Anthropic can answer.
- **The Claude Code and Copilot CLI licences.** Not read. The redistribution limit is inferred from their npm licence fields.
- **Google's general Terms of Service, its Generative AI Prohibited Use Policy, OpenAI's Usage Policies, and GitHub's premium-request documentation.** Not read.
- **The reports of Anthropic blocking OpenCode's subscription use in January 2026.** Only secondary sources were found.

## Sources

All read on 2026-12-19. † means fetched twice to confirm the quotes used.

Anthropic:
- † <https://code.claude.com/docs/en/legal-and-compliance>
- <https://code.claude.com/docs/en/agent-sdk/overview>
- <https://code.claude.com/docs/en/authentication>
- <https://code.claude.com/docs/en/env-vars>
- <https://code.claude.com/docs/en/network-config>
- <https://www.anthropic.com/legal/consumer-terms>
- <https://www.anthropic.com/legal/aup>
- <https://support.claude.com/en/articles/13189465-logging-in-to-your-claude-account>
- <https://support.claude.com/en/articles/15036540-use-the-claude-agent-sdk-with-your-claude-plan>

OpenAI:
- † <https://learn.chatgpt.com/docs/app-server>
- <https://learn.chatgpt.com/docs/auth>
- <https://learn.chatgpt.com/docs/auth/ci-cd-auth>
- <https://learn.chatgpt.com/docs/enterprise/access-tokens>
- <https://learn.chatgpt.com/docs/sign-in-with-chatgpt>
- <https://developers.openai.com/siwc/token-sharing-open-source>
- † <https://developers.openai.com/siwc/token-sharing-open-source/self-hosted-vms>
- <https://openai.com/policies/terms-of-use/>
- <https://help.openai.com/en/articles/20001542-using-your-chatgpt-plan-in-other-apps-and-sites>
- <https://github.com/zed-industries/codex-acp>

Google:
- † <https://developers.google.com/gemini-code-assist/docs/deprecations/code-assist-individuals>
- <https://github.com/google-gemini/gemini-cli/blob/main/docs/resources/tos-privacy.md>
- <https://github.com/google-gemini/gemini-cli/discussions/27274>
- <https://geminicli.com/docs/get-started/authentication/>
- † <https://antigravity.google/terms>
- <https://developers.google.com/identity/protocols/oauth2>

GitHub:
- <https://docs.github.com/en/site-policy/github-terms/github-terms-of-service>
- <https://docs.github.com/en/site-policy/github-terms/github-terms-for-additional-products-and-features>
- <https://docs.github.com/en/site-policy/acceptable-use-policies/github-acceptable-use-policies>
- <https://docs.github.com/en/copilot/how-tos/copilot-cli/set-up-copilot-cli/authenticate-copilot-cli>
- <https://docs.github.com/en/copilot/reference/copilot-cli-reference/acp-server>
- <https://docs.github.com/en/copilot/reference/copilot-allowlist-reference>
- <https://blog.github.com/changelog/2026-01-28-acp-support-in-copilot-cli-is-now-in-public-preview/>

OpenCode:
- <https://opencode.ai/docs/go>
- <https://opencode.ai/docs/zen>
- <https://opencode.ai/legal/terms-of-service>
- Source at <https://github.com/anomalyco/opencode>: `packages/core/src/plugin/provider/opencode.ts`, `docs/content/cli/acp.mdx`, `cli/providers.mdx`

ACP:
- <https://github.com/agentclientprotocol/agent-client-protocol> (release v1.26.0)
- <https://agentclientprotocol.com/protocol/v1/session-setup#resuming-sessions>
- <https://agentclientprotocol.com/protocol/v1/prompt-turn#session-usage-updates>
- <https://agentclientprotocol.com/protocol/v1/session-config-options>
- <https://github.com/agentclientprotocol/claude-agent-acp>
- <https://github.com/agentclientprotocol/codex-acp>

Commands run on the host (verified (run)):
- `npm install` of `@anthropic-ai/claude-code@2.1.353`, `@agentclientprotocol/claude-agent-acp@0.118.1`, `@openai/codex@0.179.0`, `@agentclientprotocol/codex-acp@2.16.1`, `@google/gemini-cli@0.74.1` and `@github/copilot@1.0.129` into a scratch directory.
- One ACP `initialize` each (with an empty `HOME`, no credentials, no network) against those and against Nix `opencode-2.4.6` and `antigravity-cli-1.5.26`.
- `du` for sizes.
- `copilot login --help`, `copilot help environment`, `copilot help config`, `codex login --help`, `claude setup-token --help`, `claude auth --help` and `opencode auth --help`.
- `strings` over the Claude Code and Codex binaries for credential file names and hosts.
- `grep` over the adapters' and Gemini CLI's shipped JavaScript.
