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

## The film, screen by screen

`film.html` is a self-contained console mock; the cursor clicks stable ids, so
keep them when restyling.

| # | Screen | Clicks / zooms (ids) | Caption |
|---|---|---|---|
| 1 | Title | none | youdaheDB, the database for your app and your agents |
| 2 | Overview | zoom `#card-writes` | Every project opens on its health: reads, durable writes, storage |
| 3 | Table editor | `#nav-tables` → `#btn-insert` → `#f-key` `#f-title` `#f-body` → `#btn-save-row`, zoom `#row-new` | Table editor: browse rows and insert new ones |
| 4 | API keys: create | `#nav-keys` → `#btn-create-key` → `#f-keyname` → `#seg-rw` → `#btn-create-confirm` → `#btn-copy-key` | API keys: a publishable key for browsers, secret keys for servers |
| 5 | API keys: regenerate | `#btn-regen` → `#btn-regen-confirm` | Regenerate a key in one step; the old one stops working |
| 6 | Connect dialog | `#btn-connect` → `#tab-cli` → `#tab-mcp` (zoom `#p-mcp`) → `#tab-prompt` → `#btn-copy-conn` → `#btn-connect-done` | Connect: embed it, use the CLI, or hand it to your agent over MCP |
| 7 | Agent memory | `#nav-memory` → `#f-search`, zoom `#h1`, point `#card-calls` | Agent memory: what your agents remember, searchable and durable |
| 8 | End card | none | Every write saved. Every read in microseconds. |

The console, keys, CLI connect and MCP shown here are the product design, not
shipped yet; the page caption labels the video "Product preview". When a screen
ships, swap its mock for a capture of the real thing.
