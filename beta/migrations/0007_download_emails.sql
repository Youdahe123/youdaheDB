-- The email asked for before a download. Kept apart from the anonymous
-- `download` events, and never holds an IP or a country.
--   npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0007_download_emails.sql
CREATE TABLE IF NOT EXISTS download_emails (
  email TEXT PRIMARY KEY,       -- trimmed, lower case, not verified
  first_at INTEGER NOT NULL,    -- unix seconds
  last_at INTEGER NOT NULL,
  downloads INTEGER NOT NULL DEFAULT 1,
  platform TEXT NOT NULL,       -- the latest download's
  version TEXT NOT NULL
);
