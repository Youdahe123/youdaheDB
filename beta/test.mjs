import test, { mock } from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { beta } from "./api.mjs";
import { admin } from "./admin.mjs";
import { traffic, country } from "./traffic.mjs";
import { fakeReleases } from "./demo.mjs";
import { FALLBACK } from "./releases.mjs";
import { canonicalCode, hashCode } from "./codes.mjs";
import { download } from "./download.mjs";
import { status, record, buckets, incidents, runChecks } from "./status.mjs";
import worker from "./worker.mjs";

// Some tests seed events hours or minutes apart and expect one UTC day, so the
// clock stands at noon: they failed when run near midnight.
mock.timers.enable({ apis: ["Date"], now: new Date().setUTCHours(12, 0, 0, 0) });

// `trip`: wait a macrotask before each query, like a D1 round trip, so
// parallel requests interleave between statements.
function fixture({ trip = false } = {}) {
  const wait = () => (trip ? new Promise((r) => setTimeout(r, 5)) : null);
  const sql = new DatabaseSync(":memory:");
  sql.exec(readFileSync(new URL("schema.sql", import.meta.url), "utf8"));
  const sent = [];
  const services = {
    db: {
      get: async (s, ...p) => (await wait(), sql.prepare(s).get(...p)),
      run: async (s, ...p) => (await wait(), sql.prepare(s).run(...p)),
      all: async (s, ...p) => (await wait(), sql.prepare(s).all(...p)),
      batch: async (list) => {
        await wait();
        sql.exec("BEGIN");
        try {
          for (const [s, ...p] of list) sql.prepare(s).run(...p);
          sql.exec("COMMIT");
        } catch (e) {
          sql.exec("ROLLBACK");
          throw e;
        }
      },
    },
    secret: crypto.randomUUID(),
    ip: "local",
    member: async (email) =>
      email === "tester@example.org" ? "invited" : null,
    deliver: (email, code) => sent.push({ email, code }),
    installer: async () => new Uint8Array([4, 2]),
  };
  let cookie = "";
  async function call(path, data, origin = "https://test.invalid") {
    const r = await beta(
      new Request("https://test.invalid/api/beta/" + path, {
        method: data ? "POST" : "GET",
        headers: { origin, cookie, "Content-Type": "application/json" },
        body: JSON.stringify(data),
      }),
      services,
    );
    if (r.headers.has("set-cookie"))
      cookie = r.headers.get("set-cookie").split(";")[0];
    return r;
  }
  return { call, sent, sql, services };
}
const email = "tester@example.org";
const profile = { role: "Engineer", project: "Local notes", source: "GitHub" };
test("membership, single use, onboarding, return visit and logout", async () => {
  const { call, sent, sql } = fixture();
  assert.equal((await call("installer")).status, 401);
  assert.equal(
    (await call("start", { email }, "https://other.invalid")).status,
    403,
  );
  const challenge = await call("start", { email });
  assert.match(
    challenge.headers.get("set-cookie"),
    /HttpOnly; SameSite=Strict; Max-Age=600; Secure/,
  );
  assert.equal((await challenge.json()).code, undefined);
  assert.equal((await call("start", { email })).status, 429);
  assert.equal((await call("complete", profile)).status, 401);
  const auth = await Promise.all([
    call("verify", sent[0]),
    call("verify", sent[0]),
  ]);
  assert.equal(auth.filter((r) => r.ok).length, 1);
  assert.equal((await call("installer")).status, 401);
  assert.equal(
    (await call("complete", { ...profile, project: " " })).status,
    400,
  );
  assert.equal((await call("complete", profile)).status, 200);
  assert.equal((await call("installer")).status, 200);
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_profiles").get().n, 1);
  await call("logout", {});
  assert.equal((await call("installer")).status, 401);
  sql.exec("DELETE FROM beta_limits");
  await call("start", { email });
  assert.equal((await (await call("verify", sent[1])).json()).step, "ready");
});
test("ineligible, expired and exhausted challenges cannot create sessions", async () => {
  const { call, sent, sql } = fixture();
  await call("start", { email: "not-invited@example.org" });
  assert.equal(sent.length, 0);
  await call("start", { email });
  const wrong = sent[0].code === "000000" ? "999999" : "000000";
  for (let n = 0; n < 5; n++)
    assert.equal((await call("verify", { code: wrong })).status, 400);
  assert.equal((await call("verify", sent[0])).status, 400);
  sql.exec("DELETE FROM beta_limits");
  await call("start", { email });
  sql.exec("UPDATE beta_sessions SET expires=0");
  assert.equal((await call("verify", sent[1])).status, 401);
  assert.equal((await call("installer")).status, 401);
});

test("parallel guesses can't beat the 5-attempt cap", async () => {
  const { call, sent } = fixture({ trip: true });
  await call("start", { email });
  const right = sent[0].code;
  const guesses = [];
  for (let n = 0; guesses.length < 49; n++) {
    const c = String(n).padStart(6, "0");
    if (c !== right) guesses.push({ code: c });
  }
  guesses.push(sent[0]); // the right code, sent as the 50th parallel guess
  const r = await Promise.all(guesses.map((g) => call("verify", g)));
  assert.equal(r.filter((x) => x.ok).length, 0);
  assert.equal((await call("verify", sent[0])).status, 400);
});
test("a chunked body past 4 KiB is refused", async () => {
  const { sent } = fixture();
  const big = new TextEncoder().encode(JSON.stringify({ email: "x".repeat(1 << 20) }));
  const body = new ReadableStream({
    start(c) {
      for (let i = 0; i < big.length; i += 1024) c.enqueue(big.slice(i, i + 1024));
      c.close();
    },
  });
  const r = await beta(
    new Request("https://test.invalid/api/beta/start", {
      method: "POST",
      headers: { origin: "https://test.invalid", "Content-Type": "application/json" },
      body,
      duplex: "half",
    }),
    { db: { get() {}, run() {} }, secret: "s", ip: "x", member: async () => null, deliver() {}, installer: async () => null },
  );
  assert.equal(r.status, 413);
  assert.equal(sent.length, 0);
});

