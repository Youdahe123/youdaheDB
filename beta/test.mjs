import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { beta } from "./api.mjs";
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
  return { call, sent, sql };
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
