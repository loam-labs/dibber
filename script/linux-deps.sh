#!/usr/bin/env bash
# System packages a Debian/Ubuntu machine needs to build Dibber (gpui's
# windowing, fonts, audio and GPU libraries). Used by CI; run it once locally.
set -euo pipefail

sudo=""
if [ "$(id -u)" -ne 0 ]; then sudo="sudo"; fi

$sudo apt-get update
$sudo apt-get install -y \
  gcc g++ make cmake clang pkg-config \
  libasound2-dev libfontconfig-dev libglib2.0-dev libssl-dev libva-dev \
  libvulkan1 libwayland-dev libx11-xcb-dev libxkbcommon-x11-dev libzstd-dev
