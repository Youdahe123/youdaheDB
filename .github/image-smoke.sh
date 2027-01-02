#!/usr/bin/env bash
# Checks a built server image (#125) the way docs/docker.md tells people to
# run it: size, non-root, refuses to start open, logins, `docker stop` in the
# middle of writes, and the same data after a restart and in a new container.
# usage: image-smoke.sh <image> <expected-version>
set -euo pipefail
if [ $# -ne 2 ]; then
  echo "::error::usage: image-smoke.sh <image> <expected-version>"
  exit 2
fi
image="$1"
version="$2"
max_bytes=20000000   # 20 MB unpacked, the limit in #125
id="ydb-smoke-$$"
port=17879
export YOUDAHEDB_PASSWORD="smoke-$$-$RANDOM$RANDOM"
tmp="$(mktemp -d)"

cleanup() {
  status=$?
  if [ "$status" -ne 0 ]; then
    for c in "$id" "$id-2"; do
      echo "--- $c" >&2
      docker logs "$c" >&2 2>&1 || true
    done
  fi
  docker rm -f "$id" "$id-2" "$id-size" "$id-load" >/dev/null 2>&1 || true
  docker volume rm "$id" "$id-empty" >/dev/null 2>&1 || true
  rm -rf "$tmp"
  exit "$status"
}
trap cleanup EXIT

die() { echo "::error::$*"; exit 1; }

want() {   # want <what> <got> <expected>
  [ "$2" = "$3" ] || die "$1: got '$2', want '$3'"
  echo "ok: $1"
}

# the image's own CLI, from the host's network, so the published port is tested
cli() {
  docker run --rm -i --network host -e YOUDAHEDB_PASSWORD --entrypoint /bin/youdahedb-cli \
    "$image" --addr "127.0.0.1:$port" "$@"
}

start() {   # start <container>, locked down as docs/docker.md recommends
  docker run -d --name "$1" -p "127.0.0.1:$port:7878" -v "$id:/data" \
    --read-only --cap-drop ALL --security-opt no-new-privileges \
    "$image" --allow-plaintext-remote >/dev/null
}

wait_up() {   # wait_up <container>
  for _ in $(seq 1 50); do
    [ "$(docker inspect -f '{{.State.Running}}' "$1")" = true ] || die "$1 exited"
    if cli --user alice --timeout 1s --no-retry ping >/dev/null 2>&1; then return 0; fi
    sleep 0.3
  done
  die "$1 never answered on port $port"
}

stop() {   # stop <container>: must end on SIGTERM, not on docker's SIGKILL 30 s later
  local begin=$SECONDS
  docker stop -t 30 "$1" >/dev/null
  [ $((SECONDS - begin)) -lt 15 ] || die "docker stop took $((SECONDS - begin)) s"
  want "$1: exit status after docker stop (143 is SIGTERM, 137 is SIGKILL)" \
    "$(docker inspect -f '{{.State.ExitCode}}' "$1")" 143
}

refuses() {   # refuses <what> <text in the message> <docker run arguments...>
  local what="$1" text="$2" status=0 out
  shift 2
  out="$(timeout 20 docker run --rm "$@" 2>&1)" || status=$?
  want "$what: exit status" "$status" 2
  case "$out" in
    *"$text"*) ;;
    *) die "$what: the message lacks '$text': $out" ;;
  esac
}

for b in youdahedb-server youdahedb-cli; do
  want "$b version" "$(docker run --rm --entrypoint "/bin/$b" "$image" --version)" "$b $version"
done

# every file, unpacked: what it takes on disk whichever way docker stores it
docker create --name "$id-size" "$image" >/dev/null
bytes="$(docker export "$id-size" | wc -c | tr -d ' ')"
[ "$bytes" -gt 1000000 ] || die "docker export gave only $bytes bytes"
[ "$bytes" -lt "$max_bytes" ] || die "the image is $bytes bytes, the limit is $max_bytes"
echo "ok: size is $bytes bytes, under $max_bytes"

