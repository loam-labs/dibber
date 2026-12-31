# Getting started

This guide gets you from nothing to your first merged request in about 15
minutes, most of it spent downloading a model. If something goes wrong, see
[Troubleshooting](TROUBLESHOOTING.md).

## 1. What you need

Required:

- **git**
- **Rust**, stable with edition 2024 support, if you build Dibber yourself:
  <https://rustup.rs>
- **A model server** that speaks the OpenAI chat API. Dibber finds
  [Ollama](https://ollama.com), LM Studio and llama.cpp on this machine. You can
  add vLLM, OpenRouter, OpenAI and others in Settings.

Optional:

| Tool | What it adds |
| --- | --- |
| Chrome, Edge or Chromium | Agents open your app in a headless browser, click through it, and take before/after screenshots. |
| [GitHub CLI](https://cli.github.com) (`gh`), logged in | Merges become GitHub pull requests. |
| Git for Windows (Git Bash) | On Windows, agents run commands in bash instead of `cmd`. Models write bash far more reliably. |
| [Docker](https://www.docker.com) | Each ticket's commands run in a dev container, and services such as databases can run too. Without Docker, commands run on your machine. |

## 2. Get a model

Install a model server and download a model that can call tools. With Ollama,
look for the **tools** tag in its [model library](https://ollama.com/search?c=tools),
then:

```sh
ollama pull <model>
```

Dibber doesn't pick a model for you, because the good ones change quickly.
Bigger, newer coding models do noticeably better. A small local model is fine
for a first try.

## 3. Install or build Dibber

**Download a release.** Open the
[Releases page](https://github.com/loam-labs/dibber/releases) and pick the
file for your system:

| System | File |
| --- | --- |
| Windows | `dibber-<version>-x86_64-pc-windows-msvc.zip`: unzip it and run `dibber.exe`. |
| macOS, Apple silicon | `dibber-<version>-aarch64-apple-darwin.dmg`: drag Dibber to Applications. |
| macOS, Intel | `dibber-<version>-x86_64-apple-darwin.dmg` |
| Linux | `dibber-<version>-x86_64-unknown-linux-gnu.AppImage` or the `.tar.gz`. Run `chmod +x` on the AppImage first. |

Each release also has a `SHA256SUMS.txt` to check the download against. Entries
labelled **Pre-release** are candidates for the next version, built after every
merge. Pick the latest one without the label unless you want to test.

**Builds are not signed.** Dibber has no Apple or Microsoft code-signing
certificate yet, so your system warns you the first time you start it. If you'd
rather not click past that, build from source instead. To get past it:

- **macOS (Gatekeeper)** says the app "can't be opened" or is from an
  unidentified developer. Control-click Dibber in Applications, choose
  **Open**, then **Open** again. Or try to open it once,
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

On first launch, Dibber shows a setup guide with three steps, which you can do
in any order:

1. **This computer** shows which of the tools from section 1 it found. Only git
   is needed. If git doesn't know your name and email yet, type them there.
2. **A model** lists what Ollama on port 11434, LM Studio on port 1234 and
   llama.cpp on port 8080 have. Pick one and Dibber tries it right away, so you
   know that it can call tools. For any other server, click **Use another
   server**.
3. **Your first project** opens a folder or creates one. See
   [Add a project](#5-add-a-project).

The project then asks what to build first and offers a few examples. To see the
guide again, press Ctrl+K and choose **Open the setup guide**.

A project without a model shows a **Choose a model** card with the same list.
Models that can call tools come first, marked `tools ✓`. Models marked
`no tools` can't be picked, because agents need tool calls. Click one, and
Dibber uses it for every role, writes `~/.dibber/config.toml` and starts work.
If no server is found, start one or click **Open Settings** to add one.

> **Tip:** set `DIBBER_HOME` to another folder to try things out without
> touching `~/.dibber`.

## 4. Choose your models (Settings)

Click **Settings** in the sidebar.

- **Providers.** Use the **Add:** buttons for Ollama, LM Studio, llama.cpp,
  OpenRouter or OpenAI, or edit the URL of any OpenAI-compatible server.
  Dibber asks each server which models it has when Settings opens and after
  you edit its URL.
- **API keys.** For hosted providers, type the *name* of an environment
  variable such as `OPENROUTER_API_KEY`, not the key itself. Set that variable
  before you start Dibber.
- **Roles.** Pick a model for the refiner, coder, reviewer and dreamer, and for
  the `local` and `strong` tiers. A ticket that keeps bouncing in review moves up
  to the `strong` tier automatically, so put your best model there.
- **Images.** Optional. Pick an image model if your projects need pictures. Any
  server with the OpenAI images API works, and Dibber was tested with Unsloth
  Studio and FLUX.2 klein. **Test** makes one image. Leave **Batch asset
  generation** on when the chat model and the image model share a graphics
  card. Qwen-Image-2.1 and GPT Image models draw real transparency, which
  gives cleaner sprites and icons. Check the license of a model before you sell
  what it draws: Qwen-Image-2.1 is for non-commercial use only, and FLUX.2
  klein 4B is Apache 2.0.

Click **Save**. Open projects pick up the change right away.

## 5. Add a project

Click **+** next to **Projects** in the sidebar. **Open a folder…** picks a
folder you already have. For a new one, type a name, pick where it goes with
**Change…** and click **Create**. Any folder works:

- An **empty folder** gets `git init` and a first commit automatically.
- A **folder with your files but no git** gets `git init` and a first commit
  too. Before committing, Dibber adds to `.gitignore` anything that looks like
  a secret (`.env`, keys), dependency and build folders (`node_modules/`,
  `target/`, `.venv/`...) and files over 50 MB, and tells you which. Remove a
  line from `.gitignore` if one of them belongs in git.
- An **existing repo** is used as is. The base branch is whatever branch is
  checked out.

The **×** on the open project removes it from Dibber. Its folder and files
stay. If you delete or move a project's folder, Dibber drops it from the list
and never creates it again.

On Windows, closing the window keeps Dibber running in the system tray, so
agents keep working. Click the tray icon to open it, or right-click for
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
ten. Click the line under them to see the rest, and open an archived ticket
to restore it.

What every agent should know about the project lives in `AGENTS.md` in the
repo, and skills live in `.agents/skills/`. Older projects may
still have `.dibber/context.md` or `.dibber/skills/*.md`. Dibber reads them
until a chore it files moves them to the new places.

Your own code is never edited in your checkout. Each ticket gets its own git
worktree under `~/.dibber/worktrees/`.

If something keeps work from being committed or backed up, such as no git, no
remote, unpushed changes or `gh` not signed in, a banner shows how to fix it.
It goes away by itself once it's fixed.

## 6. Tell Dibber about the project

A new project needs three things: **checks**, the commands that prove the code
works; a way to **run the app** for the Run button; and an **`AGENTS.md`** that
covers the users, the stack and how to build and test. Dibber works them out
for you.

Once a model is set up, Dibber starts a **setup run** for each new project. An
empty repo has nothing to set up, so the run waits until your first request's
code lands. The run reads the repo and searches the web, then runs the commands
it found in a clean copy of your base branch, so you see what passes before you
decide.

The result is **one card** in your **Inbox**: "Approve this project's setup".
It shows:

- each command with a ✓ or ✗, and the end of its output when it failed
- the `checks`, `[preview]` and `[services]` settings exactly as they'll be
  written to `.dibber/project.toml`
- anything you already set, marked as kept
- a draft `AGENTS.md` if the repo has none, and notes on what it couldn't settle

Click **Apply this setup** to write the settings. Approving also files a chore,
"Add AGENTS.md", that agents do on a branch and merge like any ticket. A failed check is still applied if you
approve it, so look at the ✗ first. **Dismiss** keeps everything as it is. The
autonomy dial never approves this card.

Dibber runs setup again by itself when the project's setup files change on
the base branch. That means a manifest such as `package.json` or
`pyproject.toml`, the CI workflows, `.devcontainer/`, the task runner or
`AGENTS.md`. When a rerun finds nothing to change, you get no card. A failed
setup run is retried a few minutes later. If it keeps failing, Dibber files a
ticket for the agents to fix the setup, and runs setup again once it merges.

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
setup = "npm ci"        # prepares the old code; the [preview] setup if left out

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
it batches them. Two settings in `~/.dibber/config.toml` control when:

```toml
[notify]
# No notifications in this range (it may wrap midnight).
quiet_hours = "22:00-08:00"
# Routine news waits for these times and arrives as one notification.
office_hours = ["09:30", "16:00"]
```

Urgent news still comes through: a decision that holds up other work while
that project's agents have nothing to do. Press `S` on an Inbox item to snooze
it until your next office hours, or 09:00 tomorrow if you haven't set any. A new
question on the same ticket still shows at once.

**Appearance.** Dibber follows your system's light or dark mode. To pick one,
use Settings > Appearance, or set `[appearance] theme` to `"light"`, `"dark"`
or `"system"` in `~/.dibber/config.toml`.

**Dev containers.** If the repo has a `.devcontainer/devcontainer.json` and
Docker is running, each ticket's commands, checks and app run inside a
container built from it. Checks then pass or fail the same on every machine.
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

**The Run button.** The project header shows **▶ Run app** next to **Ask**. It
works once `[preview]` has a `start` command, which the setup run fills in.
It starts your app and its services from the base branch in a separate copy,
then opens it in your browser. While it runs, the header shows **Open app**
and **■ Stop**. **Ctrl+R**, or "Run the app" in the Ctrl+K palette, does the
same. A ticket's
panel has **▶ Run this branch** to try that ticket's work before it merges.
One app runs at a time.

## 7. Your first request

1. Under **New request**, describe what you want the way you would to a
   teammate: who it's for and what they should be able to do. Click **Submit**.
2. The **refiner** reads the code and writes a spec with small tickets. If
   something is unclear, it asks you in your **Inbox**.
3. You click **Approve spec**, unless the autonomy dial approved it for you
   because it was small and safe.
4. The **coder** picks up a ticket, works in its own worktree and runs your
   checks. The agent dock in the ticket panel shows what it's doing.
5. The **reviewer** reads the diff like a pull request. It either approves or
   sends it back with specific findings. The coder must answer each one.
6. You click **Approve merge**, or the dial does it for you. Dibber merges
   locally, or opens a GitHub PR and waits for it to merge. To see the code first,
   click **Review changes**. The **Overview** tab has the request, the
   coder's summary, screenshots and the reviewer's findings. **Files
   changed** shows the diff, unified or side by side, with each finding on
   its line.
   - Hover a line and press **+** to comment, or drag over the line
     numbers to pick a range.
   - Finish with **Approve & merge**, **Request changes** or **Comment**.
     With Request changes, each comment becomes a numbered item the coder
     must answer.

To ask about the project, press **Ask** or Ctrl+J. The answer draws on the
project's tickets, your past decisions, metrics, run logs and code, and lists
what it read. If work should change, it suggests a request you can file with
one click.

If an agent gets stuck on a decision, the ticket goes to **Needs human** with
options. Pick one, or click **Ask the coder** to talk it through first. The
button names whichever agent raised it.

**Pause** lets running agents finish and starts nothing new. **Stop now** stops
them and puts their tickets back in the queue. **Resume** carries on.

### Say what the product is for

Click **Product goals** in Settings > This project. It opens
`.dibber/product.md` in your editor, starting from a template. It has five
sections: `## Vision`, `## Users`, `## Goals`, `## Non-goals` and
`## Constitution`, the rules the product must always respect. Write goals as
list items with ids, **most important first**:

```markdown
## Goals
- G1: Players can finish a level in under a minute
- G2: Scores persist between sessions
```

The refiner and the dreamer read the file. The refiner links tickets to a goal
when it's obvious. The dreamer must cite a goal for every idea except bug and
security fixes, so its backlog follows your goals instead of its own taste.
Linked tickets show their goal id, such as `G2`, and rank a little above equal
ones. Dragging a card still wins. Without a `product.md`, the dreamer sticks to
your requests and bugs. The setup card can draft the file from your README.

## 8. Going further

- **GitHub PRs.** Add a GitHub remote, push your base branch, and run
  `gh auth login`. With `merge = "auto"` Dibber switches to PRs by itself.
  Screenshots go into the PR description.
- **Images.** With an image model picked, each spec lists the images it needs,
  and approving the spec approves them. In a project without images yet, Dibber
  first draws the main one and a few of the largest set in a few looks and asks
  you to pick. If you have a direction in mind, say so in the request, or drop
  pictures on the request box, which adds their paths to it: all looks then
  follow it, and you pick the closest or say what to change. A path in a later
  answer or note works too. A set is a group of images people see together, such as a row of
  icons, and the spec says what its images share. Your pick is saved in
  `.agents/skills/art-style/SKILL.md`. Edit its Style section or a line under
  Sets to change the images that come next. Dibber unloads the chat model, makes
  every image that is ready, loads the chat model again and looks at the
  results. Code that only needs an image's size starts with a placeholder.
  Rejected versions stay in `.dibber/assets/`, which git ignores. Replace
  `asset_planner.md`, `asset_styles.md`, `asset_reviewer.md`, `asset_set.md` or
  `asset_in_place.md` in `.dibber/roles/` to change how images are planned, how
  looks are written, and how images are judged alone, side by side and on the
  page.
- **Ceremonies.** In the **Ceremonies** panel, turn on the *dreamer*, which
  proposes new work for the Backlog, or the *retro*, which looks back every 10
  finished tickets and proposes process changes. Both are off by default, so
  they spend no tokens until you want them. **Run now** runs one once. You can
  also write your own.
- **Role prompts.** Put `coder.md`, `reviewer.md`, `review_look.md` or `refiner.md` in
  `.dibber/roles/` to replace the built-in prompt for that project, or in
  `~/.dibber/roles/` for all projects. The built-ins are in
  `crates/dibber-core/prompts/`.
- **Project instructions.** Put what agents need to know in `AGENTS.md` at the
  repo root. Other coding tools read it too. Nested
  `AGENTS.md` files are listed, and agents read the closest one before they
  change files under it. If there is none, `CLAUDE.md` is used.
- **Skills.** Put how-to guides for agents in `.agents/skills/<name>/SKILL.md`,
  the open Agent Skills format. Agents see a list of them and load one when
  they need it. Dibber also reads `.claude/skills/` in the repo and
  `~/.agents/skills/` for all your projects.
- **Inbox.** The Inbox is the home screen. It lists everything waiting on you
  across all projects, and what shipped since you last looked.

Questions? See the [FAQ](FAQ.md). Problems? See [Troubleshooting](TROUBLESHOOTING.md). Design and plans: [ROADMAP](ROADMAP.md).
