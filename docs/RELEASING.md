# Releasing

`.github/workflows/release.yml` runs when you push a `vX.Y.Z` tag. It builds and
smoke-tests every platform, the desktop app and the SDKs, then publishes one
GitHub Release. The tag must match the version in `Cargo.toml`,
`app/src-tauri/tauri.conf.json`, `sdk/python/pyproject.toml` and
`sdk/node/package.json`.

## Each release

1. Bump the version in those four files, in `app/src-tauri/Cargo.toml`, in both
   `Cargo.lock` files and `sdk/node/package-lock.json`, in `VERSION_FALLBACK`
   in `app/ui/tutorial.js`, and in the download commands in `README.md`.
2. If there is news for app users, update `app/ui/news.js`. Write the release
   notes in `docs/releases/X.Y.Z.md`. Update what the docs say isn't released
   yet.
3. Merge to `main` and wait for CI and QA to pass there. The workflow refuses a
   commit they haven't passed on.
4. Tag that commit `vX.Y.Z` and push the tag.
5. Put the written notes on the release, which starts with only a list of pull
   requests: `gh release edit vX.Y.Z --notes-file docs/releases/X.Y.Z.md`
6. Press Release on the site's admin page. Until then the download page and the
   app's update notice stay on the old version ([beta/README.md](../beta/README.md)).

## Signing the Mac app

Without Apple secrets the app and the `youdahedb-server` inside it are ad-hoc
signed, and macOS blocks the first open. With all six of these repository
secrets, the workflow signs both with a Developer ID, notarizes, staples the
ticket to the app and the `.dmg`, and fails if Gatekeeper rejects either. With
only some of them it fails and names the missing ones.

| secret | value |
|---|---|
| `APPLE_CERTIFICATE` | the "Developer ID Application" certificate and its private key, exported as a `.p12`, in base64 |
| `APPLE_CERTIFICATE_PASSWORD` | the password chosen for that export |
| `APPLE_SIGNING_IDENTITY` | the certificate's name: `Developer ID Application: NAME (TEAMID)` |
| `APPLE_ID` | the Apple Account email |
| `APPLE_PASSWORD` | an app-specific password, not the account's own |
| `APPLE_TEAM_ID` | the 10-character Team ID |

To try them without releasing, run the workflow by hand (Actions > Release >
Run workflow): it builds, signs and checks the app and publishes nothing.

## Publishing the server image

After the GitHub Release is published, the `image` jobs build the Docker image
([docker.md](docker.md)) for amd64 and arm64, test each one, and push them to
`ghcr.io/youdahe123/youdahedb` as `X.Y.Z-amd64` and `X.Y.Z-arm64`, joined as
`X.Y.Z`. `latest` moves too, but only when this is the highest version released,
so re-running an old release can't move it back. Only stable tags are
published. It is off until you turn it on, and no image has been published yet:

1. `gh variable set GHCR_PUBLISH --body true --repo Youdahe123/youdaheDB`
2. After the first publish, open the package under your GitHub profile >
   Packages > youdahedb > Package settings and change its visibility to
   public. GitHub makes a new package private, and making it public can't be
   undone.
3. Remove the "not released yet" note from [docker.md](docker.md) and
   [README.md](../README.md).

There is no secret to add: the jobs use the workflow's own token, with
`packages: write` on those two jobs only.

## Publishing the SDKs

After the GitHub Release is published, the `pypi` and `npm` jobs upload the
same SDK files to PyPI and npm under the name `youdahedb`. This only happens for
stable tags. A tag with a suffix, such as `v0.2.0-rc.1`, is never published to
a registry.

Each registry is opt-in. A registry that isn't set up is skipped with a
`::notice::`, so it never makes a release fail. Do the setup once.

The last job, `npm and PyPI serve the release`, then reads both registries the
way `npm` and `pip` do. It fails if one that is switched on doesn't serve the
new version within about 15 minutes, or serves files that differ from the
GitHub release. The GitHub release is already out by then: fix the registry,
then use "Re-run failed jobs" on the same run. Don't tag again.

### PyPI (Trusted Publishing, no token)

1. Create an account at https://pypi.org/account/register/ and turn on 2FA.
2. Go to https://pypi.org/manage/account/publishing/ and use "Add a new pending
   publisher". The project doesn't exist yet, so it has to be a pending
   publisher. Fill in:
   - PyPI project name: `youdahedb`
   - Owner: `Youdahe123`
   - Repository name: `youdaheDB`
   - Workflow name: `release.yml`
   - Environment name: `pypi`
3. In GitHub, go to Settings > Environments > New environment and name it
   `pypi`. Optionally limit its deployment tags to `v*`.
4. Turn it on: `gh variable set PYPI_PUBLISH --body true --repo Youdahe123/youdaheDB`

The first publish creates the project and turns the pending publisher into a
normal one.

### npm

Use trusted publishing (OIDC). Every publish with a token since v0.1.6 has
failed with `EOTP`, and npm plans to end direct publishing with tokens on
February 28, 2027.

npm expires a publisher that hasn't published once within 2 days; you then have
to delete it and add it again. So add each one just before its first use.

1. On npmjs.com > youdahedb > Settings > Trusted publishing, add a GitHub
   Actions publisher: organization or user `Youdahe123`, repository
   `youdaheDB`, workflow filename `npm-publish.yml`, environment empty, and
   tick `npm publish` (only `npm stage publish` is allowed by default).
2. `gh variable set NPM_TRUSTED_PUBLISHING --body true --repo Youdahe123/youdaheDB`
3. `gh secret delete NPM_TOKEN --repo Youdahe123/youdaheDB`, and revoke the
   token on npmjs.com.
4. Test it with a release npm doesn't have yet:
   `gh workflow run npm-publish.yml --repo Youdahe123/youdaheDB -f tag=vX.Y.Z`
5. Within 2 days before the next release, add a second publisher the same way
   for `release.yml`.
6. Optionally, under the package's Settings > Publishing access, choose
   "Require two-factor authentication and disallow tokens". Trusted publishing
   keeps working.

When `NPM_TRUSTED_PUBLISHING` is `true`, both workflows use OIDC and ignore
`NPM_TOKEN`. Otherwise they use the token. In both cases the package is
published with provenance.

If only the npm job fails, the GitHub release and PyPI are already out and
correct, and `npm install youdahedb` keeps giving the previous version. Fix the
setup, then use "Re-run failed jobs", or run `npm-publish.yml` with the tag.
