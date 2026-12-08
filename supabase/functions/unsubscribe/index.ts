// Removes an address from the waitlist.
//
// POST ?e=<email>&t=<token>   from the one-click List-Unsubscribe header
//                             (body "List-Unsubscribe=One-Click"), or from
//                             youdahedb.dev/unsubscribe.html after a click.
// GET does nothing on purpose: mail scanners prefetch links, and a prefetch
// must never unsubscribe anyone.
//
// Deployed with --no-verify-jwt: the signed token is the authorization.

import { createClient } from "jsr:@supabase/supabase-js@2";
import { verifyUnsub } from "../_shared/unsub.ts";

const SITE = Deno.env.get("SITE_URL") ?? "https://youdahedb.dev";
const admin = createClient(Deno.env.get("SUPABASE_URL")!, Deno.env.get("SUPABASE_SERVICE_ROLE_KEY")!);
const cors = {
  "Access-Control-Allow-Origin": SITE,
  "Access-Control-Allow-Methods": "POST, OPTIONS",
  "Access-Control-Allow-Headers": "content-type",
};

Deno.serve(async (req) => {
  if (req.method === "OPTIONS") return new Response(null, { headers: cors });
  if (req.method !== "POST") {
    return new Response(null, { status: 303, headers: { Location: `${SITE}/unsubscribe.html${new URL(req.url).search}` } });
  }
  const u = new URL(req.url);
  const email = (u.searchParams.get("e") ?? "").trim();
  const token = u.searchParams.get("t") ?? "";
  if (!(await verifyUnsub(email, token))) return Response.json({ ok: false, error: "bad link" }, { status: 400, headers: cors });

  const { data, error } = await admin.from("waitlist").select("id, email");
  if (error) return Response.json({ ok: false, error: "try again" }, { status: 500, headers: cors });
  const ids = (data ?? []).filter((r) => String(r.email).trim().toLowerCase() === email.toLowerCase()).map((r) => r.id);
  if (ids.length) {
    const { error: e2 } = await admin.from("waitlist").delete().in("id", ids);
    if (e2) return Response.json({ ok: false, error: "try again" }, { status: 500, headers: cors });
  }
  return Response.json({ ok: true }, { headers: cors });
});
