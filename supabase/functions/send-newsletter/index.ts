// Sends one newsletter to everyone on the waitlist, through Resend, using the
// RESEND_API_KEY secret already set for send-waitlist-email.
//
// Called by hand, never by the browser. Every request must carry
//   x-newsletter-token: <NEWSLETTER_TOKEN secret>
// Body (JSON):
//   { subject, html, text?, attachments?: [{filename, content(base64), content_id}],
//     mode: "count" | "test" | "send", test_to?: "you@example.com", skip?: ["a@b.c"] }
// "count" sends nothing and returns the list size. "test" sends to test_to only.
// "send" sends one email per address (nobody sees another), skipping `skip`,
// and returns the addresses it sent to so a re-run can skip them.
// Templates should contain {{unsubscribe_url}}; it is filled per recipient.

import { createClient } from "jsr:@supabase/supabase-js@2";
import { unsubHeaders, unsubLinks } from "../_shared/unsub.ts";

const RESEND_KEY = Deno.env.get("RESEND_API_KEY");
const TOKEN = Deno.env.get("NEWSLETTER_TOKEN");
// A person, not a brand inbox: mail from a name gets opened and replied to more,
// and replies are what tell Gmail the list wants this.
const FROM = Deno.env.get("NEWSLETTER_FROM") ?? "Youdahe from youdaheDB <youdahe@youdahedb.dev>";
const REPLY_TO = "youdaheasfaw@gmail.com";

const admin = createClient(
  Deno.env.get("SUPABASE_URL")!,
  Deno.env.get("SUPABASE_SERVICE_ROLE_KEY")!,
);

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function sendOne(to: string, b: any) {
  // Per-recipient unsubscribe: {{unsubscribe_url}} in the template becomes this
  // address's signed link, and the List-Unsubscribe headers get Gmail's
  // one-click button.
  const { page } = await unsubLinks(to);
  const fill = (t: string) => t.replaceAll("{{unsubscribe_url}}", page);
  const res = await fetch("https://api.resend.com/emails", {
    method: "POST",
    headers: { Authorization: `Bearer ${RESEND_KEY}`, "Content-Type": "application/json" },
    body: JSON.stringify({
      from: FROM, to: [to], reply_to: REPLY_TO, subject: b.subject,
      html: fill(b.html), ...(b.text ? { text: fill(b.text) } : {}),
      headers: await unsubHeaders(to),
      ...(b.attachments?.length ? { attachments: b.attachments } : {}),
    }),
  });
  return { ok: res.ok, status: res.status, detail: res.ok ? "" : (await res.text()).slice(0, 200) };
}

Deno.serve(async (req) => {
  if (!TOKEN || req.headers.get("x-newsletter-token") !== TOKEN) return new Response("forbidden", { status: 403 });
  if (!RESEND_KEY) return new Response("RESEND_API_KEY is not set", { status: 500 });
  const b = await req.json();
  if (!b.subject || !b.html) return new Response("subject and html are required", { status: 400 });

  if (b.mode === "test") {
    if (!b.test_to) return new Response("test_to is required", { status: 400 });
    return Response.json(await sendOne(b.test_to, b));
  }

  const { data, error } = await admin.from("waitlist").select("email").order("created_at");
  if (error) return new Response(error.message, { status: 500 });
  const seen = new Set<string>(), list: string[] = [];
  for (const r of data ?? []) {
    const e = String(r.email ?? "").trim();
    if (e && !seen.has(e.toLowerCase())) { seen.add(e.toLowerCase()); list.push(e); }
  }
  const skip = new Set<string>((b.skip ?? []).map((e: string) => e.toLowerCase()));
  const todo = list.filter((e) => !skip.has(e.toLowerCase()));
  if (b.mode !== "send") return Response.json({ list: list.length, to_send: todo.length });

  const sent: string[] = [], failed: { email: string; status: number; detail: string }[] = [];
  for (const e of todo) {
    const r = await sendOne(e, b);
    if (r.ok) sent.push(e); else failed.push({ email: e, status: r.status, detail: r.detail });
    await sleep(550); // Resend's default limit is 2 requests a second
  }
  return Response.json({ list: list.length, sent: sent.length, failed, sent_to: sent });
});
