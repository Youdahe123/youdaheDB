// Private admin API for the beta: read-only reports plus a few actions
// (revoke/restore a code, triage feedback). Every route needs an admin
// session created from the ADMIN_TOKEN secret; without that secret the whole
// surface answers 503 and is never open.
import { capped, digest, record } from "./api.mjs";
import { traffic } from "./traffic.mjs";
import { listReleases, plan, publish, Refused } from "./releases.mjs";
import { downloadsReport, WINDOWS } from "./downloads.mjs";

const TTL = 8 * 3600;
const DAY = 86400;
const encoder = new TextEncoder();
const headers = {
  "Cache-Control": "no-store",
  "X-Robots-Tag": "noindex, nofollow",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};
const json = (data, status = 200, extra = {}) =>
  Response.json(data, { status, headers: { ...headers, ...extra } });
const error = (status, message) => json({ error: message }, status);

export const userTypes = [
  "code_signin",
  "code_fail",
  "email_start",
  "email_verify",
  "survey_complete",
  "installer_download",
  "download",
  "feedback",
  "logout",
];
export const adminTypes = [
  "admin_login",
  "admin_login_fail",
  "admin_logout",
  "admin_revoke",
  "admin_restore",
  "admin_feedback",
  "admin_release",
];
const quote = (list) => list.map((t) => "'" + t + "'").join(",");
// Things a person does. Failures and admin actions don't make anyone active.
const ACTIVE = quote([
  "code_signin",
  "email_start",
  "email_verify",
  "survey_complete",
  "installer_download",
  "feedback",
  "logout",
]);
const SIGNIN = quote(["code_signin", "email_verify"]);
const feedbackKinds = ["bug", "idea", "praise", "other"];
export const platforms = ["mac-arm", "mac-intel", "linux"];
// A public `download` event's detail: "<platform> <version> <country>".
function parseDownload(detail) {
  const [platform, version, country] = String(detail ?? "").split(" ");
  return {
    platform: platforms.includes(platform) ? platform : "other",
    version: version || null,
    country: /^[A-Z][A-Z0-9]$/.test(country ?? "") && country !== "XX" ? country : null,
  };
}
const feedbackStatus = ["new", "seen", "done"];

