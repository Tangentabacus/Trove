#!/bin/sh
# Checks that two versions of Trove work together: deploy/versions.sh OLD NEW, two directories that hold
# trove-server and trove-engine. Starts with the old ones, then updates one side before the other, in both
# orders, with the same data. Files have to arrive in both directions after each step.
set -eu
old=$(cd "$1" && pwd) new=$(cd "$2" && pwd) order=${3:-}
if [ -z "$order" ]; then
  # Both orders at the same time. They share nothing.
  "$0" "$old" "$new" "server first" & one=$!
  "$0" "$old" "$new" "app first"
  wait $one
  echo "They work together"
  exit
fi
dir=$(mktemp -d) server= engine= step=
cleanup() {
  code=$?
  [ $code = 0 ] || { echo "FAILED: $step"; tail -n 20 "$dir"/*/server.log "$dir"/*/home/engine.log; } >&2
  kill $server $engine 2>/dev/null || true
  wait
  rm -rf "$dir"
  exit $code
}
trap cleanup EXIT
get() { curl -ksSf --noproxy 127.0.0.1 "$@"; }
# soon WHAT COMMAND...: waits up to 30 seconds for the command to succeed.
soon() {
  what=$1; shift
  for i in $(seq 150); do "$@" >/dev/null 2>&1 && return; sleep 0.2; done
  echo "$what: did not happen" >&2; return 1
}
gone() { [ ! -e "$1" ]; }

run_server() {
  if [ -n "$server" ]; then kill "$server"; wait "$server" || true; fi
  "$1/trove-server" >>"$at/server.log" 2>&1 & server=$!
  soon "the server starts" get "$url/health"
}
run_engine() {
  if [ -n "$engine" ]; then "$app/trove-engine" quit >/dev/null; wait "$engine" || true; fi
  app=$1
  "$app/trove-engine" run 2>/dev/null & engine=$!
  soon "the app starts" "$app/trove-engine" status
}
# Files in both directions, new, changed, renamed and deleted, and a large one.
check() {
  step="$order: $1" n=$((n + 1))
  echo "$step"
  here=$at/laptop there=$at/data/files/Files
  "$app/trove-engine" sync >/dev/null
  mkdir "$here/up $n"
  echo "up $n" >"$here/up $n/a.txt"
  head -c 9000000 /dev/urandom >"$here/up $n/large"
  echo "down $n" >"$there/down $n.txt"
  soon "a new file goes up" cmp "$here/up $n/a.txt" "$there/up $n/a.txt"
  soon "a large file goes up" cmp "$here/up $n/large" "$there/up $n/large"
  soon "a new file comes down" cmp "$there/down $n.txt" "$here/down $n.txt"
  echo "changed $n" >"$here/both.txt"
  soon "a change goes up" cmp "$here/both.txt" "$there/both.txt"
  mv "$here/up $n" "$here/moved $n"
  soon "a rename goes up" test -e "$there/moved $n/large" -a ! -e "$there/up $n"
  printf x | dd of="$there/moved $n/large" bs=1 seek=5000000 conv=notrunc 2>/dev/null
  soon "a change to a large file comes down" cmp "$there/moved $n/large" "$here/moved $n/large"
  rm "$there/down $n.txt"
  soon "a deletion comes down" gone "$here/down $n.txt"
  soon "nothing is wrong" sh -c '"$1" health | grep -q "\"state\": \"ok\""' - "$app/trove-engine"
}

port=18450
[ "$order" = "server first" ] || port=18451
at=$dir/$port url=https://127.0.0.1:$port/api/v1 n=0 step="$order: setup"
mkdir -p "$at/laptop"
export TROVE_DATA="$at/data" TROVE_SETUP_CODE=versions-test-code TROVE_LISTEN=127.0.0.1:$port TROVE_HOME="$at/home"
app=$old
run_server "$old"
made=$(get "$url/setup" -H 'content-type: application/json' \
  -d "{\"code\":\"versions-test-code\",\"label\":\"Test\",\"address\":\"127.0.0.1:$port\",\"folder\":{\"name\":\"Files\"}}")
field() { printf %s "$made" | sed -n "s/.*\"$1\":\"\([^\"]*\)\".*/\1/p"; }
key=$(field secret) folder=$(field folder_id) link=$(field pairing_link)
run_engine "$old"
"$app/trove-engine" pair "$link" >/dev/null
"$app/trove-engine" add "$folder" "$at/laptop" >/dev/null
check "both old"
if [ "$order" = "server first" ]; then
  run_server "$new"; check "new server, old app"
  run_engine "$new"; check "both new"
else
  run_engine "$new"; check "old server, new app"
  # A computer that is connected only now, by the new app to the old server.
  "$app/trove-engine" disconnect >/dev/null
  link=$(get "$url/handoff" -H "authorization: Bearer $key" -H 'content-type: application/json' -d '{"kind":"sync"}' |
    sed 's/.*"link":"\([^"]*\)".*/\1/')
  "$app/trove-engine" pair "$link" >/dev/null
  "$app/trove-engine" add "$folder" "$at/laptop" >/dev/null
  check "old server, new app connected anew"
  run_server "$new"; check "both new"
fi
"$app/trove-engine" quit >/dev/null; wait "$engine" || true
kill "$server"; wait "$server" || true
server= engine=
