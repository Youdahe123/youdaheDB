import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { beta } from "./api.mjs";
import { admin } from "./admin.mjs";
import { canonicalCode, hashCode } from "./codes.mjs";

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
  for (const token of [undefined, "", "short"]) {
    const { call } = console_(services, { token });
    assert.equal((await call("overview")).status, 503);
    assert.equal((await call("login", { token: "short" })).status, 503);
  }
  const { call } = console_(services);
  assert.deepEqual(Object.keys(await (await call("session")).json()), ["signedIn", "now"]);
  for (const path of ["overview", "people", "waitlist", "feedback", "events", "timeseries"]) {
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
    [["waitlist", 6], ["invited", 4], ["signedIn", 2], ["surveyed", 1], ["downloaded", 1]],
  );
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
