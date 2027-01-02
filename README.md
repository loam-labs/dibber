# Dibber

[![CI](https://github.com/loam-labs/dibber/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/loam-labs/dibber/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/loam-labs/dibber?include_prereleases&sort=semver)](https://github.com/loam-labs/dibber/releases)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

![The Dibber board for a sample expense tracker, with an agent at work on one ticket, a merge waiting for approval, one ticket to do and six done](docs/images/board.png)

Dibber is a desktop kanban board where AI agents do the tickets. You write what
you want in plain words. Agents turn it into a spec and small tickets, write the
code, run your checks, review each other's diffs and merge.

You're the product manager. You approve the spec and the merge, and answer when
an agent hits a decision it shouldn't make alone.

It runs on your machine, on your repos, with the model you choose. That can be a
local one. There's no Dibber account and no telemetry.

> **Dibber is early.** Expect rough edges and breaking changes. Its agents run
> shell commands on your computer, so read [SECURITY.md](SECURITY.md) before you
> point it at anything you care about.

## Try it

You need git and a model that can call tools, served by
[Ollama](https://ollama.com), LM Studio, llama.cpp or any other
OpenAI-compatible API. The model matters more than anything else here: a small
one is fine for a first look, and a strong coding model does much better.

1. Download Dibber for Windows, macOS or Linux from
   [Releases](https://github.com/loam-labs/dibber/releases). The builds aren't
   code-signed yet, so Windows and macOS will
   [warn you the first time](docs/GETTING_STARTED.md#3-install-or-build-dibber).
2. Start it and click **+** next to **Projects**. Open a repo you have, or
   create an empty one.
3. Pick a model from the ones Dibber finds on your machine. Hosted models go in
   Settings.
4. Click **New request**, say what you want and submit it.

To build it yourself, install [Rust](https://rustup.rs) and run:

```sh
git clone https://github.com/loam-labs/dibber
cd dibber
cargo run --release -p dibber-app
```

[Getting started](docs/GETTING_STARTED.md) covers the rest, including how
Dibber works out your project's checks.

## What happens to a request

```mermaid
flowchart LR
    you(["You ask"])
    refiner["Refiner writes a spec"]
    coder["Coder builds a ticket"]
    reviewer["Reviewer reads the diff"]
    land["Merge"]
    accept(["You try it"])

    you --> refiner
    refiner -->|"you approve"| coder
    coder -->|"checks pass"| reviewer
    reviewer -->|"changes requested"| coder
    reviewer -->|"you approve"| land
    land --> accept

    classDef human fill:#fff3d6,stroke:#c28a00,color:#1f1f1f
    classDef agent fill:#e3efff,stroke:#3b78c4,color:#1f1f1f
    class you,accept human
    class refiner,coder,reviewer agent
```

You choose how much of this waits for you. Dibber can approve small, safe
changes by itself and stop for the risky ones, such as migrations, auth or new
dependencies.

When an agent gets stuck, the ticket lands in your Inbox with a short summary
and a few options to pick from. There's one Inbox for all your projects.

Here Dibber has drawn a few plants in different styles and wants to know which
one to use for the rest:

![The Inbox showing the same plants and window drawn in three styles, asking which look all images should have](docs/images/pick-a-look.png)

When a ticket is ready to merge, you can read the diff, comment on lines, send
it back or approve it. This ticket is from a second sample project, an expense
tracker:

![The review screen for a ticket, with the changed files on the left, the diff on the right and buttons to approve and merge, request changes or comment](docs/images/review.png)

And this is the finished plant app. It's a small sample project made on one
computer, with Qwen 4 writing the code and a local image model drawing the plants:

![The finished sample app, a painted window with six potted plants on the sill, two of them drooping, and a tab for each room with a water drop where a plant is thirsty](docs/images/finished-app.jpg)

## Why not just use a coding agent?

Use one. They're great at one task in one chat. Dibber is for when you have
twenty tasks across three projects and have lost track of what's done, what
broke and what's waiting on you.

- **Passing tests have to mean something.** Your checks run before and after
  every change. New tests must fail on the old code and pass on the new code.
- **Someone else reviews it.** A separate agent reads each diff like a pull
  request and sends it back when something is off. You can comment on lines too.
- **Agents look at the app.** They open it in a headless browser, click through
  it, read the console and attach before and after screenshots.
- **Your checkout is left alone.** Every ticket gets its own git worktree.
  Finished work merges locally or goes up as a GitHub pull request.
- **It can make the artwork.** Point it at an image model and it draws the
  pictures a request needs, in a style you pick.
- **It's all plain files.** Tickets are Markdown in your repo. Agents follow
  your `AGENTS.md` and the skills in `.agents/skills/`.

## Good to know before you start

- Commands run directly on your machine unless the repo has a dev container and
  Docker is running.
- Agents take their time, especially on a local model. Hand over a request and
  come back to it.
- Dibber commits its ticket files to your repo, under `.dibber/`.
- Anthropic models work through a gateway such as OpenRouter for now.

More answers are in the [FAQ](docs/FAQ.md) and
[Troubleshooting](docs/TROUBLESHOOTING.md). The [roadmap](docs/ROADMAP.md) says
where this is going.

## License

[MIT](LICENSE)
