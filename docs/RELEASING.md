# Releasing

Dibber ships in two channels, and both are built by GitHub Actions.

| Channel | Tag | Who gets it | How it is made |
| --- | --- | --- | --- |
| Release candidate | `v0.1.0-rc.3` | People who turned on **Include pre-releases** in Settings > Updates | Automatically, after every green CI run on `main` |
| Release | `v0.1.0` | Everyone | By hand: you promote a candidate |

Versions follow [semver](https://semver.org). Before 1.0, anything can change
between minor versions. The workspace version in `Cargo.toml` is always the
version being worked on, and the notes for it collect under `Unreleased` in
[CHANGELOG.md](../CHANGELOG.md).

## How a candidate happens

1. A pull request merges into `main`, and CI passes.
2. The Release workflow starts by itself. It numbers the candidate
   (`v<version>-rc.<n>`), builds Windows, macOS and Linux, smoke tests each
   build, signs the checksums and publishes a pre-release.
3. Dibber's updater shows it to anyone on the candidate channel, with the notes
   from the changelog.

Docs-only merges build nothing, and if `main` has moved on by the time CI
finishes, only the newest commit gets a candidate.

## How to cut a release

1. Run `bash script/release.sh`, or `bash script/release.sh 0.2.0` to jump to a
   different version. It opens a pull request that turns `Unreleased` into a
   dated section for the version.
2. Merge it. A candidate is built from that merge.
3. Install the candidate from the Releases page, or from Settings > Updates
   with pre-releases on, and try it.
4. Open **Actions > Release > Run workflow**, and put the candidate's tag, for
   example `v0.1.0-rc.3`, in **promote**.

Promoting builds the same commit again with the final version number, because
the number is part of the binary. It publishes `v0.1.0` as the latest release,
deletes the candidates for that version, and tries to commit `Start 0.1.1` to
`main` so the next merge builds a candidate for the next version. Branch
protection requires pull requests, so that push is refused and the job
warns instead. Bump `Cargo.toml` to the next version in a pull request; do it
with `script/stamp-version.sh 0.1.1`. Aim for a bigger step the same way.

If the candidate is bad, fix it with a normal pull request. The merge builds
`rc.4`; promote that one.

## Dry runs

**Run workflow** with **promote** empty builds and smoke tests any branch
without publishing. Use it to check a change to the release workflow itself.

## Fixing a published release

Never replace a published build. Releases are signed and users may already have
them. Ship a new version instead: a patch release goes through the same steps. To
pull a bad one, mark it as a pre-release or delete it on GitHub; the updater
only offers what is listed.

## One-time setup

- The repository secret `MINISIGN_SECRET_KEY` holds the release signing key.
  Its public half is compiled into the updater in
  `crates/dibber-core/src/update.rs`. Without the secret, releases fail on
  purpose. `cargo run -p dibber-sign -- keygen <dir>` makes a new pair.
- In Settings > Actions > General, workflow permissions must allow read and
  write, so the workflow can publish and start the next version. If you protect
  `main`, let `github-actions` bypass it, or bump the version by hand after a
  release.

## From your own machine

`script/release-local.sh` builds Windows and Linux locally, signs, and can
publish. It is the fallback when Actions is unavailable. It has no macOS build.
