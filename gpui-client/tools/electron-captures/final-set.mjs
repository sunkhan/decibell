#!/usr/bin/env node
// The main screens beside Electron's, as one set:
//   node final-set.mjs --native <dir> --electron <dir> --out <dir> [--sheets <dir>] [--fuzz 2%]
// Reads <screen>-<theme>.png from both capture dirs (decibell-capture --app --all-themes, run.sh with
// CAPTURE_GRAYSCALE_TEXT=1), crops both to the 1280 × 768 content area as pairs.mjs does, and writes
// <out>/<screen>/<theme>-{native,electron,diff}.png, <out>/index.html (each pair side by side, by
// screen and theme), <out>/table.md (screen × theme → % of pixels differing) and, with --sheets, one
// JPEG contact sheet per screen (<sheets>/<screen>.jpg: the seven themes, native above Electron).
// A pixel "differs" when any channel is off by more than the fuzz (magick compare -metric AE -fuzz).
// Zero npm deps; needs ImageMagick 7 (`magick`). final-set.sh runs the whole chain.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

export const SCREENS = [
  "auth",
  "auth-register",
  "main-home",
  "dm-plain",
  "main-server",
  "voice-stage-4",
  "voice-focus",
  "call-stage",
  "settings-appearance",
  "settings-account",
  "server-settings-overview",
  "server-settings-roles",
  "search-results",
  "profile-popup",
  "image-viewer",
];
const THEMES = ["nocturne", "matinee", "graphite", "graphite-light", "console", "console-light", "console-split"];

const opts = { native: null, electron: null, out: null, sheets: null, fuzz: "2%" };
const argv = process.argv.slice(2);
for (let i = 0; i < argv.length; i++) {
  const [k, inline] = argv[i].split(/=(.*)/s);
  const v = inline ?? argv[++i];
  if (k === "--native") opts.native = path.resolve(v);
  else if (k === "--electron") opts.electron = path.resolve(v);
  else if (k === "--out") opts.out = path.resolve(v);
  else if (k === "--sheets") opts.sheets = path.resolve(v);
  else if (k === "--fuzz") opts.fuzz = v;
  else {
    console.error(`final-set.mjs: unknown option ${k}`);
    process.exit(2);
  }
}
if (!opts.native || !opts.electron || !opts.out) {
  console.error("final-set.mjs: --native, --electron and --out are required");
  process.exit(2);
}

function magick(args) {
  const r = spawnSync("magick", args, { encoding: "utf8" });
  if (r.error || r.status > 1) throw new Error(`magick ${args.join(" ")}: ${r.error?.message ?? r.stderr}`);
  return r;
}
function size(file) {
  const [w, h] = magick(["identify", "-format", "%w %h", file]).stdout.trim().split(" ").map(Number);
  return { w, h };
}

const rows = [];
fs.rmSync(opts.out, { recursive: true, force: true });
for (const screen of SCREENS) {
  const dir = path.join(opts.out, screen);
  fs.mkdirSync(dir, { recursive: true });
  for (const theme of THEMES) {
    const g = path.join(opts.native, `${screen}-${theme}.png`);
    const e = path.join(opts.electron, `${screen}-${theme}.png`);
    if (!fs.existsSync(g) || !fs.existsSync(e)) {
      rows.push({ screen, theme, pct: null, note: !fs.existsSync(g) ? "no native capture" : "no Electron capture" });
      continue;
    }
    const native = path.join(dir, `${theme}-native.png`);
    const electron = path.join(dir, `${theme}-electron.png`);
    const diff = path.join(dir, `${theme}-diff.png`);
    // The native capture is the window with its 10 px margin and 32 px title bar: its content area.
    const { w, h } = size(g);
    magick([g, "-crop", `${w - 20}x${h - 52}+10+42`, "+repage", "-background", "black", "-alpha", "remove", "-alpha", "off", native]);
    // An Electron page drawn as a whole window (`framed`) loses its 32 px title-bar band.
    const json = e.replace(/\.png$/, ".json");
    const framed = fs.existsSync(json) && JSON.parse(fs.readFileSync(json, "utf8"))?.framed === true;
    const es = size(e);
    magick([e, ...(framed ? ["-crop", `${es.w}x${es.h - 32}+0+32`, "+repage"] : []), "-background", "black", "-alpha", "remove", "-alpha", "off", electron]);
    const a = size(native);
    const b = size(electron);
    let note = "";
    if (a.w !== b.w || a.h !== b.h) note = `sizes differ (native ${a.w}×${a.h}, Electron ${b.w}×${b.h})`;
    const r = magick(["compare", "-metric", "AE", "-fuzz", opts.fuzz, native, electron, diff]);
    const ae = Number(/^\s*([\d.e+]+)/.exec(r.stderr)?.[1]);
    rows.push({ screen, theme, pct: (100 * ae) / (a.w * a.h), note });
  }
}

