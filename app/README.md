# youdaheDB desktop app

A [Tauri 2](https://tauri.app) window around `youdahedb-server` (#132), with
a data browser (#134), a query editor (#135) and node status (#137). It is a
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
- **Connect to another server** by address, saved as a project. Without
  TLS (#126, not built yet) anything other than loopback shows a warning.

**Known gap, Windows:** the engine reads secure random bytes from
`/dev/urandom`, which Windows doesn't have, so `--add-user` (and SCRAM
logins) fail there. The app then shows "couldn't create the admin user" and
doesn't start the server without auth. Needs an engine fix before the `.msi`
is usable.

App-data folder: `~/Library/Application Support/dev.youdahedb.desktop` on macOS,
`%APPDATA%\dev.youdahedb.desktop` on Windows, `~/.local/share/dev.youdahedb.desktop`
on Linux. It holds `data/`, `users`, `credential.json`, `projects.json`, `server.pid`
and `intro-seen`.

## Screens

Every value comes from the server, through the engine's own client
(`src-tauri/src/db.rs`) over one logged-in connection; the window calls it
with Tauri commands (`db_*`, `kv_*`). Nothing is mocked.

- **Projects** (⌘1). A project is one server: **Local**, the bundled one,
  plus servers you add by address. They're saved in `projects.json` in the
  app-data folder (mode 0600); a password only if you tick the box, otherwise
  the app asks when you open the project. One database per server for now.
- **Data** (⌘2). Collections in the explorer; documents in a table, a page
  at a time with the DOC_SCAN cursor (50 to 1000 rows a page, never the
  whole collection), so 100k+ documents page as fast as 10. View, edit
  (replace), patch (RFC 7396), delete, insert; a new collection is made by
  inserting its first document. **Find by index** pages FIND results;
  indexes are created, watched while they build, and dropped in the right
  pane. Server errors are shown verbatim (`INVALID_DOCUMENT: ...`). JSON is
  never round-tripped through `JSON.parse`, so `1.0` and big numbers stay
  as stored. Keys: ↑ ↓ select, Enter edit, ⌫ delete, ← → page, `n` new,
  `/` find, `r` reload, ⌘S save, Esc cancel.
- **Query** (⌘3). The CLI's read commands, one per line; ⌘↵ runs the line
  at the cursor: `find COLL PATH OP VALUE [OP VALUE]`, `doc get`,
  `doc list`, `get`, `scan`, `collections`, `index list`, `--limit N`.
  Results as a table or JSON, Load more for the next page, a history in the
  explorer. Parse errors point at the column. Writes, unindexed filters,
  sorting and counts aren't supported yet, and the screen says so.
- **Status** (⌘4). State, version, address, port, pid, uptime, data folder
  and its size on disk, login, ping and protocol version, recent warnings and
  errors. A remote server only reports reachability, ping and protocol: the
  protocol has no stats request yet, so memtable, compaction and slow
  queries aren't shown.
- **Graph** and **Agent** are listed as coming soon.

⌘K jumps to a collection, a view or a project.

## First launch

The first time the app opens:

1. **Black.** The whole window is black from the first frame, before any
   of the app shows (only the macOS window buttons are drawn by the OS).
2. **Intro.** The youdaheDB mark, three stacked slabs, builds in with a
   `000`–`100` counter and zooms through, ported from the website's intro
   (same slabs and easing, 1.18 s, then 0.78 s out). A click, Enter or Esc
   skips it.
3. **Sign-in screen.** A centred panel on black:
   - the mark and **youdaheDB**, and one line: "A database you run
     yourself: JSON documents and indexes on a crash-safe storage engine."
   - **Continue with Google**, **Continue with GitHub**, and an email and
     password with **Sign in with email**;
   - **Continue without an account**, the primary button: "Runs the
     database on this computer. Nothing is sent anywhere.";
   - the local server's state (starting, running with its address, or
     stopped with its error and **Restart server**);
   - links, opened in the system browser: Documentation
     (`youdahedb.dev/docs.html`), GitHub, Protocol (`docs/protocol.md`)
     and the write-up *Building a Distributed Database From Scratch*.
4. **The app**, on the Local project, then the **Getting started**
   walkthrough in the bottom panel (9 steps, Next and Back), with each part
   of the window it explains outlined in blue.

**The sign-in options are placeholders until youdaheDB Cloud.** There are
no accounts yet. Google, GitHub and the email form open no provider page,
send nothing, and keep nothing: the window never reads the email or
password fields, it only empties them. Using any of them shows "Accounts
come with youdaheDB Cloud. For now the app runs locally without one:
continue without an account." Everyone gets in with **Continue without an
account**.

The server starts in the background from the first frame. If it fails, the
sign-in screen shows the error and a restart, and so does the app's banner
once inside.

Links open through the `open_link` command (`src-tauri/src/intro.rs`),
which takes a link's name, not an address, and opens its fixed `https://`
address with the OS's opener (`open`, `xdg-open`, `start`).

Entering the app writes `intro-seen` to the app-data folder; later launches
go straight to the app. Type **Replay intro** in ⌘K to see the whole flow
again, or delete that file to get it back on the next launch. With reduced
motion turned on in the OS, the black screen goes straight to the sign-in
screen without animating. If the window's scripts never run, the black
screen lifts by itself after 4 s.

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
