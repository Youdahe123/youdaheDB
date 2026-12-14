# Private desktop beta

## Review on this Mac

Run with Node 24 or newer from the repository root.

```sh
BETA_DMG=/absolute/path/to/youdaheDB.dmg node beta/dev.mjs
```

Open http://127.0.0.1:4173/download. The development server accepts only
beta@example.com. The test inbox appears below the verification form. The
SQLite store is in memory and resets when the process exits. Each fresh
preview login gets a new identity so the questions can be reviewed again.
This server must stay loopback-only. It never loads Supabase or Resend keys.

## Hosted mode, after approval

The static site alone cannot authorize downloads. Use the separate Worker
configuration in this directory with the same web assets. The existing root
deployment is unchanged. Only use the hosted handler in worker.mjs for a
shared environment. It contains no development mail sink.

- Create a private D1 database with schema.sql. Profiles use the Supabase
  waitlist UUID and contain role, intended project, discovery source and time.
  Sessions last 24 hours. The next sign-in by the same member skips the survey.
- Set BETA_CUTOFF to the UTC timestamp that defines the invited waitlist cohort.
  The Worker looks up only a matching waitlist ID. No waitlist export is used.
  Do not grant public read access to the waitlist.
- Set server-side secrets SUPABASE_SERVICE_ROLE_KEY, RESEND_API_KEY and a
  high-entropy OTP_SECRET. Configure the verified Resend sender in worker.mjs.
  Only an eligible sign-in triggers a transactional message. Codes expire after
  ten minutes and five unsuccessful attempts. Delivery errors are logged by
  status without the recipient or passcode.
- Keep R2 private with no public URL or domain. Put the approved Apple silicon
  DMG at youdaheDB-0.1.0-arm64.dmg. Never attach the installer to a public release.
- Validate with a dedicated test address before switching site traffic. Test
  sign-in, an uninvited address, expiration, sign-out and direct installer
  access. The gated page does not trust the old sandbox localStorage flag.
