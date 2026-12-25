// DEMO data for the loopback admin preview (ADMIN_DEMO=1 node beta/dev.mjs).
// Fake people at example.com, a believable funnel over ten days, some
// feedback, and a fake Supabase waitlist. Never used by the Worker.
import { hashCode } from "./codes.mjs";

const DAY = 86400;
const names = [
  "ana.lima", "ben.okafor", "chen.wei", "dana.kowalski", "eli.marsh",
  "farah.haddad", "gus.lindqvist", "hana.sato", "ivan.petrov", "jo.mensah",
  "kai.nakamura", "lena.fischer", "riley.park", "omar.aziz", "priya.rao",
  "sam.ortega",
];
const roles = ["Engineer", "Developer", "Student", "Founder", "Researcher", "Engineer", "Developer", "Student"];
const sources = ["GitHub", "X / Twitter", "Reddit", "GitHub", "A friend or coworker", "LinkedIn", "GitHub", "Newsletter",
  "Search", "Reddit", "GitHub", "X / Twitter", "GitHub", "LinkedIn", "Reddit", "Search"];
const projects = [
  "Local-first notes app that syncs over WebRTC",
  "Telemetry store for a fleet of Raspberry Pis",
  "Course project: building a toy LSM tree",
  "Embedded cache for our checkout service",
  "Benchmarking crash recovery against SQLite",
  "Offline inventory for a small bakery",
  "Learning Rust storage internals",
  "Event log for a multiplayer game server",
];
const feedback = [
  [0, "idea", "Would love a way to export a table to CSV straight from the console.", "console", "done"],
  [1, "bug", "The installer opened twice when I double-clicked the DMG. Second window was blank.", "download", "seen"],
  [2, "praise", "kill -9 test held up. Nice work on the WAL.", "console", "new"],
  [0, "bug", "Query tab loses my text when I switch to Traces and back.", "console", "new"],
  [null, "other", "Is there a Linux build planned?", "feedback", "new"],
  [4, "idea", "A dark/light toggle for the docs would help reading at night.", "docs", "done"],
];