// Equal-length SHA-256 digests compared without an early exit.
async function same(a, b) {
  const [x, y] = await Promise.all(
    [a, b].map(
      async (v) =>
        new Uint8Array(await crypto.subtle.digest("SHA-256", encoder.encode(v))),
    ),
  );
  let d = 0;
  for (let i = 0; i < x.length; i++) d |= x[i] ^ y[i];
  return d === 0;
}
function random() {
  return Array.from(crypto.getRandomValues(new Uint8Array(32)), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
}
const rate = (num, den) => (den ? num / den : null);
const int = (v, lo, hi, fallback) => {
  const n = Number.parseInt(v, 10);
  return Number.isFinite(n) ? Math.min(hi, Math.max(lo, n)) : fallback;
};
const seconds = (iso) => Math.floor(Date.parse(iso) / 1000);

export async function admin(request, services) {
  try {
    return await route(request, services);
  } catch {
    return error(500, "Something went wrong reading the beta data.");
  }
}

async function route(request, services) {
  const { db, preview } = services;
  const token = services.token;
  if (typeof token !== "string" || !token || (!preview && token.length < 24))
    return error(503, "Admin is disabled. Set the ADMIN_TOKEN secret.");
  const url = new URL(request.url);
  const path = url.pathname.slice("/api/admin/".length);
  const now = Math.floor(Date.now() / 1000);
  const cookie = preview ? "ydb_admin_preview" : "__Host-ydb_admin";
  const fingerprint = await digest("admin|" + token);
  const ipTag = async () =>
    "ip:" + (await digest(token + "|ip|" + services.ip)).slice(0, 10);
  const log = (type, member, email, detail) =>
    record(db, now, type, member, email, detail);
  const all = async (sql, ...p) => (await db.all(sql, ...p)) ?? [];

  let body = {};
  if (request.method === "POST") {
    if (
      request.headers.get("origin") !== url.origin ||
      !request.headers.get("content-type")?.startsWith("application/json")
    )
      return error(403, "Invalid request.");
    const text = await capped(request, 4096);
    if (text === null) return error(413, "Request too large.");
    try {
      body = JSON.parse(text);
    } catch {
      body = null;
    }
    if (!body || typeof body !== "object") return error(400, "Invalid request.");
  } else if (request.method !== "GET") return error(405, "Method not allowed.");

  function setCookie(value, age) {
    return {
      "Set-Cookie":
        cookie +
        "=" +
        value +
        "; Path=/; HttpOnly; SameSite=Strict; Max-Age=" +
        age +
        (preview ? "" : "; Secure"),
    };
  }

  if (request.method === "POST" && path === "login") {
    await db.run("DELETE FROM beta_limits WHERE expires<=?", now);
    const hit = await db.get(
      "INSERT INTO beta_limits VALUES (?,1,?) ON CONFLICT(id) DO UPDATE SET requests=requests+1 RETURNING requests",
      await digest("admin-ip:" + services.ip + 600),
      now + 600,
    );
    if (hit.requests > 5) {
      await log("admin_login_fail", null, null, "limited " + (await ipTag()));
      return error(429, "Too many attempts. Wait 10 minutes and try again.");
    }
    const given = typeof body.token === "string" ? body.token : "";
    if (given.length > 512 || !(await same(given, token))) {
      await log("admin_login_fail", null, null, "wrong " + (await ipTag()));
      return error(401, "That password isn't right.");
    }
    const session = random();
    await db.run("DELETE FROM admin_sessions WHERE expires<=?", now);
    await db.run(
      "INSERT INTO admin_sessions(id,token,created,expires) VALUES(?,?,?,?)",
      await digest(session),
      fingerprint,
      now,
      now + TTL,
    );
    await log("admin_login");
    return json({ expires: now + TTL }, 200, setCookie(session, TTL));
  }

  const raw = request.headers
    .get("cookie")
    ?.split(/;\s*/)
    .find((v) => v.startsWith(cookie + "="))
    ?.slice(cookie.length + 1);
  const id = raw && /^[0-9a-f]{64}$/.test(raw) ? await digest(raw) : "";
  const session = id
    ? await db.get(
        "SELECT expires FROM admin_sessions WHERE id=? AND token=? AND expires>?",
        id,
        fingerprint,
        now,
      )
    : null;

  if (request.method === "POST" && path === "logout") {
    if (id) await db.run("DELETE FROM admin_sessions WHERE id=?", id);
    if (session) await log("admin_logout");
    return json({ ok: true }, 200, setCookie("", 0));
  }
  // The page's first probe: says only whether this browser is signed in.
  if (request.method === "GET" && path === "session")
    return json(session ? { signedIn: true, expires: session.expires, now } : { signedIn: false, now });
  if (!session) return error(401, "Please sign in.");

  if (request.method === "GET") {
    if (path === "overview") return json(await overview());
    if (path === "timeseries")
      return json(await timeseries(int(url.searchParams.get("days"), 1, 90, 30)));
    if (path === "people") return json(await people());
    if (path === "downloads") {
      const days = Number(url.searchParams.get("days"));
      return json(await downloadsReport(services, now, WINDOWS.includes(days) ? days : 30));
    }
    if (path === "releases") return json(await listReleases(services));
    if (path === "traffic")
      return json(await traffic(services.cfAnalytics, url.searchParams.get("days") === "30" ? 30 : 7));
    if (path === "waitlist") {
      const list = await waitlist();
      if (!list) return error(502, "The waitlist (Supabase) is unavailable right now.");
      return json(await waitlistReport(list));
    }
    if (path === "feedback" || path === "events") {
      const r = await (path === "feedback" ? feedback : events)(url.searchParams);
      return r.error ? error(400, r.error) : json(r);
    }
    return error(404, "Unknown route.");
  }

  if (path === "feedback/status") {
    const { id: fid, status } = body;
    if (typeof fid !== "string" || fid.length > 64 || !feedbackStatus.includes(status))
      return error(400, "Pick an item and a status of new, seen or done.");
    const hit = await db.get(
      "UPDATE beta_feedback SET status=? WHERE id=? RETURNING id, email",
      status,
      fid,
    );
    if (!hit) return error(404, "That feedback no longer exists.");
    await log("admin_feedback", null, hit.email, status + " " + fid.slice(0, 8));
    return json({ ok: true, id: fid, status });
  }
  if (path === "releases/publish") {
    let ready;
    try {
      ready = await plan(services, body);
    } catch (e) {
      if (e instanceof Refused) return error(e.status, e.message);
      throw e;
    }
    // Progress streams as one JSON object per line: {step}, then {done} or {error}.
    const { readable, writable } = new TransformStream();
    const out = writable.getWriter();
    const send = (o) => out.write(encoder.encode(JSON.stringify(o) + "\n")).catch(() => {});
    (async () => {
      try {
        const result = await publish(services, ready, (step, extra) => send({ step, ...extra }));
        await log("admin_release", null, null, ready.from.version + " → " + result.current.version);
        await send({ done: true, ...result });
      } catch (e) {
        await send({
          error:
            e instanceof Refused
              ? e.message
              : "Publishing failed (" + (e?.message || "unknown error") + "). Beta users still get v" + ready.from.version + ".",
        });
      } finally {
        await out.close().catch(() => {});
      }
    })();
    return new Response(readable, {
      headers: { ...headers, "Content-Type": "application/x-ndjson; charset=utf-8" },
    });
  }
  if (path === "codes/revoke" || path === "codes/restore") {
    const member = body.member;
    if (typeof member !== "string" || !member || member.length > 100)
      return error(400, "Pick a person.");
    const revoke = path === "codes/revoke";
    const hit = await db.get(
      "UPDATE beta_codes SET revoked=? WHERE member=? RETURNING email",
      revoke ? 1 : 0,
      member,
    );
    if (!hit) return error(404, "No access code for that person.");
    // A revoked code also ends the sessions it already opened.
    if (revoke) await db.run("DELETE FROM beta_sessions WHERE member=?", member);
    await log(revoke ? "admin_revoke" : "admin_restore", member, hit.email);
    return json({ ok: true, member, revoked: revoke });
  }
  return error(404, "Unknown route.");

  async function waitlist() {
    try {
      const rows = await services.waitlist();
      return Array.isArray(rows) ? rows : null;
    } catch {
      return null;
    }
  }

  // First time each member reached a step: sign-in (a finished survey proves
  // one even if it predates the event log) and download.
  async function firsts() {
    const signin = await all(
      `SELECT member, min(at) at FROM (
         SELECT member, at FROM beta_events WHERE type IN (${SIGNIN}) AND member IS NOT NULL
         UNION ALL SELECT member, completed FROM beta_profiles)
       GROUP BY member`,
    );
    const download = await all(
      "SELECT member, min(at) at FROM beta_events WHERE type='installer_download' AND member IS NOT NULL GROUP BY member",
    );
    return { signin, download };
  }

  async function overview() {
    const list = await waitlist();
    const codes = await all("SELECT member, min(created) created FROM beta_codes GROUP BY member");
    const { signin, download } = await firsts();
    const surveyed = (await db.get("SELECT count(*) n FROM beta_profiles")).n;
    const within = (rows, from, to) => rows.filter((r) => r.at >= from && r.at < to).length;
    const count = (rows, from, to) => within(rows.map((r) => ({ at: r.created ?? r.at })), from, to);
    const week = now - 7 * DAY,
      fortnight = now - 14 * DAY;
    async function active(from, to = now + 1) {
      return (
        await db.get(
          `SELECT count(DISTINCT member) n FROM beta_events WHERE member IS NOT NULL AND type IN (${ACTIVE}) AND at>=? AND at<?`,
          from,
          to,
        )
      ).n;
    }
    const funnel = [
      { key: "waitlist", label: "Waitlist", count: list ? list.length : null },
      { key: "invited", label: "Invited", count: codes.length },
      { key: "signedIn", label: "Signed in", count: signin.length },
      { key: "surveyed", label: "Survey done", count: surveyed },
      { key: "downloaded", label: "Downloaded", count: download.length },
    ];
    for (let i = 1; i < funnel.length; i++)
      funnel[i].rate =
        funnel[i - 1].count == null ? null : rate(funnel[i].count, funnel[i - 1].count);
    // Anonymous downloads since the waitlist ended. Not a step of the invite
    // funnel above, so no rate.
    const pub = await all(
      "SELECT detail, count(*) n, sum(at>=?) last, sum(at>=? AND at<?) prev FROM beta_events WHERE type='download' GROUP BY detail",
      week,
      fortnight,
      week,
    );
    const downloads = { total: 0, last: 0, prev: 0, byPlatform: Object.fromEntries(platforms.map((p) => [p, 0])), byCountry: {}, unknownCountry: 0 };
    for (const r of pub) {
      const d = parseDownload(r.detail);
      downloads.total += r.n;
      downloads.last += r.last;
      downloads.prev += r.prev;
      downloads.byPlatform[d.platform] = (downloads.byPlatform[d.platform] ?? 0) + r.n;
      if (d.country) downloads.byCountry[d.country] = (downloads.byCountry[d.country] ?? 0) + r.n;
      else downloads.unknownCountry += r.n;
    }
    funnel.push({ key: "public", label: "Public downloads", count: downloads.total, rate: null, separate: true });
    const fb = await all(
      "SELECT kind, count(*) n, sum(status='new') fresh FROM beta_feedback GROUP BY kind",
    );
    const fbNew = fb.reduce((a, r) => a + r.fresh, 0);
    const fbTimes = await all("SELECT created at FROM beta_feedback WHERE created>=?", fortnight);
    const fails = await db.get(
      "SELECT count(*) n, count(DISTINCT substr(detail, instr(detail, 'ip:'))) sources FROM beta_events WHERE type='code_fail' AND at>=?",
      now - DAY,
    );
    const live = await db.get(
      "SELECT count(*) n FROM beta_sessions WHERE expires>? AND stage IN ('project','ready')",
      now,
    );
    const a7 = await active(week);
    const revoked = await db.get(
      "SELECT count(*) n FROM (SELECT member FROM beta_codes GROUP BY member HAVING min(revoked)=1)",
    );
    return {
      now,
      waitlistAvailable: !!list,
      codes: { issued: codes.length, revoked: revoked.n },
      funnel,
      rates: {
        click: rate(signin.length, codes.length),
        survey: rate(surveyed, signin.length),
        download: rate(download.length, surveyed),
      },
      active: { d1: await active(now - DAY), d7: a7, d30: await active(now - 30 * DAY), live: live.n },
      feedback: {
        total: fb.reduce((a, r) => a + r.n, 0),
        new: fbNew,
        byKind: Object.fromEntries(feedbackKinds.map((k) => [k, fb.find((r) => r.kind === k)?.n ?? 0])),
      },
      codeFails24h: { count: fails.n, sources: fails.sources },
      downloads: {
        ...downloads,
        byCountry: Object.entries(downloads.byCountry)
          .map(([code, n]) => ({ code, n }))
          .sort((a, b) => b.n - a.n || a.code.localeCompare(b.code)),
      },
      // Each KPI with what happened this week and the week before.
      kpi: {
        invited: { value: codes.length, last: count(codes, week, now + 1), prev: count(codes, fortnight, week) },
        clickRate: {
          value: rate(signin.length, codes.length),
          then: rate(
            signin.filter((r) => r.at < week).length,
            codes.filter((r) => r.created < week).length,
          ),
        },
        signedIn: { value: signin.length, last: within(signin, week, now + 1), prev: within(signin, fortnight, week) },
        downloaded: { value: download.length, last: within(download, week, now + 1), prev: within(download, fortnight, week) },
        publicDownloads: { value: downloads.total, last: downloads.last, prev: downloads.prev },
        active7: { value: a7, prev: await active(fortnight, week) },
        feedbackNew: { value: fbNew, last: within(fbTimes, week, now + 1), prev: within(fbTimes, fortnight, week) },
      },
    };
  }

  async function timeseries(days) {
    const first = Math.floor(now / DAY) - days + 1;
    const dates = Array.from({ length: days }, (_, i) =>
      new Date((first + i) * DAY * 1000).toISOString().slice(0, 10),
    );
    const rows = await all(
      "SELECT at/86400 d, type, count(*) n FROM beta_events WHERE at>=? AND substr(type,1,6)<>'admin_' GROUP BY d, type",
      first * DAY,
    );
    const events = {};
    for (const r of rows) {
      if (!userTypes.includes(r.type)) continue;
      (events[r.type] ??= new Array(days).fill(0))[r.d - first] += r.n;
    }
    // Public downloads per day, split by platform.
    const dl = Object.fromEntries(platforms.map((p) => [p, new Array(days).fill(0)]));
    for (const r of await all(
      "SELECT at/86400 d, detail, count(*) n FROM beta_events WHERE type='download' AND at>=? GROUP BY d, detail",
      first * DAY,
    )) {
      const { platform } = parseDownload(r.detail);
      if (dl[platform] && r.d - first < days) dl[platform][r.d - first] += r.n;
    }
    const list = await waitlist();
    let signups = null;
    if (list) {
      signups = { before: 0, total: list.length, bySource: {}, beforeBySource: {} };
      for (const w of list) {
        const at = seconds(w.created_at);
        const d = Math.floor(at / DAY) - first;
        const src = w.source || "Unknown";
        if (!(d >= 0)) {
          signups.before++;
          signups.beforeBySource[src] = (signups.beforeBySource[src] ?? 0) + 1;
          continue;
        }
        if (d >= days) continue;
        (signups.bySource[src] ??= new Array(days).fill(0))[d]++;
      }
    }
    return { days: dates, events, signups, downloads: dl };
  }

  async function people() {
    const base = await all(
      `SELECT c.member, max(c.email) email, min(c.created) invited, min(c.revoked) revoked,
         p.role, p.project, p.source, p.completed
       FROM beta_codes c LEFT JOIN beta_profiles p ON p.member=c.member
       GROUP BY c.member ORDER BY invited, email`,
    );
    const ev = await all(
      `SELECT member,
         min(CASE WHEN type IN (${SIGNIN}) THEN at END) first_signin,
         max(CASE WHEN type IN (${ACTIVE}) THEN at END) last_seen,
         sum(type='installer_download') downloads,
         min(CASE WHEN type='installer_download' THEN at END) first_download,
         sum(type='code_fail') fails
       FROM beta_events WHERE member IS NOT NULL GROUP BY member`,
    );
    const fb = await all(
      "SELECT email, count(*) n FROM beta_feedback WHERE email IS NOT NULL GROUP BY email",
    );
    const byMember = new Map(ev.map((r) => [r.member, r]));
    const byEmail = new Map(fb.map((r) => [r.email, r.n]));
    const rows = base.map((p) => {
      const e = byMember.get(p.member) ?? {};
      const downloads = e.downloads ?? 0;
      // Active: downloaded, then came back (an hour or more later) this week.
      const status =
        downloads && e.last_seen >= now - 7 * DAY && e.last_seen > e.first_download + 3600
          ? "active"
          : downloads
            ? "downloaded"
            : p.completed
              ? "surveyed"
              : e.first_signin
                ? "clicked"
                : "invited";
      return {
        member: p.member,
        email: p.email,
        invited: p.invited,
        code: p.revoked ? "revoked" : "active",
        firstSignin: e.first_signin ?? null,
        lastSeen: e.last_seen ?? null,
        survey: p.completed
          ? { role: p.role, project: p.project, source: p.source, at: p.completed }
          : null,
        downloads,
        feedback: byEmail.get(p.email) ?? 0,
        fails: e.fails ?? 0,
        status,
      };
    });
    return { now, rows };
  }

  async function waitlistReport(list) {
    const cutoff = Math.floor(services.cutoff / 1000);
    const codes = await all("SELECT member, email FROM beta_codes");
    const invites = await all("SELECT member, email FROM beta_invites");
    const members = new Set([...codes, ...invites].map((r) => r.member));
    const emails = new Set([...codes, ...invites].map((r) => r.email?.toLowerCase()));
    const rows = list
      .map((w) => {
        const joined = seconds(w.created_at);
        return {
          email: w.email ?? null,
          source: w.source || "Unknown",
          joined: Number.isFinite(joined) ? joined : null,
          invited: members.has(w.id) || emails.has(w.email?.toLowerCase()),
          beforeCutoff: Number.isFinite(cutoff) && joined <= cutoff,
        };
      })
      .sort((a, b) => (b.joined ?? 0) - (a.joined ?? 0));
    const sources = new Map();
    for (const r of rows) {
      const s = sources.get(r.source) ?? { source: r.source, n: 0, invited: 0 };
      s.n++;
      if (r.invited) s.invited++;
      sources.set(r.source, s);
    }
    return {
      now,
      cutoff: Number.isFinite(cutoff) ? cutoff : null,
      total: rows.length,
      invited: rows.filter((r) => r.invited).length,
      beforeCutoff: rows.filter((r) => r.beforeCutoff).length,
      bySource: [...sources.values()].sort((a, b) => b.n - a.n || a.source.localeCompare(b.source)),
      rows,
    };
  }

  async function feedback(q) {
    const kind = q.get("kind") || "",
      status = q.get("status") || "";
    if ((kind && !feedbackKinds.includes(kind)) || (status && !feedbackStatus.includes(status)))
      return { error: "Unknown filter." };
    const rows = await all(
      `SELECT id, created, email, kind, message, page, status FROM beta_feedback
       WHERE (?='' OR kind=?) AND (?='' OR status=?) ORDER BY created DESC, id LIMIT 500`,
      kind,
      kind,
      status,
      status,
    );
    const counts = await all("SELECT kind, status, count(*) n FROM beta_feedback GROUP BY kind, status");
    return { now, rows, counts };
  }

  async function events(q) {
    const known = [...userTypes, ...adminTypes];
    let types = (q.get("type") || "").split(",").filter(Boolean);
    if (types.includes("admin")) types = [...types.filter((t) => t !== "admin"), ...adminTypes];
    if (types.length > 20 || types.some((t) => !known.includes(t))) return { error: "Unknown type." };
    const limit = int(q.get("limit"), 1, 200, 50);
    // Cursor "at.id" of the last row shown; newest first by time, then id.
    const [bAt, bId] = (q.get("before") || "").split(".").map((v) => int(v, 0, Number.MAX_SAFE_INTEGER, 0));
    const member = (q.get("member") || "").slice(0, 100);
    const where = ["1=1"],
      params = [];
    if (types.length) {
      where.push("type IN (" + types.map(() => "?").join(",") + ")");
      params.push(...types);
    }
    if (member) {
      where.push("member=?");
      params.push(member);
    }
    if (bAt) {
      where.push("(at<? OR (at=? AND id<?))");
      params.push(bAt, bAt, bId || 0);
    }
    const rows = await all(
      `SELECT id, at, type, member, email, detail FROM beta_events WHERE ${where.join(" AND ")} ORDER BY at DESC, id DESC LIMIT ?`,
      ...params,
      limit,
    );
    return { now, rows, more: rows.length === limit };
  }
}
