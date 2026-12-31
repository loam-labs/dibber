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
   (`v<version>-rc.<n>`), builds Windows, macOS and Linux, smoke tests every
   build but the one for Apple silicon, signs the checksums and publishes a
   pre-release.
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
4. Check macOS, which CI doesn't: open **Actions > macOS > Run workflow** on
   `main` and wait for it to pass. A job cancelled with no steps got no
   machine from GitHub, so run it again. The Apple silicon build is made on an
   Intel Mac and never started there, so also open that candidate on a Mac with
   Apple silicon.
5. Open **Actions > Release > Run workflow**, and put the candidate's tag, for
   example `v0.1.0-rc.3`, in **promote**.
6. Open a pull request that starts the next version:
   `bash script/stamp-version.sh 0.1.1`, or a bigger step if you plan one.
   Until it merges, merges to `main` build no candidates.

Promoting builds nothing. The release is the candidate's files, unchanged,
so what people download is exactly what you tested. The workflow checks each
file's checksum and build attestation, renames `dibber-0.1.0-rc.3-*` to
`dibber-0.1.0-*`, signs a new checksum list and publishes `v0.1.0` as the
latest release. It deletes the candidates for that version.

This works because a candidate is a numbered build of the version, not a
different version, the way Mozilla numbers its release candidates. The binary,
its folders, the dmg volume and Info.plist all say `0.1.0`. The candidate
number and commit are compiled in separately, and Settings shows them under
the version as "Build 3, commit abc1234." The updater uses them to order
candidates, and never offers a release built from its own commit.

Candidates built before this change have their rc number compiled in, and the
workflow refuses to promote them. Merge anything to `main` to get a new one.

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

- The `release` environment holds the secret `MINISIGN_SECRET_KEY`, the release
  signing key. Only `main` can use the environment, so a workflow on any other
  branch can't read the key. Without the secret, releases fail on purpose.
- The key's public half is compiled into the updater as `PUBLIC_KEY` in
  `crates/dibber-core/src/update.rs`, and is printed in
  [SECURITY.md](../SECURITY.md). `cargo run -p dibber-sign -- keygen <dir>`
  makes a new pair.
- Keep the only copy of the secret key in a password manager, not on disk.

## Replacing the signing key

Installed copies trust only the key compiled into them, so a new key has to
reach users through a release signed with the old one.

1. Make a new pair with `dibber-sign keygen`.
2. Put the new public key in `PUBLIC_KEY` and in SECURITY.md, and release that
   version signed with the old key.
3. Once that release is out, replace `MINISIGN_SECRET_KEY` in the `release`
   environment with the new secret key.

If the old key leaked, users have to download the release by hand instead,
because anyone holding the old key can also sign updates.
