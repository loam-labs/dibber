#!/usr/bin/env bash
# Get a version ready to release: a pull request that turns the CHANGELOG's
# "Unreleased" notes into a section for the version, and sets the version if
# you give a different one.
#
#   bash script/release.sh            release the version already in Cargo.toml
#   bash script/release.sh 0.2.0      or a bigger step than the planned one
#
# Merge the pull request, wait for the release candidate it produces, try it,
# then promote it (docs/RELEASING.md). Needs git and gh.
set -euo pipefail

cd "$(dirname "$0")/.."
die() { echo "release: $*" >&2; exit 1; }

current=$(grep -m1 '^version' Cargo.toml | cut -d '"' -f2)
version="${1:-$current}"
branch="release-$version"

[ -z "$(git status --porcelain)" ] || die "the working tree has changes; commit or stash them first"
git fetch -q origin
[ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "HEAD isn't origin/main; start from an up-to-date main"
! git rev-parse -q --verify "refs/tags/v$version" > /dev/null || die "v$version is already released"
! grep -q "^## \[$version\]" CHANGELOG.md || die "CHANGELOG.md already has a section for $version"
awk '/^## \[Unreleased\]/ {f=1; next} /^## \[/ {f=0} f' CHANGELOG.md | grep -q '[^[:space:]]' \
  || die "the Unreleased section of CHANGELOG.md is empty; there is nothing to release"

git switch -q -c "$branch"
if [ "$version" != "$current" ]; then
  bash script/stamp-version.sh "$version"
fi
today=$(date +%Y-%m-%d)
awk -v v="$version" -v d="$today" '/^## \[Unreleased\]/ { print; print ""; print "## [" v "] - " d; next } { print }' CHANGELOG.md > CHANGELOG.md.new
mv CHANGELOG.md.new CHANGELOG.md

git add -A
git commit -q -m "Release $version"
git push -q -u origin "$branch"
gh pr create --base main --head "$branch" --title "Release $version" \
  --body "Turns the Unreleased notes into the $version section. After the merge, CI passes and a release candidate is built. Try it, then promote it from Actions > Release (docs/RELEASING.md)."
