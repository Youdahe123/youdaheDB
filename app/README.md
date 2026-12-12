# youdaheDB desktop app

A [Tauri 2](https://tauri.app) window around `youdahedb-server` (#132). It is a
separate Cargo package with its own workspace and lock file, so the engine
crate at the repo root keeps zero dependencies.

```
app/
  ui/                 the window: plain HTML, CSS and JS, fonts bundled, no CDN
  src-tauri/          the Rust side: starts, watches and stops the server
  scripts/sidecar.sh  builds youdahedb-server and puts it where Tauri bundles it
  scripts/icon.py     draws the app icon
```

## What it does

- **On launch** it starts the bundled `youdahedb-server` with
  `--listen 127.0.0.1:0` (a free port), its data in the OS app-data folder,
  and a users file, so every connection logs in.
- **First run** creates the user `admin` with the server's own
  `--add-user` (password on stdin) and saves the password in
  `credential.json`, mode 0600. It is never logged. If that file goes
  missing, the next launch sets a new password.
- **On quit** (or SIGTERM / SIGINT / SIGHUP to the app) it sends the server
  SIGTERM, waits 5 s, then kills it. On Windows it terminates the process.
  Either way is safe: every acknowledged write is already fsynced in the WAL.
- **If the server dies**, the window says so, with its exit status and last
  message, and offers a restart. A server left running by a crashed app is
  stopped on the next launch (`server.pid`).
- **Connect to another server** by address. Without TLS (#126, not built
  yet) anything other than loopback shows a warning.

**Known gap, Windows:** the engine reads secure random bytes from
`/dev/urandom`, which Windows doesn't have, so `--add-user` (and SCRAM
logins) fail there. The app then shows "couldn't create the admin user" and
doesn't start the server without auth. Needs an engine fix before the `.msi`
is usable.

App-data folder: `~/Library/Application Support/dev.youdahedb.desktop` on macOS,
`%APPDATA%\dev.youdahedb.desktop` on Windows, `~/.local/share/dev.youdahedb.desktop`
on Linux. It holds `data/`, `users`, `credential.json` and `server.pid`.

## Run in dev

Needs Rust 1.89+, the [Tauri prerequisites](https://tauri.app/start/prerequisites/)
for your OS, and the Tauri CLI:

```sh
cargo install tauri-cli --version '^2' --locked
cd app/src-tauri
cargo tauri dev
```

`cargo tauri dev` runs `scripts/sidecar.sh` first, which builds the server
from the repo root. Without the CLI:

```sh
bash app/scripts/sidecar.sh          # once, and after engine changes
cd app/src-tauri && cargo run
```

`cargo check` and `cargo clippy` in `app/src-tauri` also need the sidecar
built first: Tauri's build script checks that it exists.

## Build installers

```sh
cd app/src-tauri
cargo tauri build                    # this OS's installers
cargo tauri build --bundles dmg      # or msi, appimage
```

Output lands in `app/src-tauri/target/release/bundle/`. Builds are unsigned:
macOS asks you to right-click and Open the first time, Windows SmartScreen
asks you to choose "Run anyway".

CI builds `.dmg` (Apple silicon and Intel), `.msi` and `.AppImage` on every
`v*` tag and attaches them to the release, next to the server binaries (the
`app` job in `.github/workflows/release.yml`).

## Icons

`src-tauri/icons/` comes from `scripts/icon.py` (the mark from
`web/favicon.svg`). To redraw them on macOS:

```sh
python3 app/scripts/icon.py /tmp/master.png 1024
mkdir /tmp/icon.iconset
for s in 16 32 128 256 512; do
  sips -z $s $s /tmp/master.png --out /tmp/icon.iconset/icon_${s}x${s}.png
  sips -z $((s*2)) $((s*2)) /tmp/master.png --out /tmp/icon.iconset/icon_${s}x${s}@2x.png
done
iconutil -c icns /tmp/icon.iconset -o app/src-tauri/icons/icon.icns
cp /tmp/icon.iconset/icon_32x32.png app/src-tauri/icons/32x32.png
cp /tmp/icon.iconset/icon_128x128.png app/src-tauri/icons/128x128.png
cp /tmp/icon.iconset/icon_128x128@2x.png app/src-tauri/icons/128x128@2x.png
cp /tmp/icon.iconset/icon_512x512.png app/src-tauri/icons/icon.png
python3 app/scripts/icon.py --ico app/src-tauri/icons/icon.ico \
  /tmp/icon.iconset/icon_{16x16,32x32,32x32@2x,256x256}.png
```

## Fonts

`ui/fonts/` holds Geist and Geist Mono (latin, variable weight) under the SIL
Open Font License; see `ui/fonts/OFL.txt`.
