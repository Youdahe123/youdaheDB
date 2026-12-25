// Which macOS build beta users download, and promoting a GitHub release to it.
// Injected services (worker.mjs, dev.mjs, tests):
//   github: { list() -> GitHub REST releases, download(url) -> Uint8Array }
//   kv:     { exists(key) -> bool, put(key, bytes) }
const encoder = new TextEncoder();
export const MAX_DMG = 25 * 1024 * 1024; // the KV value limit
// Before migration 0004 runs (or if its tables are empty) downloads keep
// serving the build that was hardcoded until now.
export const FALLBACK = {
  version: "0.1.4",
  tag: "v0.1.4",
  kv_key: "youdaheDB-0.1.4-arm64.dmg",
  sha256: "93a9ae986fab581683bf1ad488b1c1e9d3e45faa5fae37e5d1b984a932056623",
  size: 4455859,
  released_at: null,
  fallback: true,
};
// Installer sizes per platform for the public download page. Publishing saves
// them in beta_settings as `sizes:<version>`; 0.1.4 predates that.
const FALLBACK_SIZES = { "mac-arm": 4455859, "mac-intel": 4767304, linux: 83085816 };
const SIZED = {
  "mac-arm": /-aarch64-apple-darwin\.dmg$/,
  "mac-intel": /-x86_64-apple-darwin\.dmg$/,
  linux: /-x86_64-unknown-linux-gnu\.AppImage$/,
  windows: /-x86_64-pc-windows-msvc\.msi$/,
};
export async function platformSizes(db, rel) {
  let saved = null;
  try {
    saved = JSON.parse((await db.get("SELECT value FROM beta_settings WHERE key=?", "sizes:" + rel.version))?.value ?? "null");
  } catch {}
  const base = rel.version === FALLBACK.version ? FALLBACK_SIZES : {};
  const out = {};
  for (const k of Object.keys(SIZED)) {
    const v = saved?.[k] ?? base[k] ?? (k === "mac-arm" ? rel.size : null);
    out[k] = Number.isSafeInteger(v) && v > 0 ? v : null;
  }
  return out;
}
export const fileName = (version) => "youdaheDB-" + version + "-arm64.dmg";
const DMG = /^youdahedb-app-(.+)-aarch64-apple-darwin\.dmg$/;

export async function currentRelease(db) {
  try {
    const row = await db.get(
      "SELECT r.* FROM beta_settings s JOIN beta_releases r ON r.version=s.value WHERE s.key='current_version'",
    );
    if (row) return row;
  } catch {}
  return FALLBACK;
}

async function sha256(bytes) {
  return Array.from(new Uint8Array(await crypto.subtle.digest("SHA-256", bytes)), (b) =>
    b.toString(16).padStart(2, "0"),
  ).join("");
}
const versionOf = (tag) => String(tag).match(/(\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?)/)?.[1] ?? null;
// Semver-ish compare: numbers first, a pre-release sorts before its release.
export function compare(a, b) {
  const [ma, pa = ""] = String(a).split(/-(.*)/);
  const [mb, pb = ""] = String(b).split(/-(.*)/);
  const x = ma.split(".").map(Number),
    y = mb.split(".").map(Number);
  for (let i = 0; i < 3; i++) if ((x[i] || 0) !== (y[i] || 0)) return (x[i] || 0) - (y[i] || 0);
  if (pa === pb) return 0;
  return !pa ? 1 : !pb ? -1 : pa.localeCompare(pb);
}

// GitHub releases, shared for 5 minutes per github service object.
const cache = new WeakMap();
async function githubReleases(github) {
  const hit = cache.get(github);
  if (hit && hit.until > Date.now()) return hit.value;
  const value = Promise.resolve().then(() => github.list());
  cache.set(github, { until: Date.now() + 5 * 60 * 1000, value });
  value.catch(() => cache.delete(github));
  return value;
}
function shape(r) {
  const assets = r.assets || [];
  const dmg = assets.find((a) => DMG.test(a.name));
  return {
    tag: r.tag_name,
    version: versionOf(r.tag_name),
    name: r.name || r.tag_name,
    publishedAt: r.published_at || null,
    prerelease: !!r.prerelease,
    notes: typeof r.body === "string" ? r.body.slice(0, 20000) : "",
    htmlUrl: r.html_url || null,
    dmg: dmg ? { name: dmg.name, size: dmg.size, url: dmg.browser_download_url } : null,
    sums: assets.find((a) => a.name === "SHA256SUMS")?.browser_download_url ?? null,
    sizes: Object.fromEntries(
      Object.entries(SIZED).map(([k, re]) => [
        k,
        assets.find((a) => a.name.startsWith("youdahedb-app-") && re.test(a.name))?.size ?? null,
      ]),
    ),
  };
}

