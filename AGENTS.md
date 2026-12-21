# Dibber

Agile-on-rails kanban driven by an LLM agent loop we own. Rust workspace:
`crates/dibber-core` (all logic, no GUI) and `crates/dibber-app` (gpui-kit UI).
Reading order for the core is in `crates/dibber-core/src/lib.rs`.

Read `docs/ROADMAP.md` first for the vision, principles and direction.

## Rules
- Keep the agent loop barebones and human-readable; no async runtime in core.
- Only the orchestrator thread writes tickets and git (single writer, message
  passing).
- Prefer an open standard over a Dibber-only format. Agent instructions live in
  the repo's `AGENTS.md` and skills in `.agents/skills/<name>/SKILL.md` (Agent
  Skills); Dibber changes those only through a ticket branch, like any code.
- Dibber's own state lives in `<repo>/.dibber/`; never hardcode a language or
  build tool.
- API keys only via env vars named in config; never write secrets to files.
- Don't point Dibber at its own repo, and don't commit unless asked.
- User-facing copy is plain sentences, with no parenthetical asides.
- Pull requests follow `.github/pull_request_template.md`: Why, What, Testing.
- Pull requests squash-merge, so the PR title is the commit on main: imperative
  mood, plain sentence, no type prefix. Write the changelog by hand, never
  from commit messages.

## Plan Mode

- Make the plan extremely concise. Sacrifice grammar for the sake of concision.
- At the end of each plan, give me a list of unresolved questions to answer, if any.

## Before finishing
- `cargo test -p dibber-core`
- `cargo clippy --workspace --all-targets`
- `cargo fmt --check`
