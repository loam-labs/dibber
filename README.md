# Dibber

**You decide what gets planted. AI agents do the digging.**

[![CI](https://github.com/loam-labs/dibber/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/loam-labs/dibber/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/loam-labs/dibber?include_prereleases&sort=semver)](https://github.com/loam-labs/dibber/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

![The Dibber board for a sample recipe site, with two agents at work, two epics in flight and three decisions waiting on you](docs/images/board.png)

Drop an idea onto the board. Dibber's agents split it into small tickets, write
the code, run the tests, review each other's diffs and merge the work. They
only stop to ask you when a product or architecture call comes up.

Dibber is a desktop app that talks to any OpenAI-compatible API, local or
hosted.

> **Status: early.** Dibber isn't production-ready. Expect rough edges and
> breaking changes. [docs/ROADMAP.md](docs/ROADMAP.md) says where it's going.
>
> Dibber's agents run shell commands on your machine. Read
> [SECURITY.md](SECURITY.md) before you point it at a project.

---

## Quickstart

**Download:** get Dibber for Windows, macOS or Linux from the
[Releases page](https://github.com/loam-labs/dibber/releases). Builds are
not code-signed, so macOS and Windows warn you the first time you start it. See
[how to get past that](docs/GETTING_STARTED.md#3-install-or-build-dibber).

Dibber tells you when an update is out and installs it when you click. To get
release candidates, turn on **Include pre-releases** in Settings > Updates.

**Or build it:** you need [Rust](https://rustup.rs), git, and a model server
such as [Ollama](https://ollama.com), LM Studio or llama.cpp running on this
machine. Dibber finds it and asks you to pick a model on first launch.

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
4. Wait for the setup card in your Inbox. It proposes the checks, how to run
   the app and an `AGENTS.md`. Look it over and click **Apply this setup**. You
   can also set `checks` yourself in `.dibber/project.toml`, for example
   `checks = ["npm test"]`.
5. Type a request under **New request** and click **Submit**. Watch it move
   across the board.

[docs/GETTING_STARTED.md](docs/GETTING_STARTED.md) walks through the rest,
including hosted models and GitHub PRs. See also [docs/FAQ.md](docs/FAQ.md) and
[docs/TROUBLESHOOTING.md](docs/TROUBLESHOOTING.md).

## Why this exists

I wanted to skip the heavy agent frameworks, write a small orchestrator from
scratch, and see how far today's local models get on real codebases without
someone holding their hand.

The weekend experiment turned into a working app, so here it is. Read the code,
run it against your own models, take ideas, or open an issue to tell me what
broke.

## Why Dibber

Coding agents are good at one task in one chat. Real work is a stream of
requests across several projects, and the hard part is keeping track: what's in
progress, what broke, what's waiting on you, and when it will ship.

Dibber runs every request through the same steps: refine, spec, code, review,
merge. One Inbox lists everything waiting on you across all your projects, most
urgent first.

Agents run your project's checks before and after every change, and can't hand
over work that breaks a check that used to pass. Tickets are Markdown files in
`<repo>/.dibber/`, committed to your repo. Each agent works in its own git
worktree, so your checkout stays untouched. The agent loop is plain sequential
Rust you can read in one sitting.

## How it works

```mermaid
flowchart LR
    you(["You"])
    refiner["Refiner"]
    coder["Coder"]
    reviewer["Reviewer"]
    land["Merge"]
    accept(["You accept"])
    needs(["Needs human"])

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

You approve two things: the spec and the merge. The autonomy dial can approve
small, safe ones for you. Everything else waits in your Inbox.

When an agent hits a call it can't make, such as unclear intent or something
irreversible, it moves the ticket to **Needs human**. You get a summary, the
decision, and up to four options with the recommended one first. Click one, or
chat with the agent.

## Features

- **Any OpenAI-compatible server.** Ollama, LM Studio, llama.cpp, vLLM,
  OpenRouter, OpenAI and others. Pick a model per role, and a stronger one for
  tickets that keep bouncing in review.
- **Any folder.** Dibber sets up git if needed, then proposes the project's
  checks, how to run it and an `AGENTS.md` on one card.
- **Autonomy dial.** Spec and merge approval can be `always`, `risky` or
  `never`. Risky means big tickets, bug or security fixes, dependency changes,
  migrations, auth or CI, many review rounds, or missing tests.
- **Proof the tests work.** The new tests have to fail on the old code and pass
  on the new code. Before and after screenshots show what changed on screen.
- **Inbox and forecasts.** OS notifications, a digest of what happened since you
  last looked, and Monte Carlo forecasts built from your own history.
- **Parallel agents.** Up to 4 at once. Each merge is checked again, so two
  clean changes can't break each other.
- **Browser checks.** Agents open your app in headless Chrome or Edge, click
  through it, read console errors and take screenshots for the ticket and PR.
- **Images.** Pick a local image model and Dibber makes the pictures a request
  needs. It swaps the models on your graphics card once per batch, then looks at
  every image and corrects what is wrong.
- **GitHub PRs.** With a GitHub remote and `gh` signed in, merges become PRs.
  Dibber watches them and sends conflicts back to the coder.
- **Dev containers.** If your repo has one and Docker is running, each ticket's
  commands run inside it.
- **Ceremonies.** Scheduled agents, off by default. A *dreamer* proposes new
  work and a *retro* proposes process changes.
- **Your files.** Agents follow your repo's `AGENTS.md` and the Agent Skills in
  `.agents/skills/`. Role prompts, ceremonies and settings are Markdown and TOML
  files in `.dibber/`. Agents can search the web without an API key.
- **Ask and review.** Press Ctrl+J to ask about a project. Read a ticket's diff
  like a PR and comment on lines before you merge.

## Repository layout

| Path | What's there |
| --- | --- |
| `crates/dibber-core` | All the logic: workflow rails, agent loop, tools, orchestrator, git. No GUI, tested headless. Reading order in `src/lib.rs`. |
| `crates/dibber-app` | The desktop UI, built on gpui-kit. Builds the `dibber` binary. |
| `crates/dibber-egress` | The small proxy that limits what a ticket's container can reach. |
| `crates/dibber-sign` | Signs release checksums for the in-app updater. |
| `crates/dibber-core/prompts` | Built-in role prompts and skills. Projects can override them. |
| `docs/ROADMAP.md` | Vision, principles and direction. |

## Contributing

Issues and PRs are welcome. [CONTRIBUTING.md](CONTRIBUTING.md) has the build
steps and the checks to run before you send a change.

Try UI changes with `DIBBER_HOME` pointing at a scratch folder, so your real
`~/.dibber` is left alone. Don't point Dibber at its own repo.

## License

[MIT](LICENSE)
