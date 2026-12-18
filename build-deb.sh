#!/bin/sh
# Build the arm64 .deb for the CardputerZero (works on macOS and Linux).
# Usage: sh build-deb.sh          -> dist/timegrapher-zero_<version>_arm64.deb
set -e
cd "$(dirname "$0")"
rustup target add aarch64-unknown-linux-musl >/dev/null
cargo build --release --target aarch64-unknown-linux-musl
python3 packaging/make_deb.py target/aarch64-unknown-linux-musl/release/timegrapher-zero dist
