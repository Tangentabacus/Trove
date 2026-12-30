#!/bin/sh
# Builds the server for Linux into dist/, and trove-away, which reaches it from afar. Both are static programs: deploy/build.sh x86_64|aarch64|i686
set -eu
cd "$(dirname "$0")/.."
target=$1-unknown-linux-musl
if ! command -v cargo-zigbuild >/dev/null; then
  # A copy that is there may be half of one, left by a build cache.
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
case $1 in x86_64) arch=amd64 ;; aarch64) arch=arm64 ;; i686) arch=386 ;; esac
(cd away && CGO_ENABLED=0 GOOS=linux GOARCH=$arch go build -trimpath -ldflags '-s -w' -o "../dist/trove-away-$version-linux-$1" .)
