# Getting started

This guide takes you from nothing to your first request merged. It takes about
15 minutes, most of it waiting for a model to download. If something goes
wrong, see [Troubleshooting](TROUBLESHOOTING.md).

## 1. What you need

Required:

- **git**
- **Rust** (stable, with edition 2024 support), only if you build Dibber
  yourself: <https://rustup.rs>
- **A model server** that speaks the OpenAI chat API.
  [Ollama](https://ollama.com), LM Studio and llama.cpp on this machine are
  found for you. vLLM, OpenRouter and OpenAI also work (add them in Settings).

Optional, each turns on more features:

| Tool | What it adds |
| --- | --- |
| Chrome, Edge or Chromium | Agents open your app in a headless browser, click through it, and take before/after screenshots. |
| [GitHub CLI](https://cli.github.com) (`gh`), logged in | Merges become GitHub pull requests. |
| Git for Windows (Git Bash) | On Windows, agents run commands in bash instead of `cmd`. Models write bash far more reliably. |
| [Docker](https://www.docker.com) | Each ticket's commands run in a dev container, and services (databases) can run too. Without Docker, commands run on your machine. |

## 2. Get a model

Install a model server and download a model that can call tools. With Ollama,
look for the **tools** tag in its [model library](https://ollama.com/search?c=tools),
then:

```sh
ollama pull <model>
```

Dibber does not pick a model for you, because good models change quickly.
Bigger and newer coding models give noticeably better results. A small local
model is fine for trying Dibber out.

## 3. Install or build Dibber

**Download a release.** Open the
[Releases page](https://github.com/loam-labs/dibber/releases) and pick the
file for your system:

| System | File |
| --- | --- |
| Windows | `dibber-<version>-x86_64-pc-windows-msvc.zip`: unzip it and run `dibber.exe`. |
| macOS, Apple silicon | `dibber-<version>-aarch64-apple-darwin.dmg`: drag Dibber to Applications. |
| macOS, Intel | `dibber-<version>-x86_64-apple-darwin.dmg` |
| Linux | `dibber-<version>-x86_64-unknown-linux-gnu.AppImage` (run `chmod +x` on it first) or the `.tar.gz`. |

Each release also has a `SHA256SUMS.txt` to check the download against. Entries
labelled **Pre-release** are candidates for the next version, built after every
merge. Pick the latest one without the label unless you want to test.

**Builds are not signed.** Dibber has no Apple or Microsoft code-signing
certificate yet, so your system warns you the first time you start it. The
warning is about who signed the file, not about what is in it. If you would
rather not skip it, build from source (below). To get past it:

- **macOS (Gatekeeper)** says the app "can't be opened" or is from an
  unidentified developer. Right-click (or Control-click) Dibber in
  Applications, choose **Open**, then **Open** again. Or try to open it once,
  then go to **System Settings > Privacy & Security** and click **Open
  Anyway**. Or in a terminal:
  `xattr -dr com.apple.quarantine /Applications/Dibber.app`
- **Windows (SmartScreen)** says "Windows protected your PC". Click **More
  info**, then **Run anyway**. If you unzipped it first, you can also
  right-click the zip, open **Properties** and tick **Unblock** before
  unzipping.
- **Linux** has no such warning.

**Or build from source:**

```sh
git clone https://github.com/loam-labs/dibber
cd dibber
cargo run --release -p dibber-app
```

The first build takes a few minutes. The binary is called `dibber` and ends
up in `target/release/`.

On first launch, open a project. Until a model is set up it shows a **Choose a
model** card. Dibber looks for Ollama (`localhost:11434`), LM Studio
(`localhost:1234`) and llama.cpp (`localhost:8080`) and lists the models they
have, with the ones that can call tools first. Each shows `tools ✓`, `no tools`
or `tools unknown` (the server did not say). A model marked `no tools` can't
be picked, because agents need tool calls. Click one. Dibber uses it for every
role, writes `~/.dibber/config.toml` for you and starts work. If nothing is
found, start a server (Dibber keeps looking), or click **Open Settings** to
add one.

> **Tip:** set `DIBBER_HOME` to another folder to keep a separate config, e.g.
> for trying things out without touching `~/.dibber`.

## 4. Choose your models (Settings)

Click **Settings** in the sidebar.

- **Providers.** Use the **Add:** buttons for Ollama, LM Studio, llama.cpp,
  OpenRouter or OpenAI, or edit the URL of any OpenAI-compatible server.
  Dibber asks each server which models it has when Settings opens and after
  you edit its URL.
- **API keys.** For hosted providers you type the *name* of an environment
  variable (e.g. `OPENROUTER_API_KEY`), never the key itself. Set that variable
  before you start Dibber. Dibber never writes a key to disk.
- **Roles.** Pick a model for each role (refiner, coder, reviewer), and for the
  `local` and `strong` tiers. A ticket that keeps bouncing in review moves up
  to the `strong` tier automatically, so put your best model there.

Click **Save**. Open projects pick up the change right away.

## 5. Add a project

Click **+** next to **Projects** in the sidebar. **Open a folder…** picks a
folder you already have; or type a name, choose where it goes (**Change…**)
and click **Create** for a new one. Any folder works:

- An **empty folder** gets `git init` and a first commit automatically.
- A **folder with your files but no git** gets `git init` and a first commit
  too. Before committing, Dibber adds to `.gitignore` anything that looks like
  a secret (`.env`, keys), dependency and build folders (`node_modules/`,
  `target/`, `.venv/`...) and files over 50 MB, and tells you which. Remove a
  line from `.gitignore` if one of them belongs in git.
- An **existing repo** is used as is. The base branch is whatever branch is
  checked out.

The **×** on the open project removes it from Dibber; its folder and files
stay. If you delete or move a project's folder, Dibber drops it from the list
and never creates it again.

Closing the window keeps Dibber running in the system tray (Windows), so
agents go on working. Click the tray icon to open it, or right-click for
**Pause all agents** and **Quit Dibber**. On macOS, closing hides the app;
the Dock brings it back.

Dibber creates a `.dibber/` folder in the project:

```
.dibber/
  project.toml   # how Dibber works on this project
  tickets/       # one Markdown file per ticket (committed)
  archive/       # finished tickets off the board, and index.md with one line each
  roles/         # optional role prompt overrides
  retros/        # retro notes
```

A finished ticket leaves the board a week after it is done, once its request
is finished and the last retro has seen it. It moves to `archive/` and gets a
line in `archive/index.md`, which agents read for history. After 90 days the
archived file and its run logs and screenshots are removed, but the index
line stays and git still has the full ticket. The Done lane shows the newest
ten; click the line under them to see the rest, and open an archived ticket
to restore it.

What every agent should know about the project lives in `AGENTS.md` in the
repo itself (see below), and skills in `.agents/skills/`. Older projects may
still have `.dibber/context.md` or `.dibber/skills/*.md`. Dibber reads them
until a chore it files moves them to the new places.

Your own code is never edited in your checkout. Each ticket gets its own git
worktree under `~/.dibber/worktrees/`.

If something keeps work from being committed or backed up (no git, no remote,
unpushed changes, `gh` not logged in), a banner shows the steps to fix it.
Dibber looks again every minute, so the banner goes away by itself once it's
fixed.

## 6. Tell Dibber about the project

A new project needs three things: **checks** (the commands that prove the code
works), a way to **run the app** (the Run button), and an **`AGENTS.md`** (who
the users are, the stack, how to build and test). Dibber works them out for you.

When you add a project and a model is set up, Dibber runs a **setup run**
by itself. An empty repo has nothing to set up yet, so the run waits until your
first request's code lands. The run only reads the repo and looks things up on
the web. It never changes anything. It then runs the commands it found in a
clean copy of your base branch, so you see what passes before you decide.

The result is **one card** in your **Inbox**: "Approve this project's setup".
It shows:

- each command with a ✓ or ✗, and the end of its output when it failed;
- the settings exactly as they will be written to `.dibber/project.toml`
  (`checks`, `[preview]`, `[services]`);
- anything you had already set, marked as kept (Dibber never overwrites it);
- a draft `AGENTS.md`, if the repo has none, and notes on what it couldn't settle.

Click **Apply this setup** to write the settings. The `AGENTS.md` is not written
directly: approving files a normal chore, "Add AGENTS.md", that agents do on a
branch and that merges like any ticket. A failed check is still applied if you
approve it, so look at the ✗ first. **Dismiss** keeps everything as it is. The
autonomy dial never approves this card.

There is no button to run it again: Dibber runs it again by itself when the
project's setup files change on the base branch (a new manifest such as
`package.json` or `pyproject.toml`, the CI workflows, `.devcontainer/`, the
task runner or `AGENTS.md`). When a rerun finds nothing to change, you get no
card. A setup run that fails is retried a few minutes later; if it keeps
failing, Dibber files a ticket for the agents to make the project's setup work,
and runs setup again once it merges.

Checks run before agents start, before they hand work over, and before a
merge. A change that breaks a check that used to pass is refused. Without
checks, Dibber can't verify anything, so the autonomy dial makes you approve
every merge.

**Or set it by hand.** Edit `.dibber/project.toml` and write `AGENTS.md`
yourself. The setup run leaves anything you already set alone.

```toml
checks = ["npm run lint", "npm test"]
# Run after the coder's edits and before the checks; never a gate.
format = ["npx biome format --write ."]
```

Other settings you may want:

```toml
# Where finished work goes: "auto" (PRs once GitHub is ready, local merges
# until then), "local", or "github_pr".
merge = "auto"

# Agents working at once (1-4). Also in Settings > This project.
max_parallel = 1

# How to run your app so agents can look at it in a browser.
[preview]
setup = "npm ci"
start = "npm run dev -- --port {port}"   # Dibber picks a free port

# When work waits for you: "always", "risky" or "never".
# Also in Settings > This project.
[autonomy]
spec_review = "risky"
merge_review = "risky"
max_size = "S"          # biggest ticket that can pass a "risky" gate

# Red-green proof: re-run the new tests against the old code.
[tdd]
red_green = true
setup = "npm ci"        # prepares the old-code tree, if needed

# Web search and page reading for agents (no key needed).
[web]
enabled = true

# Commands agents run (and your checks and app) start without Dibber's API
# keys and tokens. Let a variable through if the project needs it.
[env]
pass = ["NPM_TOKEN"]

# How the coder edits: "replace" (exact old text -> new text) or "hashline"
# (line anchors like 12:a3f from read_file; fewer tokens, no whitespace misses).
edit_mode = "replace"

# Long runs: "summary" (the model sums up older turns) or "elide" (old tool
# output is cut).
compaction = "summary"

# Language servers: the coder sees errors and warnings right after each edit.
# The setup run proposes these; a server that won't start only turns them off.
[[lsp]]
command = ["typescript-language-server", "--stdio"]
files = ["*.ts", "*.tsx"]
language = "typescript"
```

Everything has a sensible default. `crates/dibber-core/src/config.rs`
documents every field.

**Notifications.** Dibber only notifies you about things that wait on you, and
it batches them. Two settings in `~/.dibber/config.toml` keep it from pulling
you back all day:

```toml
[notify]
# No notifications in this range (it may wrap midnight).
quiet_hours = "22:00-08:00"
# Routine news waits for these times and arrives as one notification.
office_hours = ["09:30", "16:00"]
```

Urgent news still comes through either way: a decision that holds up other
work while that project's agents have nothing to do. The Inbox shows how many
decisions were asked of you today. Press `S` on an Inbox item to snooze it
until the next office-hours time (or 09:00 tomorrow without office hours); a
new question on the same ticket still shows at once.

**Appearance.** Dibber follows your system's light or dark mode. To pick one,
use Settings > Appearance, or set `[appearance] theme = "light"` (or
`"dark"`, `"system"`) in `~/.dibber/config.toml`.

**Dev containers.** If the repo has a `.devcontainer/devcontainer.json` (the
open standard VS Code, Codespaces and others use) and Docker is running, each
ticket's commands, checks and app run inside a container built from it. Your
machine then only needs Dibber, git and Docker, and checks pass or fail the
same everywhere.
- Only the ticket's worktree is mounted.
- The image is rebuilt only when the definition changes.
- The container goes away with the ticket.
- An app server inside must listen on `$HOST` (`0.0.0.0`) as well as `$PORT`.

Supported: `image` or `build`, `containerEnv`/`remoteEnv`, users,
`workspaceFolder` and the lifecycle commands. Not yet: `features` and Docker
Compose. Docker is optional. Without it, or with a definition Dibber can't run,
commands run on your machine instead. The project then shows **not isolated**
and a banner says why, and it clears once Docker works. A new project's first
ticket adds a devcontainer.json for you.

**The Run button.** The project header always shows **▶ Run app**, next to
**Ask**. It works once `[preview]` has a `start` command, which the setup run
fills in. Until then it is greyed out, and hovering says why. It starts your
app from the base branch in a separate copy, with its services, so your own
files stay as they are, then opens it in your browser. While it runs, the
header shows **Open app** and **■ Stop**, whichever branch is running.
**Ctrl+R**, or "Run the app" in the Ctrl+K palette, does the same. A ticket's
panel has **▶ Run this branch** to try that ticket's work before it merges.
One app runs at a time.

## 7. Your first request

1. Under **New request**, describe what you want the way you would to a
   teammate: who it's for and what they should be able to do. Click **Submit**.
2. The **refiner** reads the code and writes a spec with small tickets. If
   something is unclear it asks you (the ticket shows up in your **Inbox**).
3. You approve the spec with **Approve spec → create tickets**, unless the
   autonomy dial approved it for you because it was small and safe.
4. The **coder** picks up a ticket, works in its own worktree and runs your
   checks. The agent dock in the ticket panel shows live what it is doing.
5. The **reviewer** reads the diff like a pull request. It either approves or
   sends it back with specific findings. The coder must answer each one.
6. You click **Approve merge** (or the dial does). Dibber merges locally or
   opens a GitHub PR and waits for it to be merged. To see the code first,
   click **Review changes**. The **Overview** tab has the request, the
   coder's summary, screenshots and the reviewer's findings. **Files
   changed** shows the diff, unified or side by side, with each finding on
   its line.
   - Hover a line and press **+** to comment, or drag over the line
     numbers to pick a range.
   - Finish with **Approve & merge**, **Request changes** or **Comment**.
     With Request changes, each comment becomes an item (P1, P2…) the
     coder must answer.

To ask about the project at any time, press **Ask** (or Ctrl+K). The answer
comes from the project's tickets, your past decisions, metrics, run logs and
code, and lists what it read. It never changes anything. If the answer means
work should change, it suggests a request you can file with one click.

If an agent gets stuck on a decision, the ticket goes to **Needs human** with
options. Pick one, or click **Ask the coder** (or whichever agent raised it)
to talk it through first.

**Pause** lets running agents finish and starts nothing new. **Stop now** stops
them and puts their tickets back in the queue. **Resume** carries on.

### Say what the product is for (optional, recommended)

Click **Product goals** in the header. It opens `.dibber/product.md` in your
editor (created from a template if it doesn't exist yet). It is plain Markdown
with five sections: `## Vision`, `## Users`, `## Goals`, `## Non-goals` and
`## Constitution` (rules the product must always respect). Write goals as list
items with ids, **most important first**:

```markdown
## Goals
- G1: Players can finish a level in under a minute (the core loop)
- G2: Scores persist between sessions (a reason to come back)
```

The refiner and the dreamer read the file. The refiner links tickets to a goal
when it is obvious; the dreamer must cite a goal for every idea it proposes
(bug and security fixes excepted), so its backlog follows your goals instead of
its own taste. Linked tickets show their goal id (`G2`) and rank a little above
equal ones, earlier goals a little higher; dragging a card still wins. Without
a `product.md` the dreamer stays close to your requests and to bugs. The setup
card can draft the file from your README (goals only if the README states them).

## 8. Going further

- **GitHub PRs.** Add a GitHub remote, push your base branch, and run
  `gh auth login`. With `merge = "auto"` Dibber switches to PRs by itself.
  Screenshots go into the PR description.
- **Ceremonies.** In the **Ceremonies** panel, turn on the *dreamer* (proposes
  new work into the Backlog) or the *retro* (reviews how the process went
  every 10 finished tickets and proposes improvements). Both are off by
  default so they spend no tokens until you want them. **Run now** tries one
  once. You can also write your own.
- **Role prompts.** Put `coder.md`, `reviewer.md` or `refiner.md` in
  `.dibber/roles/` to replace the built-in prompt for that project (or in
  `~/.dibber/roles/` for all projects). The built-ins are in
  `crates/dibber-core/prompts/`.
- **Project instructions.** Put what agents need to know in `AGENTS.md` at the
  repo root (the open standard other coding tools read too). Nested
  `AGENTS.md` files are listed, and agents read the closest one before they
  change files under it. If there is none, `CLAUDE.md` is used.
- **Skills.** Put how-to guides for agents in `.agents/skills/<name>/SKILL.md`
  (the open Agent Skills format). Agents see a list of them and load one when
  they need it. Dibber also reads `.claude/skills/` in the repo and
  `~/.agents/skills/` for all your projects.
- **Inbox.** The Inbox (the home screen) lists everything waiting on you
  across all projects, and a "since you last looked" digest of what shipped.

Questions? See the [FAQ](FAQ.md). Problems? See [Troubleshooting](TROUBLESHOOTING.md). Design and plans: [ROADMAP](ROADMAP.md).