const accessCode = "YDB-7K3M-9QXR-2HTV-AB4C";
async function grant(sql, code = accessCode, member = "coded") {
  sql
    .prepare("INSERT INTO beta_codes(hash,member,email,created) VALUES(?,?,?,0)")
    .run(await hashCode(code), member, member + "@example.org");
}
test("canonical codes fold case, separators and look-alikes", async () => {
  assert.equal(canonicalCode("ydb-abcd efgh-jkmn-pqrs"), "ABCDEFGHJKMNPQRS");
  assert.equal(canonicalCode("YDB-OOII-LLOO-0000-1111"), "00111100" + "00001111");
  assert.equal(canonicalCode("YDB-UUUU-AAAA-AAAA-AAAA"), "");
  assert.equal(canonicalCode("YDB-AAAA-AAAA-AAAA"), "");
  assert.equal(canonicalCode(42), "");
  assert.match(await hashCode(accessCode), /^[0-9a-f]{64}$/);
  assert.equal(await hashCode("nope"), "");
});
test("an access code signs in, onboards and downloads", async () => {
  const { call, sql } = fixture();
  await grant(sql);
  const r = await call("code", { code: accessCode });
  assert.equal(r.status, 200);
  assert.match(r.headers.get("set-cookie"), /HttpOnly; SameSite=Strict; Max-Age=86400; Secure/);
  assert.equal((await r.json()).step, "project");
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_sessions").get().n, 1);
  // A code session is never a challenge.
  assert.equal((await call("verify", { code: "123456" })).status, 400);
  assert.equal((await (await call("session")).json()).step, "project");
  assert.equal((await call("installer")).status, 401);
  assert.equal((await call("complete", profile)).status, 200);
  assert.equal((await call("installer")).status, 200);
  // Signing in again replaces the old session and skips the survey.
  const again = await call("code", { code: accessCode });
  assert.equal((await again.json()).step, "ready");
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_sessions").get().n, 1);
  assert.equal((await call("installer")).status, 200);
});
test("access codes tolerate case, spacing and O/0", async () => {
  const { call, sql } = fixture();
  await grant(sql, "YDB-0000-1111-ABCD-EFGH");
  for (const code of [
    "ydb-0000-1111-abcd-efgh",
    "  YDB 0000 1111 ABCD EFGH ",
    "0000-1111-ABCD-EFGH",
    "YDB-OOOO-IlLi-ABCD-EFGH",
    "ydb0000iiiiabcdefgh",
  ])
    assert.equal((await call("code", { code })).status, 200, code);
});
test("wrong, revoked and malformed codes look the same; IPs are capped", async () => {
  const { call, sql } = fixture();
  await grant(sql);
  await grant(sql, "YDB-REVO-KED0-0000-0000", "gone");
  sql.exec("UPDATE beta_codes SET revoked=1 WHERE member='gone'");
  const bodies = [];
  for (const code of ["YDB-7K3M-9QXR-2HTV-AB4D", "YDB-REVO-KED0-0000-0000", "YDB-UUUU", 12, undefined]) {
    const r = await call("code", { code });
    assert.equal(r.status, 400);
    bodies.push(await r.text());
  }
  assert.equal(new Set(bodies).size, 1);
  assert.match(bodies[0], /That access code isn't valid\./);
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_sessions").get().n, 0);
  assert.equal((await call("code", { code: accessCode }, "https://other.invalid")).status, 403);
  for (let n = 5; n < 20; n++) await call("code", { code: "wrong" });
  assert.equal((await call("code", { code: accessCode })).status, 429);
});
test("feedback is stored, validated and rate limited", async () => {
  const { call, sql } = fixture();
  const ok = await call("feedback", { kind: "idea", message: " More disks ", page: "download" });
  assert.deepEqual(await ok.json(), { ok: true });
  let row = sql.prepare("SELECT * FROM beta_feedback").get();
  assert.equal(row.kind, "idea");
  assert.equal(row.message, "More disks");
  assert.equal(row.email, null);
  assert.equal(row.page, "download");
  assert.equal((await call("feedback", { kind: "rant", message: "x" })).status, 400);
  assert.equal((await call("feedback", { kind: "bug", message: "  " })).status, 400);
  assert.equal((await call("feedback", { kind: "bug", message: "x".repeat(2001) })).status, 400);
  assert.equal((await call("feedback", { kind: "bug", message: "x", email: "nope" })).status, 400);
  assert.equal((await call("feedback", { kind: "bug", message: "x".repeat(5000) })).status, 413);
  // A signed-in session lends its email; an explicit one wins.
  await grant(sql);
  await call("code", { code: accessCode });
  await call("feedback", { kind: "bug", message: "signed in" });
  await call("feedback", { kind: "praise", message: "given", email: "Me@Example.org" });
  row = sql.prepare("SELECT email FROM beta_feedback WHERE message='signed in'").get();
  assert.equal(row.email, "coded@example.org");
  row = sql.prepare("SELECT email FROM beta_feedback WHERE message='given'").get();
  assert.equal(row.email, "me@example.org");
  // 7 requests so far reached the limiter (the 413 never did).
  for (const n of [8, 9, 10])
    assert.equal((await call("feedback", { kind: "other", message: "" + n })).status, 200);
  assert.equal((await call("feedback", { kind: "other", message: "11" })).status, 429);
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_feedback").get().n, 6);
});

// ── admin ──
const adminToken = "a".repeat(20) + "-admin-test-token";
function console_(services, extra = {}) {
  const s = {
    ...services,
    token: adminToken,
    cutoff: Date.parse("2026-12-14T19:23:59Z"),
    waitlist: async () => [],
    ...extra,
  };
  let cookie = "";
  async function call(path, data, origin = "https://test.invalid") {
    const r = await admin(
      new Request("https://test.invalid/api/admin/" + path, {
        method: data ? "POST" : "GET",
        headers: { origin, cookie, "Content-Type": "application/json" },
        body: data ? JSON.stringify(data) : undefined,
      }),
      s,
    );
    if (r.headers.has("set-cookie"))
      cookie = r.headers.get("set-cookie").split(";")[0];
    return r;
  }
  return { call, services: s, login: () => call("login", { token: adminToken }) };
}
const event = (sql, at, type, member, email = member + "@example.com", detail = null) =>
  sql
    .prepare("INSERT INTO beta_events(at,type,member,email,detail) VALUES(?,?,?,?,?)")
    .run(at, type, member, email, detail);

test("admin is closed without a token and without a session", async () => {
  const { services } = fixture();
  for (const token of [undefined, ""]) {
    const { call } = console_(services, { token });
    assert.equal((await call("overview")).status, 503);
    assert.equal((await call("login", { token: "short" })).status, 503);
  }
  const { call } = console_(services);
  assert.deepEqual(Object.keys(await (await call("session")).json()), ["signedIn", "now"]);
  for (const path of ["overview", "people", "waitlist", "feedback", "events", "timeseries", "traffic"]) {
    const r = await call(path);
    assert.equal(r.status, 401, path);
    assert.equal(r.headers.get("cache-control"), "no-store");
    assert.match(r.headers.get("x-robots-tag"), /noindex/);
  }
  assert.equal((await call("codes/revoke", { member: "x" })).status, 401);
  assert.equal((await call("feedback/status", { id: "x", status: "done" })).status, 401);
  // A forged cookie of the right shape is still no session.
  const forged = await admin(
    new Request("https://test.invalid/api/admin/overview", {
      headers: { cookie: "__Host-ydb_admin=" + "0".repeat(64) },
    }),
    console_(services).services,
  );
  assert.equal(forged.status, 401);
});

test("admin login: wrong tokens are rate limited, a right one opens a session", async () => {
  const { services, sql } = fixture();
  const { call, login } = console_(services);
  assert.equal((await call("login", { token: adminToken }, "https://other.invalid")).status, 403);
  for (let n = 0; n < 5; n++)
    assert.equal((await call("login", { token: "wrong-" + n })).status, 401);
  assert.equal((await login()).status, 429);
  const fails = sql.prepare("SELECT detail FROM beta_events WHERE type='admin_login_fail'").all();
  assert.equal(fails.length, 6);
  assert.ok(fails.every((f) => /^(wrong|limited) ip:[0-9a-f]{10}$/.test(f.detail)));
  sql.exec("DELETE FROM beta_limits");
  const r = await login();
  assert.equal(r.status, 200);
  assert.match(
    r.headers.get("set-cookie"),
    /^__Host-ydb_admin=[0-9a-f]{64}; Path=\/; HttpOnly; SameSite=Strict; Max-Age=28800; Secure$/,
  );
  const stored = sql.prepare("SELECT * FROM admin_sessions").get();
  assert.equal(stored.expires - stored.created, 28800);
  assert.ok(!r.headers.get("set-cookie").includes(stored.id));
  assert.equal((await call("overview")).status, 200);
  assert.equal((await (await call("session")).json()).signedIn, true);
  // Rotating ADMIN_TOKEN ends every session.
  const rotated = await admin(
    new Request("https://test.invalid/api/admin/session", {
      headers: { cookie: r.headers.get("set-cookie").split(";")[0] },
    }),
    { ...console_(services).services, token: "b".repeat(40) },
  );
  assert.equal((await rotated.json()).signedIn, false);
  assert.equal((await call("logout", {})).status, 200);
  assert.equal((await call("overview")).status, 401);
  assert.equal(sql.prepare("SELECT count(*) n FROM admin_sessions").get().n, 0);
});

test("overview numbers on a seeded cohort", async () => {
  const { services, sql } = fixture();
  const now = Math.floor(Date.now() / 1000),
    day = 86400;
  for (const [i, m] of ["p1", "p2", "p3", "p4"].entries())
    sql
      .prepare("INSERT INTO beta_codes(hash,member,email,created) VALUES(?,?,?,?)")
      .run("h" + i, m, m + "@example.com", now - 10 * day);
  // p1: signs in, surveys, downloads, comes back today. p2: signs in 20 days
  // ago and stops. p3 and p4: nothing but a failed code.
  event(sql, now - 9 * day, "code_signin", "p1");
  event(sql, now - 9 * day, "survey_complete", "p1");
  event(sql, now - 9 * day, "installer_download", "p1");
  event(sql, now - 3600, "code_signin", "p1");
  event(sql, now - 20 * day, "email_verify", "p2");
  event(sql, now - 60, "code_fail", "p3", null, "revoked ip:0123456789");
  event(sql, now - 60, "admin_revoke", "p4");
  // Public downloads: anonymous, three this week and one the week before.
  event(sql, now - 120, "download", null, null, "mac-arm 0.1.4 US");
  event(sql, now - 2 * day, "download", null, null, "mac-arm 0.1.4 DE");
  event(sql, now - 3 * day, "download", null, null, "linux 0.1.4 XX");
  event(sql, now - 10 * day, "download", null, null, "mac-intel 0.1.3 US");
  sql.prepare("INSERT INTO beta_profiles VALUES('p1','Engineer','x','GitHub',?)").run(now - 9 * day);
  sql
    .prepare("INSERT INTO beta_sessions(id,email,member,stage,sent,expires) VALUES('s','p1@example.com','p1','ready',?,?)")
    .run(now, now + 100);
  sql.prepare("INSERT INTO beta_feedback(id,created,kind,message) VALUES('f1',?,'bug','x'),('f2',?,'idea','y')").run(now, now);
  sql.exec("UPDATE beta_feedback SET status='done' WHERE id='f2'");
  const list = Array.from({ length: 6 }, (_, i) => ({
    id: "w" + i,
    email: "w" + i + "@example.com",
    created_at: new Date((now - (40 - i) * day) * 1000).toISOString(),
    source: i % 2 ? "GitHub" : "Reddit",
  }));
  const { call, login } = console_(services, { waitlist: async () => list });
  await login();
  const o = await (await call("overview")).json();
  assert.deepEqual(
    o.funnel.map((f) => [f.key, f.count]),
    [["waitlist", 6], ["invited", 4], ["signedIn", 2], ["surveyed", 1], ["downloaded", 1], ["public", 4]],
  );
  assert.equal(o.funnel[5].rate, null);
  assert.deepEqual(o.downloads.byPlatform, { "mac-arm": 2, "mac-intel": 1, linux: 1, windows: 0 });
  assert.deepEqual(o.downloads.byCountry, [{ code: "US", n: 2 }, { code: "DE", n: 1 }]);
  assert.equal(o.downloads.unknownCountry, 1);
  assert.deepEqual(o.kpi.publicDownloads, { value: 4, last: 3, prev: 1 });
  assert.equal(o.rates.click, 0.5);
  assert.equal(o.funnel[2].rate, 0.5);
  assert.equal(o.funnel[4].rate, 1);
  assert.deepEqual(o.active, { d1: 1, d7: 1, d30: 2, live: 1 });
  assert.deepEqual(o.feedback, { total: 2, new: 1, byKind: { bug: 1, idea: 1, praise: 0, other: 0 } });
  assert.deepEqual(o.codeFails24h, { count: 1, sources: 1 });
  assert.equal(o.kpi.clickRate.then, 0.5);
  assert.deepEqual(o.kpi.invited, { value: 4, last: 0, prev: 4 });
  assert.deepEqual(o.kpi.signedIn, { value: 2, last: 0, prev: 1 });
  const people = (await (await call("people")).json()).rows;
  assert.deepEqual(
    people.map((p) => [p.member, p.status]),
    [["p1", "active"], ["p2", "clicked"], ["p3", "invited"], ["p4", "invited"]],
  );
  assert.equal(people[0].survey.role, "Engineer");
  const ts = await (await call("timeseries?days=30")).json();
  assert.equal(ts.days.length, 30);
  assert.equal(ts.events.code_signin.at(-1), 1);
  assert.equal(ts.signups.before, 6);
  assert.equal(ts.downloads["mac-arm"].at(-1), 1);
  assert.equal(ts.downloads["mac-arm"].reduce((a, b) => a + b), 2);
  assert.equal(ts.downloads.linux.reduce((a, b) => a + b), 1);
  assert.equal(ts.events.download.reduce((a, b) => a + b), 4);
  assert.equal((await call("timeseries?days=x")).status, 200);
  const w = await (await call("waitlist")).json();
  assert.equal(w.total, 6);
  assert.equal(w.beforeCutoff, 6);
  assert.deepEqual(w.bySource.map((s) => [s.source, s.n]), [["GitHub", 3], ["Reddit", 3]]);
  assert.equal((await call("events?type=nope")).status, 400);
  const ev = await (await call("events?type=code_fail,admin&limit=5")).json();
  assert.deepEqual(ev.rows.map((r) => r.type).sort(), ["admin_login", "admin_revoke", "code_fail"]);
  // Newest first by time, paged with an "at.id" cursor.
  const page1 = await (await call("events?limit=3")).json();
  assert.ok(page1.more);
  const tail = page1.rows.at(-1);
  const page2 = await (await call("events?limit=50&before=" + tail.at + "." + tail.id)).json();
  const all = [...page1.rows, ...page2.rows];
  assert.equal(all.length, sql.prepare("SELECT count(*) n FROM beta_events").get().n);
  assert.ok(all.every((r, i) => !i || all[i - 1].at > r.at || (all[i - 1].at === r.at && all[i - 1].id > r.id)));
  // A failing Supabase leaves the rest of the overview standing.
  const down = console_(services, { waitlist: async () => { throw Error("down"); } });
  await down.login();
  const o2 = await (await down.call("overview")).json();
  assert.equal(o2.waitlistAvailable, false);
  assert.equal(o2.funnel[0].count, null);
  assert.equal(o2.funnel[1].count, 4);
  assert.equal((await down.call("waitlist")).status, 502);
});

test("revoke blocks a code and ends its sessions; restore re-enables it", async () => {
  const { call, sql, services } = fixture();
  await grant(sql);
  assert.equal((await call("code", { code: accessCode })).status, 200);
  const a = console_(services);
  await a.login();
  assert.equal((await a.call("codes/revoke", { member: "nobody" })).status, 404);
  assert.equal((await a.call("codes/revoke", { member: 7 })).status, 400);
  assert.equal((await a.call("codes/revoke", { member: "coded" })).status, 200);
  assert.equal((await call("session").then((r) => r.json())).step, "signin");
  assert.equal((await call("code", { code: accessCode })).status, 400);
  assert.equal((await a.call("codes/restore", { member: "coded" })).status, 200);
  assert.equal((await call("code", { code: accessCode })).status, 200);
  const types = sql.prepare("SELECT type, member, detail FROM beta_events ORDER BY id").all();
  assert.deepEqual(
    types.map((t) => t.type),
    ["code_signin", "admin_login", "admin_revoke", "code_fail", "admin_restore", "code_signin"],
  );
  assert.match(types[3].detail, /^revoked ip:[0-9a-f]{10}$/);
});

test("every beta action leaves an event, without codes or passcodes", async () => {
  const { call, sql, sent } = fixture();
  await grant(sql);
  await call("code", { code: "YDB-7K3M-9QXR-2HTV-AB4D" });
  await call("code", { code: "nope" });
  await call("code", { code: accessCode });
  await call("complete", profile);
  await call("installer");
  await call("feedback", { kind: "praise", message: "nice" });
  await call("logout", {});
  await call("start", { email: "nobody@example.org" });
  await call("start", { email });
  await call("verify", sent[0]);
  const rows = sql.prepare("SELECT type, member, email, detail FROM beta_events ORDER BY id").all();
  assert.deepEqual(
    rows.map((r) => [r.type, r.member]),
    [
      ["code_fail", null],
      ["code_fail", null],
      ["code_signin", "coded"],
      ["survey_complete", "coded"],
      ["installer_download", "coded"],
      ["feedback", "coded"],
      ["logout", "coded"],
      ["email_start", "invited"],
      ["email_verify", "invited"],
    ],
  );
  assert.equal(rows[0].detail.split(" ")[0], "unknown");
  assert.equal(rows[1].detail.split(" ")[0], "malformed");
  assert.equal(rows[3].detail, "Engineer · GitHub");
  assert.equal(rows[5].detail, "praise");
  const dump = JSON.stringify(rows);
  for (const secret of [accessCode, "7K3M", "AB4D", sent[0].code, "local"])
    assert.ok(!dump.includes(secret), secret);
});

test("a failing event log never breaks the request", async () => {
  const { call, sql, services } = fixture();
  const run = services.db.run;
  services.db.run = async (s, ...p) => {
    if (s.includes("beta_events")) throw Error("log down");
    return run(s, ...p);
  };
  await grant(sql);
  assert.equal((await call("code", { code: "wrong" })).status, 400);
  assert.equal((await call("code", { code: accessCode })).status, 200);
  assert.equal((await call("complete", profile)).status, 200);
  assert.equal((await call("installer")).status, 200);
  assert.equal((await call("feedback", { kind: "bug", message: "x" })).status, 200);
  assert.equal((await call("logout", {})).status, 200);
  const a = console_(services);
  assert.equal((await a.login()).status, 200);
  assert.equal((await a.call("codes/revoke", { member: "coded" })).status, 200);
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_events").get().n, 0);
});

test("feedback can be filtered and triaged", async () => {
  const { call, sql, services } = fixture();
  await call("feedback", { kind: "bug", message: "one" });
  await call("feedback", { kind: "idea", message: "two" });
  const a = console_(services);
  await a.login();
  const list = await (await a.call("feedback")).json();
  assert.equal(list.rows.length, 2);
  assert.ok(list.rows.every((r) => r.status === "new"));
  const id = list.rows.find((r) => r.kind === "bug").id;
  assert.equal((await a.call("feedback/status", { id, status: "archived" })).status, 400);
  assert.equal((await a.call("feedback/status", { id: "missing", status: "done" })).status, 404);
  assert.equal((await a.call("feedback/status", { id, status: "done" })).status, 200);
  assert.equal(sql.prepare("SELECT status FROM beta_feedback WHERE id=?").get(id).status, "done");
  const done = await (await a.call("feedback?status=done")).json();
  assert.deepEqual(done.rows.map((r) => r.message), ["one"]);
  const ideas = await (await a.call("feedback?kind=idea&status=new")).json();
  assert.deepEqual(ideas.rows.map((r) => r.message), ["two"]);
  assert.equal((await a.call("feedback?kind=rant")).status, 400);
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_events WHERE type='admin_feedback'").get().n, 1);
});

// ── traffic ──
// Shaped like real Cloudflare GraphQL answers (httpRequests1dGroups,
// httpRequestsAdaptiveGroups, workersInvocationsAdaptive).
const NOW = Date.parse("2026-12-17T12:02:00Z");
function cfFixture({ zone, failDaily, failAdaptive, account = "acct" } = {}) {
  const calls = [];
  const day = (date, requests, uniques, countries) => ({
    dimensions: { date },
    sum: {
      requests,
      pageViews: Math.round(requests / 4),
      cachedRequests: Math.round(requests / 2),
      bytes: requests * 1000,
      threats: 1,
      countryMap: countries.map(([c, n]) => ({ clientCountryName: c, requests: n, threats: c === "XX" ? 1 : 0 })),
      responseStatusMap: [
        { edgeResponseStatus: 200, requests: requests - 10 },
        { edgeResponseStatus: 404, requests: 8 },
        { edgeResponseStatus: 502, requests: 2 },
      ],
    },
    uniq: { uniques },
  });
  const daily = [];
  for (let i = 13; i >= 0; i--) {
    const date = new Date(NOW - i * 86400000).toISOString().slice(0, 10);
    // Previous week 100/day, this week 200/day.
    daily.push(i >= 7 ? day(date, 100, 10, [["US", 100]]) : day(date, 200, 20, [["US", 120], ["ET", 50], ["XX", 30]]));
  }
  const hour = (h) => new Date(NOW - h * 3600000).toISOString().slice(0, 13) + ":00:00Z";
  const adaptive = [
    { count: 40, dimensions: { clientCountryName: "US", clientRequestPath: "/", edgeResponseStatus: 200, datetimeHour: hour(20) }, sum: { visits: 30, edgeResponseBytes: 1 } },
    { count: 25, dimensions: { clientCountryName: "ET", clientRequestPath: "/api/beta/code", edgeResponseStatus: 200, datetimeHour: hour(3) }, sum: { visits: 0, edgeResponseBytes: 1 } },
    { count: 5, dimensions: { clientCountryName: "ET", clientRequestPath: "/api/beta/session", edgeResponseStatus: 401, datetimeHour: hour(2) }, sum: { visits: 0, edgeResponseBytes: 1 } },
    { count: 3, dimensions: { clientCountryName: "NG", clientRequestPath: "/download.html", edgeResponseStatus: 500, datetimeHour: hour(1) }, sum: { visits: 3, edgeResponseBytes: 1 } },
  ];
  const workers = [
    { dimensions: { date: "2026-12-16" }, sum: { requests: 100, errors: 1, subrequests: 30 }, quantiles: { cpuTimeP50: 2, cpuTimeP99: 9 } },
    { dimensions: { date: "2026-12-17" }, sum: { requests: 300, errors: 3, subrequests: 90 }, quantiles: { cpuTimeP50: 4, cpuTimeP99: 7 } },
  ];
  return {
    calls,
    cf: {
      zone: zone || "zone-" + Math.random(),
      account,
      script: "youdahedb",
      async graphql(query, variables) {
        calls.push(query.match(/query (\w+)/)[1]);
        if (query.includes("httpRequests1dGroups")) {
          if (failDaily) return { data: null, errors: [{ message: "zone not authorized" }] };
          return { data: { viewer: { zones: [{ httpRequests1dGroups: daily.filter((d) => d.dimensions.date >= variables.since) }] } }, errors: null };
        }
        if (query.includes("httpRequestsAdaptiveGroups")) {
          if (failAdaptive) return { data: null, errors: [{ message: "cannot request data older than 259200s" }] };
          return { data: { viewer: { zones: [{ httpRequestsAdaptiveGroups: adaptive }] } }, errors: null };
        }
        return { data: { viewer: { accounts: [{ workersInvocationsAdaptive: workers }] } }, errors: null };
      },
    },
  };
}

test("traffic: missing config is a setup state, not an error", async () => {
  assert.deepEqual(await traffic(null), { configured: false });
  assert.deepEqual(await traffic({ zone: "", graphql() {} }), { configured: false });
  const { services } = fixture();
  const a = console_(services);
  await a.login();
  const r = await a.call("traffic?days=7");
  assert.equal(r.status, 200);
  assert.deepEqual(await r.json(), { configured: false });
});

test("traffic: daily and 24 h answers are normalized", async () => {
  const { cf } = cfFixture();
  const t = await traffic(cf, 7, NOW);
  assert.equal(t.configured, true);
  assert.equal(t.source, "adaptive");
  assert.equal(t.daily.length, 7);
  assert.equal(t.daily.at(-1).date, "2026-12-17");
  assert.equal(t.totals.requests, 1400);
  assert.equal(t.totals.visitors, 140);
  assert.equal(t.totals.pageViews, 350);
  assert.equal(t.totals.cacheRatio, 0.5);
  assert.equal(t.totals.s4xx, 56);
  assert.equal(t.totals.errorRate, 70 / 1400);
  assert.equal(t.prev.requests, 700);
  assert.deepEqual(
    t.countries.map((c) => [c.code, c.name, c.requests]),
    [["US", "United States", 840], ["ET", "Ethiopia", 350], ["XX", "Unknown", 210]],
  );
  assert.equal(t.countries.find((c) => c.code === "ET").visits24h, 0);
  assert.deepEqual(t.topPaths, [
    { path: "/", requests: 40 },
    { path: "/api/beta/*", requests: 30 },
    { path: "/download.html", requests: 3 },
  ]);
  assert.deepEqual(t.statusClasses, { "2xx": 65, "4xx": 5, "5xx": 3 });
  assert.equal(t.statusWindow, "24h");
  assert.equal(t.coverageHours, 20);
  assert.equal(t.notes.length, 1);
  assert.equal(t.workers.requests, 400);
  assert.equal(t.workers.errors, 4);
  assert.equal(t.workers.cpuP50, 3.5);
  assert.equal(t.workers.cpuP99, 9);
  assert.deepEqual(country("ng"), { code: "NG", name: "Nigeria" });
  assert.deepEqual(country("T1"), { code: "T1", name: "Tor network" });
  assert.equal(country("Germany").code, "DE");
  // 30 days with only 14 recorded: no previous period to compare.
  assert.equal((await traffic(cfFixture().cf, 30, NOW)).prev, null);
});

test("traffic: GraphQL errors become readable messages", async () => {
  const daily = await traffic(cfFixture({ failDaily: true }).cf, 7, NOW);
  assert.deepEqual(daily, { configured: true, days: 7, error: "Cloudflare: zone not authorized" });
  const thrown = await traffic({ zone: "z-throw", graphql: async () => { throw Error("socket hang up"); } }, 7, NOW);
  assert.equal(thrown.error, "Couldn't reach the Cloudflare analytics API.");
  const partial = await traffic(cfFixture({ failAdaptive: true, account: null }).cf, 7, NOW);
  assert.equal(partial.source, "daily");
  assert.equal(partial.topPaths, null);
  assert.equal(partial.statusWindow, "7d");
  assert.equal(partial.workers, null);
  assert.match(partial.notes[0], /older than 259200s/);
  const { services } = fixture();
  const a = console_(services, { cfAnalytics: cfFixture({ failDaily: true }).cf });
  await a.login();
  const r = await a.call("traffic");
  assert.equal(r.status, 200);
  assert.match((await r.json()).error, /^Cloudflare: zone not authorized$/);
});

test("traffic: results are cached for five minutes", async () => {
  const { cf, calls } = cfFixture();
  await traffic(cf, 7, NOW);
  await traffic(cf, 7, NOW + 60000);
  assert.deepEqual(calls, ["Daily", "Recent", "Workers"]);
  await Promise.all([traffic(cf, 30, NOW), traffic(cf, 30, NOW)]);
  assert.equal(calls.filter((c) => c === "Daily").length, 2);
  // A failure isn't cached.
  const bad = cfFixture({ failDaily: true });
  await traffic(bad.cf, 7, NOW);
  await traffic(bad.cf, 7, NOW);
  assert.equal(bad.calls.length, 2);
});

// ── releases ──
// GitHub and KV fakes from demo.mjs: the real tags and notes, installers as
// sized buffers whose hashes SHA256SUMS lists.
async function releaseRig() {
  const base = fixture();
  const rel = await fakeReleases({ latency: 0 });
  let puts = 0;
  const kv = { ...rel.kv, put: async (k, b) => (puts++, rel.kv.put(k, b)) };
  base.services.github = rel.github;
  base.services.kv = kv;
  base.services.installer = async (key) => rel.kv.store.get(key) ?? null;
  const a = console_(base.services);
  await a.login();
  const stream = async (r) => (await r.text()).trim().split("\n").map((l) => JSON.parse(l));
  const publish = async (data) => {
    const r = await a.call("releases/publish", data);
    return { status: r.status, lines: r.ok ? await stream(r) : [await r.json()] };
  };
  // A signed-in, surveyed beta user who can download.
  await grant(base.sql);
  await base.call("code", { code: accessCode });
  await base.call("complete", profile);
  return { ...base, rel, a, publish, puts: () => puts };
}
const current = (sql) => sql.prepare("SELECT value FROM beta_settings WHERE key='current_version'").get()?.value;

test("releases: the empty table falls back to the 0.1.4 build", async () => {
  const { call, rel } = await releaseRig();
  rel.kv.store.set(FALLBACK.kv_key, new Uint8Array([1, 4]));
  const info = await call("release");
  assert.equal(info.headers.get("cache-control"), "public, max-age=60");
  assert.deepEqual(await info.json(), {
    version: "0.1.4",
    size: 4455859,
    sizes: { "mac-arm": 4455859, "mac-intel": 4767304, linux: 83085816, windows: null },
  });
  const dl = await call("installer");
  assert.equal(dl.status, 200);
  assert.match(dl.headers.get("content-disposition"), /filename="youdaheDB-0\.1\.4-arm64\.dmg"/);
  assert.deepEqual(new Uint8Array(await dl.arrayBuffer()), new Uint8Array([1, 4]));
});

test("releases: publish needs an admin session and the same origin", async () => {
  const { services } = fixture();
  const a = console_(services);
  assert.equal((await a.call("releases/publish", { tag: "v0.1.3" })).status, 401);
  assert.equal((await a.call("releases")).status, 401);
  await a.login();
  assert.equal((await a.call("releases/publish", { tag: "v0.1.3" }, "https://evil.invalid")).status, 403);
});

test("releases: publish, installer switch, rollback and no re-upload", async () => {
  const { sql, call, a, publish, puts, rel } = await releaseRig();
  const list = await (await a.call("releases")).json();
  assert.deepEqual(list.releases.map((r) => r.tag), ["v0.1.4", "v0.1.3", "v0.1.2", "desktop-0.1.0-beta.1"]);
  assert.equal(list.current.version, "0.1.4");
  assert.equal(list.current.fallback, true);
  assert.equal(list.releases[1].dmg.size, 4005183);
  assert.equal(list.releases[3].prerelease, true);
  assert.equal(list.releases[3].dmg, null);
  assert.match(list.releases[0].notes, /pull\/171/);

  const up = await publish({ tag: "v0.1.3" });
  assert.equal(up.status, 200);
  assert.deepEqual(up.lines.map((l) => l.step ?? (l.done ? "done" : "error")), ["downloading", "verifying", "uploading", "live", "done"]);
  assert.equal(up.lines.at(-1).current.version, "0.1.3");
  assert.equal(up.lines.at(-1).from, "0.1.4");
  assert.equal(current(sql), "0.1.3");
  assert.equal(puts(), 1);
  assert.deepEqual(await (await call("release")).json(), {
    version: "0.1.3",
    size: 4005183,
    sizes: { "mac-arm": 4005183, "mac-intel": 4310297, linux: 82643448, windows: null },
  });
  const dl = await call("installer");
  assert.match(dl.headers.get("content-disposition"), /filename="youdaheDB-0\.1\.3-arm64\.dmg"/);
  assert.equal((await dl.arrayBuffer()).byteLength, 4005183);
  assert.ok(rel.kv.store.has("youdaheDB-0.1.3-arm64.dmg"));

  // Again: same sha already stored, so nothing is uploaded.
  const again = await publish({ tag: "v0.1.3" });
  assert.equal(again.lines.at(-1).uploaded, false);
  assert.ok(again.lines.some((l) => l.step === "uploading" && l.skipped));
  assert.equal(puts(), 1);

  // Roll forward then back.
  await publish({ tag: "v0.1.4" });
  assert.equal(current(sql), "0.1.4");
  await publish({ tag: "v0.1.2" });
  assert.equal(current(sql), "0.1.2");
  assert.match((await call("installer")).headers.get("content-disposition"), /0\.1\.2/);
  const events = sql.prepare("SELECT detail FROM beta_events WHERE type='admin_release' ORDER BY id").all();
  assert.deepEqual(events.map((e) => e.detail), ["0.1.4 → 0.1.3", "0.1.3 → 0.1.3", "0.1.3 → 0.1.4", "0.1.4 → 0.1.2"]);
  const after = await (await a.call("releases")).json();
  assert.equal(after.releases.find((r) => r.isCurrent).tag, "v0.1.2");
  assert.equal(after.releases.filter((r) => r.wasReleasedToBeta).length, 3);
});

test("releases: mismatches, missing assets and pre-releases are refused", async () => {
  const { sql, publish, puts, rel } = await releaseRig();
  // Corrupt the 0.1.3 installer after SHA256SUMS was made.
  const url = [...rel.files.keys()].find((u) => u.includes("0.1.3-aarch64-apple-darwin.dmg"));
  rel.files.get(url)[100] = 7;
  const bad = await publish({ tag: "v0.1.3" });
  assert.equal(bad.status, 200);
  assert.match(bad.lines.at(-1).error, /Checksum mismatch/);
  assert.equal(current(sql), undefined);
  assert.equal(puts(), 0);
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_releases").get().n, 0);
  assert.equal(sql.prepare("SELECT count(*) n FROM beta_events WHERE type='admin_release'").get().n, 0);

  const pre = await publish({ tag: "desktop-0.1.0-beta.1" });
  assert.equal(pre.status, 409);
  assert.match(pre.lines[0].error, /pre-release/);
  const noDmg = await publish({ tag: "desktop-0.1.0-beta.1", allowPrerelease: true });
  assert.equal(noDmg.status, 422);
  assert.match(noDmg.lines[0].error, /no Mac/);
  assert.equal((await publish({ tag: "v9.9.9" })).status, 404);
  assert.equal((await publish({ tag: 5 })).status, 400);

  // A pre-release that does have an installer goes through once allowed.
  const list = await rel.github.list();
  rel.github.list = async () => [
    ...list,
    { ...list[0], tag_name: "v0.2.0-beta.1", prerelease: true, assets: list[0].assets },
  ];
  const { publish: pub2, sql: sql2 } = await (async () => {
    const r = await releaseRig();
    r.services.github.list = rel.github.list;
    return r;
  })();
  assert.equal((await pub2({ tag: "v0.2.0-beta.1" })).status, 409);
  const ok = await pub2({ tag: "v0.2.0-beta.1", allowPrerelease: true });
  assert.equal(ok.lines.at(-1).current.version, "0.2.0-beta.1");
  assert.equal(current(sql2), "0.2.0-beta.1");
  assert.equal(current(sql), undefined);
});

test("releases: the GitHub list is cached", async () => {
  const { a, rel } = await releaseRig();
  await a.call("releases");
  await a.call("releases");
  await a.call("releases/publish", { tag: "desktop-0.1.0-beta.1" });
  assert.equal(rel.github.calls, 1);
});

// ── public downloads ──
async function dlRig() {
  const r = await releaseRig();
  let ip = "203.0.113.9";
  const get = (platform, { country = "DE", method = "POST", email = "a@example.com", origin } = {}) =>
    download(new Request("https://test.invalid/api/download/" + platform, {
      method,
      ...(method === "POST" ? { body: new URLSearchParams({ email }) } : {}),
      headers: origin ? { origin } : {},
    }), {
      db: r.services.db,
      ip,
      country,
    });
  return { ...r, get, setIp: (v) => (ip = v) };
}
const GH = "https://github.com/Youdahe123/youdaheDB/releases/download/";
const downloads = (sql) => sql.prepare("SELECT * FROM beta_events WHERE type='download' ORDER BY id").all();

test("download: each platform redirects to its asset of the current version", async () => {
  const { get, publish, sql } = await dlRig();
  const want = {
    "mac-arm": "-aarch64-apple-darwin.dmg",
    "mac-intel": "-x86_64-apple-darwin.dmg",
    linux: "-x86_64-unknown-linux-gnu.AppImage",
  };
  for (const [platform, tail] of Object.entries(want)) {
    const r = await get(platform);
    assert.equal(r.status, 302);
    assert.equal(r.headers.get("location"), GH + "v0.1.4/youdahedb-app-0.1.4" + tail);
    assert.equal(r.headers.get("cache-control"), "no-store");
  }
  await publish({ tag: "v0.1.3" });
  assert.equal((await get("linux")).headers.get("location"), GH + "v0.1.3/youdahedb-app-0.1.3-x86_64-unknown-linux-gnu.AppImage");
  assert.equal((await get("mac-arm")).headers.get("location"), GH + "v0.1.3/youdahedb-app-0.1.3-aarch64-apple-darwin.dmg");
  // A stored version that could escape the URL path falls back to 0.1.4.
  sql.prepare("UPDATE beta_releases SET tag='../x' WHERE version='0.1.3'").run();
  assert.equal((await get("mac-intel")).headers.get("location"), GH + "v0.1.4/youdahedb-app-0.1.4-x86_64-apple-darwin.dmg");
});

test("download: unknown platforms and other methods are refused", async () => {
  const { get, sql } = await dlRig();
  for (const p of ["win", "", "mac-arm/x", "MAC-ARM", "__proto__", "toString"])
    assert.equal((await get(p)).status, 404, p);
  assert.equal((await get("mac-arm", { method: "PUT" })).status, 405);
  for (const method of ["GET", "HEAD"]) {
    const r = await get("mac-arm", { method });
    assert.equal(r.status, 302);
    assert.equal(r.headers.get("location"), "/download.html");
  }
  assert.equal(downloads(sql).length, 0);
});

test("download: Windows gets the .msi, and a 404 for a release without one", async () => {
  const { get, publish, sql, rel, call } = await dlRig();
  assert.equal((await get("windows")).status, 404);
  assert.equal(downloads(sql).length, 0);
  const list = await rel.github.list();
  const name = "youdahedb-app-0.1.3-x86_64-pc-windows-msvc.msi";
  rel.github.list = async () =>
    list.map((r) => (r.tag_name === "v0.1.3" ? { ...r, assets: [...r.assets, { name, size: 4400000 }] } : r));
  assert.equal((await publish({ tag: "v0.1.3" })).status, 200);
  assert.equal((await (await call("release")).json()).sizes.windows, 4400000);
  const r = await get("windows");
  assert.equal(r.status, 302);
  assert.equal(r.headers.get("location"), GH + "v0.1.3/" + name);
  assert.deepEqual(downloads(sql).map((e) => e.detail), ["windows 0.1.3 DE"]);
});

test("download: it takes an email, kept once per address and apart from the event", async () => {
  const { get, sql } = await dlRig();
  for (const email of ["", "nope", "a@b", "a b@example.com", "x".repeat(250) + "@example.com"])
    assert.equal((await get("mac-arm", { email })).status, 400, email.slice(0, 20));
  assert.equal((await get("mac-arm", { email: "x".repeat(5000) })).status, 413);
  assert.equal((await get("mac-arm", { origin: "https://evil.invalid" })).status, 403);
  assert.equal(downloads(sql).length, 0);
  assert.equal((await get("mac-arm", { email: " Ada@Example.com ", origin: "https://test.invalid" })).status, 302);
  assert.equal((await get("linux", { email: "ada@example.com" })).status, 302);
  const rows = sql.prepare("SELECT email,downloads,platform,version FROM download_emails").all();
  assert.deepEqual(rows.map((r) => ({ ...r })), [{ email: "ada@example.com", downloads: 2, platform: "linux", version: "0.1.4" }]);
  assert.ok(!JSON.stringify(downloads(sql)).includes("ada"));
  // Before migration 0007 has run, the download still works.
  sql.exec("DROP TABLE download_emails");
  assert.equal((await get("linux")).status, 302);
});
test("download: the event is anonymous: platform, version, country only", async () => {
  const { get, sql } = await dlRig();
  await get("mac-arm", { country: "US" });
  await get("linux", { country: null });
  await get("mac-intel", { country: "<script>" });
  const rows = downloads(sql);
  assert.deepEqual(rows.map((e) => e.detail), ["mac-arm 0.1.4 US", "linux 0.1.4 XX", "mac-intel 0.1.4 XX"]);
  for (const e of rows) {
    assert.equal(e.member, null);
    assert.equal(e.email, null);
  }
  const everything = JSON.stringify(sql.prepare("SELECT * FROM beta_events").all()) +
    JSON.stringify(sql.prepare("SELECT * FROM beta_limits").all());
  assert.ok(!everything.includes("203.0.113.9"));
});

test("download: 30 per IP per 10 minutes", async () => {
  const { get, sql, setIp } = await dlRig();
  for (let i = 0; i < 30; i++) assert.equal((await get("mac-arm")).status, 302);
  const r = await get("mac-arm");
  assert.equal(r.status, 429);
  assert.equal(downloads(sql).length, 30);
  setIp("198.51.100.4");
  assert.equal((await get("mac-arm")).status, 302);
  sql.exec("UPDATE beta_limits SET expires=0");
  setIp("203.0.113.9");
  assert.equal((await get("mac-arm")).status, 302);
});

test("download: a broken store still redirects", async () => {
  const boom = async () => {
    throw Error("d1 down");
  };
  const r = await download(new Request("https://test.invalid/api/download/linux", { method: "POST", body: new URLSearchParams({ email: "a@example.com" }) }), {
    db: { get: boom, run: boom, all: boom },
    ip: "x",
  });
  assert.equal(r.status, 302);
  assert.equal(r.headers.get("location"), GH + "v0.1.4/youdahedb-app-0.1.4-x86_64-unknown-linux-gnu.AppImage");
});

test("download: the signed-in installer still works beside public downloads", async () => {
  const { call, get, rel } = await dlRig();
  rel.kv.store.set(FALLBACK.kv_key, new Uint8Array([1, 4]));
  await get("mac-arm");
  const dl = await call("installer");
  assert.equal(dl.status, 200);
  assert.match(dl.headers.get("content-disposition"), /youdaheDB-0\.1\.4-arm64\.dmg/);
});

// ── SDK install lines ──
// web/sdk.js holds the one switch. While the PyPI and npm names aren't
// claimed, no page may tell anyone to install them by name.
test("site: no registry install command for a registry that's switched off", async () => {
  const { readdirSync, statSync } = await import("node:fs");
  const web = new URL("../web/", import.meta.url);
  const sdk = readFileSync(new URL("sdk.js", web), "utf8");
  const pypi = sdk.match(/var PYPI = (true|false);/)?.[1];
  const npm = sdk.match(/var NPM = (true|false);/)?.[1];
  assert.ok(pypi && npm, "sdk.js declares PYPI and NPM");
  const banned = [];
  if (pypi === "false") banned.push(/pip3? install youdahedb(?![-\w./])/);
  if (npm === "false") banned.push(/npm (?:i|install) youdahedb(?![-\w./])/);
  const hits = [];
  const walk = (dir) => {
    for (const name of readdirSync(dir)) {
      const at = new URL(name, dir);
      if (statSync(at).isDirectory()) walk(new URL(name + "/", dir));
      else if (/\.(html|js|mjs|css|md|json|txt)$/.test(name) && banned.some((re) => re.test(readFileSync(at, "utf8")))) hits.push(name);
    }
  };
  walk(web);
  assert.deepEqual(hits, []);
  // And the pages that show install lines take them from sdk.js.
  for (const page of ["download.html", "sdk.html"]) {
    const html = readFileSync(new URL(page, web), "utf8");
    assert.match(html, /data-install="py"/, page);
    assert.match(html, /<script src="sdk\.js/, page);
  }
});

// ── public status ──
// A fake upstream: every registry on `v` unless overridden. Counts calls.
function upstream(over = {}) {
  const calls = [];
  const fetch = async (url) => {
    calls.push(url);
    for (const [part, answer] of Object.entries(over)) if (url.includes(part)) return answer(url);
    if (url.includes("/releases/download/")) return new Response(null, { status: 302, headers: { Location: "https://objects.invalid/x" } });
    if (url.includes("pypi.org")) return Response.json({ info: { version: "0.1.6" } });
    if (url.includes("npmjs.org")) return Response.json({ "dist-tags": { latest: "0.1.6" } });
    throw Error("unexpected " + url);
  };
  return { fetch, calls };
}
function statusFixture(over) {
  const { services, sql } = fixture();
  sql.exec("INSERT INTO beta_releases(version,tag,kv_key,sha256,size) VALUES('0.1.6','v0.1.6','k','" + "0".repeat(64) + "',1)");
  sql.exec("INSERT INTO beta_settings VALUES('current_version','0.1.6')");
  const up = upstream(over);
  const cache = {};
  const get = async () => (await status(new Request("https://test.invalid/api/status"), { db: services.db, fetch: up.fetch, cache })).json();
  return { get, up, cache, sql, services };
}
test("status: shape, all up, overall is the worst", async () => {
  const { get, up } = statusFixture();
  const r = await get();
  assert.equal(r.overall, "up");
  assert.equal(r.version, "0.1.6");
  assert.ok(Number.isFinite(Date.parse(r.checkedAt)));
  assert.deepEqual(r.checks.map((c) => c.id), ["website", "downloads", "database", "release", "pypi", "npm"]);
  for (const c of r.checks) {
    assert.deepEqual(Object.keys(c).sort(), ["days", "detail", "id", "latencyMs", "name", "status", "uptime30d"]);
    assert.equal(c.days.length, 90);
    assert.equal(c.uptime30d, null); // no history yet
    assert.equal(c.status, "up", c.id);
  }
  assert.ok(Number.isInteger(r.checks.find((c) => c.id === "database").latencyMs));
  assert.deepEqual([r.incidents, r.history, r.stale], [[], true, false]);
  assert.ok(up.calls.some((u) => u.endsWith("/releases/download/v0.1.6/SHA256SUMS")));
  // One down beats one degraded.
  const mixed = await statusFixture({
    "npmjs.org": () => Response.json({ "dist-tags": { latest: "0.1.5" } }),
    "/releases/download/": () => new Response("{}", { status: 404 }),
  }).get();
  assert.equal(mixed.overall, "down");
  assert.equal(mixed.checks.find((c) => c.id === "release").detail, "v0.1.6 not on GitHub");
});
test("status: a registry behind the current release is degraded", async () => {
  const r = await statusFixture({ "npmjs.org": () => Response.json({ "dist-tags": { latest: "0.1.5" } }) }).get();
  const npm = r.checks.find((c) => c.id === "npm");
  assert.equal(npm.status, "degraded");
  assert.equal(npm.detail, "npm on 0.1.5, latest release 0.1.6");
  assert.equal(r.overall, "degraded");
});
test("status: an upstream that throws is unreachable, and nothing leaks", async () => {
  const secret = "ECONNRESET at /srv/secret-token-abc";
  const { get, sql, up } = statusFixture({ "pypi.org": () => { throw Error(secret); } });
  const r = await get();
  const pypi = r.checks.find((c) => c.id === "pypi");
  assert.deepEqual([pypi.status, pypi.detail, pypi.latencyMs], ["down", "unreachable", null]);
  assert.equal(r.overall, "down");
  assert.doesNotMatch(JSON.stringify(r), /ECONNRESET|secret|stack|Error/);
  assert.equal(up.calls.filter((u) => u.includes("pypi.org")).length, 2); // retried once
  // A broken database is unreachable too, with the same plain words.
  const broken = { get: async () => { throw Error("D1_ERROR: " + secret); } };
  const d = await (await status(new Request("https://test.invalid/api/status"), { db: broken, fetch: upstream().fetch, cache: {} })).json();
  assert.equal(d.checks.find((c) => c.id === "database").detail, "unreachable");
  assert.equal(d.checks.find((c) => c.id === "downloads").detail, "unreachable");
  assert.doesNotMatch(JSON.stringify(d), /D1_ERROR|secret/);
  sql.close?.();
});
test("status: the result is cached, so a second call fetches nothing", async () => {
  const { get, up, cache } = statusFixture();
  const [a, b] = await Promise.all([get(), get()]);
  const first = up.calls.length;
  assert.equal(first, 3);
  const c = await get();
  assert.equal(up.calls.length, first);
  assert.equal(a.checkedAt, c.checkedAt);
  assert.equal(b.checkedAt, c.checkedAt);
  cache.at -= 61 * 1000;
  await get();
  assert.equal(up.calls.length, first + 3);
  // Only GET and HEAD.
  const post = await status(new Request("https://test.invalid/api/status", { method: "POST" }), { db: null, fetch: up.fetch, cache: {} });
  assert.equal(post.status, 405);
});
test("status: routed first by the Worker and wrangler, with the 5-minute cron", () => {
  const src = readFileSync(new URL("worker.mjs", import.meta.url), "utf8");
  assert.match(src, /path === "\/api\/status"/);
  for (const f of ["../wrangler.jsonc", "wrangler.example.jsonc"]) {
    const conf = readFileSync(new URL(f, import.meta.url), "utf8");
    assert.match(conf, /"\/api\/status"/, f);
    assert.match(conf, /"crons":\s*\["\*\/5 \* \* \* \*"\]/, f);
  }
  assert.equal(typeof worker.scheduled, "function");
});
test("status: the prune and the incidents query use an index, not the whole table", () => {
  const { sql } = statusFixture();
  const plan = (q) => sql.prepare("EXPLAIN QUERY PLAN " + q).all(0).map((r) => r.detail).join("; ");
  assert.match(plan("DELETE FROM status_checks WHERE at < ?"), /SEARCH status_checks USING .*INDEX status_checks_at /);
  assert.match(
    plan("SELECT id, at, status FROM status_checks WHERE status != 'up' AND at >= ? ORDER BY id, at"),
    /SEARCH status_checks USING .*INDEX status_checks_bad /,
  );
});
test("status: the cron writes one row per check, rolls up the day, prunes 90 days", async () => {
  const { sql, services, up } = statusFixture();
  const now = Date.now();
  const at = Math.floor(now / 1000);
  const old = at - 91 * 86400;
  const oldDay = new Date(old * 1000).toISOString().slice(0, 10);
  sql.prepare("INSERT INTO status_checks VALUES(?,?,?,?)").run(old, "npm", "down", null);
  sql.prepare("INSERT INTO status_checks VALUES(?,?,?,?)").run(at - 86400, "npm", "up", 50);
  sql.prepare("INSERT INTO status_daily(id,day,down) VALUES(?,?,?)").run("npm", oldDay, 3);
  const result = await record({ db: services.db, fetch: up.fetch, now: () => now });
  assert.equal(result.checks.length, 6);
  const rows = sql.prepare("SELECT id,status,at FROM status_checks WHERE at=? ORDER BY id").all(at);
  assert.equal(rows.length, 6);
  assert.ok(rows.every((r) => r.status === "up"));
  assert.equal(sql.prepare("SELECT count(*) n FROM status_checks WHERE at<?").get(at - 90 * 86400).n, 0);
  assert.equal(sql.prepare("SELECT count(*) n FROM status_checks").get().n, 7);
  assert.equal(sql.prepare("SELECT count(*) n FROM status_daily WHERE day=?").get(oldDay).n, 0);
  await record({ db: services.db, fetch: up.fetch, now: () => now + 300000 });
  const today = new Date(now).toISOString().slice(0, 10);
  assert.deepEqual({ ...sql.prepare("SELECT up,degraded,down FROM status_daily WHERE id='npm' AND day=?").get(today) }, { up: 2, degraded: 0, down: 0 });
  // A broken store or run never throws out of the cron.
  const broken = { get: async () => { throw Error("x"); }, batch: async () => { throw Error("D1 down"); } };
  assert.equal(await record({ db: broken, fetch: up.fetch }), null);
  assert.equal(await record({ db: services.db, run: async () => { throw Error("boom"); } }), null);
  const d1 = { prepare() { throw Error("binding gone"); }, batch() { throw Error("binding gone"); } };
  await worker.scheduled({}, { BETA_DB: d1 }, { waitUntil() {} });
  await worker.scheduled({}, {}, { waitUntil() {} });
});
test("status: daily buckets and 30-day uptime, with empty days", () => {
  const now = Date.parse("2026-12-18T12:00:00Z") / 1000;
  const rows = [
    { id: "npm", day: "2026-12-18", up: 100, degraded: 44, down: 0 },
    { id: "npm", day: "2026-12-17", up: 286, degraded: 0, down: 2 },
    { id: "npm", day: "2026-10-01", up: 0, degraded: 0, down: 288 }, // older than 30 days
  ];
  const b = buckets(rows, now, ["npm", "pypi"]);
  assert.equal(b.npm.days.length, 90);
  assert.equal(b.npm.days[0].day, "2026-09-20");
  assert.deepEqual(b.npm.days.at(-1), { day: "2026-12-18", up: 100, degraded: 44, down: 0 });
  assert.deepEqual(b.npm.days.at(-3), { day: "2026-12-16", up: 0, degraded: 0, down: 0 });
  assert.deepEqual(b.npm.days.find((d) => d.day === "2026-10-01").down, 288);
  // 30 days: 430 available of 432; degraded counts as up.
  assert.equal(b.npm.uptime30d, Math.round((430 / 432) * 10000) / 100);
  assert.equal(b.pypi.uptime30d, null);
  assert.ok(b.pypi.days.every((d) => d.up + d.degraded + d.down === 0));
});
test("status: incidents group runs of bad checks", () => {
  const now = Date.parse("2026-12-18T12:00:00Z") / 1000;
  const t = now - 3 * 86400;
  const rows = [
    { id: "npm", at: t, status: "degraded" },
    { id: "npm", at: t + 300, status: "down" },
    { id: "npm", at: t + 900, status: "degraded" }, // one missed run: still the same incident
    { id: "npm", at: t + 9000, status: "degraded" },
    { id: "pypi", at: now - 200, status: "down" }, // the latest run: ongoing
  ];
  const list = incidents(rows, now);
  assert.equal(list.length, 3);
  assert.deepEqual(list[0], { id: "pypi", component: "PyPI", status: "down", start: new Date((now - 200) * 1000).toISOString(), end: null });
  const first = list.find((i) => i.start === new Date(t * 1000).toISOString());
  assert.deepEqual([first.component, first.status, first.end], ["npm", "down", new Date((t + 1200) * 1000).toISOString()]);
  assert.equal(list.find((i) => i.start === new Date((t + 9000) * 1000).toISOString()).status, "degraded");
  assert.deepEqual(incidents([], now), []);
});
test("status: history and incidents come back from /api/status", async () => {
  const { get, sql } = statusFixture();
  const at = Math.floor(Date.now() / 1000) - 3600;
  sql.prepare("INSERT INTO status_daily(id,day,up,down) VALUES(?,?,?,?)").run("pypi", new Date(at * 1000).toISOString().slice(0, 10), 9, 1);
  sql.prepare("INSERT INTO status_checks VALUES(?,?,?,?)").run(at, "pypi", "down", null);
  const r = await get();
  const pypi = r.checks.find((c) => c.id === "pypi");
  assert.equal(pypi.uptime30d, 90);
  assert.equal(pypi.days.filter((d) => d.down).length, 1);
  assert.equal(r.incidents.length, 1);
  assert.equal(r.incidents[0].component, "PyPI");
});
test("status: a failed run serves the last good answer, marked stale", async () => {
  const { services } = fixture();
  const cache = {};
  let broken = false;
  const s = {
    db: services.db,
    cache,
    fetch: upstream().fetch,
    run: (x) => (broken ? Promise.reject(Error("boom")) : runChecks(x)),
  };
  const get = () => status(new Request("https://test.invalid/api/status"), s);
  const good = await (await get()).json();
  assert.equal(good.stale, false);
  broken = true;
  cache.at = 0;
  const r = await get();
  assert.equal(r.status, 200);
  const stale = await r.json();
  assert.equal(stale.stale, true);
  assert.equal(stale.checkedAt, good.checkedAt);
  // With nothing good to fall back on: 503, no detail.
  const none = await status(new Request("https://test.invalid/api/status"), { ...s, cache: {} });
  assert.equal(none.status, 503);
  assert.deepEqual(await none.json(), { error: "Status is unavailable." });
  // The shared cache (Cache API) is read before running anything.
  const edge = { store: new Map(), async get(k) { return this.store.get(k) ?? null; }, async put(k, v) { this.store.set(k, v); } };
  edge.store.set("good", JSON.stringify(good));
  const fromEdge = await (await status(new Request("https://test.invalid/api/status"), { ...s, cache: {}, edge })).json();
  assert.equal(fromEdge.stale, true);
  edge.store.set("fresh", JSON.stringify({ ...good, checkedAt: "shared" }));
  const shared = await (await status(new Request("https://test.invalid/api/status"), { ...s, cache: {}, edge })).json();
  assert.equal(shared.checkedAt, "shared");
});
test("status: 60 per IP per minute, then 429 with Retry-After", async () => {
  const { services } = fixture();
  const s = { db: services.db, cache: {}, fetch: upstream().fetch, ip: "203.0.113.9" };
  const get = () => status(new Request("https://test.invalid/api/status"), s);
  for (let i = 0; i < 60; i++) assert.equal((await get()).status, 200);
  const r = await get();
  assert.equal(r.status, 429);
  assert.equal(r.headers.get("retry-after"), "60");
  assert.equal(r.headers.get("access-control-allow-origin"), "*");
  assert.equal((await status(new Request("https://test.invalid/api/status"), { ...s, ip: "203.0.113.10" })).status, 200);
});
test("status: external checks retry once on a network error or a 5xx", async () => {
  let pypi = 0, npm = 0, gh = 0;
  const r = await statusFixture({
    "pypi.org": () => (++pypi === 1 ? Promise.reject(TypeError("fetch failed")) : Response.json({ info: { version: "0.1.6" } })),
    "npmjs.org": () => (++npm === 1 ? new Response("", { status: 502 }) : Response.json({ "dist-tags": { latest: "0.1.6" } })),
    "/releases/download/": () => (++gh, new Response("", { status: 503 })),
  }).get();
  const by = Object.fromEntries(r.checks.map((c) => [c.id, c]));
  assert.deepEqual([by.pypi.status, pypi], ["up", 2]);
  assert.deepEqual([by.npm.status, npm], ["up", 2]);
  assert.deepEqual([by.release.status, by.release.detail, gh], ["down", "unreachable", 2]);
});
test("status: public CORS and cache headers, and OPTIONS", async () => {
  const { services } = fixture();
  const s = { db: services.db, cache: {}, fetch: upstream().fetch };
  const r = await status(new Request("https://test.invalid/api/status"), s);
  assert.equal(r.headers.get("access-control-allow-origin"), "*");
  assert.equal(r.headers.get("cache-control"), "public, max-age=30");
  const pre = await status(new Request("https://test.invalid/api/status", { method: "OPTIONS" }), s);
  assert.equal(pre.status, 204);
  assert.equal(pre.headers.get("access-control-allow-origin"), "*");
  assert.match(pre.headers.get("access-control-allow-methods"), /GET/);
});
test("site: every deployed page with a footer links to Status without JS", async () => {
  const { readdirSync } = await import("node:fs");
  const web = new URL("../web/", import.meta.url);
  const missing = [];
  let pages = 0;
  for (const name of readdirSync(web)) {
    if (!name.endsWith(".html") || ["admin.html", "console.html"].includes(name)) continue;
    const foot = readFileSync(new URL(name, web), "utf8").match(/<footer class="foot">[\s\S]*?<\/footer>/)?.[0];
    if (!foot) continue;
    pages++;
    if (!/<a href="status\.html"[^>]*>Status<\/a>/.test(foot)) missing.push(name);
  }
  assert.ok(pages >= 15, "found " + pages + " footers");
  assert.deepEqual(missing, []);
  // The live indicator comes from site.js, which the admin never loads.
  assert.doesNotMatch(readFileSync(new URL("admin.html", web), "utf8"), /site\.js/);
  assert.match(readFileSync(new URL("status.html", web), "utf8"), /<noscript>[\s\S]*href="\/api\/status"[\s\S]*<\/noscript>/);
});
test("admin page: no session shows its own password form, no redirect", () => {
  const web = new URL("../web/", import.meta.url);
  const js = readFileSync(new URL("admin.js", web), "utf8");
  const html = readFileSync(new URL("admin.html", web), "utf8");
  assert.doesNotMatch(js, /location\.(replace|assign)\(["']\/access\.html/);
  assert.doesNotMatch(js, /location\.href\s*=\s*["']\/access/);
  assert.match(html, /<label for="token">Admin password<\/label>/);
  assert.match(html, /id="token"[^>]*type="password"[^>]*autocomplete="current-password"/);
  assert.match(html, /<meta name="robots" content="noindex,nofollow">/);
  const headers = readFileSync(new URL("_headers", web), "utf8");
  assert.match(headers, /\/admin\.html\n(?:  .*\n)*  X-Robots-Tag: noindex, nofollow/);
  // The status page links to it.
  assert.match(readFileSync(new URL("status.html", web), "utf8"), /href="\/admin\.html"/);
});
test("admin login: the per-IP limit still applies", async () => {
  const { call, login } = console_(fixture().services);
  for (let i = 0; i < 5; i++) assert.equal((await call("login", { token: "wrong" })).status, 401);
  assert.equal((await login()).status, 429);
});

// ── downloads ──
import { external, siteDownloads, TTL, assetKind } from "./downloads.mjs";
const reg = (answers) => {
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, ua: init?.headers?.["User-Agent"] });
    const a = answers(url);
    if (a instanceof Error) throw a;
    return Response.json(a.body, { status: a.status ?? 200 });
  };
  return { fetch, calls };
};
const okRegistries = (url) =>
  url.includes("last-week") ? { body: { downloads: 7 } } : url.includes("last-month") ? { body: { downloads: 30 } } : { body: { data: { last_day: 1, last_week: 5, last_month: 20 } } };
const ghFake = (list) => ({ calls: 0, async list() { this.calls++; if (list instanceof Error) throw list; return list; } });

test("downloads: windows, deltas, grouping and the daily series", async () => {
  const { services, sql } = fixture();
  const now = Math.floor(Date.now() / 1000),
    day = 86400;
  const dl = (ago, detail) => event(sql, now - ago, "download", null, null, detail);
  dl(60, "mac-arm 0.1.4 US");
  dl(90, "mac-arm 0.1.4 US");
  dl(2 * 3600, "linux 0.1.4 XX");
  dl(30 * 3600, "mac-intel 0.1.3 DE"); // previous 24 h
  dl(3 * day, "mac-arm 0.1.3 US");
  dl(10 * day, "mac-arm 0.1.2 FR"); // previous 7 d
  dl(45 * day, "mac-arm 0.1.2 GB"); // previous 30 d
  dl(200 * day, "linux 0.1.1 GB"); // all time only
  // 12 countries in the last day: top 10, then "Other countries".
  for (const [i, c] of ["JP", "KR", "BR", "MX", "NG", "ET", "KE", "IN", "SE", "NO", "PL", "ES"].entries())
    for (let k = 0; k <= (i < 10 ? 1 : 0); k++) dl(100 + i, "mac-arm 0.1.4 " + c);
  const { call, login } = console_(services, { github: ghFake([]), fetch: reg(okRegistries).fetch });
  await login();
  const d = await (await call("downloads?days=7")).json();
  assert.deepEqual(d.totals.allTime.value, 8 + 22);
  assert.deepEqual(d.totals.d1, { value: 25, prev: 1, change: 24 });
  assert.deepEqual(d.totals.d7, { value: 27, prev: 1, change: 26 });
  assert.deepEqual(d.totals.d30, { value: 28, prev: 1, change: 27 });
  assert.equal(d.days, 7);
  assert.equal(d.series.days.length, 7);
  assert.equal(d.window.total, 27);
  const sum = (a) => a.reduce((x, y) => x + y, 0);
  assert.equal(sum(Object.values(d.series.byPlatform).flat()), 27);
  assert.deepEqual(d.byPlatform.map((p) => [p.platform, p.count]), [["mac-arm", 25], ["mac-intel", 1], ["linux", 1], ["windows", 0]]);
  assert.deepEqual(d.byVersion.map((v) => [v.version, v.count]), [["0.1.4", 25], ["0.1.3", 2]]);
  assert.equal(d.byCountry.length, 12);
  assert.deepEqual(d.byCountry[0], { code: "US", name: "United States", count: 3, share: 3 / 27 });
  assert.deepEqual(d.byCountry.at(-2), { code: null, name: "Other countries", count: 5, share: 5 / 27, countries: 4, other: true });
  assert.equal(d.byCountry.at(-1).name, "Unknown");
  assert.equal(d.window.countries, 14);
  assert.equal(d.recent.length, 25);
  assert.deepEqual(Object.keys(d.recent[0]), ["at", "platform", "version", "country", "countryName"]);
  // Unknown window falls back to 30 days.
  assert.equal((await (await call("downloads?days=12")).json()).days, 30);
  assert.equal((await (await call("downloads?days=90")).json()).window.total, 29);
});

test("downloads: empty data is zeros, not errors", async () => {
  const { services } = fixture();
  const d = await siteDownloads(services.db, Math.floor(Date.now() / 1000), 30);
  assert.deepEqual(d.totals, {
    allTime: { value: 0, since: null },
    d1: { value: 0, prev: 0, change: 0 },
    d7: { value: 0, prev: 0, change: 0 },
    d30: { value: 0, prev: 0, change: 0 },
  });
  assert.deepEqual(d.byVersion, []);
  assert.deepEqual(d.byCountry, []);
  assert.deepEqual(d.recent, []);
  assert.ok(d.byPlatform.every((p) => p.count === 0 && p.share === 0));
});

test("downloads: needs an admin session", async () => {
  const { call } = console_(fixture().services);
  for (const q of ["downloads", "downloads?days=7"]) {
    const r = await call(q);
    assert.equal(r.status, 401);
    assert.equal(r.headers.get("cache-control"), "no-store");
  }
});

test("downloads: GitHub assets split into app, server and SDK", async () => {
  assert.deepEqual(
    ["a.dmg", "a.AppImage", "a.msi", "a.tar.gz", "a.zip", "a.whl", "a.tgz", "SHA256SUMS", "sql.md"].map(assetKind),
    ["app", "app", "app", "server", "server", "sdk", "sdk", null, null],
  );
  const rel = (tag, date, counts) => ({
    tag_name: tag, published_at: date, html_url: "https://github.com/x/" + tag,
    assets: Object.entries(counts).map(([name, download_count]) => ({ name, download_count })),
  });
  const list = [
    rel("v1", "2026-12-01T00:00:00Z", { "a.dmg": 5, "s.tar.gz": 2, "SHA256SUMS": 9 }),
    rel("v2", "2026-12-10T00:00:00Z", { "a.AppImage": 3, "p.whl": 4, "n.tgz": 1 }),
    { ...rel("draft", "2026-12-11T00:00:00Z", { "a.dmg": 100 }), draft: true },
    ...Array.from({ length: 11 }, (_, i) => rel("old" + i, "2025-01-" + String(i + 10) + "T00:00:00Z", { "a.dmg": 1 })),
  ];
  const x = await external({ github: ghFake(list), fetch: reg(okRegistries).fetch });
  assert.equal(x.github.available, true);
  assert.deepEqual([x.github.app, x.github.server, x.github.sdk, x.github.total], [19, 2, 5, 26]);
  assert.equal(x.github.releaseCount, 13);
  assert.equal(x.github.releases.length, 10);
  assert.deepEqual(x.github.releases[0], { tag: "v2", date: "2026-12-10T00:00:00Z", prerelease: false, app: 3, server: 0, sdk: 5, total: 8, url: "https://github.com/x/v2" });
  assert.deepEqual([x.npm.lastWeek, x.npm.lastMonth], [7, 30]);
  assert.deepEqual([x.pypi.lastDay, x.pypi.lastWeek, x.pypi.lastMonth], [1, 5, 20]);
});

test("downloads: external sources fail soft, new packages read 'not available yet'", async () => {
  const fresh = reg((url) =>
    url.includes("npmjs") ? { status: 404, body: { error: "package youdahedb not found" } } : { status: 404, body: null },
  );
  const a = await external({ github: ghFake(Error("GitHub answered HTTP 403")), fetch: fresh.fetch });
  assert.equal(a.github.available, false);
  assert.match(a.github.reason, /HTTP 403/);
  assert.equal(a.npm.available, false);
  assert.equal(a.npm.pending, true);
  assert.match(a.npm.reason, /^Stats not available yet/);
  assert.equal(a.pypi.pending, true);
  assert.ok(fresh.calls.every((c) => c.ua === "youdahedb-admin"));
  const down = await external({ github: ghFake({ nope: 1 }), fetch: reg(() => Error("offline")).fetch });
  assert.equal(down.github.available, false);
  assert.deepEqual([down.npm.available, down.npm.pending, down.pypi.available], [false, undefined, false]);
  const broken = await external({ github: undefined, fetch: reg(() => ({ status: 500, body: {} })).fetch });
  assert.match(broken.npm.reason, /HTTP 500/);
  assert.match(broken.pypi.reason, /HTTP 500/);
  assert.match(broken.github.reason, /isn't configured/);
  // Through the endpoint: site numbers still answer 200.
  const { services } = fixture();
  const c = console_(services, { github: ghFake(Error("x")), fetch: reg(() => Error("offline")).fetch });
  await c.login();
  const r = await c.call("downloads");
  assert.equal(r.status, 200);
  const d = await r.json();
  assert.equal(d.external.npm.available, false);
  assert.equal(d.totals.allTime.value, 0);
});

test("downloads: external numbers are cached for 10 minutes", async () => {
  const gh = ghFake([]);
  const r = reg(okRegistries);
  const s = { github: gh, fetch: r.fetch, dlCache: {} };
  const t0 = 1_800_000_000_000;
  await Promise.all([external(s, t0), external(s, t0)]);
  await external(s, t0 + TTL - 1);
  assert.equal(gh.calls, 1);
  assert.equal(r.calls.length, 3); // npm week + month, PyPI
  await external(s, t0 + TTL + 1);
  assert.equal(gh.calls, 2);
  assert.equal(r.calls.length, 6);
  // A failure is retried after a minute, not held for ten.
  const bad = { github: ghFake(Error("x")), fetch: r.fetch, dlCache: {} };
  await external(bad, t0);
  await external(bad, t0 + 30_000);
  assert.equal(bad.github.calls, 1);
  await external(bad, t0 + 61_000);
  assert.equal(bad.github.calls, 2);
});

test("admin page: Downloads replaces the Waitlist tab; the waitlist lives under People", async () => {
  const web = new URL("../web/", import.meta.url);
  const html = readFileSync(new URL("admin.html", web), "utf8");
  const js = readFileSync(new URL("admin.js", web), "utf8");
  assert.match(html, /id="t-downloads"[^>]*data-view="downloads"/);
  assert.match(html, /href="#downloads" data-view="downloads"/);
  assert.doesNotMatch(html, /id="t-waitlist"|id="v-waitlist"|data-view="waitlist"/);
  const people = html.slice(html.indexOf('id="v-people"'), html.indexOf('id="v-downloads"'));
  assert.match(people, /<details class="oldwl" id="oldwl">[\s\S]*Old waitlist[\s\S]*id="wl-body"/);
  assert.match(js, /VIEWS = \["overview", "people", "downloads"/);
  assert.match(js, /"#downloads"\]/); // the overview's download tile links here
  // The API still serves the waitlist.
  const { services } = fixture();
  const list = [{ id: "w1", email: "w1@example.com", created_at: "2026-11-01T00:00:00Z", source: "GitHub" }];
  const c = console_(services, { waitlist: async () => list });
  await c.login();
  const w = await (await c.call("waitlist")).json();
  assert.equal(w.total, 1);
  assert.equal(w.rows[0].email, "w1@example.com");
});
