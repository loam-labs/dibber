# Contributing to Dibber

Thanks for helping. Issues and pull requests are welcome. By taking part you
agree to the [Code of Conduct](CODE_OF_CONDUCT.md).

Read [docs/ROADMAP.md](docs/ROADMAP.md) first. It lists the design principles
and where the project is headed. For anything bigger than a small fix, open an
issue before you write code.

## Build

You need [Rust](https://rustup.rs) and git. The repo pins its compiler in
`rust-toolchain.toml`, and rustup installs it on the first build.

```sh
cargo build -p dibber-app
```

On Debian/Ubuntu, install the system libraries first:

```sh
bash script/linux-deps.sh
```

Run the app with `cargo run --release -p dibber-app`.

## Test and lint

Before you open a PR, run all of these:

```sh
cargo test -p dibber-core
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all --check
cargo deny check
```

`cargo fmt` uses the repo's `rustfmt.toml`. `cargo deny` needs
[cargo-deny](https://github.com/EmbarkStudios/cargo-deny) installed; its rules
are in `deny.toml`.

### Ignored tests

Some tests need things CI does not have. They are marked `#[ignore]` and are
skipped by default.

```sh
# Live web search and page fetch (needs network)
cargo test -p dibber-core -- --ignored web_live

# Headless browser (needs Python and Chrome or Edge)
cargo test -p dibber-core -- --ignored

# Real Docker services
DIBBER_DOCKER_TESTS=1 cargo test -p dibber-core services -- --ignored
```

## Trying changes without touching your own setup

Dibber keeps its global state (`config.toml`, role prompts, worktrees) in
`~/.dibber`. Set `DIBBER_HOME` to use another folder instead:

```sh
DIBBER_HOME=/tmp/dibber-dev cargo run -p dibber-app
```

On Windows PowerShell: `$env:DIBBER_HOME = "C:\temp\dibber-dev"`.

With `DIBBER_HOME` set, user-level skills are also read from
`$DIBBER_HOME/.agents/skills` instead of `~/.agents/skills`. Your real settings
and skills are never read or changed.

Per-project state lives in `<repo>/.dibber/` of the project you add, not in
`DIBBER_HOME`. Use a throwaway project for testing.

**Never point Dibber at its own repo.** Agents would edit and merge into the
code that runs them. Use a scratch project instead.

## Code layout

| Path | What is there |
| --- | --- |
| `crates/dibber-core` | All logic: workflow rails, agent loop, tools, orchestrator, git. No GUI. Tested headless. |
| `crates/dibber-app` | The desktop UI (gpui-kit). Builds the `dibber` binary. |
| `crates/dibber-egress` | The small proxy that limits what a ticket's container can reach. |
| `crates/dibber-sign` | Signs release checksums for the in-app updater. |
| `crates/dibber-core/prompts` | Built-in role prompts and skills. Projects can override them. |

The module reading order is in the header comment of
`crates/dibber-core/src/lib.rs`. Start there.

## Design rules

- Keep the agent loop barebones and readable. No async runtime in
  `dibber-core`.
- Only the orchestrator thread writes tickets and git. Everything else talks to
  it by message passing.
- Prefer an open standard over a Dibber-only format. Agent instructions live in
  `AGENTS.md`. Skills live in `.agents/skills/<name>/SKILL.md`.
- Dibber's own state lives in `<repo>/.dibber/`. Never hardcode a language or
  build tool.
- API keys are read only from env vars named in config. Never write a secret
  to a file.

## Commits and pull requests

Dibber squash-merges every pull request, so the pull request title becomes
the commit on `main`. Write the title as that commit message:

- Start with an imperative verb, like "Add" or "Remove".
- A plain sentence with no type prefix such as `feat:` or `fix:`.
- No period at the end, and short enough to read at a glance.

The commit body explains why the change was made, wrapped at 72 characters.
The changelog is written by hand for people and never generated from commit
messages.

- Keep a PR to one change. Add or update tests.
- Fill in the PR template: why the change is needed, what changed, and how you
  tested it. Delete a section that has nothing to say. CI checks formatting,
  lints and tests, so the checklist only covers what it can't.
- CI must be green before a PR is merged. On a PR, CI runs the checks listed
  above on Linux and Windows. macOS runs every night. Run the checks locally
  before you push, so CI isn't where you find out.
- Add a line to the "Unreleased" section of [CHANGELOG.md](CHANGELOG.md) for
  changes users will notice.

## Releases

Every green merge to `main` builds a release candidate that people on the
pre-release channel get automatically. Cutting a full release means promoting
one by hand. [docs/RELEASING.md](docs/RELEASING.md) has the steps.
