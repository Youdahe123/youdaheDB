import { roles, sources } from "../web/beta-options.mjs";
import { hashCode } from "./codes.mjs";
import { currentRelease, fileName, platformSizes } from "./releases.mjs";

const encoder = new TextEncoder();
const token = () => crypto.randomUUID().replaceAll("-", "");
export const digest = async (value) =>
  Array.from(
    new Uint8Array(
      await crypto.subtle.digest("SHA-256", encoder.encode(value)),
    ),
    (b) => b.toString(16).padStart(2, "0"),
  ).join("");
// The body as text, or null past `max` bytes. Chunked bodies carry no
// Content-Length, so count what actually arrives.
export async function capped(request, max) {
  if (Number(request.headers.get("content-length")) > max) return null;
  if (!request.body) return "";
  const reader = request.body.getReader(),
    parts = [];
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    size += value.byteLength;
    if (size > max) {
      await reader.cancel().catch(() => {});
      return null;
    }
    parts.push(value);
  }
  const all = new Uint8Array(size);
  let at = 0;
  for (const p of parts) {
    all.set(p, at);
    at += p.byteLength;
  }
  return new TextDecoder().decode(all);
}

function passcode() {
  let n;
  do {
    n = crypto.getRandomValues(new Uint32Array(1))[0];
  } while (n >= 4294000000);
  return String(n % 1000000).padStart(6, "0");
}
const headers = {
  "Cache-Control": "private, no-store",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};
const error = (status, message) =>
  Response.json({ error: message }, { status, headers });
const invalid = () =>
  error(
    400,
    "That code is invalid or expired. Check your latest code or request a new one.",
  );
const login = () => error(401, "Please sign in again.");
const kinds = ["bug", "idea", "praise", "other"];
export const validEmail = (email) =>
  email.length <= 254 && /^[^@\s]+@[^@\s]+\.[^@\s]+$/.test(email);

// Append to the event history. History is a side effect: a failed write is
// swallowed so it can never break the request that caused it.
// One counter per key and window in beta_limits; true once `cap` is passed.
// Only a digest of the key is stored, and only until the window ends.
export async function overLimit(db, key, cap, duration, now = Math.floor(Date.now() / 1000)) {
  await db.run("DELETE FROM beta_limits WHERE expires<=?", now);
  const hit = await db.get(
    "INSERT INTO beta_limits VALUES (?,1,?) ON CONFLICT(id) DO UPDATE SET requests=requests+1 RETURNING requests",
    await digest(key + duration),
    now + duration,
  );
  return hit.requests > cap;
}

export async function record(db, at, type, member, email, detail) {
  try {
    await db.run(
      "INSERT INTO beta_events(at,type,member,email,detail) VALUES(?,?,?,?,?)",
      at,
      type,
      member ?? null,
      email ?? null,
      detail ?? null,
    );
  } catch {}
}

