// Adversarial tests for GET /api/download/:platform.
import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import worker from "./worker.mjs";
import { download } from "./download.mjs";

const PREFIX = "/Youdahe123/youdaheDB/releases/download/";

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
const cols = (sql) => sql.prepare("PRAGMA table_info(beta_releases)").all().map((c) => c.name);
// Make `version`/`tag` current, bypassing admin validation (a tampered row).
function setCurrent(sql, version, tag) {
  const names = cols(sql);
  const row = Object.fromEntries(names.map((n) => [n, null]));
  Object.assign(row, { version, tag });
  for (const n of names) if (row[n] === null) row[n] = n.endsWith("_at") || n === "size" ? 0 : "x";
  sql.prepare(`INSERT OR REPLACE INTO beta_releases(${names.join(",")}) VALUES(${names.map(() => "?").join(",")})`).run(
    ...names.map((n) => row[n]),
  );
  sql.prepare("INSERT OR REPLACE INTO beta_settings(key,value) VALUES('current_version',?)").run(version);
}
const form = () => new URLSearchParams({ email: "a@example.com" });
const go = (db, path, method = "POST") =>
  download(new Request("https://test.invalid/api/download/" + path, { method, body: method === "POST" ? form() : undefined }), { db, ip: "1.2.3.4", country: "US" });

function assertPinned(loc) {
  const u = new URL(loc);
  assert.equal(u.origin, "https://github.com", loc);
  assert.ok(u.pathname.startsWith(PREFIX), "escapes release prefix after normalisation: " + u.pathname);
}

test("attack: platform path tricks never redirect", async () => {
  const { db } = store();
  const huge = "a".repeat(100_000);
  for (const p of ["../mac-arm", "mac-arm/..", "mac-arm%2F..%2F..", "%6Dac-arm", "mac-arm%00", "mac-arm?x=1/", huge, "..%2f..%2fevil.com", "//evil.com", "constructor", "hasOwnProperty"]) {
    const r = await go(db, p);
    if (r.status === 302) assertPinned(r.headers.get("location"));
    else assert.equal(r.status, 404, p.slice(0, 40));
  }
});

test("attack: tampered version/tag stays on the repo's release-download path", async () => {
  for (const [v, t] of [["0.1.4/../../x", "v0.1.4"], ["0.1.4", "v@evil.com"], ["0.1.4", "%2e%2e"], ["0.1.4", "a/b"], ["..", "v0.1.4"], ["0.1.4", ".."], ["0.1.4", "."]]) {
    const { sql, db } = store();
    setCurrent(sql, v, t);
    const r = await go(db, "mac-arm");
    assert.equal(r.status, 302);
    assertPinned(r.headers.get("location"));
  }
});

test("attack: OPTIONS / PUT are refused, no CORS opened", async () => {
  const { db } = store();
  for (const m of ["OPTIONS", "PUT", "DELETE", "PATCH"]) {
    const r = await go(db, "mac-arm", m);
    assert.equal(r.status, 405, m);
    assert.equal(r.headers.get("access-control-allow-origin"), null);
  }
});

test("attack: worker without D1 still redirects, no throw", async () => {
  const r = await worker.fetch(new Request("https://test.invalid/api/download/linux", { method: "POST", body: form() }), { ASSETS: { fetch: () => new Response("x") } }, {});
  assert.equal(r.status, 302);
  assertPinned(r.headers.get("location"));
  assert.equal(r.headers.get("cache-control"), "no-store");
});

test("attack: limiter holds under 60 parallel requests", async () => {
  const { db } = store();
  const rs = await Promise.all(Array.from({ length: 60 }, () => go(db, "linux")));
  assert.equal(rs.filter((r) => r.status === 302).length, 30);
  const r = rs.find((r) => r.status === 429);
  assert.equal(r.headers.get("cache-control"), "no-store");
});
