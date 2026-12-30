#!/bin/bash
# For the checks: gives the image "trove" some shares that already have files, and adds them as folders.
# usage: shares.sh [PORT]
set -euo pipefail
port=${1:-8443} at=https://localhost:${1:-8443}/api/v1
dir=$(mktemp -d) user=$dir/user
trap 'docker logs trove; docker rm -f trove; sudo rm -rf "$dir"' EXIT
mkdir -p "$user"/{trove,appdata/trove/tls,media/films,"personal cloud/Letters",photos,new,backups/trove-backup}
echo hello > "$user/personal cloud/Letters/to me.txt"
echo hello > "$user/media/films/film.txt"
echo hello > "$user/photos/photo.txt"
sudo chown -R 99:100 "$user"
sudo chmod 755 "$dir"
docker run -d --name trove --user 99:100 -e HOST_OS=Unraid -e TROVE_SETUP_CODE=shares-test-code -p "$port:8443" \
  -v "$user/appdata/trove:/data" -v "$user/trove:/data/files" \
  -v "$user/personal cloud:/data/files/Share 1" -v "$user/media:/data/files/Media" -v "$user/photos/:/photos" \
  -v "$user/media/films:/films" -v "$user:/everything" -v "$user/backups:/other" \
  -v "$user/appdata/trove/tls:/certificates" -v "$user/new:/new" trove
get() { curl -ksS --noproxy localhost -H "authorization: Bearer ${key:-}" -H 'content-type: application/json' "$@"; }
for i in $(seq 60); do get -f $at/health 2>/dev/null && break; sleep 1; done
# New folders are made in /new, so it cannot be a folder too.
get $at/setup -d '{"code":"shares-test-code","label":"Test","library":"/new","folder":{"name":"New","directory":"/new"}}' | grep "new folders are made in it"
key=$(get -f $at/setup -d '{"code":"shares-test-code","label":"Test","library":"/new","folder":{"name":"Files"}}' | sed 's/.*"secret":"\([^"]*\)".*/\1/')
offered=$(get -f $at/library | jq -r '.items[] | "\(.name)=\(.directory)"' | LC_ALL=C sort)
diff <(echo "$offered") - <<'END'
Media=/data/files/Media
films=/films
personal cloud=/data/files/Share 1
photos=/photos
END
adopt() { get $at/folders -d "{\"name\":\"$1\",\"directory\":\"$2\"}"; }
adopt Letters "/data/files/Share 1" | jq -e .folder_id
adopt Media /data/files/Media | jq -e .folder_id
adopt Photos /photos | jq -e .folder_id
adopt Films /films | grep "overlaps with the folder Media"
adopt All /everything | grep -E "own data"
adopt Certificates /certificates | grep "own data"
adopt Copies /other | grep "not in the library"
files() { get -f $at/folders | jq '[.items[].files] | add'; }
for i in $(seq 60); do [ "$(files)" = 3 ] && break; sleep 1; done
test "$(files)" = 3
test "$(get -f $at/folders | jq '[.items[] | select(.missing)] | length')" = 0
