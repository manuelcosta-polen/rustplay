#!/bin/sh
# Builds the Debian/Ubuntu package (target/debian/rustplay_<version>_<arch>.deb) on a Linux host.
#
#   sudo apt install build-essential pkg-config libgtk-4-dev libadwaita-1-dev \
#        libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libasound2-dev
#   cargo install cargo-deb
#   packaging/linux/build-deb.sh
set -eu
cd "$(dirname "$0")/../.."
cargo build --release --locked -p rustplay -p rustplay-cli
cargo deb --no-build -p rustplay "$@"
