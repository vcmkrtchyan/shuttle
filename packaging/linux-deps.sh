#!/bin/sh
# What building on Ubuntu needs.
set -eu
sudo apt-get update -q
sudo apt-get install -qy --no-install-recommends \
    build-essential clang cmake pkg-config dpkg-dev \
    libasound2-dev libfontconfig-dev libfreetype-dev libssl-dev \
    libwayland-dev libx11-xcb-dev libxkbcommon-dev libxkbcommon-x11-dev libvulkan1
