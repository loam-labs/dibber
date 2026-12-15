#!/usr/bin/env bash
# Package a release build of Dibber for one target into dist/.
#
#   bash script/package.sh <rust-target> <version>
#
# Expects `cargo build --release -p dibber-app --target <rust-target>` to have
# run. Windows: a zip. macOS: an .app bundle in a dmg (ad-hoc signed only; real
# signing comes after 1.0). Linux: a tar.gz and an AppImage.
#
# <version> names the files, so a candidate's are dibber-0.1.0-rc.3-*.
# Nothing inside them carries the candidate suffix: folders, the dmg volume
# and Info.plist say 0.1.0. Promoting a candidate only renames its files, so
# the final release shows the version people downloaded.
#
# Each target also gets the file the in-app updater swaps in (names must match
# `Platform::asset_name` in crates/dibber-core/src/update.rs): the bare .exe,
# the bare Linux binary, the AppImage, or Dibber.app as .app.tar.gz.
set -euo pipefail

target="$1"
version="$2"
root="$(cd "$(dirname "$0")/.." && pwd)"
assets="$root/crates/dibber-app/assets"
bin_dir="${CARGO_TARGET_DIR:-$root/target}/$target/release"
dist="$root/dist"
name="dibber-$version-$target"
# What people see once a file is open: the version without the candidate.
shown="${version%%-*}"
inner="dibber-$shown-$target"
stage="$(mktemp -d)"
mkdir -p "$dist"

case "$target" in
  *windows*)
    mkdir -p "$stage/$inner"
    cp "$bin_dir/dibber.exe" "$root/README.md" "$root/LICENSE" "$stage/$inner/"
    if command -v 7z > /dev/null; then
      (cd "$stage" && 7z a -tzip "$dist/$name.zip" "$inner" > /dev/null)
    else
      # Windows' own bsdtar writes zips (Git Bash's tar is GNU tar, which can't).
      (cd "$stage" && /c/Windows/System32/tar.exe -a -cf "$(cygpath -w "$dist/$name.zip")" "$inner")
    fi
    cp "$bin_dir/dibber.exe" "$dist/$name.exe"
    ;;

  *apple-darwin*)
    app="$stage/Dibber.app"
    mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
    cp "$bin_dir/dibber" "$app/Contents/MacOS/dibber"
    cp "$assets/icon/dibber.icns" "$app/Contents/Resources/dibber.icns"
    sed "s/@VERSION@/$shown/g" "$assets/macos/Info.plist" > "$app/Contents/Info.plist"
    # Ad-hoc signature: Apple Silicon refuses to run unsigned binaries at all.
    codesign --force --deep --sign - "$app"
    tar -C "$stage" -czf "$dist/$name.app.tar.gz" Dibber.app
    ln -s /Applications "$stage/Applications"
    hdiutil create -volname "Dibber $shown" -srcfolder "$stage" -ov -format UDZO "$dist/$name.dmg" > /dev/null
    ;;

  *linux*)
    desktop="$assets/linux/dev.loamlabs.dibber.desktop"
    # tar.gz: the binary, desktop file and icons, for a manual install.
    mkdir -p "$stage/$inner/icons"
    cp "$bin_dir/dibber" "$root/README.md" "$root/LICENSE" "$desktop" "$stage/$inner/"
    cp "$assets/icon/png/"*.png "$stage/$inner/icons/"
    tar -C "$stage" -czf "$dist/$name.tar.gz" "$inner"
    cp "$bin_dir/dibber" "$dist/$name"

    # AppImage.
    appdir="$stage/Dibber.AppDir"
    mkdir -p "$appdir/usr/bin"
    cp "$bin_dir/dibber" "$appdir/usr/bin/dibber"
    cp "$desktop" "$appdir/"
    cp "$assets/icon/png/256.png" "$appdir/dev.loamlabs.dibber.png"
    for size in 16 24 32 48 64 128 256 512; do
      dir="$appdir/usr/share/icons/hicolor/${size}x${size}/apps"
      mkdir -p "$dir"
      cp "$assets/icon/png/$size.png" "$dir/dev.loamlabs.dibber.png"
    done
    printf '#!/bin/sh\nexec "$(dirname "$(readlink -f "$0")")/usr/bin/dibber" "$@"\n' > "$appdir/AppRun"
    chmod +x "$appdir/AppRun"
    tool="$stage/appimagetool"
    curl -fsSL -o "$tool" https://github.com/AppImage/appimagetool/releases/download/continuous/appimagetool-x86_64.AppImage
    chmod +x "$tool"
    # CI runners have no FUSE: let the tool unpack itself instead.
    APPIMAGE_EXTRACT_AND_RUN=1 ARCH=x86_64 "$tool" "$appdir" "$dist/$name.AppImage"
    ;;

  *)
    echo "unknown target: $target" >&2
    exit 1
    ;;
esac

rm -rf "$stage"
echo "packaged $target into $dist"
