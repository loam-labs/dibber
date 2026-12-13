# Dibber

**You decide what gets planted. AI agents do the digging.**

[![CI](https://github.com/loam-labs/dibber/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/loam-labs/dibber/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/loam-labs/dibber?include_prereleases&sort=semver)](https://github.com/loam-labs/dibber/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

![The Dibber board for a sample recipe site: two agents at work, two epics in flight, and three decisions waiting on you](docs/images/board.png)

Drop an idea onto the board. Dibber's agents break it down into small tickets,
write the code, run tests, review each other's diffs, and merge the work. They
only interrupt you when a real architectural or product call needs to be made.

It's a lightweight, local-first desktop app that connects to any
OpenAI-compatible API, whether you're running local models on your own machine
or calling a hosted provider. Point it at Unsloth Studio, Strata, Ollama or LM
Studio.

> **Status: early.** Dibber is not meant to be production-ready yet. Expect
> rough edges and breaking changes. See [docs/ROADMAP.md](docs/ROADMAP.md) for
> the vision and direction.
>
> Dibber's agents run shell commands on your machine. Read
> [SECURITY.md](SECURITY.md) before you point it at a project.

---

## Quickstart

**Download:** get Dibber for Windows, macOS or Linux from the
[Releases page](https://github.com/loam-labs/dibber/releases). Builds are
not code-signed, so macOS and Windows warn you the first time you start it. See
[how to get past that](docs/GETTING_STARTED.md#3-install-or-build-dibber).

Dibber can update itself. Updates are signed, and they never install without
your click. To try release candidates early, turn on **Include pre-releases** in
Settings > Updates. [docs/RELEASING.md](docs/RELEASING.md) explains how releases
are made.

**Or build it:** you need [Rust](https://rustup.rs), git, and a model server such as
[Ollama](https://ollama.com), LM Studio or llama.cpp running on this machine.
Dibber finds it and lets you pick a model on first launch.

```sh
# 1. A model that can call tools (see the Ollama library's "tools" tag)
ollama pull <model>

# 2. Build and run Dibber
git clone https://github.com/loam-labs/dibber
cd dibber
cargo run --release -p dibber-app
```

3. Click **+** next to **Projects** in the sidebar. Open a folder you have, or
   name a new one and click **Create**.
4. Wait for the setup card in your Inbox: it proposes the checks, how to run
   the app and an `AGENTS.md`. Review it and click **Apply this setup**. You can
   also set `checks` yourself in `.dibber/project.toml`, for example
   `checks = ["npm test"]`.
5. Type a request under **New request** and click **Submit**. Watch it move
   across the board.

The full walkthrough, including hosted models and GitHub PRs, is in
[docs/GETTING_STARTED.md](docs/GETTING_STARTED.md). Common questions are in
[docs/FAQ.md](docs/FAQ.md). If something goes wrong, see
[docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md).

## Why this exists

Dibber started as a sandbox to scratch an itch. I wanted to strip away heavy
agent frameworks and build a simple orchestrator from scratch just to see
firsthand what works, what falls apart, and how far today's local LLMs can
actually get on real codebases without constant hand-holding.

What started as a weekend experiment grew into a working app, so I'm putting it
out there. Poke around the code, run it against your own local models, borrow
ideas, or open an issue to tell me what broke.

## Why Dibber

Coding agents are good at a single task in a single chat. Real work is a
stream of requests across several projects, and the hard part is keeping track:
what is in progress, what broke, what is waiting on you, when it will ship.

Dibber puts the agile process on rails so you don't have to:

- **You decide, agents do.** Every request goes through the same steps:
  refine → spec → code → review → merge.
- **Your attention goes where it matters.** One Inbox across all your projects
  lists what waits on you, most urgent first. With the autonomy dial, safe
  small changes go through without you; risky ones wait.
- **Evidence, not claims.** Agents run your project's checks before and after
  every change. They can't hand over work that broke a check that used to pass.
  A red-green proof shows the new tests really test the change. Before/after
  screenshots show what changed on screen.
- **Plain files, your git.** Tickets are Markdown files in `<repo>/.dibber/`,
  committed to your repo. Each agent works in its own git worktree, so your
  checkout stays untouched.
- **A loop you can read.** The agent loop is plain sequential Rust you can read
  in one sitting. No framework, no hidden service.

## How it works

```mermaid
flowchart LR
    you(["<b>You</b><br/>write a request"])
    refiner["<b>Refiner</b><br/>spec and<br/>small tickets"]
    coder["<b>Coder</b><br/>own worktree,<br/>runs your checks"]
    reviewer["<b>Reviewer</b><br/>reads the diff<br/>like a PR"]
    land["<b>Merge</b><br/>local or GitHub PR,<br/>checked again"]
    accept(["<b>You</b><br/>accept the<br/>finished request"])
    needs(["<b>Needs human</b><br/>one decision,<br/>a few options"])

    you --> refiner
    refiner -->|"spec approved"| coder
    coder -->|"checks pass, new tests proven"| reviewer
    reviewer -->|"changes requested"| coder
    reviewer -->|"merge approved"| land
    land --> accept
    refiner & coder & reviewer -.-> needs

    classDef human fill:#fff3d6,stroke:#c28a00,color:#1f1f1f
    classDef agent fill:#e3efff,stroke:#3b78c4,color:#1f1f1f
    class you,accept,needs human
    class refiner,coder,reviewer agent
```

Two approvals are yours: the spec and the merge. The autonomy dial can approve
small, safe ones for you, and everything else waits in your Inbox.

When an agent hits a decision it can't make (unclear intent, something
irreversible) it moves the ticket to **Needs human** with a summary, the one
decision, and 1–4 options, the recommended one first. You click one, or chat
with the agent to unblock it.

## Features

- **Bring your own model.** Any OpenAI-compatible server: Ollama, LM Studio,
  llama.cpp, vLLM, OpenRouter, OpenAI and others. Pick a model per role, and a
  stronger tier for tickets that bounce in review.
- **Many projects, one board each.** Any folder works. Dibber sets up git for
  you if it isn't there yet, and proposes the project's checks, how to run it
  and an `AGENTS.md` as one card you approve.
- **Autonomy dial.** For spec and merge approval, choose `always`, `risky` or
  `never`. "Risky" means big tickets, bugs or security fixes, changes to
  dependencies, migrations, auth or CI, many review rounds, or missing tests.
- **Inbox and forecasts.** Everything waiting on you in one list, OS
  notifications, a "since you last looked" digest, and Monte Carlo forecasts
  (P50/P85) from your own history.
- **Parallel agents.** Up to 4 at once, each in its own worktree. Merges are
  re-checked so two clean changes can't quietly break each other.
- **Browser checks.** Agents open your app in headless Chrome or Edge, click
  through it, read console errors and take before/after screenshots for the
  ticket and the PR.
- **GitHub PRs.** With a GitHub remote and `gh` logged in, merges become PRs.
  Dibber watches them and sends conflicts back to the coder.
- **Dev containers.** Repos with a dev container run each ticket's commands in
  Docker when it is there.
- **Ceremonies.** Optional scheduled agents, off by default: a *dreamer* that
  proposes new work, and a *retro* that proposes changes to the process.
- **Customizable.** Agents follow your repo's `AGENTS.md` and Agent Skills in
  `.agents/skills/`. Role prompts, ceremonies and settings are Markdown and
  TOML files in `.dibber/`. Agents can also search the web with no API key.
- **Ask and review.** Press Ctrl+K to ask about a project. Read a ticket's diff
  like a PR and comment on lines before you merge.

## Repository layout

| Path | What's there |
| --- | --- |
| `crates/dibber-core` | All the logic: workflow rails, agent loop, tools, orchestrator, git. No GUI, tested headless. Reading order in `src/lib.rs`. |
| `crates/dibber-app` | The desktop UI (gpui-kit). Builds the `dibber` binary. |
| `crates/dibber-egress` | The small proxy that limits what a ticket's container can reach. |
| `crates/dibber-sign` | Signs release checksums for the in-app updater. |
| `crates/dibber-core/prompts` | Built-in role prompts and skills (override them per project). |
| `docs/ROADMAP.md` | Vision, principles and direction. |

## Contributing

Issues and PRs are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) has the build
steps and the checks to run before you send a change.

Try UI changes with `DIBBER_HOME` pointing at a scratch folder, so your real
`~/.dibber` is left alone. Don't point Dibber at its own repo.

## License

[MIT](LICENSE)
