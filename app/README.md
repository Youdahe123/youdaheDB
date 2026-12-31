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
- **Every server start** rewrites `credential.json` as
  `{"user","password","port","pid","version"}` (a 0600 temp file of its
  own, fsynced, renamed over it; never through a symlink), so the SDKs'
  `Client.desktop()` finds the port without being told. Writes are
  serialized and an older server's can't land after a newer one's. A clean
  stop rewrites the file with the login alone, without `port`.
- **On quit** (or SIGTERM / SIGINT / SIGHUP to the app) it sends the server
  SIGTERM, waits 5 s, then kills it. On Windows it terminates the process,
  which comes to the same thing: the server has no SIGTERM handler.
  Either way is safe: every acknowledged write is already fsynced in the WAL.
- **If the server dies**, the window says so, with its exit status and last
  message, and offers a restart. A server left running by a crashed app is
  stopped on the next launch (`server.pid`).
- **Connect to another server** by address, saved as a project. Without
  TLS (#126, not built yet) anything other than loopback shows a warning.

**Windows** ([#146](https://github.com/Youdahe123/youdaheDB/issues/146)): the
window has the system's own title bar, shortcuts use Ctrl, and
`credential.json`, `projects.json` and `users` get an access list with only
the current user on it. The `.msi` isn't signed, so SmartScreen warns on the
first run (**More info**, then **Run anyway**).

App-data folder: `~/Library/Application Support/dev.youdahedb.desktop` on macOS,
`%APPDATA%\dev.youdahedb.desktop` on Windows, `~/.local/share/dev.youdahedb.desktop`
on Linux. It holds `data/`, `users`, `credential.json`, `projects.json`, `server.pid`
and database folders.

## Screens

Every value comes from the server, through the engine's own client
(`src-tauri/src/db.rs`) over authenticated connections; the window calls it
with Tauri commands (`db_*`, `kv_*`). Nothing is mocked.

- **Projects** (⌘1). Use **Create local project** to open a new database under
  `databases/NAME` in the app-data directory. The original **local** database
  stays in `data/` and opens by default. Remote projects are optional. They are saved in `projects.json` in the
  app-data folder (mode 0600); a password only if you tick the box, otherwise
  the app asks when you open the project.
- **Data** (⌘2). Collections in the explorer; documents in a table, a page
  at a time with the DOC_SCAN cursor (50 to 1000 rows a page, never the
  whole collection). View, edit
  (replace), patch (RFC 7396), delete, insert; a new collection is made by
  inserting its first document. **Find by index** pages FIND results;
  indexes are created, watched while they build, and dropped in the right
  pane. Server errors are shown verbatim (`INVALID_DOCUMENT: ...`). JSON is
  never round-tripped through `JSON.parse`, so `1.0` and big numbers stay
  as stored. Keys: ↑ ↓ select, Enter edit, ⌫ delete, ← → page, `n` new,
  `/` find, `r` reload, ⌘S save, Esc cancel.
- **Query** (⌘3). SQL and commands, one per line. ⌘↵ runs the line
  at the cursor: `find COLL PATH OP VALUE [OP VALUE]`, `doc get`,
  `doc list`, `get`, `scan`, `collections`, `index list`, `--limit N`.
  To try graphs, expand **Graph data** in Query. Save nodes `ada` and `bob`
  in graph `friends`, then save an edge from `ada` with label `knows` to `bob`.
  Run `traverse friends ada 2 out knows`. Depth is 1–16. Direction can be
  `out` (default), `in` or `both`. Omit the label to follow any edge.
  **Cancel** interrupts the editor connection and discards late results.
  A running SELECT stops on servers newer than 0.1.9; other work already
  dispatched may finish.
  Results as a table or JSON, Load more for the next page, a history in the
  explorer. Parse errors point at the column. [SQL](../docs/sql.md) supports
  CREATE TABLE, INSERT, SELECT with WHERE, ORDER BY and LIMIT, and primary-key
  UPDATE and DELETE. Writes commit immediately. The [Python and TypeScript SDKs](../sdk/README.md)
  connect with `Client.desktop()`, no port needed.
- **Status** (⌘4). State, version, address, port, pid, uptime, data folder
  and its size on disk, login, ping and protocol version, recent warnings and
  errors. A remote server only reports reachability, ping and protocol: the
  protocol has no stats request yet, so memtable, compaction and slow
  queries aren't shown.
- **Tutorial** (⌘5, or **Open tutorial** in ⌘K). "Connect your project to
  youdaheDB": four chapter cards. **Python** (0:29) and **TypeScript / Node**
  (0:36) are real screen recordings (`ui/tutorial/*.mp4`, H.264, no audio)
  played in the native `<video>` player with English captions on by default
  (`*.vtt`) and a poster (`*.jpg`); the CSP allows `media-src 'self'`. The
  recordings show port 49299; a line under the player says your version
  doesn't need the port anymore.
  **Let Claude Code write it** has a prompt to copy; **Claude via MCP** is
  marked next release. Under the video, **Your turn**: install, the code and
  the run command, with `Client.desktop()` (no port) and the app version
  filled in. Then
  **Check my connection**: every 1.5 s while the screen is open it reads
  `tutorial` / `hello` with `db_get` and turns green when your code has
  written it.
- **Graph** and **Agent** are listed as coming soon.
- **First launch** opens the Tutorial once the intro's walkthrough is
  finished or closed (a `localStorage` flag; the intro itself still runs
  every launch).
- **Update available**: on every launch and every 6 h after (10 minutes
  after a check that got no answer) the app runs the OS's `curl -q`
  for `https://youdahedb.dev/api/beta/release` (`update.rs`; the app has no
  HTTP client and the endpoint sends no CORS header, so the webview's CSP
  stays closed). A newer version shows a slim banner, "youdaheDB vX.Y.Z is
  out", with **Download** (the download page in your browser) and a dismiss
  that hides that version. Offline, or without curl, nothing shows. Turn
  it off or on with **Check for updates** in ⌘K; off, nothing is fetched.
- **What's new** (`news.js`): once after an update, when the intro ends, a
  popup says what changed; closing it starts the walkthrough. A new install
  doesn't get it. **What's new** in ⌘K opens it again. For a release with
  news, change `NEWS` there. It ends with one question; **Answer** opens the
  question card.
- **Question card** (`ask.js`, `feedback.rs`): once ever, after three
  queries that worked or on a later day, a card asks what you use youdaheDB
  for. **Send** posts the answer, an optional email, the app version and the
  OS to youdahedb.dev with the OS's `curl`. Nothing is sent otherwise.
- **Join Discord** in ⌘K and the status bar opens `https://youdahedb.dev/discord`,
  which redirects to the current invite (`web/_redirects`).
- **Send feedback** in ⌘K and the status bar opens
  `https://youdahedb.dev/feedback.html` in your browser.

⌘K jumps to a collection, a view or a project.

## Launch intro

Full-bleed black, no panels: type, hairlines and the blue do the work. The
five levels and the graph come from one module, `ui/cine.js`, used by both
the intro and Get Started; the flow is `ui/intro.js`. Times are from the
first frame of each state.

**1. Black.** From the first paint the whole window is black (only the
macOS window buttons are drawn by the OS). The local server starts in the
background.

**2. Closed: the layer reveal.**

| at | what |
|----|------|
| 0–400 ms | black |
| 400–1,240 ms | the five levels appear centred in the window, 90 ms apart, top to bottom: `memtable`, `L0`, `L1`, `L2`, `L3` in small mono, each plate opening from its centre (0.62 s) |
| 1,500–2,050 ms | they close in: labels fade, the plates collapse into one tight centred stack (0.55 s) |
| 2,300 ms | the stack opens into the local welcome screen |

A click, Enter, Space or Esc skips straight to the welcome screen.

**3. Opened: local welcome.** The stack moves to its place on the left
(0.8 s); the graph fades in (0.9 s) and the right side rises.

- *Left:* the five levels as a centred pyramid of grey hairline plates,
  each with its name and a chevron pointing at it, and a short note
  (`in memory`, `flushed`, `sorted run`, `10× L1`, `bottom`). Behind them a
  graph drawn on a canvas: 47 nodes in the levels' bands, each tied to two
  nodes in the level below, plus 56 faint field nodes. Pulses walk from a
  memtable node down to L3, lighting the route. This is an illustration,
  not live query traffic.
- *Right:* the youdaheDB mark; "Your database. Runs on this computer. No
  account needed."; **Cloud · Coming soon**; **Get Started**; Documentation,
  GitHub, Protocol and write-up links; and the local server state with its
  address or error/restart action. There are no fake sign-in controls.

**4. Get Started: the replay.**

| at | what |
|----|------|
| 0–700 ms | the right side fades; the levels and graph slide to the window's centre |
| 700–1,990 ms | surge: every memtable node fires three pulses, 70 ms apart, 170 ms an edge, so the wave lights memtable, L0, L1, L2, L3 in turn |
| 1,990–2,440 ms | compress: the levels close in to the stack (0.45 s), the graph fades |
| 2,440–2,840 ms | the stack vanishes (0.4 s) |
| 2,840–4,840 ms | on black, in white: "Thanks for choosing youdaheDB." / "Build cool shit." (the `i` blurred); held 2 s. It never shows over the stack |

**5. End.** The black fades into the app on the Local project. The **Getting
started** walkthrough opens in the bottom panel (10 steps, the last one opening
the Tutorial screen, Next and Back, with
a blue outline around each part of the window). About 5.1 s from the click.

**Reduced motion** (the OS setting): no reveal, movement or fades. The
black goes straight to the local welcome screen; the graph is one still
frame with a lookup drawn through all five levels. Get Started shows the line at
once, holds 2 s, then opens the app and its in-app walkthrough.

The local path needs no account: **Get Started** runs the bundled database,
and data stays on this computer. Cloud sign-in and hosted projects are not
available yet; the welcome screen says **Cloud coming soon**. Remote
self-hosted projects remain optional and display a plaintext/TLS warning.
If the local server fails, the welcome screen shows the error and a restart,
and so does the app's banner once inside. Links open through the `open_link`
command (`src-tauri/src/intro.rs`), which takes a link's name, not an
address, and opens its fixed `https://` address with the OS's opener.

The welcome screen and intro sequence appear on every launch. **Get Started**
always plays the compress animation, then the stack vanishes and the welcome line shows,
on the first launch and on every one after (there's no first-run flag), before
opening the in-app walkthrough. Use **Replay intro** in ⌘K to
replay the sequence. If the window's scripts never run, the black lifts by
itself after 4 s.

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
cargo tauri build --bundles dmg      # or appimage, msi
```

Output lands in `app/src-tauri/target/release/bundle/`. macOS builds use an
ad-hoc signature: they are not notarized, so macOS may still require you to
approve the app once in Privacy & Security. Releases are signed and notarized
once the Apple secrets are set ([RELEASING.md](../docs/RELEASING.md)).

CI publishes `.dmg` installers for Apple silicon and Intel, an `.AppImage` and
an `.msi` (installed and used once first, `.github/windows-smoke.ps1`) on every `v*` tag through the public GitHub Release.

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


## Release checks

Run these from the repository root with loopback access. The desktop test uses a fresh temporary profile and leaves existing projects alone.

```sh
bash app/scripts/sidecar.sh
cargo test --release --locked --manifest-path app/src-tauri/Cargo.toml -- --include-ignored
cargo test --release --locked --test traverse_wire -- --include-ignored --nocapture
node --test app/scripts/query.test.cjs
```

The paging test inserts 100,000 documents, checks every ID across 100-row pages and verifies 10,000 indexed matches. The desktop test covers project isolation, invalid edits, persistence, traversal and interruption of an editor connection.
