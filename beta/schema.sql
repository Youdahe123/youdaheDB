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
