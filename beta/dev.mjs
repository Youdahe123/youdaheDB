// Loopback-only review. No Supabase calls, no outgoing mail or persistent profiles.
import { createServer } from "node:http";
import { DatabaseSync } from "node:sqlite";
import { readFileSync } from "node:fs";
import { extname } from "node:path";
import { beta } from "./api.mjs";
import { hashCode } from "./codes.mjs";
const conn = new DatabaseSync(":memory:");
conn.exec(readFileSync(new URL("schema.sql", import.meta.url), "utf8"));
// One permanent access code for the preview. Its member is fixed, so the
// survey is asked once per process, then skipped like a returning user.
conn
  .prepare("INSERT INTO beta_codes(hash,member,email,created) VALUES(?,?,?,?)")
  .run(await hashCode("YDB-TEST-TEST-TEST-TEST"), "preview-code", "beta@example.com", 0);
const port = Number(process.env.PORT || 4173);
const services = {
  db: {
    get: (sql, ...params) => conn.prepare(sql).get(...params),
    run: (sql, ...params) => conn.prepare(sql).run(...params),
  },
  preview: { email: "beta@example.com", code: "624815" },
  secret: crypto.randomUUID(),
  ip: "loopback",
  member: async () => crypto.randomUUID(),
  installer: async () =>
    process.env.BETA_DMG ? readFileSync(process.env.BETA_DMG) : null,
};
const types = {
  ".html": "text/html",
  ".js": "text/javascript",
  ".mjs": "text/javascript",
  ".css": "text/css",
  ".woff2": "font/woff2",
  ".svg": "image/svg+xml",
  ".png": "image/png",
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
    if (url.pathname.startsWith("/api/beta/")) {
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
      const result = await beta(request, services);
      res.writeHead(result.status, Object.fromEntries(result.headers));
      res.end(Buffer.from(await result.arrayBuffer()));
      return;
    }
    if (url.pathname === "/download") {
      res.writeHead(302, {Location:"/access.html?next=console.html"}).end();
      return;
    }
    const page = url.pathname === "/" ? "/home.html" : url.pathname;
    if (
      !/^\/[\w.-]+$|^\/beta-fonts\/[\w.-]+$/.test(page) ||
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
        "default-src 'self'; connect-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; frame-ancestors 'none'; base-uri 'none'",
    });
    res.end(file);
  } catch (e) {
    if (e.code !== "ENOENT") console.error(e.message);
    res.writeHead(e.code === "ENOENT" ? 404 : 500).end();
  }
}).listen(port, "127.0.0.1", () =>
  console.log("http://127.0.0.1:" + port + "/download"),
);