// The table (markdown) and the page.
const cell = (r) => (r?.pct == null ? "–" : r.pct.toFixed(2));
const table = [
  `| screen | ${THEMES.join(" | ")} | range |`,
  `|---|${THEMES.map(() => "--:").join("|")}|--:|`,
  ...SCREENS.map((s) => {
    const rs = THEMES.map((t) => rows.find((r) => r.screen === s && r.theme === t));
    const ps = rs.filter((r) => r?.pct != null).map((r) => r.pct);
    const range = ps.length ? `${Math.min(...ps).toFixed(2)}–${Math.max(...ps).toFixed(2)}` : "–";
    return `| \`${s}\` | ${rs.map(cell).join(" | ")} | ${range} |`;
  }),
].join("\n");
fs.writeFileSync(path.join(opts.out, "table.md"), `${table}\n`);

const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
const fig = (src, label) => `<figure><figcaption>${label}</figcaption><a href="${esc(src)}"><img src="${esc(src)}" alt="${label}" loading="lazy"></a></figure>`;
const sections = SCREENS.map((s) => {
  const items = THEMES.map((t) => {
    const r = rows.find((x) => x.screen === s && x.theme === t);
    const head = `<h3>${esc(t)} <span>${r?.pct == null ? esc(r?.note ?? "") : `${r.pct.toFixed(2)} % of pixels differ`}</span></h3>`;
    return `<div class="pair" id="${esc(`${s}-${t}`)}">${head}<div class="row">${fig(`${s}/${t}-native.png`, "native")}${fig(`${s}/${t}-electron.png`, "Electron")}${fig(`${s}/${t}-diff.png`, "difference")}</div></div>`;
  }).join("\n");
  return `<section id="${esc(s)}"><h2>${esc(s)}</h2>\n${items}\n</section>`;
}).join("\n");
const summary = SCREENS.map((s) => `<tr><th><a href="#${esc(s)}">${esc(s)}</a></th>${THEMES.map((t) => `<td><a href="#${esc(`${s}-${t}`)}">${cell(rows.find((r) => r.screen === s && r.theme === t))}</a></td>`).join("")}</tr>`).join("\n");
fs.writeFileSync(
  path.join(opts.out, "index.html"),
  `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>Native vs Electron</title>
<style>
  :root { color-scheme: light dark; --bg: #f4f4f6; --fg: #1d1d22; --muted: #6b6b76; --line: #d6d6de; --card: #fff; }
  @media (prefers-color-scheme: dark) { :root { --bg: #131317; --fg: #e6e6ea; --muted: #9a9aa6; --line: #2c2c34; --card: #1b1b21; } }
  body { margin: 0; padding: 16px; background: var(--bg); color: var(--fg); font: 14px/1.45 system-ui, sans-serif; }
  h1 { font-size: 18px; margin: 0 0 4px; }
  .sub { color: var(--muted); margin: 0 0 16px; }
  table { border-collapse: collapse; margin-bottom: 24px; }
  th, td { border: 1px solid var(--line); padding: 4px 8px; text-align: left; font-variant-numeric: tabular-nums; }
  a { color: inherit; }
  section { background: var(--card); border: 1px solid var(--line); border-radius: 6px; padding: 12px; margin-bottom: 16px; }
  h2 { font-size: 16px; margin: 0 0 8px; }
  h3 { font-size: 13px; margin: 12px 0 6px; }
  h3 span { color: var(--muted); font-weight: 400; margin-left: 8px; }
  .row { display: grid; grid-template-columns: repeat(3, minmax(0, 1fr)); gap: 8px; }
  figure { margin: 0; }
  figcaption { color: var(--muted); font-size: 12px; margin-bottom: 4px; }
  img { display: block; width: 100%; height: auto; border: 1px solid var(--line); }
  @media (max-width: 900px) { .row { grid-template-columns: 1fr; } }
</style>
</head>
<body>
<h1>Native (GPUI) vs Electron: the main screens in seven themes</h1>
<p class="sub">Content area 1280 × 768, same fixture on both sides; a pixel differs when a channel is off by more than ${esc(opts.fuzz)} (red in the difference). Click an image for full size.</p>
<table><thead><tr><th>screen</th>${THEMES.map((t) => `<th>${t}</th>`).join("")}</tr></thead><tbody>
${summary}
</tbody></table>
${sections}
</body>
</html>
`,
);

// One contact sheet per screen: the seven themes across, native above Electron, each 1280 × 768
// shown at 300 × 180 with its theme's name.
if (opts.sheets) {
  fs.mkdirSync(opts.sheets, { recursive: true });
  for (const s of SCREENS) {
    const tiles = [];
    for (const side of ["native", "electron"]) {
      for (const t of THEMES) {
        const f = path.join(opts.out, s, `${t}-${side}.png`);
        if (fs.existsSync(f)) tiles.push(f, "-set", "label", `${side === "native" ? "native" : "Electron"} · ${t}`);
      }
    }
    // `-set label` after each file labels it; montage lays out seven per row.
    const args = ["montage"];
    for (let i = 0; i < tiles.length; i += 4) args.push("(", tiles[i], "-set", "label", tiles[i + 3], ")");
    args.push("-tile", "7x2", "-geometry", "300x180+4+4", "-pointsize", "11", "-background", "#202024", "-fill", "#d8d8de", "-quality", "72", path.join(opts.sheets, `${s}.jpg`));
    magick(args);
  }
}
console.log(`final-set: ${rows.length} pairs → ${opts.out}/index.html${opts.sheets ? `, sheets → ${opts.sheets}` : ""}`);
