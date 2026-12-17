import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { beta } from "./api.mjs";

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
