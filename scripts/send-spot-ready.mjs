#!/usr/bin/env node
// Sends the "your spot is ready" email to the beta waitlist, one person per
// request, each with their own permanent access code.
//
//   node scripts/send-spot-ready.mjs          # dry run: list + preview, sends and writes nothing
//   node scripts/send-spot-ready.mjs --send   # the real thing
//
// Needs, for --send: RESEND_API_KEY and REPLY_TO in the environment; the
// supabase CLI logged in; wrangler logged in (run from the repo root).
// Local, uncommitted config: docs/email/spot-ready.recipients.json
//   { "exclude": ["test@…"], "fix": { "typo@gmail.gom": "typo@gmail.com" } }
// Every send is appended to docs/email/spot-ready.sent.jsonl (email, member,
// code hash, Resend id — never the code), and logged people are skipped, so a
// rerun after a failure only sends to whoever is left.

import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync, appendFileSync, existsSync, mkdirSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { canonicalCode, hashCode } from "../beta/codes.mjs";

const ROOT = join(dirname(fileURLToPath(import.meta.url)), "..");
const MAIL = join(ROOT, "docs/email");
const TEMPLATE = join(MAIL, "spot-ready.html");
const CONFIG = join(MAIL, "spot-ready.recipients.json");
const LOG = join(MAIL, "spot-ready.sent.jsonl");
const PROJECT = process.env.SUPABASE_REF || "bhsshtrjkemrdxfwimyr";
const SUBJECT = process.env.SUBJECT || "Your youdaheDB spot is ready";
const FROM = process.env.FROM || "youdaheDB <hello@youdahedb.dev>";
const SEND = process.argv.includes("--send");
const EMAIL_RE = /^[^@\s'"]+@[^@\s'"]+\.[a-z]{2,}$/i;

const sh = (cmd, args) =>
  execFileSync(cmd, args, { cwd: ROOT, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });

function cutoff() {
  const m = readFileSync(join(ROOT, "wrangler.jsonc"), "utf8").match(/"BETA_CUTOFF":\s*"([^"]+)"/);
  if (!m) throw Error("BETA_CUTOFF not found in wrangler.jsonc");
  return m[1];
}

function waitlist() {
  const out = sh("supabase", [
    "db", "query", `--remote=${PROJECT}`, "--read-only",
    "select id, lower(trim(email)) as email, created_at from public.waitlist order by created_at",
  ]);
  return JSON.parse(out.slice(out.indexOf("{"))).rows;
}

function d1(sql) {
  const out = sh("npx", ["wrangler", "d1", "execute", "BETA_DB", "--remote", "--json", "--command", sql]);
  return JSON.parse(out)[0].results;
}

const q = (s) => "'" + String(s).replaceAll("'", "''") + "'";

function newCode() {
  const A = "0123456789ABCDEFGHJKMNPQRSTVWXYZ"; // Crockford base32
  const b = crypto.getRandomValues(new Uint8Array(16));
  const c = Array.from(b, (x) => A[x & 31]).join(""); // 16 chars × 5 bits = 80 bits
  return "YDB-" + c.match(/.{4}/g).join("-");
}

