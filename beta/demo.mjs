// DEMO data for the loopback admin preview (ADMIN_DEMO=1 node beta/dev.mjs).
// Fake people at example.com, a believable funnel over ten days, some
// feedback, and a fake Supabase waitlist. Never used by the Worker.
import { hashCode } from "./codes.mjs";

const DAY = 86400;
const names = [
  "ana.lima", "ben.okafor", "chen.wei", "dana.kowalski", "eli.marsh",
  "farah.haddad", "gus.lindqvist", "hana.sato", "ivan.petrov", "jo.mensah",
  "kai.nakamura", "lena.fischer", "riley.park", "omar.aziz", "priya.rao",
  "sam.ortega",
];
const roles = ["Engineer", "Developer", "Student", "Founder", "Researcher", "Engineer", "Developer", "Student"];
const sources = ["GitHub", "X / Twitter", "Reddit", "GitHub", "A friend or coworker", "LinkedIn", "GitHub", "Newsletter",
  "Search", "Reddit", "GitHub", "X / Twitter", "GitHub", "LinkedIn", "Reddit", "Search"];
const projects = [
  "Local-first notes app that syncs over WebRTC",
  "Telemetry store for a fleet of Raspberry Pis",
  "Course project: building a toy LSM tree",
  "Embedded cache for our checkout service",
  "Benchmarking crash recovery against SQLite",
  "Offline inventory for a small bakery",
  "Learning Rust storage internals",
  "Event log for a multiplayer game server",
];
const feedback = [
  [0, "idea", "Would love a way to export a table to CSV straight from the console.", "console", "done"],
  [1, "bug", "The installer opened twice when I double-clicked the DMG. Second window was blank.", "download", "seen"],
  [2, "praise", "kill -9 test held up. Nice work on the WAL.", "console", "new"],
  [0, "bug", "Query tab loses my text when I switch to Traces and back.", "console", "new"],
  [null, "other", "Is there a Linux build planned?", "feedback", "new"],
  [4, "idea", "A dark/light toggle for the docs would help reading at night.", "docs", "done"],
];

// Small deterministic PRNG so the preview looks the same on every start.
function rng(seed) {
  return () => {
    seed = (seed + 0x6d2b79f5) | 0;
    let t = Math.imul(seed ^ (seed >>> 15), 1 | seed);
    t = (t + Math.imul(t ^ (t >>> 7), 61 | t)) ^ t;
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

export async function seedDemo(conn, now = Math.floor(Date.now() / 1000)) {
  const rand = rng(16);
  const jitter = (hours) => Math.floor(rand() * hours * 3600);
  const invited = now - 10 * DAY - 6 * 3600;
  const cutoff = invited - 3600;
  const people = names.map((n, i) => ({
    member: "demo-" + String(i + 1).padStart(2, "0") + "-" + n.replace(".", "-"),
    email: n + "@example.com",
    source: sources[i],
  }));
  const ev = conn.prepare(
    "INSERT INTO beta_events(at,type,member,email,detail) VALUES(?,?,?,?,?)",
  );
  const code = conn.prepare(
    "INSERT INTO beta_codes(hash,member,email,created,revoked) VALUES(?,?,?,?,?)",
  );
  for (const [i, p] of people.entries()) {
    // Riley holds the preview code, so signing in with it shows up live.
    const raw = i === 12 ? "YDB-TEST-TEST-TEST-TEST" : "YDB-DEMO-" + String(i).padStart(4, "0") + "-0000-0000";
    code.run(await hashCode(raw), p.member, p.email, invited, i === 15 ? 1 : 0);
  }
  // Sign-in day per person (0..10 sign in), then survey, download, return.
  const signinDay = [10, 10, 10, 9, 9, 8, 7, 6, 4, 2, 1];
  for (let i = 0; i < 11; i++) {
    const p = people[i];
    let t = now - signinDay[i] * DAY + jitter(8);
    if (i === 9) {
      ev.run(t - 120, "email_start", p.member, p.email, null);
      ev.run(t, "email_verify", p.member, p.email, null);
    } else ev.run(t, "code_signin", p.member, p.email, null);
    if (i < 8) {
      t += 180 + jitter(0.2);
      const role = roles[i];
      ev.run(t, "survey_complete", p.member, p.email, role + " · " + p.source);
      conn
        .prepare("INSERT INTO beta_profiles VALUES(?,?,?,?,?)")
        .run(p.member, role, projects[i], p.source, t);
    }
    if (i < 6) {
      t += 40 + jitter(0.1);
      ev.run(t, "installer_download", p.member, p.email, null);
    }
    if (i === 2 || i === 6) ev.run(t + 900, "logout", p.member, p.email, null);
  }
  // Three come back this week after downloading.
  for (const [i, ago] of [[0, 0.2], [1, 1.4], [3, 3.1]]) {
    const p = people[i];
    ev.run(now - Math.floor(ago * DAY), "code_signin", p.member, p.email, null);
  }
  ev.run(now - 2 * DAY, "installer_download", people[0].member, people[0].email, null);
  // Mistyped and revoked codes; a keyed IP tag, never the code.
  ev.run(now - 9 * DAY, "code_fail", null, null, "malformed ip:3f9a1c0d2e");
  ev.run(now - 9 * DAY + 60, "code_fail", null, null, "unknown ip:3f9a1c0d2e");
  ev.run(now - 5 * DAY, "admin_revoke", people[15].member, people[15].email, null);
  ev.run(now - 4 * DAY, "code_fail", people[15].member, people[15].email, "revoked ip:b27e40a915");
  ev.run(now - 5 * 3600, "code_fail", null, null, "unknown ip:c81d5f3a07");
  for (const [n, [who, kind, message, page, status]] of feedback.entries()) {
    const at = now - (8 - n) * DAY + jitter(10);
    const p = who == null ? null : people[who];
    conn
      .prepare("INSERT INTO beta_feedback(id,created,email,kind,message,page,status) VALUES(?,?,?,?,?,?,?)")
      .run("demo-feedback-" + n, at, p?.email ?? null, kind, message, page, status);
    ev.run(at, "feedback", p?.member ?? null, p?.email ?? null, kind);
  }
  // Two people have the app's download page open right now.
  for (const i of [0, 1])
    conn
      .prepare("INSERT INTO beta_sessions(id,email,member,stage,sent,expires) VALUES(?,?,?,'ready',?,?)")
      .run("demo-session-" + i, people[i].email, people[i].member, now - 3600, now + 20 * 3600);
  // The waitlist: the 16 invited joined before the cutoff, 3 after it.
  const waitlist = people.map((p, i) => ({
    id: p.member,
    email: p.email,
    created_at: new Date((cutoff - (36 - i * 2) * DAY + jitter(20)) * 1000).toISOString(),
    source: p.source,
  }));
  for (const [i, n] of ["tess.moreau", "uma.berg", "vic.adeyemi"].entries())
    waitlist.push({
      id: "demo-late-" + i,
      email: n + "@example.com",
      created_at: new Date((now - (6 - i * 2) * DAY + jitter(20)) * 1000).toISOString(),
      source: ["GitHub", "Reddit", "X / Twitter"][i],
    });
  return { waitlist, cutoff: cutoff * 1000 };
}
