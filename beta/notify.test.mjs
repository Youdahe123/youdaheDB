import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { existsSync, readFileSync } from "node:fs";
import { DAILY, message, notify } from "./notify.mjs";
import { download } from "./download.mjs";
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
const post = (email) =>
  new Request("https://test.invalid/api/download/linux", { method: "POST", body: new URLSearchParams({ email }) });
const count = { website: 135, pip: 540, npm: 365, total: 1040 };

test("notify: once per new person, after the download is counted", async () => {
  const { db } = store();
  const told = [];
  const go = (email) => download(post(email), { db, ip: "1.2.3.4", country: "US", onNew: (d) => told.push(d) });
  await go("a@example.com");
  await go(" A@example.com ");
  await go("b@example.com");
  await go("not an address");
  assert.deepEqual(told.map((d) => d.email), ["a@example.com", "b@example.com"]);
  assert.equal(told[0].platform, "linux");
  const sent = [];
  assert.equal(await notify({ db, send: async (m) => sent.push(m) }, told[1]), true);
  assert.equal(sent[0].subject, "Download #3: b@example.com");
});
test("notify: the message has the person, the counts and a cat that exists", () => {
  const seen = new Set();
  for (let website = 135; website < 138; website++) {
    const m = message({ email: "a@example.com", platform: "mac-arm", version: "0.1.9", count: { ...count, website } });
    for (const part of [m.text, m.html]) for (const s of ["a@example.com", "1,040", "540", "365", "Mac (Apple silicon), v0.1.9"]) assert.ok(part.includes(s), s);
    const cat = m.html.match(/https:\/\/youdahedb\.dev(\/media\/[\w/.-]+)/)[1];
    assert.ok(existsSync(new URL("../web" + cat, import.meta.url)), cat);
    seen.add(cat);
  }
  assert.equal(seen.size, 3);
  // before the first pip and npm counts are in
  const early = message({ email: "a@b.co", platform: "linux", version: "1", count: { website: 1, pip: null, npm: null, total: null } });
  assert.doesNotMatch(early.text + early.html, /null|undefined|NaN/);
});
test("notify: an address can't put markup in the mail", () => {
  const m = message({ email: '"><img/src=x>@a.b', platform: "linux", version: "1", count });
  assert.doesNotMatch(m.html, /<img\/src/);
});
test("notify: a flood stops at the daily cap, and a failed send breaks nothing", async () => {
  const { db } = store();
  const who = { email: "a@example.com", platform: "linux", version: "1" };
  let sent = 0;
  for (let i = 0; i < DAILY + 20; i++) await notify({ db, send: async () => sent++ }, who);
  assert.equal(sent, DAILY);
  const fresh = store();
  assert.equal(await notify({ db: fresh.db, send: async () => { throw Error("down"); } }, who), false);
  const thrown = await download(post("a@example.com"), { db: fresh.db, ip: "1", onNew: () => { throw Error("boom"); } });
  assert.equal(thrown.status, 302);
});
test("notify: the Worker sends only when both secrets are set, and only to that address", async (t) => {
  const calls = [];
  t.mock.method(globalThis, "fetch", async (url, init) => (calls.push([url, JSON.parse(init.body)]), new Response("{}")));
  const run = async (env) => {
    const { sql } = store();
    const BETA_DB = {
      prepare: (s) => ({ bind: (...p) => ({ first: async () => sql.prepare(s).get(...p) ?? null, run: async () => sql.prepare(s).run(...p), all: async () => ({ results: sql.prepare(s).all(...p) }) }) }),
    };
    const later = [];
    const r = await worker.fetch(post("new@example.com"), { BETA_DB, ...env }, { waitUntil: (p) => later.push(p) });
    assert.equal(r.status, 302);
    await Promise.all(later);
  };
  await run({});
  await run({ RESEND_API_KEY: "k" });
  await run({ NOTIFY_EMAIL: "owner@example.com" });
  assert.equal(calls.length, 0);
  await run({ RESEND_API_KEY: "k", NOTIFY_EMAIL: "owner@example.com" });
  assert.equal(calls.length, 2); // the other one is the welcome email
  const [note] = calls.filter((c) => c[1].to[0] === "owner@example.com");
  assert.equal(note[0], "https://api.resend.com/emails");
  assert.deepEqual(note[1].to, ["owner@example.com"]);
});
