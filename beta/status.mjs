// Public status: GET /api/status. Each check runs in parallel with its own
// timeout; the whole answer is cached per isolate for a minute so the page
// can't be used to hammer GitHub, PyPI or npm. Details are short and public:
// on any exception a check says "unreachable", never the error itself.
//
// services: { db (or null), fetch, cache: {} (kept by the caller), now() }
import { compare } from "./releases.mjs";

export const TTL = 60 * 1000;
export const TIMEOUT = 4000;
const RANK = { up: 0, degraded: 1, down: 2 };
const SAFE = /^(?!.*\.\.)[0-9A-Za-z][0-9A-Za-z.-]{0,59}$/;
const REPO = "https://api.github.com/repos/Youdahe123/youdaheDB/releases/tags/";

const headers = {
  "Content-Type": "application/json; charset=utf-8",
  "Cache-Control": "no-store",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};

class Timeout extends Error {}
function within(ms, work) {
  let timer;
  return Promise.race([
    Promise.resolve().then(work),
    new Promise((_, no) => (timer = setTimeout(() => no(new Timeout()), ms))),
  ]).finally(() => clearTimeout(timer));
}

// Runs one check. `work` returns { status, detail }; latency is measured here.
async function check(id, name, work, now) {
  const start = now();
  try {
    const { status, detail, latency = true } = await within(TIMEOUT, work);
    return { id, name, status, latencyMs: latency ? Math.round(now() - start) : null, detail };
  } catch (e) {
    return {
      id,
      name,
      status: "down",
      latencyMs: null,
      detail: e instanceof Timeout ? "timed out" : "unreachable",
    };
  }
}

export async function runChecks({ db, fetch: get = fetch, now = () => Date.now() }) {
  const ua = { "User-Agent": "youdahedb-status" };
  const fetchJson = (url, accept = "application/json") =>
    get(url, { headers: { ...ua, Accept: accept }, signal: AbortSignal.timeout?.(TIMEOUT) });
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
  const registry = (label, url, pick) => async () => {
    const r = await fetchJson(url);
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
    check("website", "Website", () => ({ status: "up", detail: "serving", latency: false }), now),
    check(
      "downloads",
      "Downloads API",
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
      "Database",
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
      "Latest release",
      async () => {
        const rel = await known();
        if (!rel) return { status: "degraded", detail: "no current release to check" };
        const r = await fetchJson(REPO + encodeURIComponent(rel.tag), "application/vnd.github+json");
        if (r.status === 404) return { status: "down", detail: rel.tag + " not on GitHub" };
        if (r.status === 403 || r.status === 429)
          return { status: "degraded", detail: "GitHub rate limit, not checked" };
        if (!r.ok) throw Error();
        const body = await r.json();
        if (body?.draft) return { status: "degraded", detail: rel.tag + " is a draft" };
        return { status: "up", detail: rel.tag + " published" };
      },
      now,
    ),
    check("pypi", "PyPI", registry("PyPI", "https://pypi.org/pypi/youdahedb/json", (b) => b?.info?.version), now),
    check(
      "npm",
      "npm",
      registry("npm", "https://registry.npmjs.org/youdahedb", (b) => b?.["dist-tags"]?.latest),
      now,
    ),
  ]);
  const rel = await known();
  return {
    overall: checks.reduce((w, c) => (RANK[c.status] > RANK[w] ? c.status : w), "up"),
    checkedAt: new Date().toISOString(),
    version: rel?.version ?? null,
    checks,
  };
}

// Serves the cached result while it is fresh; concurrent misses share one run.
export async function status(request, services) {
  if (request.method !== "GET" && request.method !== "HEAD")
    return new Response(JSON.stringify({ error: "Method not allowed." }), {
      status: 405,
      headers: { ...headers, Allow: "GET, HEAD" },
    });
  const cache = services.cache ?? {};
  const now = Date.now();
  let body;
  try {
    if (cache.value && now - cache.at < TTL) body = cache.value;
    else {
      cache.pending ??= runChecks(services)
        .then((v) => {
          cache.value = JSON.stringify(v);
          cache.at = Date.now();
          return cache.value;
        })
        .finally(() => (cache.pending = null));
      body = await cache.pending;
    }
  } catch {
    return new Response(JSON.stringify({ error: "Status is unavailable." }), { status: 503, headers });
  }
  return new Response(request.method === "HEAD" ? null : body, { status: 200, headers });
}
