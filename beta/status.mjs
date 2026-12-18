// Public status: GET /api/status, and the cron that records uptime history.
//
// Each check runs in parallel inside a 4 s budget, and an external call is
// retried once on a network error or a 5xx while budget remains. The whole
// answer is cached for a minute, in the isolate and in the shared Cache API,
// so the page can't be used to hammer GitHub, PyPI or npm. If a fresh run
// fails outright, the last good answer is served marked `stale`. Details are
// short and public: on any exception a check says "unreachable", never the
// error itself.
//
// History: the */5 cron (worker.mjs `scheduled`) calls record(), which writes
// one status_checks row per check plus a status_daily rollup (migration 0005)
// and prunes both to 90 days. /api/status adds 90 daily buckets, a 30-day
// uptime per check, and the incidents of the last 14 days.
import { compare } from "./releases.mjs";
import { overLimit } from "./api.mjs";

export const TTL = 60; // seconds, the shared answer
export const TIMEOUT = 4000; // ms, per check
export const EVERY = 300; // seconds between cron runs
export const DAYS = 90;
export const INCIDENT_DAYS = 14;
export const LIMIT = 60; // requests per IP per minute
const KEEP_GOOD = 24 * 3600; // how long the last good answer can stand in
const RANK = { up: 0, degraded: 1, down: 2 };
const SAFE = /^(?!.*\.\.)[0-9A-Za-z][0-9A-Za-z.-]{0,59}$/;
// The release's own SHA256SUMS download, not the GitHub API: the API allows
// 60 anonymous calls an hour per IP, and cron IPs are shared, so it flaps.
const RELEASE_FILE = "https://github.com/Youdahe123/youdaheDB/releases/download/";
export const NAMES = {
  website: "Website",
  downloads: "Downloads API",
  database: "Database",
  release: "Latest release",
  pypi: "PyPI",
  npm: "npm",
};

const cors = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, HEAD, OPTIONS",
  "Access-Control-Allow-Headers": "Accept, Content-Type",
  "Access-Control-Max-Age": "86400",
};
const base = {
  ...cors,
  "Content-Type": "application/json; charset=utf-8",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};
const worst = (list) => list.reduce((w, s) => (RANK[s] > RANK[w] ? s : w), "up");
const dayOf = (sec) => new Date(sec * 1000).toISOString().slice(0, 10);

class Timeout extends Error {}
function within(ms, work) {
  let timer;
  return Promise.race([
    Promise.resolve().then(work),
    new Promise((_, no) => (timer = setTimeout(() => no(new Timeout()), ms))),
  ]).finally(() => clearTimeout(timer));
}

// Runs one check. `work(deadline)` returns { status, detail }.
async function check(id, work, now) {
  const start = now();
  const deadline = Date.now() + TIMEOUT;
  try {
    const { status, detail, latency = true } = await within(TIMEOUT, () => work(deadline));
    return { id, name: NAMES[id], status, latencyMs: latency ? Math.round(now() - start) : null, detail };
  } catch (e) {
    return {
      id,
      name: NAMES[id],
      status: "down",
      latencyMs: null,
      detail: e instanceof Timeout ? "timed out" : "unreachable",
    };
  }
}

