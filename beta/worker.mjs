import { beta } from "./api.mjs";
import { admin } from "./admin.mjs";
import { download } from "./download.mjs";
import { status, record } from "./status.mjs";
import { notify } from "./notify.mjs";
import { welcome } from "./welcome.mjs";
import { installs, refresh } from "./installs.mjs";

// The public status result: cached per isolate, and in the Cache API so
// every isolate in a colo shares it (status.mjs).
const statusCache = {};
const installsCache = {};
function statusEdge(origin) {
  const key = (k) => new Request(origin + "/__status-cache/" + k);
  return {
    async get(k) {
      const hit = await caches.default.match(key(k));
      return hit ? hit.text() : null;
    },
    put: (k, body, seconds) =>
      caches.default.put(
        key(k),
        new Response(body, {
          headers: { "Content-Type": "application/json", "Cache-Control": "public, max-age=" + seconds },
        }),
      ),
  };
}

const d1 = (BETA_DB) => ({
  get: (sql, ...params) =>
    BETA_DB.prepare(sql)
      .bind(...params)
      .first(),
  run: (sql, ...params) =>
    BETA_DB.prepare(sql)
      .bind(...params)
      .run(),
  batch: (list) =>
    BETA_DB.batch(list.map(([sql, ...params]) => BETA_DB.prepare(sql).bind(...params))),
  all: async (sql, ...params) =>
    (
      await BETA_DB.prepare(sql)
        .bind(...params)
        .all()
    ).results,
});

// Everyone on the Supabase waitlist, paged. Server-side only.
async function waitlist({ SUPABASE_URL, SUPABASE_SERVICE_ROLE_KEY }) {
  if (!SUPABASE_URL || !SUPABASE_SERVICE_ROLE_KEY) throw Error("No waitlist configuration");
  const rows = [];
  for (let page = 0; page < 50; page++) {
    const url = new URL("/rest/v1/waitlist", SUPABASE_URL);
    url.search = new URLSearchParams({
      select: "id,email,created_at,source",
      order: "created_at.asc,id.asc",
      limit: "1000",
      offset: String(page * 1000),
    });
    const result = await fetch(url, {
      headers: {
        apikey: SUPABASE_SERVICE_ROLE_KEY,
        Authorization: "Bearer " + SUPABASE_SERVICE_ROLE_KEY,
      },
    });
    if (!result.ok) throw Error("Waitlist unavailable");
    const batch = await result.json();
    rows.push(...batch);
    if (batch.length < 1000) break;
  }
  return rows;
}

// Zone (and optionally account) analytics through the GraphQL API. Null
// until CF_API_TOKEN and CF_ZONE_ID are set; the token stays in the Worker.
function cloudflare({ CF_API_TOKEN, CF_ZONE_ID, CF_ACCOUNT_ID }) {
  if (!CF_API_TOKEN || !CF_ZONE_ID) return null;
  return {
    zone: CF_ZONE_ID,
    account: CF_ACCOUNT_ID || null,
    script: "youdahedb",
    async graphql(query, variables) {
      const r = await fetch("https://api.cloudflare.com/client/v4/graphql", {
        method: "POST",
        headers: {
          Authorization: "Bearer " + CF_API_TOKEN,
          "Content-Type": "application/json",
        },
        body: JSON.stringify({ query, variables }),
      });
      let body = null;
      try {
        body = await r.json();
      } catch {}
      if (!r.ok && !body?.errors?.length)
        throw Error("Cloudflare analytics answered HTTP " + r.status);
      return body;
    },
  };
}

// Releases of the public repo. One object per isolate so its 5-minute cache
// (in releases.mjs) survives between requests.
let gh = null;
// npm, PyPI and GitHub numbers for the Downloads view, 10 minutes per isolate.
const dlCache = {};
function github({ GITHUB_TOKEN }) {
  const headers = {
    "User-Agent": "youdahedb-admin",
    ...(GITHUB_TOKEN ? { Authorization: "Bearer " + GITHUB_TOKEN } : {}),
  };
  return (gh ??= {
    async list() {
      const r = await fetch(
        "https://api.github.com/repos/Youdahe123/youdaheDB/releases?per_page=30",
        { headers: { ...headers, Accept: "application/vnd.github+json" } },
      );
      if (!r.ok) throw Error("GitHub answered HTTP " + r.status);
      return r.json();
    },
    // Release assets redirect to GitHub's object storage; read at most `max`.
    async download(url, max = 64 * 1024) {
      const r = await fetch(url, { headers: { "User-Agent": headers["User-Agent"], Accept: "application/octet-stream" } });
      if (!r.ok) throw Error("GitHub answered HTTP " + r.status + " for an asset");
      if (Number(r.headers.get("content-length")) > max) return new Uint8Array(max + 1);
      const reader = r.body.getReader();
      const parts = [];
      let size = 0;
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        size += value.byteLength;
        if (size > max) {
          await reader.cancel().catch(() => {});
          return new Uint8Array(max + 1);
        }
        parts.push(value);
      }
      const all = new Uint8Array(size);
      let at = 0;
      for (const p of parts) all.set(p, at), (at += p.byteLength);
      return all;
    },
  });
}

