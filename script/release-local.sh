#!/usr/bin/env bash
# Build, package, sign and (with --publish) release Dibber from a Windows
# machine, without GitHub Actions: Windows natively, Linux in Docker
# (ubuntu:22.04, script/linux-build.Dockerfile). No macOS (that needs a Mac).
#
#   bash script/release-local.sh             build into dist/ and stop (dry run)
#   bash script/release-local.sh --publish   then tag v<version>, push the tag,
#                                            and create the GitHub Release
#
# The version is the workspace version in Cargo.toml, and CHANGELOG.md must
# have a section for it (its text becomes the release notes). A version with a
# hyphen (0.1.0-rc.1) is published as a pre-release.
#
# Signing key: $MINISIGN_SECRET_KEY (the key text), or the file in
# $MINISIGN_KEY_FILE (default ~/.dibber-signing/minisign.key).
set -euo pipefail

publish=false
for arg in "$@"; do
  case "$arg" in
    --publish) publish=true ;;
    *) echo "unknown argument: $arg" >&2; exit 2 ;;
  esac
done

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"
version=$(grep -m1 '^version' Cargo.toml | cut -d '"' -f2)
tag="v$version"
die() { echo "release: $*" >&2; exit 1; }
step() { echo; echo "== $*"; }

# -- preflight ---------------------------------------------------------------
[ "$(uname -o 2>/dev/null)" = "Msys" ] || die "run this from Git Bash on Windows"
command -v docker > /dev/null || die "Docker is needed for the Linux build"
mkdir -p target
awk -v v="$version" 'index($0, "## [" v "]") == 1 {f=1; next} /^## \[/ {f=0} f' CHANGELOG.md > target/release-notes.md
[ -s target/release-notes.md ] || die "CHANGELOG.md has no section for $version"
if [ -z "${MINISIGN_SECRET_KEY:-}" ]; then
  key_file="${MINISIGN_KEY_FILE:-$HOME/.dibber-signing/minisign.key}"
  [ -f "$key_file" ] || die "no signing key: set MINISIGN_SECRET_KEY or MINISIGN_KEY_FILE"
  MINISIGN_SECRET_KEY="$(cat "$key_file")"
fi
export MINISIGN_SECRET_KEY
if $publish; then
  [ -z "$(git status --porcelain)" ] || die "the working tree has changes; commit them first"
  git fetch -q origin
  [ "$(git rev-parse HEAD)" = "$(git rev-parse origin/main)" ] || die "HEAD isn't origin/main; release from an up-to-date main"
  ! git rev-parse -q --verify "refs/tags/$tag" > /dev/null || die "tag $tag already exists"
  ! gh release view "$tag" > /dev/null 2>&1 || die "release $tag already exists on GitHub"
fi

# -- the same gates as CI ----------------------------------------------------
step "Checks"
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test -q -p dibber-core --locked

rm -rf dist

# -- Windows -----------------------------------------------------------------
step "Windows build"
win=x86_64-pc-windows-msvc
cargo build --release --locked -p dibber-app --target "$win"
"./target/$win/release/dibber.exe" --version
"./target/$win/release/dibber.exe" --smoke
bash script/package.sh "$win" "$version"

# -- Linux (Docker) ----------------------------------------------------------
step "Linux build (Docker, ubuntu:22.04)"
lin=x86_64-unknown-linux-gnu
docker build -q -t dibber-linux-build -f script/linux-build.Dockerfile script > /dev/null
# Named volumes keep the registry and the build between runs (and off NTFS).
MSYS_NO_PATHCONV=1 docker run --rm \
  -v "$(pwd -W):/src" -w /src \
  -v dibber-cargo-registry:/usr/local/cargo/registry \
  -v dibber-linux-target:/target -e CARGO_TARGET_DIR=/target \
  dibber-linux-build bash -c "
    set -e
    cargo build --release --locked -p dibber-app --target $lin
    /target/$lin/release/dibber --version
    /target/$lin/release/dibber --smoke
    bash script/package.sh $lin $version
  "

# -- checksums and signature -------------------------------------------------
step "Checksums and signature"
(cd dist && sha256sum -- * > SHA256SUMS.txt)
cargo run -q --release --locked -p dibber-sign -- sign dist/SHA256SUMS.txt
# The app must accept it: the key the app trusts, and every file's checksum.
cargo test -q --locked -p dibber-core update::tests::dist_is_signed -- --ignored
ls -la dist

if ! $publish; then
  echo
  echo "Dry run done: dist/ has $tag. Run with --publish to tag and release it."
  exit 0
fi

# -- publish -----------------------------------------------------------------
step "Publish $tag"
pre=()
case "$version" in *-*) pre=(--prerelease) ;; esac
git tag -a "$tag" -m "Dibber $version"
git push origin "$tag"
gh release create "$tag" dist/* --title "Dibber $version" --notes-file target/release-notes.md "${pre[@]}"
echo "Released: $(gh release view "$tag" --json url --jq .url)"
