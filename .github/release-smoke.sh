#!/usr/bin/env bash
# Smoke test for a release build (#124): start the server, put and get a key
# through the CLI, check both versions. Runs on macOS, Linux and Windows (Git Bash).
# usage: release-smoke.sh <bin-dir> <expected-version>
set -euo pipefail
if [ $# -ne 2 ] || [ ! -d "$1" ]; then
  echo "::error::usage: release-smoke.sh <bin-dir> <expected-version>"
  exit 2
fi
bin="$1"
want="$2"
ext=""
case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) ext=".exe" ;; esac
server="$bin/youdahedb-server$ext"
cli="$bin/youdahedb-cli$ext"
addr="127.0.0.1:17878"

for b in youdahedb-server youdahedb-cli; do
  got="$("$bin/$b$ext" --version | tr -d '\r')"
  if [ "$got" != "$b $want" ]; then
    echo "::error::$b --version printed '$got', want '$b $want'"
    exit 1
  fi
done

data="$(mktemp -d)"
"$server" --dir "$data/db" --listen "$addr" &
pid=$!
trap 'kill "$pid" 2>/dev/null || true; rm -rf "$data"' EXIT

# the server we started must be the one answering: a stale server on the
# same port would otherwise pass this test for a binary that can't start
alive() {
  kill -0 "$pid" 2>/dev/null || { echo "::error::youdahedb-server exited"; exit 1; }
}

up=""
for _ in $(seq 1 100); do
  alive
  if "$cli" --addr "$addr" --timeout 1s --no-retry ping >/dev/null 2>&1; then
    up=1
    break
  fi
  sleep 0.2
done
[ -n "$up" ] || { echo "::error::server never answered ping on $addr"; exit 1; }

"$cli" --addr "$addr" put release-smoke "hello from $want"
got="$("$cli" --addr "$addr" get release-smoke | tr -d '\r')"
if [ "$got" != "hello from $want" ]; then
  echo "::error::get returned '$got'"
  exit 1
fi
alive
echo "smoke ok: $want"
