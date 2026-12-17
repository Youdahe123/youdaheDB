// Site traffic for the admin Traffic tab, from the Cloudflare GraphQL
// Analytics API. `cf` is injected (worker.mjs, dev.mjs, tests):
//   { zone, account?, script?, graphql(query, variables) -> parsed JSON body }
// The API token never leaves the Worker; this module only sees graphql().
const TTL = 5 * 60 * 1000;
const DAY = 86400;
const cache = new Map();

class CfError extends Error {}
const readable = (errors) =>
  "Cloudflare: " +
  errors
    .slice(0, 2)
    .map((e) => String(e?.message || "unknown error"))
    .join("; ");

// One GraphQL call, shared for 5 minutes per query and variables. Failures
// are not cached, so the next refresh tries again.
async function cached(cf, query, variables) {
  const key = [cf.zone, cf.account || "", query, JSON.stringify(variables)].join("|");
  const now = Date.now();
  const hit = cache.get(key);
  if (hit && hit.until > now) return hit.value;
  for (const [k, v] of cache) if (v.until <= now) cache.delete(k);
  const value = (async () => {
    let body;
    try {
      body = await cf.graphql(query, variables);
    } catch (e) {
      throw new CfError(
        /^Cloudflare/.test(e?.message) ? e.message : "Couldn't reach the Cloudflare analytics API.",
      );
    }
    if (body?.errors?.length) throw new CfError(readable(body.errors));
    if (!body?.data) throw new CfError("Cloudflare: empty response.");
    return { data: body.data, at: now };
  })();
  cache.set(key, { until: now + TTL, value });
  value.catch(() => cache.delete(key));
  return value;
}
export const _resetTrafficCache = () => cache.clear();

const DAILY = `query Daily($zone: String!, $since: Date!, $limit: Int!) {
  viewer { zones(filter: { zoneTag: $zone }) {
    httpRequests1dGroups(limit: $limit, filter: { date_geq: $since }, orderBy: [date_ASC]) {
      dimensions { date }
      sum { requests pageViews cachedRequests bytes threats
        countryMap { clientCountryName requests threats }
        responseStatusMap { edgeResponseStatus requests } }
      uniq { uniques }
    } } } }`;
const ADAPTIVE = `query Recent($zone: String!, $since: Time!, $until: Time!) {
  viewer { zones(filter: { zoneTag: $zone }) {
    httpRequestsAdaptiveGroups(limit: 10000, filter: { datetime_geq: $since, datetime_lt: $until }) {
      count
      dimensions { clientCountryName clientRequestPath edgeResponseStatus datetimeHour }
      sum { visits edgeResponseBytes }
    } } } }`;
const WORKERS = `query Workers($account: String!, $script: String!, $since: Time!, $until: Time!) {
  viewer { accounts(filter: { accountTag: $account }) {
    workersInvocationsAdaptive(limit: 1000, filter: { scriptName: $script, datetime_geq: $since, datetime_lt: $until }) {
      dimensions { date }
      sum { requests errors subrequests }
      quantiles { cpuTimeP50 cpuTimeP99 }
    } } } }`;

// Cloudflare reports ISO 3166-1 alpha-2 codes in clientCountryName ("US"),
// plus XX (unknown) and T1 (Tor). Accept an English name too, just in case.
const SPECIAL = { XX: "Unknown", T1: "Tor network" };
let regionNames = null,
  byName = null;