// Small deterministic PRNG so the preview looks the same on every start.
function rng(seed) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export async function seedDemo(conn, now = Math.floor(Date.now() / 1000)) {
  const rand = rng(16);
  const jitter = (hours) => Math.floor(rand() * hours * 3600);
  const invited = now - 10 * DAY - 6 * 3600;
  const cutoff = invited - 3600;
  const people = names.map((n, i) => ({
    member: "demo-" + String(i + 1).padStart(2, "0") + "-" + n.replace(".", "-"),
    email: n + "@example.com",
    source: sources[i],
  }));
  const ev = conn.prepare(
    "INSERT INTO beta_events(at,type,member,email,detail) VALUES(?,?,?,?,?)",
  );
  const code = conn.prepare(
    "INSERT INTO beta_codes(hash,member,email,created,revoked) VALUES(?,?,?,?,?)",
  );
  for (const [i, p] of people.entries()) {
    // Riley holds the preview code, so signing in with it shows up live.
    const raw = i === 12 ? "YDB-TEST-TEST-TEST-TEST" : "YDB-DEMO-" + String(i).padStart(4, "0") + "-0000-0000";
    code.run(await hashCode(raw), p.member, p.email, invited, i === 15 ? 1 : 0);
  }
  // Sign-in day per person (0..10 sign in), then survey, download, return.
  const signinDay = [10, 10, 10, 9, 9, 8, 7, 6, 4, 2, 1];
  for (let i = 0; i < 11; i++) {
    const p = people[i];
    let t = now - signinDay[i] * DAY + jitter(8);
    if (i === 9) {
      ev.run(t - 120, "email_start", p.member, p.email, null);
      ev.run(t, "email_verify", p.member, p.email, null);
    } else ev.run(t, "code_signin", p.member, p.email, null);
    if (i < 8) {
      t += 180 + jitter(0.2);
      const role = roles[i];
      ev.run(t, "survey_complete", p.member, p.email, role + " · " + p.source);
      conn
        .prepare("INSERT INTO beta_profiles VALUES(?,?,?,?,?)")
        .run(p.member, role, projects[i], p.source, t);
    }
    if (i < 6) {
      t += 40 + jitter(0.1);
      ev.run(t, "installer_download", p.member, p.email, null);
    }
    if (i === 2 || i === 6) ev.run(t + 900, "logout", p.member, p.email, null);
  }
  // Three come back this week after downloading.
  for (const [i, ago] of [[0, 0.2], [1, 1.4], [3, 3.1]]) {
    const p = people[i];
    ev.run(now - Math.floor(ago * DAY), "code_signin", p.member, p.email, null);
  }
  ev.run(now - 2 * DAY, "installer_download", people[0].member, people[0].email, null);
  // Mistyped and revoked codes; a keyed IP tag, never the code.
  ev.run(now - 9 * DAY, "code_fail", null, null, "malformed ip:3f9a1c0d2e");
  ev.run(now - 9 * DAY + 60, "code_fail", null, null, "unknown ip:3f9a1c0d2e");
  ev.run(now - 5 * DAY, "admin_revoke", people[15].member, people[15].email, null);
  ev.run(now - 4 * DAY, "code_fail", people[15].member, people[15].email, "revoked ip:b27e40a915");
  ev.run(now - 5 * 3600, "code_fail", null, null, "unknown ip:c81d5f3a07");
  for (const [n, [who, kind, message, page, status]] of feedback.entries()) {
    const at = now - (8 - n) * DAY + jitter(10);
    const p = who == null ? null : people[who];
    conn
      .prepare("INSERT INTO beta_feedback(id,created,email,kind,message,page,status) VALUES(?,?,?,?,?,?,?)")
      .run("demo-feedback-" + n, at, p?.email ?? null, kind, message, page, status);
    ev.run(at, "feedback", p?.member ?? null, p?.email ?? null, kind);
  }
  // Two people have the app's download page open right now.
  for (const i of [0, 1])
    conn
      .prepare("INSERT INTO beta_sessions(id,email,member,stage,sent,expires) VALUES(?,?,?,'ready',?,?)")
      .run("demo-session-" + i, people[i].email, people[i].member, now - 3600, now + 20 * 3600);
  // The waitlist: the 16 invited joined before the cutoff, 3 after it.
  const waitlist = people.map((p, i) => ({
    id: p.member,
    email: p.email,
    created_at: new Date((cutoff - (36 - i * 2) * DAY + jitter(20)) * 1000).toISOString(),
    source: p.source,
  }));
  for (const [i, n] of ["tess.moreau", "uma.berg", "vic.adeyemi"].entries())
    waitlist.push({
      id: "demo-late-" + i,
      email: n + "@example.com",
      created_at: new Date((now - (6 - i * 2) * DAY + jitter(20)) * 1000).toISOString(),
      source: ["GitHub", "Reddit", "X / Twitter"][i],
    });
  // Public downloads since the site opened them 24 days ago: a launch spike,
  // then a slow climb. Each day's builds are the version live that day.
  const where = [
    ["US", 30], ["IN", 11], ["DE", 8], ["GB", 7], ["NG", 6], ["CA", 5], ["ET", 4], ["FR", 4], ["BR", 3], ["NL", 3],
    ["JP", 2], ["SE", 2], ["AU", 2], ["PL", 1.5], ["KE", 1.5], ["SG", 1], ["ES", 1], ["XX", 2],
  ];
  const place = () => pick(where, rand);
  for (let d = 0; d < 24; d++) {
    const version = d >= 10 ? "0.1.2" : d >= 2 ? "0.1.3" : "0.1.4";
    const launch = d === 21 ? 3.4 : d === 20 ? 1.9 : 1;
    for (let k = 0, m = Math.round((4 + (24 - d) * 0.45 + rand() * 6) * launch); k < m; k++) {
      const r = rand();
      const platform = r < 0.64 ? "mac-arm" : r < 0.8 ? "mac-intel" : "linux";
      const at = d ? now - d * DAY - jitter(20) : now - jitter(Math.max(0.2, ((now % DAY) / 3600) * 0.9));
      ev.run(at, "download", null, null, platform + " " + version + " " + place());
    }
  }
  return { waitlist, cutoff: cutoff * 1000 };
}

