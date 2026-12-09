# FAQ

### What is Dibber, in one sentence?
A desktop kanban board where AI agents refine, code, review and merge your
requests, and you act as the product manager who only steps in for real
decisions.

### How is this different from Claude Code, Codex, Cursor or Copilot?
Those are great at one task in one session, with you watching. Dibber is the
process around many tasks: a board per project, tickets that remember
everything, a separate reviewer, checks that must pass, forecasts, and one
Inbox for everything that needs you across all projects. You hand work over
and come back to results, not to a chat.

### Do I need an API key?
No. The default setup uses Ollama on your own machine, and web research needs
no key either. If you want a hosted model (OpenRouter, OpenAI, or any
OpenAI-compatible API), you give Dibber the *name* of an environment variable
that holds the key. The key itself is never written to a file.

### Which models work well?
Any model behind an OpenAI-compatible chat API with tool calling. Stronger
coding models give much better results; small local models are fine for
trying it out and for simple tickets. You can pick a model per role (e.g. a
cheap refiner, a strong reviewer) and a `strong` tier that tickets move up to
when they keep bouncing in review.

### Is Anthropic's API supported?
Through any OpenAI-compatible gateway (e.g. OpenRouter) today. A native
Anthropic provider is planned.

### What leaves my machine?
Only what you set up: requests to the model server you configured, and web
searches and page fetches the agents make (turn those off with
`[web] enabled = false`). With `merge = "auto"` or `"github_pr"` and a GitHub
remote, branches are pushed and PRs opened with `gh`. Dibber also asks
GitHub once a day whether there's a new version (it sends nothing about you;
turn it off in Settings > Updates). Nothing else: no telemetry, no Dibber
account.

### Where is my data?
In plain files. Tickets, project settings, metrics and forecasts live
in `<your repo>/.dibber/` and are committed to your repo. Project instructions
are your repo's own `AGENTS.md`. Run transcripts and
screenshots stay local (git-ignored). Machine-wide settings, the list of
projects and agent worktrees are in `~/.dibber/`.

### Will it mess with my checkout or my main branch?
Agents never work in your checkout. Each ticket gets its own git worktree and
branch. Code reaches your base branch only through a merge you approved (or
the autonomy dial approved for you), or through a GitHub PR. Dibber does
commit its own ticket files (`.dibber/`) to the base branch as it goes.

### Does it only work for Rust projects?
No. Dibber has no idea what language you use. You tell it how to build and
test in `.dibber/project.toml` (`checks`) and `AGENTS.md`. Web apps
get extra help from the headless browser if you set `[preview]`.

### Why is my ticket waiting for me?
The ticket and the Inbox say why, e.g. "Waiting for you because it changes
`package.json`". Common reasons: a spec or merge to approve, a question from
an agent (**Needs human**), or a risk signal from the autonomy dial (big
ticket, bug or security fix, sensitive files, many review rounds, missing
tests). Set the dial in **Settings > This project**.

### How much can I leave to it?
Set spec and merge review to `risky` (the default for new projects) and Dibber
approves small, safe, well-tested changes for you and asks about the rest.
`never` approves everything the reviewer approved. `always` asks every time.

### What if an agent gets stuck or loops?
Dibber watches for that. Repeated identical tool calls get a nudge, commands
that hang are stopped, each run has a turn budget, and a run that goes quiet
for 20 minutes is stopped and handed to you with what it was doing. Code work
also waits (rather than fails) while git isn't usable.

### How do I stop it?
**Pause** lets current runs finish and starts nothing new. **Stop now** stops
runs and puts their tickets back in the queue. A paused project stays paused
across restarts until you click **Resume**.

### Can several agents work at once?
Yes, 1–4 per project (`max_parallel`). Each works in its own worktree. Before
a merge Dibber merges in what landed meanwhile and re-runs your checks, so two
changes that each pass can't quietly break each other.

### How do I control cost?
The default is a local model, which costs nothing per token. With hosted
models, pick cheaper models for roles that need less (e.g. the refiner).
Ceremonies (dreamer, retro) are off by default. Each run has a turn budget.
Spending caps per ticket, day and project are planned.

### Can it open GitHub pull requests?
Yes. Add a GitHub remote, push your base branch, and log in with
`gh auth login`. With `merge = "auto"` Dibber switches to PRs by itself,
watches them, and sends conflicts back to the coder. Before/after screenshots
go into the PR description.

### Can I change how the agents work?
Yes, all of it is text. Override a role's prompt with
`.dibber/roles/<role>.md`, add how-to guides in `.agents/skills/<name>/SKILL.md`, add your
own ceremonies in the Ceremonies panel, and tune the process in
`project.toml`. The built-in prompts are in `crates/dibber-core/prompts/`.

### How do I keep the agents working on the right things?
Write `.dibber/product.md` (the **Product goals** button opens it): vision,
users, goals (`- G1: ...`, most important first), non-goals and a constitution.
Agents that refine and propose work read it, the dreamer has to tie each idea to
a goal, and tickets linked to a goal rank a little higher. It's your file:
Dibber writes it only when it doesn't exist (from the setup card or the button)
and never overwrites it.

### Which platforms does it run on?
Windows, macOS and Linux. Downloads are on the GitHub Releases page. Builds
are not code-signed, so macOS and Windows warn you the first time. See
[Troubleshooting](TROUBLESHOOTING.md#the-system-warns-about-an-unsigned-app).

### How do I update?
When a new version is out, Dibber says so once, with what's new. Click
Update, or later in Settings > Updates. It downloads the new version, checks
that it's signed by the Dibber release key, and asks you to restart. It
never updates without your click, and waits for running agents to finish.
To try release candidates, turn on "Include pre-releases" in Settings >
Updates. They are built after every merge, so expect rough edges. If
Dibber can't write to its own folder (Program Files, `/usr/bin`, a package
manager), download the new version from the Releases page instead.

### Does it need Docker?
No. If the repo has a `.devcontainer/devcontainer.json` and Docker is running,
each ticket's commands run in a container, so checks behave the same on every
machine. Without Docker they run on your machine and the project shows
**not isolated**. Services such as databases also use Docker.

### Can I ask Dibber about my project?
Yes. Press **Ask** or Ctrl+K (Cmd+K on macOS). The answer comes from tickets,
decisions, metrics, run logs and code, and lists what it read. It changes
nothing. If work should change, it offers to file a request.

### Can I read the code before it merges?
Yes. Click **Review changes** on a ticket. You see the diff, can comment on
lines, then **Approve & merge**, **Request changes** or **Comment**.

### What if something doesn't work?
See [TROUBLESHOOTING.md](TROUBLESHOOTING.md).

### Where is it headed?
See [ROADMAP.md](ROADMAP.md): budgets, scenario tracking, CI-aware PRs,
GitHub issues as requests, MCP tools, and deciding from your phone or chat.
