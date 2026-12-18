#!/usr/bin/env bash
# Builds youdahedb-server from the engine crate and puts it where Tauri looks
# for the sidecar: src-tauri/binaries/youdahedb-server-<target triple>[.exe].
# Tauri runs this before `cargo tauri dev` and `cargo tauri build`; run it by
# hand before a plain `cargo build` or `cargo check` in src-tauri.
#
#   bash app/scripts/sidecar.sh [TARGET]
#
# TARGET defaults to the triple Tauri is building for, else the host's.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
target="${1:-${TAURI_ENV_TARGET_TRIPLE:-$(rustc -vV | sed -n 's/^host: //p')}}"
ext=""
case "$target" in *windows*) ext=".exe" ;; esac

cargo build --release --locked --manifest-path "$root/Cargo.toml" \
  --bin youdahedb-server --target "$target"

mkdir -p "$root/app/src-tauri/binaries"
cp "$root/target/$target/release/youdahedb-server$ext" \
  "$root/app/src-tauri/binaries/youdahedb-server-$target$ext"
echo "sidecar: app/src-tauri/binaries/youdahedb-server-$target$ext"
