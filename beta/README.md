# Downloads and the (former) private beta

## Public downloads

Anyone can download after typing an email. `/download.html` is a form that
posts it to `/api/download/:platform` (`mac-arm`, `mac-intel`, `linux`,
`windows`, no sign-in), which 302-redirects to the GitHub release asset of the current version
(`beta_settings.current_version`, the version the admin Releases card picks;
0.1.4 if that's missing):

- mac-arm: `youdahedb-app-X-aarch64-apple-darwin.dmg`
- mac-intel: `youdahedb-app-X-x86_64-apple-darwin.dmg`
- linux: `youdahedb-app-X-x86_64-unknown-linux-gnu.AppImage`
- windows: `youdahedb-app-X-x86_64-pc-windows-msvc.msi` (from 0.1.8; a 404 for
  a release without one, and the page hides its button)

A GET, such as an old link, goes to `/download.html`. The address isn't
verified. It lands in `download_emails` (migration 0007), one row per
address, with no IP or country; if that write fails the download still
starts. The files are public on GitHub, so this asks, it can't enforce.
List them:

```sh
npx wrangler d1 execute youdahedb-beta --remote --command "SELECT email, platform, version, downloads, datetime(last_at,'unixepoch') last FROM download_emails ORDER BY last_at DESC"
```

Each download logs an anonymous `download` event whose detail is
`<platform> <version> <country>` (Cloudflare's `request.cf.country`, `XX` if
unknown). No IP, member, email or user agent. 30 requests per IP per 10
minutes (`beta_limits` keeps only a digest of the IP until the window ends);
a failing D1 never blocks the redirect. `/api/beta/release` also returns
`sizes` per platform; publishing a release stores them as `sizes:<version>`
in `beta_settings`. The admin overview shows the total, a per-day series by
platform, and platforms and countries.

The signed-in `/api/beta/installer` (KV) still works for old links.
/access.html keeps only the access-code box (invite codes and the admin
secret); a valid invite code just goes to /download.html. The email
passcode and survey routes stay in api.mjs but no page uses them, and the
Supabase waitlist table stays as it is.

Production: run migration 0007, then deploy. `npx wrangler deploy` picks up the
`/api/download/*` entry in `run_worker_first`.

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

## Admin dashboard

`/admin.html` (not linked from anywhere) shows the funnel, people, waitlist,
feedback and a live activity feed. Its API is `/api/admin/*` in admin.mjs.

- Auth: the Worker secret `ADMIN_TOKEN` (any length; a long one is much harder to guess). Without it every
  admin route answers 503. Logging in sets an 8-hour `__Host-ydb_admin` cookie
  (HttpOnly, Secure, SameSite=Strict); D1 keeps only its SHA-256, plus a
  fingerprint of the token, so rotating the secret ends every session. Five
  login attempts per IP per 10 minutes.
- History: `beta_events` records sign-ins, rejected codes (a reason and a
  keyed 10-hex IP tag, never the code), email starts and verifications,
  surveys, downloads, feedback, sign-outs and every admin action. A failed
  log write never fails the request.
- Not measurable here: email delivery and opens (they need Resend's API),
  installs and use of the app after download, and sign-ins made before this
  table existed, unless the session was still live when the migration ran.

Production, once:

```sh
openssl rand -hex 32                     # the token; keep it in a password manager
npx wrangler secret put ADMIN_TOKEN      # paste it
npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0003_events_admin.sql
npx wrangler deploy
```

Preview with fake data: `ADMIN_DEMO=1 node beta/dev.mjs`, then open
http://127.0.0.1:4173/admin.html and use the token `admin-dev`. The demo
gives the preview code `YDB-TEST-TEST-TEST-TEST` to riley.park, so signing in
with it shows up live.

### Traffic (Cloudflare analytics)

The Traffic tab reads the Cloudflare GraphQL Analytics API from the Worker
(traffic.mjs): daily zone totals and countries (`httpRequests1dGroups`), the
last 24 h by path, status and country (`httpRequestsAdaptiveGroups`), and
Worker invocations (`workersInvocationsAdaptive`). Each answer is cached in
memory for 5 minutes; the token never reaches the browser. Until it's set up
the tab shows these steps.

Connect Cloudflare:

1. dash.cloudflare.com → My Profile → API Tokens → Create Token → Custom.
   Permissions: Zone · Analytics · Read (add Account · Account Analytics · Read
   for Worker stats). Zone resources: youdahedb.dev.
2. `npx wrangler secret put CF_API_TOKEN`
3. Copy the Zone ID from the youdahedb.dev overview page into `CF_ZONE_ID` in
   wrangler.jsonc `vars` (it isn't secret). Optionally add `CF_ACCOUNT_ID`
   (same page) for Worker stats. Deploy.

Limits: "unique visitors" is the sum of Cloudflare's daily uniques, not
distinct people across days. Per-country visitors exist only as 24 h visits
from the adaptive dataset. On the free plan that dataset can cover less than
24 h or be refused; the tab then labels the window or falls back to daily
totals (no top paths). The map is web/admin-world.json, built once by
beta/tools/world.mjs from world-atlas (Natural Earth 1:110m, public domain).

### A note for every new download

With the `NOTIFY_EMAIL` secret set (`npx wrangler secret put NOTIFY_EMAIL`), an
address's first download sends that person's address, build and the current
counts to it through Resend, with a cat (beta/notify.mjs). Repeat downloads
don't. It stops at 50 a day, because the form takes any address. Delete the
secret to turn it off.

### The welcome email

The same first download sends the person a welcome (beta/welcome.mjs): their
number among all installs (website, pip and npm), a checklist for their system and a few tips. Replies go to
`NOTIFY_EMAIL`; without that secret it isn't sent. At most 5 a day per network
address and 40 a day in all. To see it, run `node beta/dev.mjs` and open
<http://localhost:4173/dev/welcome>. When the app's first-run steps change,
change the checklist too.

### The homepage download counter

`GET /api/installs` (beta/installs.mjs) answers `{website, pip, npm, total}`,
all-time. Website downloads are counted from `beta_events` and are live. The
*/5 cron reads pypistats (without mirrors) and the npm downloads API at most
once an hour and saves every day's count in `beta_settings` under
`installs:pypi` and `installs:npm`, because pypistats drops days after about
180. No migration. Visitors never trigger a registry call, and an outage keeps
the last count. Until the first cron run the homepage hides the strip.

pip and npm counts include automated installs (CI, bots, npm mirrors), so
they are installs, not people. Preview with real numbers:
`INSTALLS_LIVE=1 node beta/dev.mjs`.

### Releasing to beta

New versions still start as a tag: push `vX.Y.Z` and the Release workflow
builds and publishes the GitHub release with its assets and SHA256SUMS. That
doesn't change what beta users get. The admin then promotes a release:

- The Release card (top of the admin overview) lists the GitHub releases of
  Youdahe123/youdaheDB with their notes. Pick one and press Release (or Roll
  back for an older one).
- The Worker downloads `youdahedb-app-<ver>-aarch64-apple-darwin.dmg` and
  SHA256SUMS from the release, refuses a missing asset, a size over 25 MiB or
  a checksum mismatch, stores the file in KV MAC_BUILDS as
  `youdaheDB-<ver>-arm64.dmg` (skipped when that exact sha is already
  stored), and only then switches `beta_settings.current_version` and
  `beta_releases` in one D1 batch. An `admin_release` event records from → to.
- Pre-releases need "Allow pre-release". Rolling back is the same action.
- `/api/beta/installer` serves the current version's KV key and filename;
  `/api/beta/release` (public, cached 60 s) gives the download page its label.
  Until migration 0004 runs, both fall back to the 0.1.4 build.
- GitHub is read anonymously (60 requests an hour, cached 5 minutes). Set
  `npx wrangler secret put GITHUB_TOKEN` (a fine-grained, read-only token) if
  that ever runs short.

Production order for the whole admin:

```sh
npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0003_events_admin.sql
npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0004_releases.sql
npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0005_status.sql
npx wrangler d1 execute youdahedb-beta --remote --file beta/migrations/0006_status_index.sql
npx wrangler secret put ADMIN_TOKEN       # openssl rand -hex 32
npx wrangler secret put CF_API_TOKEN      # optional, for Traffic; CF_ZONE_ID in vars
npx wrangler secret put GITHUB_TOKEN      # optional
npx wrangler deploy
```

0005 adds the uptime history behind /api/status; the */5 cron trigger in
wrangler.jsonc fills it. Until it runs, the status page shows grey bars.

0004 seeds v0.1.4 with the GitHub dmg's sha and trusts that the KV object
`youdaheDB-0.1.4-arm64.dmg` is that file; re-releasing v0.1.4 then skips the
upload. If the KV object is a different build, delete that key first and
release v0.1.4 from the admin so the verified GitHub file replaces it.