function names() {
  if (regionNames !== null) return regionNames;
  try {
    regionNames = new Intl.DisplayNames(["en"], { type: "region" });
  } catch {
    regionNames = false;
  }
  return regionNames;
}
export function country(raw) {
  const s = String(raw ?? "").trim();
  if (/^[A-Za-z][A-Za-z0-9]$/.test(s)) {
    const code = s.toUpperCase();
    if (SPECIAL[code]) return { code, name: SPECIAL[code] };
    let name = code;
    try {
      name = names()?.of(code) || code;
    } catch {}
    return { code, name };
  }
  if (!byName) {
    byName = new Map();
    const dn = names();
    if (dn)
      for (let a = 65; a <= 90; a++)
        for (let b = 65; b <= 90; b++) {
          const code = String.fromCharCode(a, b);
          try {
            const n = dn.of(code);
            if (n && n !== code) byName.set(n.toLowerCase(), code);
          } catch {}
        }
  }
  const code = byName.get(s.toLowerCase());
  return code ? { code, name: s } : { code: "", name: s || "Unknown" };
}
const statusClass = (s) => {
  const c = Math.floor(Number(s) / 100);
  return c >= 1 && c <= 5 ? c + "xx" : "other";
};
// Group the API paths that carry ids or verbs; pages stay as they are.
const pathGroup = (p) => {
  const path = String(p || "/");
  for (const prefix of ["/api/beta/", "/api/admin/", "/media/", "/beta-fonts/"])
    if (path.startsWith(prefix)) return prefix + "*";
  return path.length > 120 ? path.slice(0, 117) + "…" : path;
};
const isoDate = (s) => new Date(s * 1000).toISOString().slice(0, 10);
const blank = (date) => ({
  date,
  requests: 0,
  visitors: 0,
  pageViews: 0,
  cached: 0,
  bytes: 0,
  threats: 0,
  s4xx: 0,
  s5xx: 0,
});
function total(days) {
  const t = days.reduce(
    (a, d) => {
      for (const k of ["requests", "visitors", "pageViews", "cached", "bytes", "threats", "s4xx", "s5xx"]) a[k] += d[k];
      return a;
    },
    { requests: 0, visitors: 0, pageViews: 0, cached: 0, bytes: 0, threats: 0, s4xx: 0, s5xx: 0 },
  );
  t.cacheRatio = t.requests ? t.cached / t.requests : null;
  t.errorRate = t.requests ? (t.s4xx + t.s5xx) / t.requests : null;
  return t;
}

