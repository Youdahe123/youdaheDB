// Loopback-only review. No Supabase calls, no outgoing mail or persistent profiles.
import { createServer } from "node:http";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { extname } from "node:path";
import { beta } from "./api.mjs";
import { admin } from "./admin.mjs";
import { download } from "./download.mjs";
import { status, runChecks } from "./status.mjs";
import { installs, refresh } from "./installs.mjs";
import { hashCode } from "./codes.mjs";
import { message as welcomeMail } from "./welcome.mjs";
import { seedDemo, fakeCloudflare, fakeReleases, fakeRegistries, seedStatusHistory } from "./demo.mjs";
const conn = new DatabaseSync(":memory:");
conn.exec(readFileSync(new URL("schema.sql", import.meta.url), "utf8"));
// ADMIN_DEMO=1 fills the store with a fake cohort and waitlist. Otherwise the
// preview has one permanent access code. Its member is fixed, so the survey
// is asked once per process, then skipped like a returning user.
const demo = process.env.ADMIN_DEMO === "1" ? await seedDemo(conn) : null;
if (!demo)
  conn
    .prepare("INSERT INTO beta_codes(hash,member,email,created) VALUES(?,?,?,?)")
    .run(await hashCode("YDB-TEST-TEST-TEST-TEST"), "preview-code", "beta@example.com", 0);
