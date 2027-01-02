// Writes the "Part by part" section of docs/architecture.md from
// web/docs-parts.js, so the map and the document can't disagree.
import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

const at = (p) => new URL(`../${p}`, import.meta.url);
export const DOC = at("docs/architecture.md");
const STATUS = { run: "Runs today", built: "Built, not connected", wip: "Being built", plan: "Planned", next: "Built, in the next release", example: "An example you can run", tested: "Runs on every change" };

export function parts() {
  const window = {};
  vm.runInNewContext(readFileSync(at("web/docs-parts.js"), "utf8"), { window });
  return window.YdbParts;
}

export function render(doc) {
  const { P, jobs } = parts();
  let layer = "", out = "";
  for (const p of [...Object.values(jobs), ...Object.values(P)]) {
    if (p.layer !== layer) out += `\n### ${(layer = p.layer)}\n`;
    out += `\n#### ${p.name}\n\n*${STATUS[p.status]}.* ${p.line}\n\n` + p.steps.map((s, i) => `${i + 1}. ${s}\n`).join("") +
      `\n${p.why}\n\n| | |\n|---|---|\n` + p.nums.map(([k, v]) => `| ${k} | ${v} |\n`).join("") +
      `\n${p.links.map(([t, u]) => `[${t}](${u})`).join(" · ")}\n`;
  }
  return doc.replace(/(<!-- parts:.*-->\n)[\s\S]*(<!-- \/parts -->)/, (_, a, b) => a + out + "\n" + b);
}

if (process.argv[1] === fileURLToPath(import.meta.url)) writeFileSync(DOC, render(readFileSync(DOC, "utf8")));
