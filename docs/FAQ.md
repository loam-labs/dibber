# FAQ

### What is Dibber, in one sentence?
A desktop kanban board where AI agents refine, code, review and merge your
requests, and you act as the product manager who only steps in for real
decisions.

### How is this different from Claude Code, Codex, Cursor or Copilot?
Those are great at one task in one session, with you watching. Dibber is the
process around many tasks: a board per project, tickets that remember
everything, a separate reviewer, checks that must pass, forecasts, and one
Inbox across all projects. You hand work over and come back to results instead
of a chat.

### Do I need an API key?
No. The default setup uses Ollama on your own machine, and web research needs
no key either. For a hosted model such as OpenRouter or OpenAI, you give
Dibber the *name* of an environment variable that holds the key. The key itself
is never written to a file.

### Which models work well?
Any model behind an OpenAI-compatible chat API with tool calling. Stronger
coding models do much better. Small local models are fine for a first try and
for simple tickets. You can pick a model per role, such as a cheap refiner and
a strong reviewer, and a `strong` tier that tickets move up to when they keep
bouncing in review.

### How does Dibber know a model's context window?
If the config's `context_tokens` says, that. Otherwise Dibber asks the
server when a run starts: first the model list, then the server's own
settings. When a reply is refused for being too long and names a size,
Dibber remembers that size for the rest of the session. The 128k default
is only the last guess.

### Can I tune sampling or pass a server's own options?
Yes. Sampling belongs to roles: each role can carry its own `temperature`,
`top_p` and `seed`, and the overrides still apply when a ticket escalates
to a stronger model. `max_tokens` and the context window belong to the
model. `extra_body` carries a server's own fields as written, such as a
reasoning effort or a keep-alive.

### Can Dibber make images?
Yes, with an image model you run or rent behind an OpenAI-compatible images
API. Pick it in Settings under **Models**. Dibber plans the images with the
spec, lets you pick their look from a few samples, makes the rest in one batch,
looks at each one and corrects what is wrong.
It makes single still images. Audio, video and 3D aren't there yet. A
background that repeats may show a seam, because image models rarely draw edges
that match.

### Is Anthropic's API supported?
Today, through an OpenAI-compatible gateway such as OpenRouter. A native
Anthropic provider is planned.

### What leaves my machine?
Only what you set up: requests to the model server you configured, and the
web searches and page fetches agents make. Turn those off with
`[web] enabled = false`. With `merge = "auto"` or `"github_pr"` and a GitHub
remote, branches are pushed and PRs opened with `gh`. Dibber also asks GitHub
once a day whether there's a new version. It sends nothing about you, and you
can turn it off in Settings > Updates. There's no telemetry and no Dibber
account.

### Where is my data?
In plain files. Tickets, project settings, metrics and forecasts live
in `<your repo>/.dibber/` and are committed to your repo. Project instructions
are your repo's own `AGENTS.md`. Run transcripts and screenshots stay local
and git-ignored. Machine-wide settings, the list of projects and agent
worktrees are in `~/.dibber/`.

### Will it mess with my checkout or my main branch?
Agents never work in your checkout. Each ticket gets its own git worktree and
branch. Code reaches your base branch only through a merge that you or the
autonomy dial approved, or through a GitHub PR. Dibber does commit its own
ticket files in `.dibber/` to the base branch as it goes.

### Does it only work for Rust projects?
No. Dibber doesn't care what language you use. The setup run works out how
to build and test, and you can change it with `checks` in
`.dibber/project.toml` and in `AGENTS.md`. Web apps
get extra help from the headless browser if you set `[preview]`.

### Why is my ticket waiting for me?
The ticket and the Inbox say why, for example "Waiting for you because it
changes `package.json`". Common reasons are a spec or merge to approve, a
question from an agent in **Needs human**, or a risk the autonomy dial caught:
a big ticket, a bug or security fix, sensitive files, many review rounds or
missing tests. Set the dial in **Settings > This project**.

