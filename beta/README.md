# Private desktop beta

## Review on this Mac

Run with Node 24 or newer from the repository root.

```sh
BETA_DMG=/absolute/path/to/youdaheDB.dmg node beta/dev.mjs
```

Open http://127.0.0.1:4173/access.html?next=console.html and enter 624815.
The passcode is fixed only in the loopback development server. The
SQLite store is in memory and resets when the process exits. Each fresh
preview login gets a new identity so the questions can be reviewed again.
This server must stay loopback-only. It never loads Supabase or Resend keys.

The preview also accepts one permanent access code, `YDB-TEST-TEST-TEST-TEST`.
Use "I have an access code" on the sign-in page, or open
http://127.0.0.1:4173/download.html?code=YDB-TEST-TEST-TEST-TEST to sign in
directly. Its identity is fixed, so after the first survey it goes straight to
the download.

## Hosted mode

The static site alone cannot authorize downloads. Production uses the root wrangler.jsonc. Use the example in this directory for staging with separate bindings. Only use the hosted handler in worker.mjs for a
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
- Keep the MAC_BUILDS KV namespace private for invited prerelease builds.
  Versioned public releases publish their installers through the Release workflow.
- Validate with a dedicated test address before switching site traffic. Test
  sign-in, an uninvited address, expiration, sign-out and direct installer
  access. The gated page does not trust the old sandbox localStorage flag.

## Access codes

A permanent code looks like `YDB-XXXX-XXXX-XXXX-XXXX` (16 Crockford base32
characters, 80 bits). It never expires. D1 stores only `hashCode(code)` from
codes.mjs in `beta_codes`, with the member and email it signs in as. Revoke one
with `UPDATE beta_codes SET revoked=1 WHERE email=...`. Email links can point to
`/download.html?code=...` to sign in with one click.

## Reading feedback

The form at /feedback.html writes to `beta_feedback`. Read the newest first:

```sh
npx wrangler d1 execute BETA_DB --remote --command "select datetime(created,'unixepoch') at, kind, email, page, message from beta_feedback order by created desc limit 50"
```
