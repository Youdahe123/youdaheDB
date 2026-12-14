import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { beta } from "./api.mjs";

function fixture() {
  const sql = new DatabaseSync(":memory:");
  sql.exec(readFileSync(new URL("schema.sql", import.meta.url), "utf8"));
  const sent = [];
  const services = {
    db: {
      get: (s, ...p) => sql.prepare(s).get(...p),
      run: (s, ...p) => sql.prepare(s).run(...p),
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