export async function runChecks({ db, fetch: get = fetch, now = () => Date.now() }) {
  // One retry on a network error or a 5xx, if at least 300 ms remain.
  async function request(url, accept, deadline, extra = {}) {
    for (let attempt = 0; ; attempt++) {
      const again = () => attempt === 0 && deadline - Date.now() > 300;
      let r;
      try {
        r = await get(url, {
          ...extra,
          headers: { "User-Agent": "youdahedb-status", Accept: accept },
          signal: AbortSignal.timeout(Math.max(1, deadline - Date.now())),
        });
      } catch (e) {
        if (again()) continue;
        throw e;
      }
      if (r.status >= 500 && again()) continue;
      return r;
    }
  }
  // The current release, read once and shared by the version checks.
  const release = (async () => {
    if (!db) throw Error("no store");
    const row = await db.get(
      "SELECT r.version, r.tag FROM beta_settings s JOIN beta_releases r ON r.version=s.value WHERE s.key='current_version'",
    );
    if (!row) return null;
    return SAFE.test(row.version ?? "") && SAFE.test(row.tag ?? "") ? row : undefined;
  })();
  release.catch(() => {});
  const known = async () => {
    try {
      return (await release) || null;
    } catch {
      return null;
    }
  };
  const registry = (label, url, pick) => async (deadline) => {
    const r = await request(url, "application/json", deadline);
    if (r.status === 404) return { status: "down", detail: "package not found" };
    if (!r.ok) throw Error();
    const v = pick(await r.json());
    if (typeof v !== "string" || !SAFE.test(v)) throw Error();
    const rel = await known();
    if (rel && compare(v, rel.version) < 0)
      return { status: "degraded", detail: label + " on " + v + ", latest release " + rel.version };
    return { status: "up", detail: v };
  };

  const checks = await Promise.all([
    check("website", () => ({ status: "up", detail: "serving", latency: false }), now),
    check(
      "downloads",
      async () => {
        const rel = await release;
        if (rel === null) return { status: "degraded", detail: "no current release set" };
        if (!rel) return { status: "degraded", detail: "current release unreadable" };
        return { status: "up", detail: "serving v" + rel.version };
      },
      now,
    ),
    check(
      "database",
      async () => {
        if (!db) throw Error();
        const start = now();
        const row = await db.get("SELECT 1 AS ok");
        if (row?.ok !== 1) throw Error();
        const ms = Math.round(now() - start);
        return ms > 1500
          ? { status: "degraded", detail: "slow, " + ms + " ms" }
          : { status: "up", detail: "query ok" };
      },
      now,
    ),
    check(
      "release",
      async (deadline) => {
        const rel = await known();
        if (!rel) return { status: "degraded", detail: "no current release to check" };
        // A published release redirects its asset to storage; a missing or
        // draft one is a 404. No body is read.
        const r = await request(RELEASE_FILE + encodeURIComponent(rel.tag) + "/SHA256SUMS", "*/*", deadline, {
          method: "HEAD",
          redirect: "manual",
        });
        if (r.status === 404) return { status: "down", detail: rel.tag + " not on GitHub" };
        if (r.status === 403 || r.status === 429)
          return { status: "degraded", detail: "GitHub rate limit, not checked" };
        if (!(r.ok || (r.status >= 300 && r.status < 400))) throw Error();
        return { status: "up", detail: rel.tag + " published" };
      },
      now,
    ),
    check("pypi", registry("PyPI", "https://pypi.org/pypi/youdahedb/json", (b) => b?.info?.version), now),
    check("npm", registry("npm", "https://registry.npmjs.org/youdahedb", (b) => b?.["dist-tags"]?.latest), now),
  ]);
  const rel = await known();
  return {
    overall: worst(checks.map((c) => c.status)),
    checkedAt: new Date().toISOString(),
    version: rel?.version ?? null,
    checks,
  };
}

// ── history ──

// Daily rollup rows -> per check: 90 buckets (oldest first, empty days as
// zeros) and the 30-day uptime. Degraded counts as available; only down is
// downtime. Uptime is null when there is no data.
export function buckets(rows, nowSec, ids = Object.keys(NAMES)) {
  const days = [];
  for (let i = DAYS - 1; i >= 0; i--) days.push(dayOf(nowSec - i * 86400));
  const out = {};
  for (const id of ids) {
    const have = new Map(rows.filter((r) => r.id === id).map((r) => [r.day, r]));
    const list = days.map((day) => {
      const r = have.get(day);
      return { day, up: r?.up ?? 0, degraded: r?.degraded ?? 0, down: r?.down ?? 0 };
    });
    let ok = 0,
      all = 0;
    for (const d of list.slice(-30)) {
      ok += d.up + d.degraded;
      all += d.up + d.degraded + d.down;
    }
    out[id] = { uptime30d: all ? Math.round((ok / all) * 10000) / 100 : null, days: list };
  }
  return out;
}

// Rows that weren't up, ordered by id then time -> incidents. Runs of the
// same check no more than one missed cron apart are one incident. `end` is
// the next run after the last bad one (which was up, or it would be in the
// run), or null while the latest run is still bad.
export function incidents(rows, nowSec) {
  const gap = 2 * EVERY + 60;
  const out = [];
  let cur = null;
  for (const r of rows) {
    if (cur && cur.id === r.id && r.at - cur.last <= gap) {
      cur.last = r.at;
      cur.statuses.push(r.status);
      continue;
    }
    if (cur) out.push(cur);
    cur = { id: r.id, first: r.at, last: r.at, statuses: [r.status] };
  }
  if (cur) out.push(cur);
  return out
    .map((c) => ({
      id: c.id,
      component: NAMES[c.id] ?? c.id,
      status: worst(c.statuses),
      start: new Date(c.first * 1000).toISOString(),
      end: c.last >= nowSec - gap ? null : new Date((c.last + EVERY) * 1000).toISOString(),
    }))
    .sort((a, b) => (a.start < b.start ? 1 : a.start > b.start ? -1 : 0))
    .slice(0, 50);
}

