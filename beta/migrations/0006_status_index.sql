-- An index for the status cron's prune (DELETE ... WHERE at < ?).
--   npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0006_status_index.sql
-- Without it every run, 288 a day, read the whole table. That passed D1's
-- free limit of 5 million rows read a day on 2026-12-29.
CREATE INDEX IF NOT EXISTS status_checks_at ON status_checks(at);
