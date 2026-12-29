#!/bin/sh
# Builds the server as one static program for Linux into dist/: deploy/build.sh x86_64|aarch64|i686
set -eu
cd "$(dirname "$0")/.."
target=$1-unknown-linux-musl
if ! command -v cargo-zigbuild >/dev/null; then
  python3 -m venv target/zig
  target/zig/bin/pip -q install ziglang==0.15.2 cargo-zigbuild==0.25.1
  PATH=$PWD/target/zig/bin:$PATH
fi
rustup target add "$target" wasm32-unknown-unknown
cargo zigbuild --release --locked -p trove-server --target "$target"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
install -D "target/$target/release/trove-server" "dist/trove-server-$version-linux-$1"
