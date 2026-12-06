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
before committing: the scene-1 zooms target `.lab-trace` and `.lab-grid` and the
`[data-lab=…]` buttons on the live page, so renamed selectors break them.

## What the film shows, and the honesty rule

| Scene | Tag | Source |
|---|---|---|
| The database: write, flush, missing key | Live | the real home page walkthrough |
| IDE: Cargo.toml + main.rs + `cargo run` | Live | output from a real app embedding the crate |
| CLI: put / scan / flush / restart / get | Live | output from `cargo run --release` |
| Agent setup prompt | Live | read from the page's copy button at record time |
| Console pages + Connect API (link, optional no key) | Coming next | design preview, bannered "Not available yet" |
| TCP server with auth, MCP agent memory | Coming next | design preview, bannered "Not available yet" |

Anything not built stays tagged Coming next and bannered. When a feature lands,
replace its preview scene with a real capture and flip the tag to Live, and
update the figcaption in `web/home.html` to match.
