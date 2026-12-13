#!/usr/bin/env bash
# Smoke test for a release build (#124): start the server, put and get a key
# through the CLI, run an MCP initialize and tools/list through youdahedb-mcp
# (#129), check every binary's version. Runs on macOS, Linux and Windows (Git Bash).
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
mcp="$bin/youdahedb-mcp$ext"
addr="127.0.0.1:17878"

for b in youdahedb-server youdahedb-cli youdahedb-mcp; do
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

# MCP: initialize, initialized, tools/list and one read tool, over stdio
answers="$(printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"smoke","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"kv_get","arguments":{"key":"release-smoke"}}}' \
  | "$mcp" --addr "$addr" 2>/dev/null | tr -d '\r')"
lines="$(printf '%s\n' "$answers" | grep -c '^{')"
if [ "$lines" != 3 ]; then
  echo "::error::youdahedb-mcp gave $lines answers, want 3: $answers"
  exit 1
fi
for want_text in '"id":1,"result":{"protocolVersion":"2025-06-18"' '"name":"youdahedb-mcp"' \
  '"id":2,"result":{"tools":[' '"name":"traverse"' "hello from $want"; do
  case "$answers" in
    *"$want_text"*) ;;
    *) echo "::error::youdahedb-mcp output lacks $want_text: $answers"; exit 1 ;;
  esac
done
case "$answers" in
  *'"name":"kv_put"'*) echo "::error::youdahedb-mcp listed a write tool without --allow-writes"; exit 1 ;;
esac
alive
echo "smoke ok: $want"