### How much can I leave to it?
Set spec and merge review to `risky`, the default for new projects, and Dibber
approves small, safe, well-tested changes for you and asks about the rest.
`never` approves everything the reviewer approved. `always` asks every time.

### What if an agent gets stuck or loops?
Dibber watches for that. Repeated identical tool calls get a nudge, commands
that hang are stopped, each run has a turn budget, and a run that goes quiet
for 20 minutes is stopped and handed to you with what it was doing. Code work
waits instead of failing while git isn't usable.

### How do I stop it?
**Pause** lets current runs finish and starts nothing new. **Stop now** stops
runs and puts their tickets back in the queue. A paused project stays paused
across restarts until you click **Resume**.

### Can several agents work at once?
Yes, up to 4 per project with `max_parallel`. Each works in its own worktree. Before
a merge Dibber merges in what landed meanwhile and re-runs your checks, so two
changes that each pass can't quietly break each other.

### How do I control cost?
The default is a local model, which costs nothing per token. With hosted
models, pick cheaper ones for roles that need less, such as the refiner.
Ceremonies like the dreamer and retro are off by default. Each run has a turn budget.
Spending caps per ticket, day and project are planned.

### Can it open GitHub pull requests?
Yes. Add a GitHub remote, push your base branch, and sign in with
`gh auth login`. With `merge = "auto"` Dibber switches to PRs by itself,
watches them, and sends conflicts back to the coder. Before/after screenshots
go into the PR description.

### Can I change how the agents work?
Yes, all of it is text. Override a role's prompt with
`.dibber/roles/<role>.md`, add how-to guides in `.agents/skills/<name>/SKILL.md`, add your
own ceremonies in the Ceremonies panel, and tune the process in
`project.toml`. The built-in prompts are in `crates/dibber-core/prompts/`.

### How do I keep the agents working on the right things?
Write `.dibber/product.md`. The **Product goals** button in Settings opens it.
It holds the vision, users, goals with ids like `- G1: ...` most important
first, non-goals and a constitution. The refiner and dreamer read it, the
dreamer has to tie each idea to a goal, and tickets linked to a goal rank a
little higher. It's your file. Dibber only creates it when it's missing and
never overwrites it.

### Which platforms does it run on?
Windows, macOS and Linux. Downloads are on the GitHub Releases page. Builds
are not code-signed, so macOS and Windows warn you the first time. See
[Troubleshooting](TROUBLESHOOTING.md#the-system-warns-about-an-unsigned-app).

### How do I update?
When a new version is out, Dibber says so once, with what's new. Click
Update, or do it later from Settings > Updates. Dibber downloads the new
version, checks its signature and asks you to restart. The restart waits for
running agents to finish. To try release candidates, turn on "Include
pre-releases" in Settings > Updates. They're built after every merge, so expect
rough edges. If Dibber can't write to its own folder, for example under Program
Files, `/usr/bin` or a package manager, download the new version from the
Releases page instead.

### Does it need Docker?
No. If the repo has a `.devcontainer/devcontainer.json` and Docker is running,
each ticket's commands run in a container, so checks behave the same on every
machine. Without Docker they run on your machine and the project shows
**not isolated**. Services such as databases also use Docker.

### Can I ask Dibber about my project?
Yes. Press **Ask** or Ctrl+J. The answer draws on tickets, decisions,
metrics, run logs and code, and lists what it read. If work should change, it
offers to file a request.

### Can I read the code before it merges?
Yes. Click **Review changes** on a ticket. You see the diff, can comment on
lines, then **Approve & merge**, **Request changes** or **Comment**.

### What if something doesn't work?
See [TROUBLESHOOTING.md](TROUBLESHOOTING.md).

### Where is it headed?
See [ROADMAP.md](ROADMAP.md): budgets, scenario tracking, CI-aware PRs,
GitHub issues as requests, MCP tools, and deciding from your phone or chat.
