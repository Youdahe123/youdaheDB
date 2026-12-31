import test from "node:test";
import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { counts, installs, refresh } from "./installs.mjs";
import worker from "./worker.mjs";

function store() {
  const sql = new DatabaseSync(":memory:");
  sql.exec(readFileSync(new URL("schema.sql", import.meta.url), "utf8"));
  const db = {
    get: async (q, ...p) => sql.prepare(q).get(...p),
    run: async (q, ...p) => sql.prepare(q).run(...p),
  };
  const event = (type) => sql.prepare("INSERT INTO beta_events(at,type) VALUES(1,?)").run(type);
  return { sql, db, event };
}
const T0 = Date.parse("2026-12-30T12:00:00Z");
function registries(pypi, npm) {
  const calls = [];
  const get = async (url) => {
    calls.push(url);
    const v = url.includes("pypistats.org") ? pypi() : npm();
    return v instanceof Response ? v : Response.json(v);
  };
  return { get, calls };
}
const py = (days) => ({ data: Object.entries(days).map(([date, downloads]) => ({ category: "without_mirrors", date, downloads })) });
const np = (days) => ({ downloads: Object.entries(days).map(([day, downloads]) => ({ day, downloads })) });
const ask = (services, method = "GET") => installs(new Request("https://test.invalid/api/installs", { method }), services);

test("installs: the total is website + pip + npm, and waits for all three", async () => {
  const { db, event } = store();
  event("download"), event("download"), event("installer_download"), event("login");
  assert.deepEqual(await counts(db), { website: 3, pip: null, npm: null, total: null });
  const up = registries(() => py({ "2026-12-18": 100, "2026-12-19": 5 }), () => np({ "2026-12-18": 40, "2026-12-19": 0 }));
  await refresh({ db, fetch: up.get, now: () => T0 });
  assert.deepEqual(await counts(db), { website: 3, pip: 105, npm: 40, total: 148 });
  assert.ok(up.calls.some((u) => u.endsWith("/range/2026-12-18:2026-12-30/youdahedb")));
});
test("installs: old days are kept, counts never drop, one read an hour", async () => {
  const { db } = store();
  let p = { "2026-12-18": 100, "2026-12-19": 5 };
  const up = registries(() => py(p), () => np({ "2026-12-18": 1 }));
  await refresh({ db, fetch: up.get, now: () => T0 });
  p = { "2026-12-19": 2, "2026-12-20": 7 }; // the 18th aged out, the 19th came back short
  await refresh({ db, fetch: up.get, now: () => T0 + 300_000 });
  assert.equal(up.calls.length, 2);
  await refresh({ db, fetch: up.get, now: () => T0 + 3600_000 });
  assert.equal(up.calls.length, 4);
  assert.equal((await counts(db)).pip, 112);
});
test("installs: a registry outage or a strange answer keeps the last count", async () => {
  const { db } = store();
  await refresh({ db, fetch: registries(() => py({ "2026-12-18": 9 }), () => np({ "2026-12-18": 4 })).get, now: () => T0 });
  const bad = registries(() => new Response("no", { status: 429 }), () => ({ error: "nope" }));
  await refresh({ db, fetch: bad.get, now: () => T0 + 7200_000 });
  const junk = registries(() => py({ "2026-12-19": "12", "2026-12-20": -5, nonsense: 3 }), () => { throw Error("offline"); });
  await refresh({ db, fetch: junk.get, now: () => T0 + 14400_000 });
  assert.deepEqual(await counts(db), { website: 0, pip: 9, npm: 4, total: 13 });
});
test("installs: the endpoint is cached, read-only and survives a broken database", async () => {
  const { db, event } = store();
  const cache = {};
  assert.equal((await (await ask({ db, cache })).json()).website, 0);
  event("download");
  assert.equal((await (await ask({ db, cache })).json()).website, 0);
  cache.at = 0;
  assert.equal((await (await ask({ db, cache })).json()).website, 1);
  cache.at = 0;
  assert.equal((await ask({ db: null, cache })).status, 200);
  assert.equal((await ask({ db: null, cache: {} })).status, 503);
  assert.equal((await ask({ db, cache }, "POST")).status, 405);
  assert.equal(await (await ask({ db, cache }, "HEAD")).text(), "");
});
test("installs: routed by the Worker, wrangler and the homepage", async () => {
  const r = await worker.fetch(new Request("https://test.invalid/api/installs"), {}, {});
  assert.equal(r.status, 503); // no database bound, so our handler answered
  for (const f of ["../wrangler.jsonc", "wrangler.example.jsonc"])
    assert.match(readFileSync(new URL(f, import.meta.url), "utf8"), /"\/api\/installs"/, f);
  const home = readFileSync(new URL("../web/home.html", import.meta.url), "utf8");
  for (const k of ["total", "website", "pip", "npm"]) assert.match(home, new RegExp('data-count="' + k + '"'));
  assert.match(home, /src="installs\.js/);
});