export async function history(db, nowSec) {
  const daily = await db.all(
    "SELECT id, day, up, degraded, down FROM status_daily WHERE day >= ?",
    dayOf(nowSec - (DAYS - 1) * 86400),
  );
  const bad = await db.all(
    "SELECT id, at, status FROM status_checks WHERE status != 'up' AND at >= ? ORDER BY id, at",
    nowSec - INCIDENT_DAYS * 86400,
  );
  return { perCheck: buckets(daily, nowSec), incidents: incidents(bad, nowSec) };
}

// The cron body: run every check, store one row each, roll up, prune.
// Never throws; returns what it wrote, or null.
export async function record({ db, fetch: get = fetch, now = () => Date.now(), run = runChecks }) {
  try {
    if (!db) return null;
    const result = await run({ db, fetch: get });
    const at = Math.floor(now() / 1000);
    const day = dayOf(at);
    const list = [];
    for (const c of result.checks) {
      if (!Object.hasOwn(RANK, c.status)) continue; // it names a column below
      list.push(["INSERT INTO status_checks(at,id,status,latency_ms) VALUES(?,?,?,?)", at, c.id, c.status, c.latencyMs]);
      list.push([
        "INSERT INTO status_daily(id,day," + c.status + ") VALUES(?,?,1) ON CONFLICT(id,day) DO UPDATE SET " +
          c.status + "=" + c.status + "+1",
        c.id,
        day,
      ]);
    }
    list.push(["DELETE FROM status_checks WHERE at < ?", at - DAYS * 86400]);
    list.push(["DELETE FROM status_daily WHERE day < ?", dayOf(at - (DAYS - 1) * 86400)]);
    await db.batch(list);
    return result;
  } catch (e) {
    console.error("status history: run not recorded:", e?.message ?? e);
    return null;
  }
}

// ── the endpoint ──

// services: { db | null, fetch?, ip?, cache: {} (per isolate),
//   edge?: { get(key) -> string|null, put(key, body, seconds) } (Cache API),
//   run?: runChecks override (dev and tests) }
export async function status(request, services) {
  const reply = (status, body, extra = {}) =>
    new Response(request.method === "HEAD" ? null : body, { status, headers: { ...base, ...extra } });
  if (request.method === "OPTIONS") return new Response(null, { status: 204, headers: cors });
  if (request.method !== "GET" && request.method !== "HEAD")
    return reply(405, JSON.stringify({ error: "Method not allowed." }), { Allow: "GET, HEAD, OPTIONS", "Cache-Control": "no-store" });
  const { db, cache = {}, edge = null, run = runChecks } = services;
  const nowSec = Math.floor(Date.now() / 1000);

  // 60 per IP per minute. A broken limiter never blocks the page.
  if (db && services.ip) {
    let over = false;
    try {
      over = await overLimit(db, "status-ip:" + services.ip, LIMIT, 60, nowSec);
    } catch {}
    if (over)
      return reply(429, JSON.stringify({ error: "Too many requests. Try again in a minute." }), {
        "Retry-After": "60",
        "Cache-Control": "no-store",
      });
  }
  const ok = (body) => reply(200, body, { "Cache-Control": "public, max-age=30" });

  if (cache.value && Date.now() - cache.at < TTL * 1000) return ok(cache.value);
  try {
    const shared = await edge?.get("fresh");
    if (shared) {
      cache.value = shared;
      cache.at = Date.now();
      return ok(shared);
    }
  } catch {}

  cache.pending ??= (async () => {
    try {
      const result = await within(TIMEOUT * 2, () => run(services));
      let hist = null;
      try {
        if (db) hist = await history(db, nowSec);
      } catch {}
      for (const c of result.checks) {
        const h = hist?.perCheck[c.id];
        c.uptime30d = h ? h.uptime30d : null;
        c.days = h ? h.days : [];
      }
      result.incidents = hist ? hist.incidents : [];
      result.history = !!hist;
      result.stale = false;
      const body = JSON.stringify(result);
      cache.value = cache.good = body;
      cache.at = Date.now();
      try {
        await edge?.put("fresh", body, TTL);
        await edge?.put("good", body, KEEP_GOOD);
      } catch {}
      return body;
    } catch {
      // The run itself failed: stand in with the last good answer.
      let good = cache.good;
      try {
        good ??= await edge?.get("good");
      } catch {}
      if (!good) return null;
      return JSON.stringify({ ...JSON.parse(good), stale: true });
    } finally {
      cache.pending = null;
    }
  })();
  const body = await cache.pending;
  if (!body)
    return reply(503, JSON.stringify({ error: "Status is unavailable." }), { "Cache-Control": "no-store" });
  return ok(body);
}
