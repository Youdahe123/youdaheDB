# Releasing

`.github/workflows/release.yml` runs when you push a `vX.Y.Z` tag. It builds and
smoke-tests every platform, the desktop app and the SDKs, then publishes one
GitHub Release. The tag must match the version in `Cargo.toml`,
`app/src-tauri/tauri.conf.json`, `sdk/python/pyproject.toml` and
`sdk/node/package.json`.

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

## Publishing the SDKs

After the GitHub Release is published, the `pypi` and `npm` jobs upload the
same SDK files to PyPI and npm under the name `youdahedb`. This only happens for
stable tags. A tag with a suffix, such as `v0.2.0-rc.1`, is never published to
a registry.

Each registry is opt-in. A registry that isn't set up is skipped with a
`::notice::`, so it never makes a release fail. Do the setup once.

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

npm trusted publishing (OIDC) can only be configured on a package that already
exists. Use a token for the first release, then switch to OIDC.

1. Create an account at https://www.npmjs.com/signup and turn on 2FA
   (Account > Two-Factor Authentication).
2. First release, with a token: go to Access Tokens > Generate New Token >
   Granular Access Token. Give it Read and write permission on packages, the
   shortest expiry you're comfortable with, and turn on "Bypass two-factor
   authentication" so CI can publish. Store it without echoing it:
   `gh secret set NPM_TOKEN --repo Youdahe123/youdaheDB` (paste the token when
   it asks).
3. After `youdahedb` is on npm, go to npmjs.com > youdahedb > Settings >
   Trusted Publisher and choose GitHub Actions. Set the organization or user to
   `Youdahe123`, the repository to `youdaheDB` and the workflow filename to
   `release.yml`. Leave the environment empty. Then:
   - `gh variable set NPM_TRUSTED_PUBLISHING --body true --repo Youdahe123/youdaheDB`
   - `gh secret delete NPM_TOKEN --repo Youdahe123/youdaheDB`, and revoke the
     token on npmjs.com
   - Optionally, under the package's Settings > Publishing access, choose
     "Require two-factor authentication and disallow tokens".

As long as `NPM_TOKEN` is set, the job uses the token. Without it, the job uses
OIDC when `NPM_TRUSTED_PUBLISHING` is `true`. In both cases the package is
published with provenance.
