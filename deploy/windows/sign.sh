#!/bin/sh
# Prints what a release says about its Windows installer, signed, for the app's own updates:
#   sign.sh Trove-Setup-1.2.3.exe trove-engine-1.2.3.exe > windows.update
# The second one is for the service on shared computers, which cannot run the installer.
# UPDATE_KEY is an Ed25519 private key: PKCS #8 in base64, on one line. See docs/client.md, section 11.
# `sign.sh --public` prints the other half of it, as crates/client/src/update.rs has it.
set -eu
d=$(mktemp -d)
trap 'rm -rf "$d"' EXIT
printf %s "$UPDATE_KEY" | base64 -d > "$d/key"
if [ "$1" = --public ]; then
  openssl pkey -inform DER -in "$d/key" -pubout -outform DER | tail -c 32 | od -An -v -tx1 | tr -d ' \n'
  exit
fi
file=$(basename "$1")
version=${file#Trove-Setup-}
part() { printf '"file":"%s","size":%s,"sha256":"%s"' "$(basename "$1")" "$(wc -c < "$1" | tr -d ' ')" "$(sha256sum < "$1" | cut -d' ' -f1)"; }
printf '{"version":"%s",%s,"engine":{%s}}' "${version%.exe}" "$(part "$1")" "$(part "$2")" > "$d/about"
openssl pkeyutl -sign -rawin -keyform DER -inkey "$d/key" -in "$d/about" -out "$d/sig"
od -An -v -tx1 "$d/sig" | tr -d ' \n'
echo
cat "$d/about"
echo