# no flags: no start. Plaintext accepted but no logins made: no start either.
refuses "bare run" "allow_plaintext_remote" -v "$id-empty:/data" "$image"
refuses "run without logins" "/data/users" -v "$id-empty:/data" "$image" --allow-plaintext-remote
# nor with the user's own config file, when it forgets users_file
printf '[storage]\ndir = "/data/db"\n[server]\nlisten = "0.0.0.0:7878"\n' > "$tmp/own.toml"
chmod 755 "$tmp"
chmod 644 "$tmp/own.toml"
refuses "own config without users_file" "/data/users" -v "$id-empty:/data" \
  -v "$tmp/own.toml:/etc/youdahedb/server.toml:ro" "$image" --allow-plaintext-remote

printf '%s\n' "$YOUDAHEDB_PASSWORD" |
  docker run --rm -i -v "$id:/data" "$image" --allow-plaintext-remote --add-user alice
start "$id"
wait_up "$id"

want "user in the image" "$(docker inspect -f '{{.Config.User}}' "$id")" 65532:65532
uids="$(docker top "$id" -eo uid,pid,args | awk 'NR > 1 { print $1 }' | sort -u | tr '\n' ' ')"
want "uid of every process" "$uids" "65532 "

status=0
cli --no-retry get hello >/dev/null 2>&1 || status=$?
want "a client without a login is refused (exit 4)" "$status" 4

cli --user alice put hello "from $version" >/dev/null
want "read back" "$(cli --user alice get hello)" "from $version"

# docker stop while a client writes: every write it was told "OK" about must
# still be there. The CLI prints one line per acknowledged put.
awk 'BEGIN { for (i = 1; i <= 2000000; i++) printf "put load-%07d v%d\n", i, i }' > "$tmp/puts"
docker run --rm -i --name "$id-load" --network host -e YOUDAHEDB_PASSWORD \
  --entrypoint /bin/youdahedb-cli "$image" --addr "127.0.0.1:$port" --user alice --no-retry \
  < "$tmp/puts" > "$tmp/acks" 2> "$tmp/load.err" &
load=$!
for _ in $(seq 1 100); do
  [ "$(grep -c '^OK$' "$tmp/acks" || true)" -lt 200 ] || break
  sleep 0.1
done
kill -0 "$load" 2>/dev/null || die "the writer ended early: $(cat "$tmp/load.err")"
stop "$id"
status=0
wait "$load" || status=$?
[ "$status" -ne 0 ] || die "the writer finished before docker stop: nothing was tested"
acked="$(grep -c '^OK$' "$tmp/acks" || true)"
[ "$acked" -ge 200 ] || die "only $acked writes before docker stop: $(cat "$tmp/load.err")"

check_data() {   # check_data <when>
  want "$1: first key" "$(cli --user alice get hello)" "from $version"
  cli --user alice scan load- load. > "$tmp/scan"
  local found
  found="$(grep -c '^load-' "$tmp/scan" || true)"
  # the one write in flight may be there too
  if [ "$found" -ne "$acked" ] && [ "$found" -ne $((acked + 1)) ]; then
    die "$1: $acked writes acknowledged, $found found"
  fi
  # every acknowledged one, by name and value: a count alone would miss one
  # lost when the write in flight made it
  awk -v n="$acked" 'BEGIN { for (i = 1; i <= n; i++) printf "load-%07d\tv%d\n", i, i }' > "$tmp/want"
  head -n "$acked" "$tmp/scan" | cmp - "$tmp/want" || die "$1: acknowledged writes are missing or changed"
  echo "ok: $1: all $acked acknowledged writes, by name and value"
}

docker start "$id" >/dev/null
wait_up "$id"
check_data "same container restarted"
stop "$id"
docker rm "$id" >/dev/null

start "$id-2"
wait_up "$id-2"
check_data "new container, same volume"
stop "$id-2"
echo "image ok: $image $version, $bytes bytes, $acked writes survived docker stop"
