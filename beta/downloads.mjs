// The admin Downloads report: site downloads from the event log (each
// GET /api/download/:platform leaves a `download` row, detail
// "<platform> <version> <country>"), plus registry and GitHub counts fetched
// server-side. Injected services (worker.mjs, dev.mjs, tests):
//   db:      the beta D1 wrapper
//   github:  { list() -> GitHub REST releases } (worker.mjs)
//   fetch:   fetch(url, init) for npm and PyPI stats
//   dlCache: a plain object that holds the external numbers between requests
import { country } from "./traffic.mjs";
import { compare } from "./releases.mjs";

const DAY = 86400;
export const platforms = ["mac-arm", "mac-intel", "linux", "windows"];
export const WINDOWS = [7, 30, 90];
const UA = "youdahedb-admin";
export const TTL = 10 * 60 * 1000;
// A failed source is retried after a minute, not on every 30 s refresh.
export const FAIL_TTL = 60 * 1000;

export function parseDownload(detail) {
  const [platform, version, cc] = String(detail ?? "").split(" ");
  return {
    platform: platforms.includes(platform) ? platform : "other",
    version: version || null,
    country: /^[A-Z][A-Z0-9]$/.test(cc ?? "") && cc !== "XX" ? cc : null,
  };
}
const num = (v) => Number(v) || 0;
const window_ = (value, prev) => ({ value, prev, change: value - prev });

// Site downloads for the report window (7, 30 or 90 days, UTC days).
export async function siteDownloads(db, now, days) {
  const all = async (sql, ...p) => (await db.all(sql, ...p)) ?? [];
  const t = (await db.get(
    `SELECT count(*) n, min(at) first,
       sum(at>=?) d1, sum(at>=? AND at<?) p1,
       sum(at>=?) d7, sum(at>=? AND at<?) p7,
       sum(at>=?) d30, sum(at>=? AND at<?) p30
     FROM beta_events WHERE type='download'`,
    now - DAY, now - 2 * DAY, now - DAY,
    now - 7 * DAY, now - 14 * DAY, now - 7 * DAY,
    now - 30 * DAY, now - 60 * DAY, now - 30 * DAY,
  )) ?? {};
  const totals = {
    allTime: { value: num(t.n), since: t.first ?? null },
    d1: window_(num(t.d1), num(t.p1)),
    d7: window_(num(t.d7), num(t.p7)),
    d30: window_(num(t.d30), num(t.p30)),
  };

  // Splits and the daily series cover whole UTC days, the last one today.
  const first = Math.floor(now / DAY) - days + 1;
  const dates = Array.from({ length: days }, (_, i) => new Date((first + i) * DAY * 1000).toISOString().slice(0, 10));
  const rows = await all(
    "SELECT at/86400 d, detail, count(*) n FROM beta_events WHERE type='download' AND at>=? GROUP BY d, detail",
    first * DAY,
  );
  const series = Object.fromEntries(platforms.map((p) => [p, new Array(days).fill(0)]));
  const plat = new Map(),
    ver = new Map(),
    cty = new Map();
  let total = 0,
    unknown = 0;
  for (const r of rows) {
    const d = parseDownload(r.detail);
    const i = r.d - first;
    if (i < 0 || i >= days) continue;
    total += r.n;
    if (d.platform === "other") (series.other ??= new Array(days).fill(0))[i] += r.n;
    else series[d.platform][i] += r.n;
    plat.set(d.platform, (plat.get(d.platform) ?? 0) + r.n);
    ver.set(d.version ?? "unknown", (ver.get(d.version ?? "unknown") ?? 0) + r.n);
    if (d.country) cty.set(d.country, (cty.get(d.country) ?? 0) + r.n);
    else unknown += r.n;
  }
  const share = (c) => (total ? c / total : 0);
  const byPlatform = [...platforms, ...(plat.has("other") ? ["other"] : [])].map((p) => ({
    platform: p,
    count: plat.get(p) ?? 0,
    share: share(plat.get(p) ?? 0),
  }));
  const byVersion = [...ver]
    .map(([version, count]) => ({ version, count, share: share(count) }))
    .sort((a, b) => (a.version === "unknown") - (b.version === "unknown") || compare(b.version, a.version));
  // The top 10 countries by name, the rest as one row, then unknown.
  const ranked = [...cty]
    .map(([code, count]) => ({ code, name: country(code).name, count }))
    .sort((a, b) => b.count - a.count || a.code.localeCompare(b.code));
  const byCountry = ranked.slice(0, 10).map((c) => ({ ...c, share: share(c.count) }));
  const rest = ranked.slice(10);
  if (rest.length) {
    const count = rest.reduce((a, c) => a + c.count, 0);
    byCountry.push({ code: null, name: "Other countries", count, share: share(count), countries: rest.length, other: true });
  }
  if (unknown) byCountry.push({ code: null, name: "Unknown", count: unknown, share: share(unknown), unknown: true });

  const recent = (
    await all("SELECT at, detail FROM beta_events WHERE type='download' ORDER BY at DESC, id DESC LIMIT 25")
  ).map((r) => {
    const d = parseDownload(r.detail);
    return { at: r.at, platform: d.platform, version: d.version, country: d.country, countryName: d.country ? country(d.country).name : null };
  });
  return {
    now,
    days,
    totals,
    window: { days, total, countries: ranked.length },
    byPlatform,
    byVersion,
    byCountry,
    series: { days: dates, byPlatform: series },
    recent,
  };
}

