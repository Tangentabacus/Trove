#!/bin/sh
# Builds the server as one static program for Linux into dist/: deploy/build.sh x86_64|aarch64|i686
set -eu
cd "$(dirname "$0")/.."
target=$1-unknown-linux-musl
if ! command -v cargo-zigbuild >/dev/null; then
  # Starts afresh, because a cache in CI may have kept only parts of it.
  python3 -m venv --clear target/zig
  target/zig/bin/pip -q install ziglang==0.15.2 cargo-zigbuild==0.25.1
  PATH=$PWD/target/zig/bin:$PATH
fi
rustup target add "$target" wasm32-unknown-unknown
# Zig's clang turns off the 512-bit half of AVX-512 for old processors, and then BLAKE3's optional code
# for it does not compile. This only lets it compile: whether to use it is decided when the program runs.
export CFLAGS_i686_unknown_linux_musl=-mevex512
cargo zigbuild --release --locked -p trove-server --target "$target"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
install -D "target/$target/release/trove-server" "dist/trove-server-$version-linux-$1"
