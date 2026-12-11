#!/usr/bin/env bash
# Smoke test for a release build (#124): start the server, put and get a key
# through the CLI, check both versions. Runs on macOS, Linux and Windows (Git Bash).
# usage: release-smoke.sh <bin-dir> <expected-version>
set -euo pipefail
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
trap 'kill "$pid" 2>/dev/null || true' EXIT

up=""
for _ in $(seq 1 100); do
  if "$cli" --addr "$addr" --timeout 1s ping >/dev/null 2>&1; then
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
echo "smoke ok: $want"
