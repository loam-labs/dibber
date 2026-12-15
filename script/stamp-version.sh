#!/usr/bin/env bash
# Set the workspace version in Cargo.toml and Cargo.lock.
#
#   bash script/stamp-version.sh 0.1.1
#
# Starts the next version after a release (docs/RELEASING.md). Candidates
# don't use it: they keep this version and carry their number as build
# metadata. It only edits the two files; the caller decides whether to commit
# them.
set -euo pipefail

version="${1:?usage: stamp-version.sh <version>}"
[[ "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.]+)?$ ]] || { echo "not a version: $version" >&2; exit 2; }
cd "$(dirname "$0")/.."

# The first `version = "..."` line is the workspace's own.
awk -v v="$version" '!done && /^version = "/ { print "version = \"" v "\""; done = 1; next } { print }' Cargo.toml > Cargo.toml.new
mv Cargo.toml.new Cargo.toml
# Rewrites only the workspace crates' entries; no dependency moves.
cargo update --workspace --quiet
echo "version is now $(grep -m1 '^version' Cargo.toml | cut -d '"' -f2)"
