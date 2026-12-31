import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { DAILY, PER_IP, message, steps, welcome } from "./welcome.mjs";
import { notify } from "./notify.mjs";
import worker from "./worker.mjs";

function store() {
  const sql = new DatabaseSync(":memory:");
  sql.exec(readFileSync(new URL("schema.sql", import.meta.url), "utf8"));
  const db = {
    get: async (s, ...p) => sql.prepare(s).get(...p),
    run: async (s, ...p) => sql.prepare(s).run(...p),
    all: async (s, ...p) => sql.prepare(s).all(...p),
  };
  return { sql, db };
}
const PLATFORMS = ["mac-arm", "mac-intel", "linux", "windows"];

test("welcome: every system gets its own steps and the download number", () => {
  for (const platform of PLATFORMS) {
    const m = message({ platform, number: 1136 });
    assert.match(m.subject, /#1,136/);
    for (const part of [m.text, m.html]) {
      assert.match(part, /#1,136/);
      assert.doesNotMatch(part, /undefined|NaN|\[object/);
    }
    assert.equal(m.text.match(/^\[ \]/gm).length, steps(platform).length);
  }
  const text = (platform) => message({ platform, number: 1 }).text;
  assert.match(text("mac-arm"), /Open Anyway/);
  assert.match(text("windows"), /Run anyway[\s\S]*py hello\.py/);
  assert.match(text("linux"), /chmod \+x/);
  assert.doesNotMatch(text("windows"), /python3|Terminal|chmod/);
  assert.doesNotMatch(text("linux"), /Applications|Run anyway/);
});
test("welcome: the first program is the one in the app's tutorial", () => {
  const app = readFileSync(new URL("../app/ui/tutorial.js", import.meta.url), "utf8");
  for (const line of steps("linux")[2].how[0].code.split("\n").filter(Boolean)) assert.ok(app.includes(line), line);
});
test("welcome: one address can't send many, and the day has a cap", async () => {
  const { db } = store();
  let sent = 0;
  const send = async () => sent++;
  for (let i = 0; i < PER_IP + 5; i++) await welcome({ db, ip: "1.1.1.1", send }, { platform: "linux" });
  assert.equal(sent, PER_IP);
  for (let i = 0; i < DAILY + 20; i++) await welcome({ db, ip: "2.2.2." + i, send }, { platform: "linux" });
  assert.equal(sent, DAILY);
  const down = async () => { throw Error("down"); };
  assert.equal(await welcome({ db: store().db, ip: "3", send: down }, { platform: "linux" }), false);
});
test("welcome: the number counts pip and npm installs too, in both emails", async () => {
  const { sql, db } = store();
  const save = sql.prepare("INSERT INTO beta_settings(key,value) VALUES(?,?)");
  save.run("installs:pypi", JSON.stringify({ days: { "2026-12-29": 500, "2026-12-30": 40 } }));
  save.run("installs:npm", JSON.stringify({ days: { "2026-12-30": 365 } }));
  const add = sql.prepare("INSERT INTO beta_events(at,type) VALUES(0,'download')");
  for (let i = 0; i < 135; i++) add.run();
  const got = [], send = async (m) => got.push(m.subject);
  await welcome({ db, ip: "1", send }, { platform: "linux" });
  await notify({ db, send }, { email: "a@example.com", platform: "linux", version: "1" });
  assert.match(got[0], /install #1,040\b/);
  assert.equal(got[1], "Install #1,040: a@example.com");
});
test("welcome: the Worker sends it once per person, with replies to the owner", async (t) => {
  const mails = [];
  t.mock.method(globalThis, "fetch", async (url, init) => (mails.push(JSON.parse(init.body)), new Response("{}")));
  const { sql } = store();
  const BETA_DB = {
    prepare: (s) => ({ bind: (...p) => ({ first: async () => sql.prepare(s).get(...p) ?? null, run: async () => sql.prepare(s).run(...p), all: async () => ({ results: sql.prepare(s).all(...p) }) }) }),
  };
  const later = [];
  const get = (env) =>
    worker.fetch(new Request("https://test.invalid/api/download/linux", { method: "POST", body: new URLSearchParams({ email: "New@Example.com" }) }), { BETA_DB, ...env }, { waitUntil: (p) => later.push(p) });
  const env = { RESEND_API_KEY: "k", NOTIFY_EMAIL: "owner@example.com" };
  await get(env);
  await get(env);
  await Promise.all(later);
  assert.equal(mails.length, 2);
  const [mine] = mails.filter((m) => m.to[0] === "new@example.com");
  assert.equal(mine.reply_to, "owner@example.com");
  assert.match(mine.subject, /install #\d/);
  assert.equal(mails.filter((m) => m.to[0] === "owner@example.com").length, 1);
});