function render(html, { code, url, replyTo }) {
  html = html
    .replaceAll("{{access_code}}", code)
    .replaceAll("{{access_url}}", url)
    .replaceAll("{{unsubscribe_url}}", `mailto:${replyTo}?subject=Unsubscribe`);
  const attachments = [];
  for (const name of new Set([...html.matchAll(/src="([^":/]+\.(?:jpe?g|png|gif))"/g)].map((m) => m[1]))) {
    const cid = name.replace(/[^A-Za-z0-9]/g, "-");
    attachments.push({ filename: name, content: readFileSync(join(MAIL, name)).toString("base64"), content_id: cid });
    html = html.replaceAll(`src="${name}"`, `src="cid:${cid}"`);
  }
  return { html, attachments };
}

// ---------------------------------------------------------------- build list
const config = existsSync(CONFIG) ? JSON.parse(readFileSync(CONFIG, "utf8")) : { exclude: [], fix: {} };
const exclude = new Set(config.exclude.map((e) => e.toLowerCase()));
const fix = Object.fromEntries(Object.entries(config.fix || {}).map(([a, b]) => [a.toLowerCase(), b.toLowerCase()]));
const sent = new Set(
  existsSync(LOG) ? readFileSync(LOG, "utf8").trim().split("\n").filter(Boolean).map((l) => JSON.parse(l).member) : [],
);
const limit = cutoff();
const rows = waitlist();

const list = [], skipped = [];
for (const r of rows) {
  const to = fix[r.email] || r.email;
  if (exclude.has(r.email)) skipped.push([r.email, "excluded"]);
  else if (new Date(r.created_at) > new Date(limit)) skipped.push([r.email, "after BETA_CUTOFF, not a beta member"]);
  else if (!EMAIL_RE.test(to)) skipped.push([r.email, "invalid address"]);
  else if (sent.has(r.id)) skipped.push([to, "already sent"]);
  else list.push({ member: r.id, to, fixed: to !== r.email ? r.email : null });
}

console.log(`${SEND ? "SENDING" : "DRY RUN"} · waitlist ${rows.length} · BETA_CUTOFF ${limit}`);
console.log(`subject: ${SUBJECT}\nfrom:    ${FROM}\n`);
console.log(`will send ${list.length}:`);
for (const p of list) console.log(`  ${p.to}${p.fixed ? `   (fixed from ${p.fixed})` : ""}`);
console.log(`\nskipping ${skipped.length}:`);
for (const [e, why] of skipped) console.log(`  ${e}  — ${why}`);

const template = readFileSync(TEMPLATE, "utf8");
if (!SEND) {
  const sample = newCode();
  const { html } = render(template, {
    code: sample,
    url: "https://youdahedb.dev/download.html?code=" + sample,
    replyTo: "reply@example.com",
  });
  const out = join(process.env.PREVIEW_DIR || join(ROOT, "target"), "spot-ready.preview.html");
  mkdirSync(dirname(out), { recursive: true });
  writeFileSync(out, html.replaceAll("cid:cat-shades-jpg", join(MAIL, "cat-shades.jpg")));
  console.log(`\npreview (sample code, not stored): ${out}`);
  console.log("nothing was sent, no codes were created. Run with --send to send for real.");
  process.exit(0);
}

// ---------------------------------------------------------------- real send
const KEY = process.env.RESEND_API_KEY, REPLY_TO = process.env.REPLY_TO;
if (!KEY || !REPLY_TO) throw Error("set RESEND_API_KEY and REPLY_TO");
d1("select 1 from beta_codes limit 1"); // fail fast if the migration isn't applied

let ok = 0, failed = 0;
for (const p of list) {
  const code = newCode();
  const hash = await hashCode(code);
  if (canonicalCode(code).length !== 16) throw Error("bad code shape");
  if (p.fixed) d1(`insert or ignore into beta_invites(email, member) values (${q(p.to)}, ${q(p.member)})`);
  d1(`insert into beta_codes(hash, member, email, created, revoked) values (${q(hash)}, ${q(p.member)}, ${q(p.to)}, ${Math.floor(Date.now() / 1000)}, 0)`);
  const url = "https://youdahedb.dev/download.html?code=" + code;
  const { html, attachments } = render(template, { code, url, replyTo: REPLY_TO });
  const res = await fetch("https://api.resend.com/emails", {
    method: "POST",
    headers: { Authorization: `Bearer ${KEY}`, "Content-Type": "application/json" },
    body: JSON.stringify({ from: FROM, to: [p.to], reply_to: REPLY_TO, subject: SUBJECT, html, attachments }),
  });
  const body = await res.json().catch(() => ({}));
  if (res.ok && body.id) {
    appendFileSync(LOG, JSON.stringify({ email: p.to, member: p.member, hash, resend: body.id, at: new Date().toISOString() }) + "\n");
    console.log(`  sent    ${p.to}`);
    ok++;
  } else {
    d1(`update beta_codes set revoked=1 where hash=${q(hash)}`); // an unsent code must not work
    console.log(`  FAILED  ${p.to}  ${res.status} ${JSON.stringify(body)}`);
    failed++;
  }
  await new Promise((r) => setTimeout(r, 600)); // stay under Resend's rate limit
}
console.log(`\n${ok} sent, ${failed} failed. Log: ${LOG}`);
process.exit(failed ? 1 : 0);
