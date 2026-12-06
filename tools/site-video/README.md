# Site videos

Records `web/media/youdahedb-hero.webm` and `web/media/youdahedb-demo.webm` with
Playwright driving the installed Chrome (no browser download).

```sh
cd tools/site-video
npm init -y && PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 npm i playwright-core@1
npx playwright-core install ffmpeg          # Playwright's own small ffmpeg
(cd ../../web && python3 -m http.server 8765) &   # the demo records the live page
node record.js            # or: node record.js hero | demo
```

Output lands in `out/`. The hero is the animation in `hero.html`; the demo is
the real home page with an injected cursor, zooms and captions. Re-record the
demo whenever the page layout changes.
