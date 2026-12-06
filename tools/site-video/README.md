# Site demo video

`web/home.html` has exactly one video, under the hero:
`web/media/youdahedb-demo.webm` (poster `youdahedb-demo.png`). It is recorded
from `film.html` with Playwright driving the installed Chrome.

## Re-record (do this whenever the home page layout changes)

```sh
cd tools/site-video
npm init -y && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm i playwright-core@1
npx playwright-core install ffmpeg      # Playwright's small ffmpeg
node record.js                          # serves the repo root itself on :8766
FF=~/Library/Caches/ms-playwright/ffmpeg-*/ffmpeg-mac
cp out/youdahedb-demo.webm ../../web/media/
$FF -y -ss 2 -i out/youdahedb-demo.webm -frames:v 1 ../../web/media/youdahedb-demo.png
```

Check a few frames (`$FF -ss <sec> -i out/youdahedb-demo.webm -frames:v 1 f.png`)
before committing.

## The film, scene by scene (74 s)

| # | Scene | What it shows |
|---|---|---|
| 1 | Intro | "Most apps talk to their database over a network. youdaheDB lives inside yours." |
| 2 | Logo | name types in; "The embedded database that never loses a write." |
| 3 | Five layers | isometric stack, then each plate lights up with a panel: write-ahead log, memtable, immutable files, bloom filters + sparse index, manifest |
| 4 | Crash | 25 kill -9 runs: 10,533 acknowledged, 10,533 recovered, 0 lost; 8,212 of 8,212 corrupted files caught |
| 5 | vs Redis / Supabase | what OK means, crash after OK, read cost, servers to run, data bigger than RAM |
| 6 | Latency | 2 µs in-process read vs a >= 100 µs network round trip, to scale |
| 7 | End card | tagline, youdahedb.dev, GitHub |

## Where the numbers come from

- Crash and corruption: `web/crash-results.js` (25 release runs of `tests/crash_recovery.rs`).
- 2 µs read: `cargo run --release --bin bench -- --ops 100000 --keys 10000 --read-pct 90`, read p50 (2.0 µs on 2026-12-06). Rerun and update `film.html` if it moves.
- Redis: with AOF on, the default `appendfsync everysec` can lose up to a second of acknowledged writes on a crash; the dataset is held in memory.
- Supabase: hosted Postgres; durable on commit, every query is a network round trip.
- ">= 100 µs" is a conservative same-datacenter round trip, before any server work.

Keep comparisons to documented defaults, and don't add rows the other systems would dispute.
