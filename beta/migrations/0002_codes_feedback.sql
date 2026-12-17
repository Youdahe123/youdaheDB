-- Permanent access codes and the feedback form.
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
  page TEXT
);
