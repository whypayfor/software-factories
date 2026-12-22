# Web UI design

This is the agreed design for the web UI, decided in a design review on 2026-12-16. The mockups each decision was chosen from are in [mockups/](mockups/); open them in a browser. Where a mockup shows several options, the chosen letter is named below.

## Product model

| Term | Meaning |
|---|---|
| **Chat** | One agent on one computer, talking to one person. Called a session in the API. |
| **Goal** | Shared, outcome-level work: one orchestrator that everyone on the goal talks to, the agents it starts, a task list, pull requests and shared files. Modelled on Factory's Workstreams. Written as an outcome ("Billing runs on v2"). |
| **Minion** | A non-human identity inside the organisation that shared work runs as: its own git credentials, secrets, computers and budget, a default model and standing instructions, and a list of who may use it. Set up by Owners and Admins, or by members named as its editors. It has no personality and no single job: the same minion can run many different goals. Modelled on Factory's Agent Profiles. Every org has a built-in default one that cannot be deleted. |
| **Inbox** | Everything waiting on you across chats and goals. |

Who is acting follows from whether the work is private or shared, and is never a separate choice: private chats and private goals run as the person, with their credentials and budget; shared goals, automations and work started from integrations run as a minion, with the minion's. A person's own credentials are never used in shared work. Teammates on a shared goal all talk to the same orchestrator in one thread, with their name on each message. Every audit event records both who asked and what it ran as.

Roles are Owner, Admin, Member and Viewer (read-only), set per organisation and optionally per project, plus per-minion editors. Secrets exist at three levels: personal, organisation, and minion, where a minion's secret overrides an organisation secret of the same name.

## Structure

- **Home is the chat composer.** Then your chats, then goals.
- **Shell** ([q6](mockups/q6-home-composer.html)): a persistent left sidebar. New chat, Inbox with a count, Goals, Chats; Computers and Settings at the bottom. Minions are not in the sidebar: they live in Settings under Identity. Goals and chats with something waiting carry an amber dot.
- **Composer** ([q6](mockups/q6-home-composer.html), option A): one input; chips for project and model. Starting a goal is a short guided setup instead of a switch on this box: name or template, private or shared, then where it runs (private) or which minion it runs as (shared). An Options drawer holds run as, computer size, environment, spend cap and autonomy. When a chat request looks large, the agent offers to turn it into a goal.
- **Chat page** ([q5](mockups/q5-session-view.html), option A): conversation on the left; a collapsible workspace panel on the right with Changes, Terminal and Files tabs (Browser later). Closed by default on small screens.
- **Transcript** ([q12](mockups/q12-transcript.html), option A): consecutive tool calls fold into one expandable line ("Read 3 files, ran 1 command"). Edits always show their diff. Model thinking is hidden behind a toggle.
- **Goal page** ([q9](mockups/q9-goal-page.html), options A + F): orchestrator chat on the left; Tasks, Runs (for a goal with runs or schedules), Agents, PRs, Schedules, Files, Activity and Settings as tabs on the right; a status strip on top showing progress and what is waiting on you. Opening a run from Runs shows its report and tasks, with the selection in the URL. Clicking an agent opens its own chat.
- **Inbox** ([q10](mockups/q10-inbox.html), option B): one list with the action on each row, blocking items above updates, usable from the keyboard. Clicking a row opens the chat or goal at that point. Five kinds of item: approval, question, failed, done, mention. The badge counts only the first three.
- **First run** ([q14](mockups/q14-first-run.html), option B): the app loads normally; admins see a checklist above the composer until a model provider and a node are in place. If a chat cannot start, the composer says why and links to the fix. Non-admins see "ask your admin".
- **Phone** ([q15](mockups/q15-phone.html), option B): a bottom tab bar (Chat, Inbox, Goals, More). The workspace panel opens as a full-screen sheet.

- **Settings** ([q16](mockups/q16-settings-ia.html), option B): a full page with its own navigation and a way back, grouped into You, Organisation, Identity and Instance.
- **People** ([q17](mockups/q17-members.html), option C): one page with tabs for Members, Teams, Invites and Service accounts.
- **Minions** ([q18](mockups/q18-minions.html), option E): a page under Settings → Identity, with sections General, Access, Computers, Git credentials and Secrets, plus editors and a lock.

- **Starting a goal** ([q19](mockups/q19-goal-setup.html), option A): three questions, one at a time, opened from the + next to Goals: the goal's name, private or shared, then where it runs (private) or which minion it runs as (shared). The flow remembers the last answers. No templates in the first version.
- **Audit log** ([q20](mockups/q20-audit.html), options A + E): one filterable table under Settings, where a row expands to every recorded field and its detail reads as a plain sentence; agent activity is hidden until ticked. The same events appear, pre-filtered, as an Activity section on each person, minion, computer, chat and goal. The full page is for Owners; Admins see the Activity sections of what they manage. Events from agents (tool calls and runs) are recorded as well as those from people and admins.

How Factory does each of these is recorded in [research/06](../research/06-factory-workstreams-and-settings.md).

## Visual style

See [q7b](mockups/q7b-style-dither.html); it is interactive.

- **Character:** minimal, warm and quiet, in the manner of Factory's site. Thin 1px lines, corner radii of 3 to 6px, almost no shadows.
- **Type:** Geist for text, Geist Mono for labels, code and metadata. Headings use tight negative tracking; small labels are uppercase mono with wide tracking. Both fonts are open-licensed and are bundled, not loaded from a third party.
- **Colour:** warm near-black surfaces and warm greys in dark mode, a warm off-white in light mode. Both modes ship, following the system setting.
- **Tone:** one accent colour, chosen per user from a fixed set of six (Oxblood, Ember, Amber, Moss, Steel, Bone), with a per-org default. Oxblood, a dark red, is the default. No free colour picker, so contrast is always safe.
- **Dither:** real ordered (Bayer) dithering drawn at runtime in the accent colour, never image files. Used for decoration only: the home hero, progress bars, generated agent avatars, status dots and the logo. Text, diffs and controls stay flat. Default intensity is Medium.
- **Logo** ([q13b](mockups/q13b-logo.html), A1 "Prompt door"): a sawtooth factory roofline with a shell prompt cut into the wall. It takes the accent colour. The smallest size keeps only the chevron. The wordmark is "Factories".

## Build order

Each step is usable on its own.

1. **The redesign on what exists.** Shell, style system with tones and dither, composer, chat page with the Terminal tab, inbox with approvals, failures and finished work, computers, first-run checklist including connecting a model provider from the web UI, phone layout. The Chat / Goal switch and the Minions entry are present but marked as coming.
2. **Files and minions.** A files and diff API for the Changes and Files tabs; minions with secrets and run-as; settings pages for providers, members, budgets and API keys.
3. **Goals.** The orchestrator, agents it starts, tasks, shared files and members. Designed in [goals.md](goals.md).

## Not decided yet

- A goal's own settings tab, and budgets and usage pages (layouts). Both follow Factory's structure unless decided otherwise.
- The computers page beyond its current list.
- A command palette, and typed shortcuts in the composer (`@` for a repo or minion, `/` for a mode).