export default {
  // The */5 cron in wrangler.jsonc: uptime history for /api/status,
  // and the pip and npm counts for /api/installs. A failed run is skipped, never thrown.
  async scheduled(controller, env, ctx) {
    try {
      if (env?.BETA_DB) await Promise.all([record({ db: d1(env.BETA_DB) }), refresh({ db: d1(env.BETA_DB) })]);
      else console.error("status history: no BETA_DB binding");
    } catch (e) {
      console.error("status history: scheduled failed:", e?.message ?? e);
    }
  },
  async fetch(request, env, ctx) {
    const path = new URL(request.url).pathname;
    if (path.startsWith("/api/admin/")) {
      if (!env.BETA_DB || !env.ADMIN_TOKEN)
        return Response.json(
          { error: "Admin is disabled. Set the ADMIN_TOKEN secret." },
          { status: 503, headers: { "Cache-Control": "no-store", "X-Robots-Tag": "noindex, nofollow" } },
        );
      // Memoised per request: overview and timeseries ask twice at most.
      let list;
      return admin(request, {
        db: d1(env.BETA_DB),
        token: env.ADMIN_TOKEN,
        ip: request.headers.get("cf-connecting-ip") || "unknown",
        cutoff: Date.parse(env.BETA_CUTOFF),
        waitlist: () => (list ??= waitlist(env)),
        cfAnalytics: cloudflare(env),
        github: github(env),
        fetch: (url, init) => fetch(url, init),
        dlCache,
        kv: {
          async exists(key) {
            const { keys } = await env.MAC_BUILDS.list({ prefix: key, limit: 1 });
            return keys.some((k) => k.name === key);
          },
          put: (key, bytes) => env.MAC_BUILDS.put(key, bytes),
        },
      });
    }
    if (path === "/api/status")
      return status(request, {
        db: env.BETA_DB ? d1(env.BETA_DB) : null,
        cache: statusCache,
        edge: typeof caches === "undefined" ? null : statusEdge(new URL(request.url).origin),
        ip: request.headers.get("cf-connecting-ip") || "unknown",
      });
    if (path === "/api/installs")
      return installs(request, { db: env.BETA_DB ? d1(env.BETA_DB) : null, cache: installsCache });
    // Public installer links. Without D1 they still redirect (to the
    // fallback version), they just aren't counted.
    if (path.startsWith("/api/download/")) {
      const none = async () => null;
      return download(request, {
        db: env.BETA_DB ? d1(env.BETA_DB) : { get: none, run: none, all: none },
        ip: request.headers.get("cf-connecting-ip") || "unknown",
        country: request.cf?.country,
        onNew: (who) => {
          if (!env.BETA_DB || !env.NOTIFY_EMAIL || !env.RESEND_API_KEY) return;
          const mail = (to) => async (message) => {
            const r = await fetch("https://api.resend.com/emails", {
              method: "POST",
              headers: { Authorization: "Bearer " + env.RESEND_API_KEY, "Content-Type": "application/json" },
              body: JSON.stringify({ from: "youdaheDB <hello@youdahedb.dev>", to: [to], reply_to: env.NOTIFY_EMAIL, ...message }),
            });
            if (!r.ok) throw Error("HTTP " + r.status);
          };
          const db = d1(env.BETA_DB), ip = request.headers.get("cf-connecting-ip") || "unknown";
          ctx.waitUntil(notify({ db, send: mail(env.NOTIFY_EMAIL) }, who));
          ctx.waitUntil(welcome({ db, ip, send: mail(who.email) }, who));
        },
      });
    }
    if (!path.startsWith("/api/beta/"))
      return env.ASSETS.fetch(request);
    try {
      const {
        BETA_DB,
        MAC_BUILDS,
        OTP_SECRET,
        SUPABASE_URL,
        SUPABASE_SERVICE_ROLE_KEY,
        RESEND_API_KEY,
        BETA_CUTOFF,
      } = env;
      if (
        !BETA_DB ||
        !MAC_BUILDS ||
        !OTP_SECRET ||
        !SUPABASE_URL ||
        !SUPABASE_SERVICE_ROLE_KEY ||
        !RESEND_API_KEY ||
        !Number.isFinite(Date.parse(BETA_CUTOFF))
      )
        throw Error("Missing beta configuration");
      return await beta(request, {
        db: d1(BETA_DB),
        secret: OTP_SECRET,
        ip: request.headers.get("cf-connecting-ip") || "unknown",
        async member(email) {
          // Only invite the existing cohort. Joining the public waitlist later
          // must not grant immediate access to the private binary.
          const url = new URL("/rest/v1/waitlist", SUPABASE_URL);
          url.search = new URLSearchParams({
            select: "id",
            email: "eq." + email,
            created_at: "lte." + new Date(BETA_CUTOFF).toISOString(),
            limit: "1",
          });
          const result = await fetch(url, {
            headers: {
              apikey: SUPABASE_SERVICE_ROLE_KEY,
              Authorization: "Bearer " + SUPABASE_SERVICE_ROLE_KEY,
            },
          });
          if (!result.ok) throw Error("Waitlist lookup unavailable");
          const member = (await result.json())[0]?.id;
          if (member) return member;
          const invite = await BETA_DB.prepare(
            "SELECT member FROM beta_invites WHERE email = ?",
          ).bind(email).first();
          return invite?.member || null;
        },
        deliver(email, code) {
          // Keep the response identical whether or not this address was invited.
          ctx.waitUntil(
            fetch("https://api.resend.com/emails", {
              method: "POST",
              headers: {
                Authorization: "Bearer " + RESEND_API_KEY,
                "Content-Type": "application/json",
              },
              body: JSON.stringify({
                from: "youdaheDB <hello@youdahedb.dev>",
                to: [email],
                subject: "Your youdaheDB sandbox code",
                text:
                  "Your private beta sign-in code is " +
                  code +
                  ". It expires in 10 minutes. If you did not request this, ignore this email.",
              }),
            }).then((r) => {
              if (!r.ok) console.error("Beta mail delivery failed", r.status);
            }),
          );
        },
        async installer(key) {
          return MAC_BUILDS.get(key, "stream");
        },
      });
    } catch {
      return Response.json(
        { error: "Beta access is temporarily unavailable." },
        { status: 503, headers: { "Cache-Control": "no-store" } },
      );
    }
  },
};
