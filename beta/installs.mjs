// The homepage counter: GET /api/installs, and the cron step that feeds it.
//
// Website downloads are our own event log, so they are live. pip and npm
// installs come from pypistats and the npm API, which publish one number per
// day. pypistats only keeps about 180 days, so every day we see is saved in
// beta_settings (`installs:pypi`, `installs:npm`) and the all-time count adds
// those up. The endpoint only reads the database: no visitor can make it call
// a registry.
const EVERY = 3600; // seconds between registry reads
const TIMEOUT = 8000; // ms, per registry
const FIRST = "2026-12-18"; // both packages were first published this day
const DAY = /^\d{4}-\d{2}-\d{2}$/;
export const TTL = 30; // seconds, the shared answer

const dayOf = (sec) => new Date(sec * 1000).toISOString().slice(0, 10);

// Each source: the URL to ask, and how to turn its answer into [day, count].
const SOURCES = {
  pypi: {
    url: () => "https://pypistats.org/api/packages/youdahedb/overall?mirrors=false",
    rows: (b) => b.data.filter((r) => r.category === "without_mirrors").map((r) => [r.date, r.downloads]),
  },
  npm: {
    // The npm API covers at most 18 months per call; a year back is plenty,
    // since older days are already saved.
    url: (now) => {
      const back = dayOf(now - 365 * 86400);
      return "https://api.npmjs.org/downloads/range/" + (back > FIRST ? back : FIRST) + ":" + dayOf(now) + "/youdahedb";
    },
    rows: (b) => b.downloads.map((r) => [r.day, r.downloads]),
  },
};

async function saved(db, id) {
  const row = await db.get("SELECT value FROM beta_settings WHERE key=?", "installs:" + id);
  try {
    const v = JSON.parse(row?.value ?? "null");
    return v && typeof v.days === "object" && v.days ? v : null;
  } catch {
    return null;
  }
}

// The cron body. Reads each registry at most once an hour. A failure keeps
// the last saved days and is tried again on the next run. Never throws.
export async function refresh({ db, fetch: get = fetch, now = () => Date.now() }) {
  const sec = Math.floor(now() / 1000);
  await Promise.all(
    Object.entries(SOURCES).map(async ([id, source]) => {
      try {
        const old = await saved(db, id);
        if (old && sec - old.at < EVERY) return;
        const r = await get(source.url(sec), {
          headers: { "User-Agent": "youdahedb-site", Accept: "application/json" },
          signal: AbortSignal.timeout(TIMEOUT),
        });
        if (!r.ok) throw Error("HTTP " + r.status);
        const days = { ...old?.days };
        for (const [day, n] of source.rows(await r.json())) {
          // A day never goes down, so a half-filled answer can't lose installs.
          if (DAY.test(day) && Number.isSafeInteger(n) && n > 0) days[day] = Math.max(days[day] ?? 0, n);
        }
        await db.run(
          "INSERT INTO beta_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
          "installs:" + id,
          JSON.stringify({ at: sec, days }),
        );
      } catch (e) {
        console.error("install count: " + id + " not refreshed:", e?.message ?? e);
      }
    }),
  );
}

export async function counts(db) {
  const [site, pypi, npm] = await Promise.all([
    db.get("SELECT count(*) n FROM beta_events WHERE type IN ('download','installer_download')"),
    saved(db, "pypi"),
    saved(db, "npm"),
  ]);
  const sum = (s) => (s ? Object.values(s.days).reduce((a, n) => a + n, 0) : null);
  const out = { website: site?.n ?? null, pip: sum(pypi), npm: sum(npm) };
  // No total until every part is known: a partial one would jump later.
  const all = Object.values(out);
  return { ...out, total: all.includes(null) ? null : all.reduce((a, n) => a + n, 0) };
}

const headers = {
  "Content-Type": "application/json; charset=utf-8",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};

// services: { db | null, cache: {} (per isolate) }
export async function installs(request, { db, cache = {} }) {
  const reply = (status, body, extra) =>
    new Response(request.method === "HEAD" ? null : JSON.stringify(body), { status, headers: { ...headers, ...extra } });
  if (request.method !== "GET" && request.method !== "HEAD")
    return reply(405, { error: "Method not allowed." }, { Allow: "GET, HEAD", "Cache-Control": "no-store" });
  try {
    if (!cache.value || Date.now() - cache.at >= TTL * 1000) {
      cache.value = await counts(db);
      cache.at = Date.now();
    }
    return reply(200, cache.value, { "Cache-Control": "public, max-age=" + TTL });
  } catch {
    // The last good answer beats none.
    if (cache.value) return reply(200, cache.value, { "Cache-Control": "no-store" });
    return reply(503, { error: "Counts are unavailable." }, { "Cache-Control": "no-store" });
  }
}
