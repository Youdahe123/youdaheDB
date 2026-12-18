-- Uptime history for the public status page (/api/status, status.html).
--   npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0005_status.sql
-- The cron trigger in wrangler.jsonc runs every check every 5 minutes and
-- writes one row per check here, plus a per-day rollup. Both keep 90 days.
CREATE TABLE IF NOT EXISTS status_checks (
  at INTEGER NOT NULL,          -- unix seconds of the run
  id TEXT NOT NULL,             -- check id: website, downloads, database, ...
  status TEXT NOT NULL,         -- up | degraded | down
  latency_ms INTEGER
);
CREATE INDEX IF NOT EXISTS status_checks_id_at ON status_checks(id, at);
-- Incidents only read the rows that weren't up; this keeps that read small.
CREATE INDEX IF NOT EXISTS status_checks_bad ON status_checks(at) WHERE status != 'up';
-- One row per check per UTC day, so the 90-day bars read 540 rows, not 150k.
CREATE TABLE IF NOT EXISTS status_daily (
  id TEXT NOT NULL,
  day TEXT NOT NULL,            -- YYYY-MM-DD, UTC
  up INTEGER NOT NULL DEFAULT 0,
  degraded INTEGER NOT NULL DEFAULT 0,
  down INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (id, day)
);