// A fake Cloudflare GraphQL endpoint for the Traffic tab: ~40 countries,
// 60 days of zone traffic with a spike the day the invite emails went out,
// 24 h of detailed requests, and Worker invocations. Answers in the real
// response shapes so the same normalization runs as in production.
const WEIGHTS = {
  US: 30, IN: 12, NG: 8, GB: 7, CA: 6, DE: 5, ET: 5, BR: 4, FR: 3, NL: 3, KE: 2.5,
  SE: 2, AU: 2, JP: 2, ES: 2, IT: 1.5, PL: 1.5, SG: 1.5, MX: 1.5, TR: 1.2, ZA: 1.2,
  GH: 1.2, EG: 1, AR: 1, CH: 1, IE: 1, PK: 1, BD: 1, ID: 1, VN: 1, KR: 1, PH: 0.8,
  UA: 0.8, RO: 0.8, PT: 0.7, NO: 0.6, FI: 0.6, DK: 0.6, CO: 0.6, CL: 0.5, XX: 0.4,
};
const PATHS = [
  ["/", 30], ["/home.js", 14], ["/app.css", 14], ["/download.html", 9], ["/docs.html", 7],
  ["/api/beta/session", 6], ["/api/beta/code", 2], ["/feedback.html", 2], ["/access.html", 3],
  ["/post-write-ahead-log.html", 3], ["/media/hero.mp4", 4], ["/console.html", 2], ["/favicon.svg", 4],
];
function pick(table, r) {
  const total = table.reduce((a, [, w]) => a + w, 0);
  let x = r() * total;
  for (const [k, w] of table) if ((x -= w) < 0) return k;
  return table[0][0];
}
export function fakeCloudflare(now = Math.floor(Date.now() / 1000)) {
  const spike = Math.floor((now - 10 * DAY - 6 * 3600) / DAY); // the invite day
  const countries = Object.entries(WEIGHTS);
  const totalW = countries.reduce((a, [, w]) => a + w, 0);
  function day(d) {
    const r = rng(d);
    const trend = 1 + (d - (spike - 60)) / 90;
    const bump = d === spike ? 4.2 : d === spike + 1 ? 2.1 : d > spike ? 1.3 : 1;
    const weekend = [0, 6].includes(new Date(d * DAY * 1000).getUTCDay()) ? 0.75 : 1;
    const requests = Math.round(420 * trend * bump * weekend * (0.85 + r() * 0.3));
    const countryMap = countries
      .map(([c, w]) => ({
        clientCountryName: c,
        requests: Math.round(((requests * w) / totalW) * (0.6 + r() * 0.8)),
        threats: c === "XX" || r() < 0.03 ? Math.ceil(r() * 3) : 0,
      }))
      .filter((c) => c.requests > 0);
    const sum = countryMap.reduce((a, c) => a + c.requests, 0);
    const s4 = Math.round(sum * (0.035 + r() * 0.02)),
      s5 = Math.round(sum * r() * 0.004),
      s3 = Math.round(sum * 0.06);
    return {
      dimensions: { date: new Date(d * DAY * 1000).toISOString().slice(0, 10) },
      sum: {
        requests: sum,
        pageViews: Math.round(sum * 0.31),
        cachedRequests: Math.round(sum * (0.5 + r() * 0.12)),
        bytes: Math.round(sum * (38000 + r() * 12000)),
        threats: countryMap.reduce((a, c) => a + c.threats, 0),
        countryMap,
        responseStatusMap: [
          { edgeResponseStatus: 200, requests: sum - s3 - s4 - s5 },
          { edgeResponseStatus: 304, requests: s3 },
          { edgeResponseStatus: 404, requests: s4 },
          { edgeResponseStatus: 502, requests: s5 },
        ].filter((s) => s.requests > 0),
      },
      uniq: { uniques: Math.round(sum * (0.16 + r() * 0.05)) },
    };
  }
  return {
    zone: "demo-zone",
    account: "demo-account",
    script: "youdahedb",
    async graphql(query, v) {
      if (query.includes("httpRequests1dGroups")) {
        const from = Math.floor(Date.parse(v.since) / 1000 / DAY);
        const to = Math.floor(now / DAY);
        const rows = [];
        for (let d = from; d <= to; d++) rows.push(day(d));
        return { data: { viewer: { zones: [{ httpRequests1dGroups: rows.slice(0, v.limit) }] } }, errors: null };
      }
      if (query.includes("httpRequestsAdaptiveGroups")) {
        const r = rng(7);
        const until = Date.parse(v.until) / 1000;
        const rows = new Map();
        for (let i = 0; i < 2400; i++) {
          const at = until - Math.floor(r() * DAY);
          const hour = new Date(Math.floor(at / 3600) * 3600 * 1000).toISOString().slice(0, 19) + "Z";
          const c = pick(countries, r);
          const path = pick(PATHS, r);
          const status = path === "/api/beta/session" && r() < 0.5 ? 401 : r() < 0.04 ? 404 : r() < 0.003 ? 502 : r() < 0.05 ? 304 : 200;
          const key = [c, path, status, hour].join("|");
          const row = rows.get(key) ?? {
            count: 0,
            dimensions: { clientCountryName: c, clientRequestPath: path, edgeResponseStatus: status, datetimeHour: hour },
            sum: { visits: 0, edgeResponseBytes: 0 },
          };
          row.count++;
          if (path === "/" || path.endsWith(".html")) row.sum.visits += r() < 0.6 ? 1 : 0;
          row.sum.edgeResponseBytes += 40000;
          rows.set(key, row);
        }
        return { data: { viewer: { zones: [{ httpRequestsAdaptiveGroups: [...rows.values()] }] } }, errors: null };
      }
      if (query.includes("workersInvocationsAdaptive")) {
        const from = Math.floor(Date.parse(v.since) / 1000 / DAY);
        const rows = [];
        for (let d = from; d <= Math.floor(now / DAY); d++) {
          const r = rng(d + 99);
          const requests = Math.round(day(d).sum.requests * 0.12);
          rows.push({
            dimensions: { date: new Date(d * DAY * 1000).toISOString().slice(0, 10) },
            sum: { requests, errors: Math.round(requests * r() * 0.006), subrequests: Math.round(requests * 0.4) },
            quantiles: { cpuTimeP50: 1.1 + r() * 0.6, cpuTimeP99: 6 + r() * 9 },
          });
        }
        return { data: { viewer: { accounts: [{ workersInvocationsAdaptive: rows }] } }, errors: null };
      }
      return { data: null, errors: [{ message: "unknown query" }] };
    },
  };
}