// GitHub releases and the installer store are always offline fakes here.
const releases = await fakeReleases();
if (demo) await releases.seedCurrent(conn);
const port = Number(process.env.PORT || 4173);
const db = {
  get: (sql, ...params) => conn.prepare(sql).get(...params),
  run: (sql, ...params) => conn.prepare(sql).run(...params),
  all: (sql, ...params) => conn.prepare(sql).all(...params),
  batch(list) {
    conn.exec("BEGIN");
    try {
      for (const [sql, ...params] of list) conn.prepare(sql).run(...params);
      conn.exec("COMMIT");
    } catch (e) {
      conn.exec("ROLLBACK");
      throw e;
    }
  },
};
const adminServices = {
  db,
  preview: true,
  token: "admin-dev",
  ip: "loopback",
  cutoff: demo?.cutoff ?? Date.now(),
  waitlist: async () => demo?.waitlist ?? [],
  // DEMO only. Without it the Traffic tab shows its setup card.
  cfAnalytics: demo ? fakeCloudflare() : null,
  github: releases.github,
  // npm and PyPI stats are always fakes here: numbers in DEMO, otherwise
  // "not available yet". DL_EXTERNAL=pending|down shows the other states.
  fetch: fakeRegistries(process.env.DL_EXTERNAL || (demo ? "" : "pending")),
  dlCache: {},
  kv: releases.kv,
};
// The production response headers for static files, from web/_headers.
const rules = new Map();
{
  let at = null;
  for (const line of readFileSync(new URL("../web/_headers", import.meta.url), "utf8").split("\n")) {
    if (!line.trim() || line.trim().startsWith("#")) continue;
    if (!/^\s/.test(line)) rules.set((at = line.trim()), {});
    else if (at) {
      const i = line.indexOf(":");
      rules.get(at)[line.slice(0, i).trim()] = line.slice(i + 1).trim();
    }
  }
}
const services = {
  db,
  preview: { email: "beta@example.com", code: "624815" },
  secret: crypto.randomUUID(),
  ip: "loopback",
  member: async () => crypto.randomUUID(),
  installer: async (key) =>
    process.env.BETA_DMG ? readFileSync(process.env.BETA_DMG) : releases.kv.store.get(key) ?? null,
};
// /api/status calls GitHub, PyPI and npm only with STATUS_LIVE=1. Otherwise a
// fake upstream answers: every registry on the current version, and
// STATUS_FAKE=degraded|down puts npm one version behind or PyPI offline.
// STATUS_FAKE=stale: one good run, then every run fails (the last good answer
// is served, marked stale). STATUS_FAKE=error: the endpoint answers 500.
// STATUS_HISTORY=1 seeds 90 days of DEMO uptime history.
if (process.env.STATUS_HISTORY === "1") seedStatusHistory(conn);
const statusCache = {};
let statusBroken = false;
const statusServices = () => ({
  db,
  cache: statusCache,
  ip: "loopback",
  fetch: process.env.STATUS_LIVE === "1" ? fetch : fakeUpstream,
  run: (s) => (statusBroken ? Promise.reject(Error("fake failure")) : runChecks(s)),
});
async function fakeUpstream(url) {
  await new Promise((r) => setTimeout(r, 40 + Math.random() * 80));
  const v = db.get("SELECT value FROM beta_settings WHERE key='current_version'")?.value ?? "0.1.4";
  const behind = v.replace(/\d+$/, (n) => Math.max(0, n - 1));
  if (url.includes("pypi.org") && process.env.STATUS_FAKE === "down") throw Error("fake outage");
  const body = url.includes("pypi.org")
    ? { info: { version: v } }
    : url.includes("npmjs.org")
      ? { "dist-tags": { latest: process.env.STATUS_FAKE === "degraded" ? behind : v } }
      : { tag_name: "v" + v, draft: false };
  return Response.json(body);
}
const types = {
  ".html": "text/html",
  ".js": "text/javascript",
  ".mjs": "text/javascript",
  ".css": "text/css",
  ".woff2": "font/woff2",
  ".svg": "image/svg+xml",
  ".png": "image/png",
  ".webm": "video/webm",
  ".json": "application/json",
  ".webmanifest": "application/manifest+json",
};
createServer(async (req, res) => {
  try {
    if (
      !["localhost:" + port, "127.0.0.1:" + port].includes(req.headers.host)
    ) {
      res.writeHead(403).end();
      return;
    }
    const url = new URL("http://" + req.headers.host + req.url);
    // Public downloads redirect to the real GitHub asset; DL_COUNTRY fakes
    // Cloudflare's country header.
    if (url.pathname.startsWith("/api/download/")) {
      const chunks = [];
      for await (const c of req) chunks.push(c);
      const body = req.method === "POST" ? Buffer.concat(chunks) : undefined;
      const result = await download(new Request(url, { method: req.method, body }), {
        db,
        ip: "loopback",
        country: process.env.DL_COUNTRY,
      });
      res.writeHead(result.status, Object.fromEntries(result.headers)).end(await result.text());
      return;
    }
    // The homepage counter. Fake numbers with ADMIN_DEMO=1; INSTALLS_LIVE=1
    // reads the real pip and npm counts.
    if (url.pathname === "/api/installs") {
      if (process.env.INSTALLS_LIVE === "1") await refresh({ db });
      const result = demo && process.env.INSTALLS_LIVE !== "1"
        ? Response.json({ website: 134, pip: 540, npm: 365, total: 1039 })
        : await installs(new Request(url, { method: req.method }), { db });
      res.writeHead(result.status, Object.fromEntries(result.headers)).end(await result.text());
      return;
    }
    // The welcome email as each system gets it. Nothing is sent.
    if (url.pathname === "/dev/welcome") {
      const os = url.searchParams.get("os") || "mac-arm";
      const names = { "mac-arm": "Mac", windows: "Windows", linux: "Linux" };
      if (!names[os]) return void res.writeHead(404).end();
      const mail = welcomeMail({ platform: os, number: 1040 });
      const bar = `<div style="padding:14px;text-align:center;background:#111;font:14px system-ui;color:#aaa">${Object.entries(names)
        .map(([k, v]) => `<a href="?os=${k}" style="color:${k === os ? "#fff" : "#888"};margin:0 10px">${v}</a>`)
        .join("")}<br><span style="display:inline-block;margin-top:8px">Subject: ${mail.subject}</span></div>`;
      res.writeHead(200, { "Content-Type": "text/html; charset=utf-8" }).end(mail.html.replace(/<body[^>]*>/, (b) => b + bar));
      return;
    }
    if (url.pathname === "/api/status") {
      if (process.env.STATUS_FAKE === "error") {
        res.writeHead(500, { "Cache-Control": "no-store" }).end();
        return;
      }
      if (process.env.STATUS_FAKE === "stale" && !statusBroken) {
        await status(new Request(url), statusServices());
        statusBroken = true;
        statusCache.at = 0;
      }
      const result = await status(new Request(url, { method: req.method }), statusServices());
      res.writeHead(result.status, Object.fromEntries(result.headers)).end(await result.text());
      return;
    }
    const api = url.pathname.startsWith("/api/admin/")
      ? admin
      : url.pathname.startsWith("/api/beta/")
        ? beta
        : null;
    if (api) {
      let body = "";
      for await (const part of req) {
        body += part;
        if (body.length > 4096) {
          res.writeHead(413).end();
          return;
        }
      }
      const request = new Request(url, {
        method: req.method,
        headers: req.headers,
        body: body || undefined,
      });
      const result = await api(
        request,
        api === admin ? adminServices : services,
      );
      res.writeHead(result.status, Object.fromEntries(result.headers));
      // Stream, so publish progress lines arrive as they happen.
      if (result.body) for await (const chunk of result.body) res.write(chunk);
      res.end();
      return;
    }
    if (url.pathname === "/download" || url.pathname === "/status") {
      res.writeHead(302, { Location: url.pathname + ".html" }).end();
      return;
    }
    const page = url.pathname === "/" ? "/home.html" : url.pathname;
    if (
      !/^\/(?:(?:beta-fonts|media)\/)?[\w.-]+$/.test(page) ||
      !types[extname(page)]
    ) {
      res.writeHead(404).end();
      return;
    }
    const file = readFileSync(new URL("../web" + page, import.meta.url));
    res.writeHead(200, {
      "Content-Type": types[extname(page)] + "; charset=utf-8",
      "Cache-Control": "no-store",
      "Content-Security-Policy":
        "default-src 'self'; connect-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline' https://fonts.googleapis.com; font-src 'self' https://fonts.gstatic.com; frame-ancestors 'self'; base-uri 'none'",
      ...rules.get(page),
    });
    res.end(file);
  } catch (e) {
    if (e.code !== "ENOENT") console.error(e.message);
    res.writeHead(e.code === "ENOENT" ? 404 : 500).end();
  }
}).listen(port, "127.0.0.1", () => {
  console.log("site:  http://127.0.0.1:" + port + "/download");
  console.log(
    "admin: http://127.0.0.1:" + port + "/admin.html  (token admin-dev" +
      (demo ? ", DEMO data" : "") + ")",
  );
});
