import { beta } from "./api.mjs";

export default {
  async fetch(request, env, ctx) {
    if (!new URL(request.url).pathname.startsWith("/api/beta/"))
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
        db: {
          get: (sql, ...params) =>
            BETA_DB.prepare(sql)
              .bind(...params)
              .first(),
          run: (sql, ...params) =>
            BETA_DB.prepare(sql)
              .bind(...params)
              .run(),
        },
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
          return MAC_BUILDS.get("youdaheDB-0.1.0-arm64.dmg", "stream");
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
