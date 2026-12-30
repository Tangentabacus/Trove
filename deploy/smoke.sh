#!/bin/sh
# Runs a program from dist/ on an emulated old processor, sets it up, and stores and reads a file.
set -eu
cd "$(dirname "$0")/.."
program=$(ls "$PWD"/dist/trove-server-*-linux-"$1")
# Debian and Ubuntu name these differently from release to release.
emulator() { command -v "qemu-$1-static" || command -v "qemu-$1"; }
case $1 in
  i686) run="$(emulator i386) -cpu pentium3,+sse2" ;;
  x86_64) run="$(emulator x86_64) -cpu qemu64,-sse3,-cx16" ;;
  aarch64) run="$(emulator aarch64) -cpu cortex-a53" ;;
esac
dir=$(mktemp -d)
export TROVE_DATA="$dir/data" TROVE_SETUP_CODE=smoke-test-code TROVE_LISTEN=127.0.0.1:18443
at=https://127.0.0.1:18443/api/v1
get() { curl -ksSf --noproxy 127.0.0.1 "$@"; }
$run "$program" &
server=$!
trap 'kill $server 2>/dev/null || true; wait $server || true; rm -rf "$dir"' EXIT
for i in $(seq 60); do get $at/health 2>/dev/null && break; sleep 1; done
key=$(get -X POST $at/setup -H 'content-type: application/json' -d '{"code":"smoke-test-code","label":"Test","folder":{"name":"Files"}}' | sed 's/.*"secret":"\([^"]*\)".*/\1/')
echo hello > "$dir/data/files/Files/from the disk.txt"
for i in $(seq 60); do get $at/folders -H "authorization: Bearer $key" | grep -q '"files":1' && break; sleep 1; done
get $at/folders -H "authorization: Bearer $key" | grep '"files":1'
grep VmHWM /proc/$server/status
$run "$program" healthcheck
$run "$(ls "$PWD"/dist/trove-away-*-linux-"$1")" version | grep "part of Trove"
echo "Works on $1"
