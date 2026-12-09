# Dibber: vision and direction

Dibber is a desktop app that puts the agile process on rails, driven by an LLM
agent loop you own. You are the product manager. Agents refine requests into
small tickets, write and test the code, review each other's work like a pull
request, and merge it. They interrupt you only for a decision that is really
yours.

## North star

**A high-performing software team, automated and correct.** Every feature
should be something a strong team does: small slices, reproducible
environments, an always-green trunk, flags for unfinished work, independent
review, and a watchful eye on production. Trunk-based development is the model:
short-lived ticket branches merge into one base branch that stays green.

Dibber is the senior team. The window is the product manager's control panel,
for five jobs: **watch** the team work, **ask** about the project, **test** the
product, **review** the work, and **unblock** agents. Everything else (setup,
environments, models, cleanup, retries) happens by itself.

What sets it apart:

- **Local-first, you own the loop.** It runs on your machine with local or
  hosted models behind an OpenAI-compatible API. No account, no metered runs.
- **Your attention is the product.** One inbox across projects, ranked by cost
  of delay, with decisions framed as a few options and a recommendation.
- **Agile you can plan with.** Sizing, prioritization, forecasts checked
  against actuals, and ceremonies such as a retro.
- **Deterministic checks before LLM judgement.** Your project's checks gate
  every change, new tests must fail before the fix and pass after, and merges
  are re-checked.
- **It owns merge and trunk health**, not just a merge-ready PR.

## Principles

- **A readable loop.** The agent loop is plain sequential code you can read in
  one sitting. No async runtime in the core, no framework.
- **Stateless tickets.** Every run starts from files: a role prompt, the repo's
  `AGENTS.md` and the ticket. The ticket is the memory.
- **One writer.** Only the orchestrator writes tickets and base-branch commits.
  Agents return outcomes; the UI sends commands. Parallel workers cannot race.
- **Rails in one place.** Every allowed ticket state change lives in a pure,
  tested state machine (`workflow.rs`).
- **Open standards over private formats.** Instructions are `AGENTS.md`, skills
  are Agent Skills (`.agents/skills/<name>/SKILL.md`), and MCP is the way to add
  tools. A project works the same in Dibber and in other agent tools.
- **Plain files, your git.** Dibber's state is Markdown and TOML in
  `<repo>/.dibber/`. No language or build tool is hardcoded.
- **Escalate only when needed.** Agents record assumptions and carry on. A
  question carries a summary, the one decision, and options with tradeoffs.
- **Failures become work.** Retry with backoff, then a fix ticket. A manual
  button is a bug unless it is a decision, a test, or "do it now".
- **Secrets stay in env vars.** Config holds the variable name, never the key.
- **Every harness component earns its place.** Each guard assumes something the
  model can't do alone. When models improve, remove the ones that no longer pay.

## Direction

Ideas and next steps, roughly grouped. None of these are commitments.

**Cost and trust**
- Token and dollar budgets per ticket, day and project, with pause and escalate.
- Native Anthropic provider behind the existing `Provider` trait.

**Quality as sensors**
- Scenarios with ids, mapped to tests or screenshots, kept as living specs.
- A definition of done tied to checks the gate can enforce.
- Flaky-check detection, optional coverage and mutation trends.

**Product and delivery**
- Releases: group requests, forecast a date, write release notes.
- CI-aware PRs: red CI and review comments come back to the coder.
- Post-merge deploy hook, smoke check and rollback.
- Feature flags for unfinished work, with cleanup of flags that are fully out.

**More inputs and outputs**
- GitHub issues as requests; error trackers as a source of bugs.
- MCP servers as agent tools.
- Maintenance ceremonies: dependency updates, security audit, tech-debt hotspots.
- Decide from anywhere: a chat bridge and a quick-capture hotkey.

**Teams**
- Several people, one repo: the board on its own branch, ticket claims as
  leases, humans as assignees, opt-in presence.

**Workspace**
- A terminal into a ticket's worktree and container.
- Compose files as the service definition.
- An external coding harness as an optional coder behind the role boundary.
  Owning the loop stays the default.
