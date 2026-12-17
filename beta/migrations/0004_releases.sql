-- Beta releases: which build beta users download, switchable from the admin.
--   npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0004_releases.sql
-- Seeds today's build. sha256 and size are the v0.1.4 GitHub release's
-- youdahedb-app-0.1.4-aarch64-apple-darwin.dmg, from its SHA256SUMS.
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
INSERT OR IGNORE INTO beta_releases VALUES (
  '0.1.4', 'v0.1.4', 'youdaheDB-0.1.4-arm64.dmg',
  '93a9ae986fab581683bf1ad488b1c1e9d3e45faa5fae37e5d1b984a932056623', 4455859,
  NULL, CAST(strftime('%s', 'now') AS INTEGER), 'migration');
INSERT OR IGNORE INTO beta_settings VALUES ('current_version', '0.1.4');