// DEMO download counts for a release asset: apps most, then servers, then SDKs.
function demoCount(tag, name) {
  let seed = 0;
  for (const c of tag + name) seed = (seed * 31 + c.charCodeAt(0)) | 0;
  const r = rng(seed)();
  const base = /\.(dmg|AppImage|msi)$/.test(name) ? 60 : /\.(tar\.gz|zip)$/.test(name) ? 14 : /\.(whl|tgz)$/.test(name) ? 6 : 3;
  const age = { "v0.1.2": 2.2, "v0.1.3": 1.4, "v0.1.4": 0.6 }[tag] ?? 1;
  return Math.round(base * age * (0.5 + r));
}

// Stand-in for npm's and pypistats' download APIs in the preview.
// DL_EXTERNAL=pending answers like a brand-new package, =down like an outage.
export function fakeRegistries(mode = "") {
  return async (url) => {
    await new Promise((r) => setTimeout(r, 30));
    if (mode === "down") throw Error("fake outage");
    if (mode === "pending")
      return url.includes("npmjs.org")
        ? Response.json({ error: "package youdahedb not found" }, { status: 404 })
        : new Response("Not Found", { status: 404 });
    if (url.includes("last-week")) return Response.json({ downloads: 37, start: "", end: "", package: "youdahedb" });
    if (url.includes("last-month")) return Response.json({ downloads: 112, start: "", end: "", package: "youdahedb" });
    if (url.includes("pypistats.org"))
      return Response.json({ data: { last_day: 9, last_week: 64, last_month: 203 }, package: "youdahedb", type: "recent_downloads" });
    return new Response("Not Found", { status: 404 });
  };
}

