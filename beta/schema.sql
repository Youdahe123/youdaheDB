-- Private Cloudflare D1 binding BETA_DB. No database credentials in the browser.
CREATE TABLE IF NOT EXISTS beta_sessions (
  id TEXT PRIMARY KEY,
  email TEXT NOT NULL,
  member TEXT,
  proof TEXT,
  attempts INTEGER NOT NULL DEFAULT 0,
  stage TEXT NOT NULL,
  sent INTEGER NOT NULL,
  expires INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS beta_expiry ON beta_sessions(expires);
CREATE TABLE IF NOT EXISTS beta_limits (
  id TEXT PRIMARY KEY,
  requests INTEGER NOT NULL,
  expires INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS beta_profiles (
  member TEXT PRIMARY KEY,
  role TEXT NOT NULL,
  project TEXT NOT NULL,
  source TEXT NOT NULL,
  completed INTEGER NOT NULL
);

-- Individual invitations outside the original cohort still require email verification.
CREATE TABLE IF NOT EXISTS beta_invites (
  email TEXT PRIMARY KEY,
  member TEXT UNIQUE NOT NULL
);

-- Permanent access codes. Only the SHA-256 of the canonical code is stored.
-- Revoke with revoked=1; codes never expire.
CREATE TABLE IF NOT EXISTS beta_codes (
  hash TEXT PRIMARY KEY,
  member TEXT NOT NULL,
  email TEXT NOT NULL,
  created INTEGER NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS beta_feedback (
  id TEXT PRIMARY KEY,
  created INTEGER NOT NULL,
  email TEXT,
  kind TEXT NOT NULL,
  message TEXT NOT NULL,
  page TEXT,
  status TEXT NOT NULL DEFAULT 'new'
);

-- The email asked for before a download. Same as migration 0007.
CREATE TABLE IF NOT EXISTS download_emails (
  email TEXT PRIMARY KEY,       -- trimmed, lower case, not verified
  first_at INTEGER NOT NULL,    -- unix seconds
  last_at INTEGER NOT NULL,
  downloads INTEGER NOT NULL DEFAULT 1,
  platform TEXT NOT NULL,       -- the latest download's
  version TEXT NOT NULL
);

-- Append-only history for the admin dashboard. Sessions are deleted on expiry
-- and logout, so they can't answer "who signed in". Never holds IPs, codes or
-- passcodes; code_fail keeps at most a keyed, truncated hash of the IP.
CREATE TABLE IF NOT EXISTS beta_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at INTEGER NOT NULL,
  type TEXT NOT NULL,
  member TEXT,
  email TEXT,
  detail TEXT
);
CREATE INDEX IF NOT EXISTS beta_events_at ON beta_events(at);
CREATE INDEX IF NOT EXISTS beta_events_type ON beta_events(type, at);
CREATE INDEX IF NOT EXISTS beta_events_member ON beta_events(member, at);

-- Admin sessions: the SHA-256 of the cookie value, and a fingerprint of the
-- ADMIN_TOKEN that created it, so rotating the secret ends every session.
CREATE TABLE IF NOT EXISTS admin_sessions (
  id TEXT PRIMARY KEY,
  token TEXT NOT NULL,
  created INTEGER NOT NULL,
  expires INTEGER NOT NULL
);

-- The build beta users download. Seeded by migration 0004; empty here so
-- tests and the preview exercise the built-in 0.1.4 fallback.
CREATE TABLE IF NOT EXISTS beta_releases (
  version TEXT PRIMARY KEY,
  tag TEXT NOT NULL,
  kv_key TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  notes TEXT,
  released_at INTEGER,
  released_by TEXT
);
CREATE TABLE IF NOT EXISTS beta_settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL
);

-- Uptime history for /api/status. Same as migrations 0005 and 0006.
CREATE TABLE IF NOT EXISTS status_checks (
  at INTEGER NOT NULL,          -- unix seconds of the run
  id TEXT NOT NULL,             -- check id: website, downloads, database, ...
  status TEXT NOT NULL,         -- up | degraded | down
  latency_ms INTEGER
);
CREATE INDEX IF NOT EXISTS status_checks_id_at ON status_checks(id, at);
-- Incidents only read the rows that weren't up; this keeps that read small.
CREATE INDEX IF NOT EXISTS status_checks_bad ON status_checks(at) WHERE status != 'up';
-- The cron's prune, every 5 minutes, would read the whole table without this.
CREATE INDEX IF NOT EXISTS status_checks_at ON status_checks(at);
-- One row per check per UTC day, so the 90-day bars read 540 rows, not 150k.
CREATE TABLE IF NOT EXISTS status_daily (
  id TEXT NOT NULL,
  day TEXT NOT NULL,            -- YYYY-MM-DD, UTC
  up INTEGER NOT NULL DEFAULT 0,
  degraded INTEGER NOT NULL DEFAULT 0,
  down INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (id, day)
);
