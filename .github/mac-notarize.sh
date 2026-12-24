#!/usr/bin/env bash
# Developer ID signing for the Mac app (#213). `cargo tauri build` signs the
# app and the server inside it, notarizes and staples the app, then signs the
# .dmg; it doesn't notarize the .dmg, so `dmg` does that.
#
#   mac-notarize.sh secrets                  all Apple secrets, or none: prints yes or no
#   mac-notarize.sh dmg DMG                  notarize the .dmg and staple the ticket
#   mac-notarize.sh verify DMG VERSION       what a downloaded copy must pass
#
# All read the environment: APPLE_CERTIFICATE, APPLE_CERTIFICATE_PASSWORD,
# APPLE_SIGNING_IDENTITY, APPLE_ID, APPLE_PASSWORD, APPLE_TEAM_ID.
set -euo pipefail

fail() {
  echo "::error::$*" >&2
  exit 1
}

# With only some of them Tauri would skip notarizing, or fail halfway through
secrets() {
  local v missing="" found=""
  for v in APPLE_CERTIFICATE APPLE_CERTIFICATE_PASSWORD APPLE_SIGNING_IDENTITY \
           APPLE_ID APPLE_PASSWORD APPLE_TEAM_ID; do
    if [ -n "${!v:-}" ]; then found="$found $v"; else missing="$missing $v"; fi
  done
  if [ -z "$found" ]; then
    echo no
  elif [ -n "$missing" ]; then
    fail "some Apple secrets are set but not:$missing. Set all six, or none for an ad-hoc signed app."
  else
    echo yes
  fi
}

notarize_dmg() {
  local dmg="$1" out status id try
  out="$(mktemp)"
  # Rejected software can still exit 0, so the status decides
  xcrun notarytool submit "$dmg" --apple-id "$APPLE_ID" --password "$APPLE_PASSWORD" \
    --team-id "$APPLE_TEAM_ID" --wait --timeout 30m --output-format json > "$out" || true
  status="$(plutil -extract status raw -o - "$out" 2>/dev/null)" || status="no answer"
  id="$(plutil -extract id raw -o - "$out" 2>/dev/null)" || id=""
  echo "notarytool: $status ${id:+(submission $id)}"
  if [ "$status" != Accepted ]; then
    cat "$out" >&2
    [ -z "$id" ] || xcrun notarytool log "$id" --apple-id "$APPLE_ID" \
      --password "$APPLE_PASSWORD" --team-id "$APPLE_TEAM_ID" >&2 || true
    fail "Apple didn't notarize $(basename "$dmg"): $status"
  fi
  # the ticket can take a moment to reach the servers stapler asks
  for try in 1 2 3 4 5; do
    if xcrun stapler staple "$dmg"; then return; fi
    [ "$try" = 5 ] || sleep "${STAPLE_DELAY:-15}"
  done
  fail "couldn't staple the ticket to $(basename "$dmg")"
}

# Signed by us with Developer ID, a secure timestamp and no debug entitlement
check_signature() {
  local path="$1" info
  codesign --verify --strict --verbose=2 "$path" || fail "$path: bad signature"
  info="$(codesign -dvv "$path" 2>&1)"
  [[ "$info" == *"Authority=Developer ID Application: "* ]] || fail "$path: not signed with a Developer ID Application certificate"
  [[ "$info" == *"TeamIdentifier=$APPLE_TEAM_ID"* ]] || fail "$path: not signed by team APPLE_TEAM_ID"
  [[ "$info" == *"Timestamp="* ]] || fail "$path: no secure timestamp"
}

verify() {
  local dmg="$1" version="$2" app bin got
  # the app inside the .dmg: Tauri deletes the one it copied in
  mount="$(mktemp -d)"
  trap 'hdiutil detach "$mount" -quiet || true' EXIT
  hdiutil attach "$dmg" -readonly -nobrowse -mountpoint "$mount" -quiet || fail "can't open $dmg"
  app="$mount/youdaheDB.app"
  [ -f "$app/Contents/MacOS/youdahedb-server" ] || fail "$app has no youdahedb-server"
  for bin in "$app"/Contents/MacOS/*; do
    check_signature "$bin"
    [[ "$(codesign -dv "$bin" 2>&1)" =~ flags=[^\ ]*runtime ]] || fail "$bin: no hardened runtime"
    if [[ "$(codesign -d --entitlements - "$bin" 2>/dev/null)" == *get-task-allow* ]]; then
      fail "$bin: has the get-task-allow entitlement"
    fi
  done
  codesign --verify --deep --strict --verbose=2 "$app" || fail "$app: bad signature"
  got="$("$app/Contents/MacOS/youdahedb-server" --version)" || fail "the signed server doesn't start"
  [ "$got" = "youdahedb-server $version" ] || fail "the signed server says '$got', want $version"
  xcrun stapler validate "$app" || fail "$app: no notarization ticket"
  spctl -a -vvv -t exec "$app" || fail "Gatekeeper rejects $app"

  check_signature "$dmg"
  xcrun stapler validate "$dmg" || fail "$dmg: no notarization ticket"
  spctl -a -vvv -t open --context context:primary-signature "$dmg" || fail "Gatekeeper rejects $dmg"
}

case "${1:-} $#" in
  "secrets 1") secrets ;;
  "dmg 2") notarize_dmg "$2" ;;
  "verify 3") verify "$2" "$3" ;;
  *) sed -n '2,12s/^# \{0,1\}//p' "$0" >&2; exit 2 ;;
esac
