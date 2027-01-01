import test from "node:test";
import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { DOC, parts, render } from "../scripts/architecture-doc.mjs";

const root = new URL("../", import.meta.url);
const read = (p) => readFileSync(new URL(p, root), "utf8");
const { P: PARTS, jobs, tours } = parts();
const P = { ...jobs, ...PARTS };
const page = read("web/docs.html"), map = read("web/docs-map.js");

test("docs: architecture.md matches the map's parts", () => {
  const doc = readFileSync(DOC, "utf8");
  assert.equal(doc, render(doc), "run: node scripts/architecture-doc.mjs");
});

test("docs: every part is whole, drawn and placed on the map", () => {
  for (const [id, p] of Object.entries(P)) {
    for (const k of ["name", "layer", "tag", "line", "cap", "why"]) assert.ok(p[k], `${id}.${k}`);
    assert.ok(["run", "next", "built", "wip", "plan", "example", "tested"].includes(p.status), id);
    assert.ok(p.steps.length && p.nums.length && p.links.length && p.h > 0, id);
    assert.doesNotMatch(p.draw(), /undefined|NaN/, id);
    assert.match(map, new RegExp(`^  ${id}: \\[`, "m"), `${id} has no place on the map`);
  }
});

test("docs: tours and links go to parts and sections that exist", () => {
  for (const t of tours) for (const [id] of t.steps) if (id) assert.ok(P[id], `${t.id}: ${id}`);
  for (const f of ["web/docs.html", "web/start.html", "web/docs-map.js"]) {
    for (const [, id] of read(f).matchAll(/href="#map-(\w+)"/g)) assert.ok(P[id], `${f}: #map-${id}`);
    for (const [, id] of read(f).matchAll(/href="docs\.html#([\w-]+)"/g)) assert.match(page, new RegExp(`id="${id}"`), `${f}: #${id}`);
  }
  for (const [, id] of page.matchAll(/href="#([\w-]+)"/g)) if (!id.startsWith("map-")) assert.match(page, new RegExp(`id="${id}"`), id);
});

test("docs: links into the repository point at files that exist", () => {
  const all = [page, map, ...Object.values(P).flatMap((p) => p.links.map(([, u]) => u))].join("\n");
  for (const [, f] of all.matchAll(/youdaheDB\/(?:blob|tree)\/main\/([\w./-]+)/g))
    assert.ok(existsSync(new URL(f, root)), f);
});

test("docs: the connections on the map join parts that are on it", () => {
  const edges = map.slice(map.indexOf("const EDGES"), map.indexOf("const REQUESTS"));
  for (const [, a, b] of edges.matchAll(/\['(\w+)', '(\w+)'/g)) assert.ok(P[a] && P[b], `${a} to ${b}`);
  const reqs = map.slice(map.indexOf("const REQUESTS"), map.indexOf("const row"));
  const joined = new Set([...edges.matchAll(/\['(\w+)', '(\w+)'(, 'plan')?/g)].filter((m) => !m[3]).flatMap(([, a, b]) => [`${a} ${b}`, `${b} ${a}`]));
  for (const [, path] of reqs.matchAll(/\['(?:read|write)', '([\w ]+)'/g)) {
    const p = path.split(" ");
    for (let i = 1; i < p.length; i++) assert.ok(joined.has(`${p[i - 1]} ${p[i]}`), `${path}: ${p[i - 1]} to ${p[i]}`);
  }
});