// ── external numbers ──
// Each source answers {available: true, ...} or {available: false, reason},
// with `pending: true` when the registry just doesn't know the package yet.
const soft = (reason, extra = {}) => ({ available: false, reason, ...extra });

export function assetKind(name) {
  if (/\.(dmg|AppImage|msi)$/i.test(name)) return "app";
  if (/\.(tar\.gz|zip)$/i.test(name)) return "server";
  if (/\.(whl|tgz)$/i.test(name)) return "sdk";
  return null; // checksums and docs
}
async function githubStats(github) {
  if (!github?.list) return soft("GitHub isn't configured.");
  let list;
  try {
    list = await github.list();
  } catch (e) {
    return soft("GitHub didn't answer (" + (e?.message || "network error") + ").");
  }
  if (!Array.isArray(list)) return soft("GitHub answered in an unexpected shape.");
  const releases = list
    .filter((r) => r && !r.draft)
    .map((r) => {
      const row = { tag: String(r.tag_name ?? ""), date: r.published_at ?? null, prerelease: !!r.prerelease, app: 0, server: 0, sdk: 0, total: 0, url: r.html_url ?? null };
      for (const a of r.assets ?? []) {
        const kind = assetKind(String(a?.name ?? ""));
        if (!kind) continue;
        row[kind] += num(a.download_count);
      }
      row.total = row.app + row.server + row.sdk;
      return row;
    })
    .sort((a, b) => String(b.date ?? "").localeCompare(String(a.date ?? "")));
  const sum = (k) => releases.reduce((a, r) => a + r[k], 0);
  return {
    available: true,
    total: sum("total"),
    app: sum("app"),
    server: sum("server"),
    sdk: sum("sdk"),
    releaseCount: releases.length,
    releases: releases.slice(0, 10),
  };
}
async function getJson(fetch, url) {
  const r = await fetch(url, { headers: { "User-Agent": UA, Accept: "application/json" } });
  let body = null;
  try {
    body = await r.json();
  } catch {}
  return { status: r.status, ok: r.ok, body };
}
const notFound = (r) => r.status === 404 || /not found/i.test(String(r.body?.error ?? ""));
async function npmStats(fetch) {
  if (!fetch) return soft("npm isn't configured.");
  try {
    const base = "https://api.npmjs.org/downloads/point/";
    const [week, month] = await Promise.all(["last-week", "last-month"].map((p) => getJson(fetch, base + p + "/youdahedb")));
    if (notFound(week) || notFound(month)) return soft("Stats not available yet. npm counts a new package after a day or two.", { pending: true });
    if (!week.ok || !month.ok) return soft("npm didn't answer (HTTP " + (week.ok ? month.status : week.status) + ").");
    if (!Number.isFinite(week.body?.downloads) || !Number.isFinite(month.body?.downloads)) return soft("npm answered in an unexpected shape.");
    return { available: true, lastWeek: week.body.downloads, lastMonth: month.body.downloads };
  } catch {
    return soft("Couldn't reach the npm stats API.");
  }
}
async function pypiStats(fetch) {
  if (!fetch) return soft("PyPI isn't configured.");
  try {
    const r = await getJson(fetch, "https://pypistats.org/api/packages/youdahedb/recent");
    if (notFound(r)) return soft("Stats not available yet. pypistats counts a new package after a day or two.", { pending: true });
    if (!r.ok) return soft("pypistats didn't answer (HTTP " + r.status + ").");
    const d = r.body?.data;
    if (![d?.last_day, d?.last_week, d?.last_month].every(Number.isFinite)) return soft("pypistats answered in an unexpected shape.");
    return { available: true, lastDay: d.last_day, lastWeek: d.last_week, lastMonth: d.last_month };
  } catch {
    return soft("Couldn't reach the pypistats API.");
  }
}

// One cached answer per source. Concurrent requests share one fetch.
export async function external(services, nowMs = Date.now()) {
  const cache = (services.dlCache ??= {});
  const sources = {
    github: () => githubStats(services.github),
    npm: () => npmStats(services.fetch),
    pypi: () => pypiStats(services.fetch),
  };
  const out = {};
  await Promise.all(
    Object.entries(sources).map(async ([key, get]) => {
      const hit = cache[key];
      if (hit && hit.until > nowMs) {
        out[key] = { ...(await hit.value), fetchedAt: hit.at };
        return;
      }
      const value = get().catch(() => soft("Something went wrong reading this source."));
      cache[key] = { at: Math.floor(nowMs / 1000), until: nowMs + TTL, value };
      const v = await value;
      if (!v.available && !v.pending) cache[key].until = nowMs + FAIL_TTL;
      out[key] = { ...v, fetchedAt: cache[key].at };
    }),
  );
  return out;
}

export async function downloadsReport(services, now, days) {
  const [site, ext] = await Promise.all([siteDownloads(services.db, now, days), external(services, now * 1000)]);
  return { ...site, external: ext };
}
