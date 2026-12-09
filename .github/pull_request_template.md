## What

<!-- What does this change do? -->

## Why

<!-- The problem it solves. Link an issue if there is one. -->

## How I tested it

<!-- Commands you ran, and anything you tried by hand. -->

## Checklist

- [ ] `cargo test -p dibber-core` passes
- [ ] `cargo clippy --workspace --all-targets -- -D warnings` is clean
- [ ] `cargo fmt --all --check` is clean
- [ ] `cargo deny check` passes (if dependencies changed)
- [ ] Tests added or updated
- [ ] Docs updated, and a line added to `CHANGELOG.md` under "Unreleased" if users will notice
- [ ] No async runtime in `dibber-core`; only the orchestrator writes tickets and git
- [ ] No secrets, personal paths or machine names in the diff
