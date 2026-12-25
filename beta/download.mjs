// Public downloads: GET /api/download/:platform redirects to the GitHub
// release asset of the current version. No sign-in. Each one logs an
// anonymous `download` event: platform, version and country, nothing else.
import { digest, record } from "./api.mjs";
import { currentRelease, FALLBACK, platformSizes } from "./releases.mjs";

export const REPO = "https://github.com/Youdahe123/youdaheDB";
// Release asset names, from the Release workflow.
export const PLATFORMS = {
  "mac-arm": (v) => "youdahedb-app-" + v + "-aarch64-apple-darwin.dmg",
  "mac-intel": (v) => "youdahedb-app-" + v + "-x86_64-apple-darwin.dmg",
  linux: (v) => "youdahedb-app-" + v + "-x86_64-unknown-linux-gnu.AppImage",
  windows: (v) => "youdahedb-app-" + v + "-x86_64-pc-windows-msvc.msi",
};
// Starts with a letter or digit and never contains "..", so a tag can only
// name one release, never step out of releases/download/.
const SAFE = /^(?!.*\.\.)[0-9A-Za-z][0-9A-Za-z.-]{0,59}$/;

// A stored version or tag that could break out of the URL path is ignored.
const usable = (r) => (SAFE.test(r?.version ?? "") && SAFE.test(r?.tag ?? "") ? r : FALLBACK);
export const assetUrl = (platform, { version, tag }) =>
  REPO + "/releases/download/" + tag + "/" + PLATFORMS[platform](version);

const headers = {
  "Cache-Control": "no-store",
  "X-Content-Type-Options": "nosniff",
  "Referrer-Policy": "no-referrer",
};
const text = (status, body) =>
  new Response(body + "\n", { status, headers: { ...headers, "Content-Type": "text/plain; charset=utf-8" } });

// services: { db, ip, country }
export async function download(request, { db, ip, country }) {
  if (request.method !== "GET" && request.method !== "HEAD") return text(405, "Method not allowed.");
  const platform = new URL(request.url).pathname.slice("/api/download/".length);
  if (!Object.hasOwn(PLATFORMS, platform)) return text(404, "Unknown platform. Use mac-arm, mac-intel, linux or windows.");
  const now = Math.floor(Date.now() / 1000);
  // 30 per IP per 10 minutes. Only a digest of the IP is kept, and only until
  // the window ends. A broken limiter never blocks a download.
  try {
    await db.run("DELETE FROM beta_limits WHERE expires<=?", now);
    const hit = await db.get(
      "INSERT INTO beta_limits VALUES (?,1,?) ON CONFLICT(id) DO UPDATE SET requests=requests+1 RETURNING requests",
      await digest("dl-ip:" + ip + 600),
      now + 600,
    );
    if (hit?.requests > 30) return text(429, "Too many downloads. Wait a few minutes and try again.");
  } catch {}
  const release = usable(await currentRelease(db));
  // Releases before 0.1.8 have no .msi; say so rather than redirect to a 404.
  if (platform === "windows" && !(await platformSizes(db, release)).windows)
    return text(404, "Version " + release.version + " has no Windows app.");
  const location = assetUrl(platform, release);
  if (request.method === "GET") {
    const where = /^[A-Z][A-Z0-9]$/.test(country ?? "") ? country : "XX";
    await record(db, now, "download", null, null, platform + " " + release.version + " " + where);
  }
  return new Response(null, { status: 302, headers: { ...headers, Location: location } });
}