export async function listReleases({ db, github }) {
  const current = await currentRelease(db);
  let rows = [];
  try {
    rows = (await db.all("SELECT * FROM beta_releases")) ?? [];
  } catch {}
  const local = new Map(rows.map((r) => [r.version, r]));
  let gh = [],
    githubError = null;
  try {
    gh = (await githubReleases(github)).filter((r) => !r.draft).map(shape);
  } catch (e) {
    githubError = "GitHub releases are unavailable right now (" + (e?.message || "error") + ").";
  }
  const out = gh.map((r) => {
    const l = local.get(r.version);
    local.delete(r.version);
    return {
      ...r,
      dmg: r.dmg ? { name: r.dmg.name, size: r.dmg.size } : null,
      sums: undefined,
      sizes: undefined,
      isCurrent: r.version === current.version,
      wasReleasedToBeta: !!l,
      releasedAt: l?.released_at ?? null,
    };
  });
  // Versions released to beta that GitHub no longer lists (or can't be reached).
  for (const l of local.values())
    out.push({
      tag: l.tag,
      version: l.version,
      name: l.tag,
      publishedAt: null,
      prerelease: l.version.includes("-"),
      notes: l.notes || "",
      htmlUrl: null,
      dmg: { name: l.kv_key, size: l.size },
      isCurrent: l.version === current.version,
      wasReleasedToBeta: true,
      releasedAt: l.released_at,
    });
  out.sort((a, b) => compare(b.version, a.version));
  return {
    current: {
      version: current.version,
      tag: current.tag,
      size: current.size,
      sha256: current.sha256,
      releasedAt: current.released_at,
      fallback: !!current.fallback,
    },
    releases: out,
    githubError,
  };
}

class Refused extends Error {
  constructor(status, message) {
    super(message);
    this.status = status;
  }
}
// Everything that can be checked before any download. Throws Refused.
export async function plan({ db, github }, body) {
  const tag = body?.tag;
  if (typeof tag !== "string" || !tag || tag.length > 100) throw new Refused(400, "Pick a release.");
  let list;
  try {
    list = await githubReleases(github);
  } catch {
    throw new Refused(502, "GitHub releases are unavailable right now. Try again in a minute.");
  }
  const raw = list.find((r) => r.tag_name === tag && !r.draft);
  if (!raw) throw new Refused(404, "There's no GitHub release tagged " + tag + ".");
  const r = shape(raw);
  if (!r.version) throw new Refused(422, tag + " isn't a version tag.");
  if (r.prerelease && body.allowPrerelease !== true)
    throw new Refused(409, tag + " is a pre-release. Tick “allow pre-release” to release it anyway.");
  if (!r.dmg) throw new Refused(422, tag + " has no Mac (Apple silicon) installer to release.");
  if (!r.sums) throw new Refused(422, tag + " has no SHA256SUMS, so its installer can't be verified.");
  if (r.dmg.size > MAX_DMG) throw new Refused(422, "The installer is over 25 MiB, too large to store.");
  const from = await currentRelease(db);
  return { release: r, from };
}

// Download, verify, store, then switch. `step(name, extra)` reports progress.
// The D1 switch happens only after the KV write, in one batch.
export async function publish({ db, github, kv }, { release: r, from }, step, actor = "admin") {
  const key = fileName(r.version);
  step("downloading");
  const sums = new TextDecoder().decode(await github.download(r.sums));
  const line = sums.split(/\r?\n/).find((l) => l.trim().split(/\s+\*?/)[1] === r.dmg.name);
  const expected = line?.trim().split(/\s+/)[0]?.toLowerCase();
  if (!/^[0-9a-f]{64}$/.test(expected || ""))
    throw new Refused(422, "SHA256SUMS doesn't list " + r.dmg.name + ".");
  let known = null;
  try {
    known = await db.get("SELECT sha256, kv_key FROM beta_releases WHERE version=?", r.version);
  } catch {}
  let uploaded = false,
    size = r.dmg.size;
  if (known?.sha256 === expected && known.kv_key === key && (await kv.exists(key))) {
    step("verifying", { skipped: true });
    step("uploading", { skipped: true });
  } else {
    const bytes = await github.download(r.dmg.url, MAX_DMG);
    if (bytes.byteLength > MAX_DMG) throw new Refused(422, "The installer is over 25 MiB, too large to store.");
    step("verifying");
    const actual = await sha256(bytes);
    if (actual !== expected)
      throw new Refused(422, "Checksum mismatch: the download doesn't match SHA256SUMS. Nothing was changed.");
    size = bytes.byteLength;
    step("uploading");
    await kv.put(key, bytes);
    uploaded = true;
  }
  const now = Math.floor(Date.now() / 1000);
  await db.batch([
    [
      `INSERT INTO beta_releases(version,tag,kv_key,sha256,size,notes,released_at,released_by) VALUES(?,?,?,?,?,?,?,?)
       ON CONFLICT(version) DO UPDATE SET tag=excluded.tag, kv_key=excluded.kv_key, sha256=excluded.sha256,
         size=excluded.size, notes=excluded.notes, released_at=excluded.released_at, released_by=excluded.released_by`,
      r.version,
      r.tag,
      key,
      expected,
      size,
      r.notes,
      now,
      actor,
    ],
    [
      "INSERT INTO beta_settings(key,value) VALUES('current_version',?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
      r.version,
    ],
    [
      "INSERT INTO beta_settings(key,value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
      "sizes:" + r.version,
      JSON.stringify({ ...r.sizes, "mac-arm": size }),
    ],
  ]);
  step("live");
  return { current: { version: r.version, tag: r.tag, size, sha256: expected, releasedAt: now }, from: from.version, uploaded };
}
export { Refused };
