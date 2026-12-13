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

Full-bleed black, no panels: type, hairlines and the blue do the work. The
five levels and the graph come from one module, `ui/cine.js`, used by both
the intro and Get Started; the flow is `ui/intro.js`. Times are from the
first frame of each state.

**1. Black.** From the first paint the whole window is black (only the
macOS window buttons are drawn by the OS). The server starts in the
background now.

**2. Closed: the layer reveal.**

| at | what |
|----|------|
| 0–400 ms | black |
| 400–1,240 ms | the five levels appear centred in the window, 90 ms apart, top to bottom: `memtable`, `L0`, `L1`, `L2`, `L3` in small mono, each plate opening from its centre (0.62 s) |
| 1,500–2,050 ms | they close in: labels fade, the plates collapse into one tight centred stack (0.55 s) |
| 2,300 ms | the stack opens into state 3 |

A click, Enter, Space or Esc skips straight to state 3.

**3. Opened.** Starts with the stack moving to its place on the left
(0.8 s); the graph fades in (0.9 s) and the right side rises, item by item,
60 ms apart.

- *Left:* the five levels as a centred pyramid of grey hairline plates,
  each with its name and a chevron pointing at it, and a short note
  (`in memory`, `flushed`, `sorted run`, `10× L1`, `bottom`). Behind them a
  graph drawn in code on a canvas: 47 nodes in the levels' bands, each tied
  to two nodes in the level below, plus 56 faint field nodes that fade away
  from the centre (about 100 nodes, cap). Pulses walk an edge path from a
  memtable node down to L3, 300–420 ms an edge, a new one every
  0.65–1.1 s, at most four at once. A node that's hit flashes (a square ring
  opening out, 0.52 s) and lights its level's chevron, name and plate in
  blue for 0.24 s. Static edges are drawn once to an offscreen canvas; each
  frame copies it and draws the pulses. It runs on `requestAnimationFrame`
  and stops while the window is hidden or the screen is gone.
- *Right,* top to bottom: the mark and `youdaheDB`; the heading
  "**Log in.** The links and documentation continue with Google."; **Continue
  with Google**, **Continue with GitHub**, an email and password with **Sign
  in with email** (placeholders, below); **Get Started**, the primary
  button, with "Runs the database on this computer. Nothing is sent
  anywhere."; text links Documentation, GitHub, Protocol and *Building a
  Distributed Database From Scratch*, opened in the system browser; the
  local server line (starting, running with its address, or stopped with
  its error and **Restart server**).
- *Top right:* **? Walkthrough** (or press `?`).

**4. Walkthrough of the opened screen.** Starts by itself 1.1 s after
the screen opens on a first entry, and from **? Walkthrough** any time.
Everything blurs (3 px) and dims; the item of the step stays sharp, with a
1 px blue outline, a blue line with an arrowhead pointing at it, and a
label. Next / Back (or → / ←), `NN / 16`, Esc or **esc leave** to stop;
Finish on the last step returns to the opened screen.

| # | target | label |
|---|--------|-------|
| 1 | memtable level | memtable: New writes land here first, in memory, once the write-ahead log has them. |
| 2 | L0 level | L0: A full memtable is flushed to disk as a sorted table. L0 tables may overlap. |
| 3 | L1 level | L1: Compaction merges L0 into one sorted run with no overlaps. Its size target is 10 MB. |
| 4 | L2 level | L2: The next sorted run, ten times the size of L1. |
| 5 | L3 level | L3: The bottom level, where data settles. It has no size target. |
| 6 | the graph (its nodes' bounds) | The graph: Lookups walking the levels: the memtable first, then L0 down to L3. A drawing, not live traffic. |
| 7 | heading | Heading: Sign-in arrives with youdaheDB Cloud. Nothing here needs an account. |
| 8 | Continue with Google | A placeholder until youdaheDB Cloud. It opens nothing and sends nothing. |
| 9 | Continue with GitHub | A placeholder until youdaheDB Cloud. It opens nothing and sends nothing. |
| 10 | email, password, Sign in with email | Email and password: A placeholder too. The app never reads or keeps what you type here. |
| 11 | Get Started | Runs youdaheDB on this computer and opens the app. No account needed. |
| 12 | Documentation link | youdahedb.dev/docs, in your browser. |
| 13 | GitHub link | The source code, in your browser. |
| 14 | Protocol link | The wire protocol spec, docs/protocol.md, in your browser. |
| 15 | write-up link | Building a Distributed Database From Scratch: how youdaheDB was built. |
| 16 | local server line | The database on this computer, starting in the background. If it fails, the error and a restart show here. |

The label goes on the side of the item with room (right, left, below,
above), the outline and line follow the item on resize.

**5. Get Started: the replay.**

| at | what |
|----|------|
| 0–700 ms | the right side and the walkthrough control fade (0.3 s); the levels and graph slide to the window's centre |
| 700–1,990 ms | surge: every memtable node fires three pulses, 70 ms apart, 170 ms an edge, so the wave lights memtable, L0, L1, L2, L3 in turn |
| 1,990–2,440 ms | the levels close in to the stack (0.45 s), the graph fades |
| 2,440–3,140 ms | the stack zooms through (scale 2.6) and fades (0.7 s) |

**6. End.** From 2,940 ms "Thank you for choosing youdaheDB." and under it,
in mono, "Build cool sh*i*t" with only the `i` blurred (CSS `filter:
blur(1.3px)`, still legible) fade in (0.4 s), hold 1.5 s, then the black
fades (0.3 s) into **the app**, on the Local project, with the **Getting
started** walkthrough in the bottom panel (9 steps, Next and Back, each part
of the window outlined in blue). About 5.1 s from the click.

**Reduced motion** (the OS setting): no reveal, no movement, no fades. The
black goes straight to the opened screen; the graph is one still frame with
one lookup drawn through all five levels, no pulses. The walkthrough is the
same, without transitions. Get Started shows the end line at once, holds
1.5 s, then the app.

**The sign-in options are placeholders until youdaheDB Cloud.** There are
no accounts yet. Google, GitHub and the email fields open no provider page,
send nothing, and keep nothing: there is no `<form>`, the window never reads
the email or password fields (it empties the password on every use and
both on Get Started), and using any of them shows "Accounts come with
youdaheDB Cloud. Until then, Get Started runs youdaheDB on this computer."
Everyone gets in with **Get Started**. Checked in headless Chrome with
`localStorage`, `fetch`, XHR, `sendBeacon`, `WebSocket`, `window.open`,
IndexedDB and `document.cookie` hooked: using all three placeholders with
an address and password typed makes no call and no write; Get Started
writes only `youdahedb.intro.seen`.

If the server fails, the opened screen shows the error and a restart, and
so does the app's banner once inside. Links open through the `open_link`
command (`src-tauri/src/intro.rs`), which takes a link's name, not an
address, and opens its fixed `https://` address with the OS's opener
(`open`, `xdg-open`, `start`).

Get Started writes `intro-seen` to the app-data folder; later launches go
straight to the app. Type **Replay intro** in ⌘K to see the whole flow
again (walkthroughs included), or delete that file to get it back on the
next launch. If the window's scripts never run, the black lifts by itself
after 4 s.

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
