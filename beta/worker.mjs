import { beta } from "./api.mjs";
import { admin } from "./admin.mjs";

const d1 = (BETA_DB) => ({
  get: (sql, ...params) =>
    BETA_DB.prepare(sql)
      .bind(...params)
      .first(),
  run: (sql, ...params) =>
    BETA_DB.prepare(sql)
      .bind(...params)
      .run(),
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

export default {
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
        async installer() {
          return MAC_BUILDS.get("youdaheDB-0.1.4-arm64.dmg", "stream");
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