// Offline stand-ins for GitHub and the MAC_BUILDS KV namespace. Releases are
// the real tags and notes (fixtures/github-releases.json, from `gh release
// view`); each installer is a zero-filled buffer of the real size with a
// label, and SHA256SUMS lists its true hash, so publishing verifies for real.
export async function fakeReleases({ latency = 350 } = {}) {
  const { readFileSync } = await import("node:fs");
  const list = JSON.parse(readFileSync(new URL("fixtures/github-releases.json", import.meta.url), "utf8"));
  const files = new Map();
  const hex = async (b) =>
    Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", b)), (x) => x.toString(16).padStart(2, "0")).join("");
  for (const r of list) {
    const lines = [];
    for (const a of r.assets) {
      if (!a.name.endsWith(".dmg")) continue;
      const bytes = new Uint8Array(a.size);
      bytes.set(new TextEncoder().encode("youdaheDB demo installer " + r.tagName + " " + a.name + "\n"));
      files.set(a.url, bytes);
      lines.push((await hex(bytes)) + "  " + a.name);
    }
    const sums = r.assets.find((a) => a.name === "SHA256SUMS");
    if (sums) files.set(sums.url, new TextEncoder().encode(lines.join("\n") + "\n"));
  }
  const github = {
    calls: 0,
    async list() {
      this.calls++;
      return list.map((r) => ({
        tag_name: r.tagName,
        name: r.name,
        published_at: r.publishedAt,
        prerelease: r.isPrerelease,
        draft: false,
        body: r.body,
        html_url: "https://github.com/Youdahe123/youdaheDB/releases/tag/" + r.tagName,
        assets: r.assets.map((a) => ({ name: a.name, size: a.size, browser_download_url: a.url, download_count: demoCount(r.tagName, a.name) })),
      }));
    },
    async download(url) {
      // A little latency so the progress steps are visible in the preview.
      if (latency) await new Promise((r) => setTimeout(r, latency));
      const f = files.get(url);
      if (!f) throw Error("GitHub answered HTTP 404 for an asset");
      return f;
    },
  };
  const store = new Map();
  const kv = {
    store,
    exists: async (key) => store.has(key),
    put: async (key, bytes) => {
      if (latency) await new Promise((r) => setTimeout(r, latency));
      store.set(key, bytes);
    },
  };
  // The installer that's live today, as migration 0004 seeds it.
  async function seedCurrent(conn) {
    const v14 = list.find((r) => r.tagName === "v0.1.4");
    const asset = v14.assets.find((a) => /aarch64-apple-darwin\.dmg$/.test(a.name));
    const bytes = files.get(asset.url);
    store.set("youdaheDB-0.1.4-arm64.dmg", bytes);
    conn
      .prepare("INSERT INTO beta_releases VALUES(?,?,?,?,?,?,?,?)")
      .run("0.1.4", "v0.1.4", "youdaheDB-0.1.4-arm64.dmg", await hex(bytes), bytes.byteLength, v14.body, Math.floor(Date.parse(v14.publishedAt) / 1000) + 600, "migration");
    conn.prepare("INSERT INTO beta_settings VALUES('current_version','0.1.4')").run();
  }
  return { github, kv, seedCurrent, files };
}

// DEMO uptime history for the status page preview (STATUS_HISTORY=1 node
// beta/dev.mjs): 90 days of rollups with a few bad days, and the raw runs of
// the last 14 days with two short incidents. Fixed pattern, no randomness.
export function seedStatusHistory(conn, now = Math.floor(Date.now() / 1000)) {
  const ids = ["website", "downloads", "database", "release", "pypi", "npm"];
  const day = (s) => new Date(s * 1000).toISOString().slice(0, 10);
  const daily = conn.prepare("INSERT OR REPLACE INTO status_daily(id,day,up,degraded,down) VALUES(?,?,?,?,?)");
  const raw = conn.prepare("INSERT INTO status_checks(at,id,status,latency_ms) VALUES(?,?,?,?)");
  // History starts 70 days ago, so the oldest bars show "no data".
  const bad = { npm: { 9: ["degraded", 34] }, release: { 3: ["down", 3] }, pypi: { 41: ["down", 6] }, database: { 22: ["degraded", 2] } };
  conn.exec("BEGIN");
  for (let ago = 0; ago < 70; ago++) {
    for (const id of ids) {
      const [kind, n] = bad[id]?.[ago] ?? [null, 0];
      const total = ago === 0 ? Math.floor((now % DAY) / 300) + 1 : 288;
      daily.run(id, day(now - ago * DAY), total - n, kind === "degraded" ? n : 0, kind === "down" ? n : 0);
    }
  }
  // Raw runs for the incidents in the last 14 days (rows that weren't up).
  for (const [id, days] of Object.entries(bad))
    for (const [ago, [kind, n]] of Object.entries(days)) {
      if (ago > 14) continue;
      const start = Math.floor((now - ago * DAY) / DAY) * DAY + 13 * 3600;
      for (let i = 0; i < n; i++) raw.run(start + i * 300, id, kind, kind === "down" ? null : 180);
    }
  conn.exec("COMMIT");
}
