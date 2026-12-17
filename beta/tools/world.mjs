// Build web/admin-world.json, the admin Traffic map, from Natural Earth
// 1:110m countries (public domain) as packaged by world-atlas (ISC):
//
//   npm pack world-atlas@2 && tar xzf world-atlas-2.0.2.tgz
//   node beta/tools/world.mjs package/countries-110m.json web/admin-world.json
//
// Run once; only its output is committed. Keeps the TopoJSON idea (shared
// arcs, delta-encoded integers) at 0.1 degree precision, drops Antarctica
// and tags every country with its ISO 3166-1 alpha-2 code, the code
// Cloudflare analytics reports.
import { readFileSync, writeFileSync } from "node:fs";

const [src, out] = process.argv.slice(2);
if (!src || !out) throw Error("usage: node beta/tools/world.mjs countries-110m.json out.json");
const topo = JSON.parse(readFileSync(src, "utf8"));

// Natural Earth short names that don't match Intl's English region names.
const OVERRIDES = {
  "United States of America": "US", "Dem. Rep. Congo": "CD", "Congo": "CG",
  "Central African Rep.": "CF", "S. Sudan": "SS", "Bosnia and Herz.": "BA",
  "Dominican Rep.": "DO", "Eq. Guinea": "GQ", "eSwatini": "SZ", "Falkland Is.": "FK",
  "Fr. S. Antarctic Lands": "TF", "Solomon Is.": "SB", "N. Cyprus": "CY",
  "Somaliland": "SO", "Kosovo": "XK", "W. Sahara": "EH", "Côte d'Ivoire": "CI",
  "Macedonia": "MK", "North Macedonia": "MK", "Myanmar": "MM", "Czechia": "CZ",
  "Timor-Leste": "TL", "Palestine": "PS", "Taiwan": "TW", "Russia": "RU",
  "Vietnam": "VN", "Laos": "LA", "Brunei": "BN", "Turkey": "TR", "Bahamas": "BS",
  "Gambia": "GM", "Cabo Verde": "CV", "Hong Kong": "HK", "Greenland": "GL",
  "Puerto Rico": "PR", "New Caledonia": "NC", "Trinidad and Tobago": "TT",
};
const names = new Intl.DisplayNames(["en"], { type: "region" });
const byName = new Map();
for (let a = 65; a <= 90; a++)
  for (let b = 65; b <= 90; b++) {
    const code = String.fromCharCode(a, b);
    try {
      const n = names.of(code);
      if (n && n !== code) byName.set(n.toLowerCase(), code);
    } catch {}
  }

// Decode the quantized, delta-encoded arcs to degrees, then re-encode at 0.1°.
const { scale, translate } = topo.transform;
const arcs = topo.arcs.map((arc) => {
  let x = 0, y = 0, px = null, py = null;
  const flat = [];
  for (const [dx, dy] of arc) {
    x += dx;
    y += dy;
    const lon = Math.round((x * scale[0] + translate[0]) * 10);
    const lat = Math.round((y * scale[1] + translate[1]) * 10);
    if (px === null) flat.push(lon, lat);
    else if (lon !== px || lat !== py) flat.push(lon - px, lat - py);
    else continue;
    px = lon;
    py = lat;
  }
  return flat;
});

// Absolute points of an arc (or reversed for ~i), in tenths of a degree.
function points(i) {
  const flat = arcs[i < 0 ? ~i : i];
  const pts = [];
  for (let k = 0, x = 0, y = 0; k < flat.length; k += 2) pts.push([(x += flat[k]), (y += flat[k + 1])]);
  return i < 0 ? pts.reverse() : pts;
}
const delta = (pts) => pts.flatMap(([x, y], k) => (k ? [x - pts[k - 1][0], y - pts[k - 1][1]] : [x, y]));
// A ring that crosses the antimeridian (Russia, Fiji) would streak across a
// flat map. Unwrap it, then emit one copy clamped to each side of 180°.
function ringOut(ids) {
  const pts = [];
  for (const id of ids) pts.push(...(pts.length ? points(id).slice(1) : points(id)));
  if (!pts.some((p, k) => k && Math.abs(p[0] - pts[k - 1][0]) > 1800)) return [ids];
  const un = [pts[0].slice()];
  for (let k = 1; k < pts.length; k++) {
    let x = pts[k][0];
    while (x - un[k - 1][0] > 1800) x -= 3600;
    while (x - un[k - 1][0] < -1800) x += 3600;
    un.push([x, pts[k][1]]);
  }
  const clamp = (shift) => un.map(([x, y]) => [Math.max(-1800, Math.min(1800, x + shift)), y]);
  const xs = un.map((p) => p[0]);
  const out = [{ c: delta(clamp(0)) }];
  if (Math.max(...xs) > 1800) out.push({ c: delta(clamp(-3600)) });
  if (Math.min(...xs) < -1800) out.push({ c: delta(clamp(3600)) });
  return out;
}

const missing = [];
const countries = [];
for (const g of topo.objects.countries.geometries) {
  const name = g.properties.name;
  if (name === "Antarctica") continue;
  const code = OVERRIDES[name] ?? byName.get(name.toLowerCase());
  if (!code) missing.push(name);
  const polys = (g.type === "Polygon" ? [g.arcs] : g.arcs).map((rings) => rings.flatMap(ringOut));
  countries.push([code ?? "", name, polys]);
}
if (missing.length) console.warn("no alpha-2 code for:", missing.join(", "));
const doc = {
  about: "Natural Earth 1:110m countries (public domain) via world-atlas 2.0.2 (ISC). Built by beta/tools/world.mjs. Coordinates are tenths of a degree; arcs are delta-encoded [lon,lat,dlon,dlat,...]; a negative arc index ~i means arc i reversed; a ring {c:[...]} is inline delta-encoded points (rings split at the antimeridian).",
  arcs,
  countries,
};
writeFileSync(out, JSON.stringify(doc));
console.log(out, countries.length, "countries,", JSON.stringify(doc).length, "bytes");
