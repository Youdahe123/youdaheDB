-- Event history, feedback triage and admin sessions. Apply once:
--   npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0003_events_admin.sql
-- (ALTER TABLE is not repeatable; a second run fails on the duplicate column.)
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
CREATE TABLE IF NOT EXISTS admin_sessions (
  id TEXT PRIMARY KEY,
  token TEXT NOT NULL,
  created INTEGER NOT NULL,
  expires INTEGER NOT NULL
);
ALTER TABLE beta_feedback ADD COLUMN status TEXT NOT NULL DEFAULT 'new';

-- Backfill what the tables already prove, marked detail 'backfill'
-- (survey rows carry role and source like live ones): a finished survey, and
-- any sign-in whose session is still alive. Older sign-ins left no trace.
INSERT INTO beta_events(at, type, member, email, detail)
  SELECT p.completed, 'survey_complete', p.member,
    (SELECT email FROM beta_codes c WHERE c.member = p.member LIMIT 1),
    p.role || ' · ' || p.source
  FROM beta_profiles p;
INSERT INTO beta_events(at, type, member, email, detail)
  SELECT s.sent, CASE WHEN EXISTS(SELECT 1 FROM beta_codes c WHERE c.member = s.member)
    THEN 'code_signin' ELSE 'email_verify' END, s.member, s.email, 'backfill'
  FROM beta_sessions s
  WHERE s.stage IN ('project', 'ready') AND s.member IS NOT NULL;