// Preview supplies an isolated mail sink and mock membership. The deployed
// Worker never imports the development server or enables the test inbox.
export async function beta(request, services) {
  const { db, preview, secret } = services;
  const url = new URL(request.url);
  const path = url.pathname.slice("/api/beta/".length);
  const now = Math.floor(Date.now() / 1000);
  const log = (type, member, email, detail) =>
    record(db, now, type, member, email, detail);
  const cookie = preview ? "ydb_preview" : "__Host-ydb_beta";
  const raw = request.headers
    .get("cookie")
    ?.split(/;\s*/)
    .find((v) => v.startsWith(cookie + "="))
    ?.slice(cookie.length + 1);
  const id = raw && /^[0-9a-f]{32}$/.test(raw) ? await digest(raw) : "";
  const row = id
    ? await db.get(
        "SELECT * FROM beta_sessions WHERE id=? AND expires>?",
        id,
        now,
      )
    : null;
  function reply(data, session, seconds = 86400) {
    const h = new Headers(headers);
    if (session !== undefined)
      h.set(
        "Set-Cookie",
        cookie +
          "=" +
          session +
          "; Path=/; HttpOnly; SameSite=Strict; Max-Age=" +
          seconds +
          (preview ? "" : "; Secure"),
      );
    return Response.json(
      {
        ...data,
        ...(preview ? { preview: true, testEmail: preview.email } : {}),
      },
      { headers: h },
    );
  }
  function challenge(email, wait, session) {
    return reply(
      { step: "verify", email, wait },
      session,
      600,
    );
  }
  if (request.method === "GET" && path === "session") {
    if (!row) return reply({ step: "signin" });
    if (row.stage === "verify")
      return challenge(
        row.email,
        Math.max(0, row.sent + 60 - now),
      );
    return reply({ step: row.stage });
  }
  // Public: the version and sizes the download page shows.
  if (request.method === "GET" && path === "release") {
    const rel = await currentRelease(db);
    return Response.json(
      { version: rel.version, size: rel.size, sizes: await platformSizes(db, rel) },
      {
        headers: {
          "Cache-Control": "public, max-age=60",
          "X-Content-Type-Options": "nosniff",
        },
      },
    );
  }
  if (request.method === "GET" && path === "installer") {
    if (row?.stage !== "ready" || !row.member) return login();
    if (
      !(await db.get("SELECT 1 FROM beta_profiles WHERE member=?", row.member))
    )
      return login();
    const rel = await currentRelease(db);
    const file = await services.installer(rel.kv_key);
    if (!file) return error(503, "Installer unavailable.");
    await log("installer_download", row.member, row.email);
    return new Response(file, {
      headers: {
        ...headers,
        "Content-Type": "application/x-apple-diskimage",
        "Content-Disposition":
          'attachment; filename="' + fileName(rel.version) + '"',
        "Cross-Origin-Resource-Policy": "same-origin",
      },
    });
  }
  if (
    request.method !== "POST" ||
    request.headers.get("origin") !== url.origin ||
    !request.headers.get("content-type")?.startsWith("application/json")
  )
    return error(403, "Invalid request.");
  const text = await capped(request, 4096);
  if (text === null) return error(413, "Request too large.");
  let body = null;
  try {
    body = JSON.parse(text);
  } catch {}
  if (!body || typeof body !== "object") return error(400, "Invalid form.");
  if (path === "logout") {
    if (id) await db.run("DELETE FROM beta_sessions WHERE id=?", id);
    if (row?.member && row.stage !== "verify")
      await log("logout", row.member, row.email);
    return reply({ step: "signin" }, "", 0);
  }
  const limited = (key, cap, duration) => overLimit(db, key, cap, duration, now);
  const busy = () =>
    error(429, "Too many requests. Please wait and try again.");
  if (path === "code") {
    // A keyed, truncated hash of the IP: enough to see one source hammering
    // codes, useless for recovering the address.
    const fail = async (reason, who) =>
      log(
        "code_fail",
        who?.member,
        who?.email,
        reason + " ip:" + (await digest(secret + "|ip|" + services.ip)).slice(0, 10),
      );
    if (await limited("code-ip:" + services.ip, 20, 600)) {
      await fail("limited");
      return busy();
    }
    const hash = await hashCode(body.code);
    const grant = hash
      ? await db.get(
          "SELECT member, email, revoked FROM beta_codes WHERE hash=?",
          hash,
        )
      : null;
    // Wrong, revoked and malformed codes all get the same answer.
    if (!grant || grant.revoked) {
      await fail(!hash ? "malformed" : grant ? "revoked" : "unknown", grant);
      return error(400, "That access code isn't valid.");
    }
    const session = token(),
      key = await digest(session);
    await db.run("DELETE FROM beta_sessions WHERE expires<=?", now);
    if (id) await db.run("DELETE FROM beta_sessions WHERE id=?", id);
    const made = await db.get(
      `INSERT INTO beta_sessions(id,email,member,proof,stage,sent,expires)
     VALUES(?,?,?,NULL,CASE WHEN EXISTS(SELECT 1 FROM beta_profiles WHERE member=?) THEN 'ready' ELSE 'project' END,?,?)
     RETURNING stage`,
      key,
      grant.email,
      grant.member,
      grant.member,
      now,
      now + 86400,
    );
    await log("code_signin", grant.member, grant.email);
    return reply({ step: made.stage }, session);
  }
  if (path === "feedback") {
    if (await limited("fb-ip:" + services.ip, 10, 600)) return busy();
    const { kind, message, page } = body;
    let email =
      typeof body.email === "string" ? body.email.trim().toLowerCase() : "";
    if (
      !kinds.includes(kind) ||
      typeof message !== "string" ||
      !message.trim() ||
      message.length > 2000 ||
      (email && !validEmail(email)) ||
      (page !== undefined && (typeof page !== "string" || page.length > 200))
    )
      return error(
        400,
        "Pick a kind and write a message of up to 2000 characters.",
      );
    // Only a signed-in (verified) session vouches for its email.
    if (!email && (row?.stage === "project" || row?.stage === "ready"))
      email = row.email;
    await db.run(
      "INSERT INTO beta_feedback(id,created,email,kind,message,page) VALUES(?,?,?,?,?,?)",
      token(),
      now,
      email || null,
      kind,
      message.trim(),
      page || null,
    );
    await log(
      "feedback",
      row?.stage === "project" || row?.stage === "ready" ? row.member : null,
      email || null,
      kind,
    );
    return Response.json({ ok: true }, { headers });
  }
  if (path === "start") {
    const email =
      typeof body.email === "string" ? body.email.trim().toLowerCase() : "";
    if (!validEmail(email))
      return error(400, "Enter a valid email address.");
    if (preview && email !== preview.email)
      return error(
        400,
        "Use " + preview.email + " in this preview. No real email is sent.",
      );
    await db.run("DELETE FROM beta_sessions WHERE expires<=?", now);
    if (!preview) {
      for (const [key, cap, duration] of [
        ["ip:" + services.ip, 20, 600],
        ["email:" + email, 1, 60],
        ["hour:" + email, 5, 3600],
      ])
        if (await limited(key, cap, duration)) return busy();
    }
    const session = token(),
      key = await digest(session),
      code = preview?.code ?? passcode();
    const member = await services.member(email);
    const proof = await digest(secret + key + code);
    if (id) await db.run("DELETE FROM beta_sessions WHERE id=?", id);
    await db.run(
      "INSERT INTO beta_sessions(id,email,member,proof,stage,sent,expires) VALUES(?,?,?,?,'verify',?,?)",
      key,
      email,
      member,
      proof,
      now,
      now + 600,
    );
    if (!preview && member) services.deliver(email, code);
    if (member) await log("email_start", member, email);
    return challenge(email, 60, session);
  }
  if (!row) return login();
  if (path === "verify") {
    if (
      row.stage !== "verify" ||
      typeof body.code !== "string" ||
      !/^\d{6}$/.test(body.code)
    )
      return invalid();
    // Every guess first takes one of the 5 attempts in a single statement, so
    // parallel guesses can't all pass the cap before any of them counts.
    const guess = await db.get(
      "UPDATE beta_sessions SET attempts=attempts+1 WHERE id=? AND stage='verify' AND member IS NOT NULL AND attempts<5 AND expires>? RETURNING proof",
      id,
      now,
    );
    if (!guess) return invalid();
    const proof = await digest(secret + id + body.code);
    if (guess.proof !== proof) return invalid();
    // A single conditional update consumes the challenge, even on concurrent requests.
    const session = token(),
      key = await digest(session);
    const used = await db.get(
      `UPDATE beta_sessions SET id=?,proof=NULL,expires=?,
     stage=CASE WHEN EXISTS(SELECT 1 FROM beta_profiles WHERE member=beta_sessions.member) THEN 'ready' ELSE 'project' END
     WHERE id=? AND proof=? AND stage='verify' AND expires>? RETURNING stage`,
      key,
      now + 86400,
      id,
      proof,
      now,
    );
    if (!used) return invalid();
    await log("email_verify", row.member, row.email);
    return reply({ step: used.stage }, session);
  }
  if (path === "complete") {
    if (row.stage !== "project" || !row.member) return login();
    const { role, project, source } = body;
    if (
      !roles.includes(role) ||
      !sources.includes(source) ||
      typeof project !== "string" ||
      !project.trim() ||
      project.length > 500
    )
      return error(
        400,
        "Choose a role, describe your project and select a source.",
      );
    await db.run(
      "INSERT INTO beta_profiles VALUES(?,?,?,?,?) ON CONFLICT(member) DO NOTHING",
      row.member,
      role,
      project.trim(),
      source,
      now,
    );
    await db.run(
      "UPDATE beta_sessions SET stage='ready' WHERE id=? AND stage='project'",
      id,
    );
    await log("survey_complete", row.member, row.email, role + " · " + source);
    return reply({ step: "ready" });
  }
  return error(404, "Unknown route.");
}