export async function traffic(cf, days = 7, nowMs = Date.now()) {
  if (!cf || !cf.zone || typeof cf.graphql !== "function") return { configured: false };
  const now = Math.floor(nowMs / 1000);
  const today = Math.floor(now / DAY);
  const first = today - days + 1;
  // Five-minute buckets keep the cache keys stable between refreshes.
  const until = Math.floor(now / 300) * 300;
  const notes = [];
  let daily;
  try {
    daily = await cached(cf, DAILY, {
      zone: cf.zone,
      since: isoDate((first - days) * DAY),
      limit: days * 2 + 1,
    });
  } catch (e) {
    return { configured: true, days, error: e instanceof CfError ? e.message : "Couldn't reach the Cloudflare analytics API." };
  }
  const groups = daily.data?.viewer?.zones?.[0]?.httpRequests1dGroups ?? [];
  const byDate = new Map();
  const countries = new Map();
  const statusPeriod = {};
  for (const g of groups) {
    const date = g.dimensions?.date;
    if (!date) continue;
    const d = blank(date);
    const sum = g.sum || {};
    d.requests = sum.requests || 0;
    d.pageViews = sum.pageViews || 0;
    d.cached = sum.cachedRequests || 0;
    d.bytes = sum.bytes || 0;
    d.threats = sum.threats || 0;
    d.visitors = g.uniq?.uniques || 0;
    const inPeriod = Date.parse(date) / 1000 >= first * DAY;
    for (const s of sum.responseStatusMap || []) {
      const c = statusClass(s.edgeResponseStatus);
      if (c === "4xx") d.s4xx += s.requests || 0;
      if (c === "5xx") d.s5xx += s.requests || 0;
      if (inPeriod) statusPeriod[c] = (statusPeriod[c] || 0) + (s.requests || 0);
    }
    if (inPeriod)
      for (const c of sum.countryMap || []) {
        const { code, name } = country(c.clientCountryName);
        const row = countries.get(code || name) ?? { code, name, requests: 0, threats: 0 };
        row.requests += c.requests || 0;
        row.threats += c.threats || 0;
        countries.set(code || name, row);
      }
    byDate.set(date, d);
  }
  const series = (from, n) =>
    Array.from({ length: n }, (_, i) => {
      const date = isoDate((from + i) * DAY);
      return byDate.get(date) ?? blank(date);
    });
  const current = series(first, days);
  const before = series(first - days, days);
  const hasPrev = before.some((d) => byDate.has(d.date));
  let updated = daily.at;

  // The last 24 hours by path, status and country. Free zones may answer with
  // a shorter window or an error; then the daily numbers stand in.
  let source = "daily",
    topPaths = null,
    statusClasses = statusPeriod,
    statusWindow = days + "d",
    countries24h = null,
    coverageHours = null;
  try {
    const recent = await cached(cf, ADAPTIVE, {
      zone: cf.zone,
      since: new Date((until - DAY) * 1000).toISOString(),
      until: new Date(until * 1000).toISOString(),
    });
    const rows = recent.data?.viewer?.zones?.[0]?.httpRequestsAdaptiveGroups ?? [];
    if (rows.length) {
      const paths = new Map(),
        status = {},
        c24 = new Map();
      let earliest = until;
      for (const r of rows) {
        const n = r.count || 0;
        const dim = r.dimensions || {};
        const p = pathGroup(dim.clientRequestPath);
        paths.set(p, (paths.get(p) || 0) + n);
        const sc = statusClass(dim.edgeResponseStatus);
        status[sc] = (status[sc] || 0) + n;
        const { code, name } = country(dim.clientCountryName);
        const row = c24.get(code || name) ?? { code, name, requests: 0, visits: 0 };
        row.requests += n;
        row.visits += r.sum?.visits || 0;
        c24.set(code || name, row);
        const t = Date.parse(dim.datetimeHour) / 1000;
        if (t < earliest) earliest = t;
      }
      source = "adaptive";
      topPaths = [...paths].map(([path, requests]) => ({ path, requests })).sort((a, b) => b.requests - a.requests).slice(0, 12);
      statusClasses = status;
      statusWindow = "24h";
      countries24h = [...c24.values()].sort((a, b) => b.requests - a.requests);
      coverageHours = Math.min(24, Math.ceil((until - earliest) / 3600));
      if (coverageHours < 24) notes.push("Cloudflare returned only the last " + coverageHours + " h of detailed traffic.");
      updated = Math.min(updated, recent.at);
    } else notes.push("No detailed traffic in the last 24 h; paths and status use daily totals.");
  } catch (e) {
    notes.push(
      "Detailed 24 h traffic isn't available" +
        (e instanceof CfError ? " (" + e.message.replace(/^Cloudflare: /, "") + ")" : "") +
        ". Status uses daily totals; top paths need it.",
    );
  }

  // Worker invocations need the account id and Account Analytics: Read.
  let workers = null;
  if (cf.account) {
    try {
      const w = await cached(cf, WORKERS, {
        account: cf.account,
        script: cf.script || "youdahedb",
        since: new Date((until - days * DAY) * 1000).toISOString(),
        until: new Date(until * 1000).toISOString(),
      });
      const rows = w.data?.viewer?.accounts?.[0]?.workersInvocationsAdaptive ?? [];
      if (rows.length) {
        const sum = (k) => rows.reduce((a, r) => a + (r.sum?.[k] || 0), 0);
        const requests = sum("requests");
        workers = {
          requests,
          errors: sum("errors"),
          subrequests: sum("subrequests"),
          errorRate: requests ? sum("errors") / requests : null,
          // Request-weighted median; the worst day's p99.
          cpuP50: requests
            ? rows.reduce((a, r) => a + (r.quantiles?.cpuTimeP50 || 0) * (r.sum?.requests || 0), 0) / requests
            : null,
          cpuP99: Math.max(0, ...rows.map((r) => r.quantiles?.cpuTimeP99 || 0)),
        };
      }
    } catch (e) {
      notes.push("Worker stats unavailable" + (e instanceof CfError ? " (" + e.message.replace(/^Cloudflare: /, "") + ")" : "") + ".");
    }
  }

  const list = [...countries.values()].sort((a, b) => b.requests - a.requests);
  const visits = new Map((countries24h || []).map((c) => [c.code || c.name, c.visits]));
  for (const c of list) if (visits.has(c.code || c.name)) c.visits24h = visits.get(c.code || c.name);
  return {
    configured: true,
    days,
    source,
    updatedAt: new Date(updated).toISOString(),
    coverageHours,
    notes,
    totals: total(current),
    prev: hasPrev ? total(before) : null,
    daily: current,
    countries: list,
    countries24h,
    topPaths,
    statusClasses,
    statusWindow,
    workers,
  };
}
