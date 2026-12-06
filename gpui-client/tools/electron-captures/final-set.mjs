#!/usr/bin/env node
// The capture set in the four themes, Nocturne and Matinee beside Electron's (docs/captures.md):
//   node final-set.mjs --native <dir> --electron <dir> --out <dir> [--jpegs <dir>] [--fuzz 2%] [--tile WxH]
//   node final-set.mjs --list
// Reads <screen>-<theme>.png from both capture dirs (decibell-capture --app --all-themes; run.sh with
// CAPTURE_GRAYSCALE_TEXT=1, Nocturne and Matinee only: Electron has no Pure Black pair), crops both to
// the 1280 × 768 content area as pairs.mjs does, and writes <out>/<screen>/<theme>-native.png (every
// theme), <theme>-{electron,diff}.png where Electron has the screen, <out>/index.html (screen × theme,
// pairs side by side), <out>/table.md (screen × paired theme → % of pixels differing) and, with
// --jpegs, one JPEG per screen and theme (<jpegs>/<screen>-<theme>.jpg: the native capture, and for
// Nocturne and Matinee the native beside Electron's when Electron has the screen), each 1280 × 768
// shown at --tile (default 400x240), JPEG quality 72 (the old contact sheets' compression).
// A pixel "differs" when any channel is off by more than the fuzz (magick compare -metric AE -fuzz).
// Zero npm deps; needs ImageMagick 7 (`magick`). final-set.sh runs the whole chain.
import { spawnSync } from "node:child_process";
import fs from "node:fs";
import path from "node:path";

// The screens, in docs/captures.md's order; `electron` where the renderer has the same page.
export const SCREENS = [
  { name: "auth", electron: true },
  { name: "auth-register", electron: true },
  { name: "main-home", electron: true },
  { name: "dm-plain", electron: true },
  { name: "main-server", electron: true },
  { name: "main-sign-in-banner", electron: false },
  { name: "voice-stage-4", electron: true },
  { name: "voice-stage-live", electron: true },
  { name: "voice-stage-streams", electron: true },
  { name: "voice-stage-more-streams", electron: false },
  { name: "voice-focus", electron: true },
  { name: "voice-spatial", electron: false },
  { name: "call-stage", electron: true },
  { name: "go-live-4k120", electron: false },
  { name: "settings-appearance", electron: true },
  { name: "settings-account", electron: true },
  { name: "settings-audio", electron: true },
  { name: "settings-audio-processing", electron: false },
  { name: "settings-audio-end", electron: false },
  { name: "server-settings-overview", electron: true },
  { name: "server-settings-roles", electron: true },
  { name: "search-results", electron: true },
  { name: "profile-popup", electron: true },
  { name: "image-viewer", electron: true },
  { name: "toasts-main", electron: false },
  { name: "toasts-dialog", electron: false },
];
export const THEMES = ["pure-black", "pure-black-oled", "nocturne", "matinee"];
export const PAIRED = ["nocturne", "matinee"];

// `--list`: the screens' names (final-set.sh captures them).
if (process.argv.includes("--list")) {
  console.log(SCREENS.map((s) => s.name).join(" "));
  process.exit(0);
}

const opts = { native: null, electron: null, out: null, jpegs: null, fuzz: "2%", tile: "400x240" };
const argv = process.argv.slice(2);
for (let i = 0; i < argv.length; i++) {
  const [k, inline] = argv[i].split(/=(.*)/s);
  const v = inline ?? argv[++i];
  if (k === "--native") opts.native = path.resolve(v);
  else if (k === "--electron") opts.electron = path.resolve(v);
  else if (k === "--out") opts.out = path.resolve(v);
  else if (k === "--jpegs") opts.jpegs = path.resolve(v);
  else if (k === "--fuzz") opts.fuzz = v;
  else if (k === "--tile") opts.tile = v;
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
const missing = [];
fs.rmSync(opts.out, { recursive: true, force: true });
for (const { name: screen, electron: hasElectron } of SCREENS) {
  const dir = path.join(opts.out, screen);
  fs.mkdirSync(dir, { recursive: true });
  for (const theme of THEMES) {
    const g = path.join(opts.native, `${screen}-${theme}.png`);
    if (!fs.existsSync(g)) {
      missing.push(`${screen}-${theme}: no native capture`);
      continue;
    }
    // The native capture is the window with its 10 px margin and 32 px title bar: its content area.
    const native = path.join(dir, `${theme}-native.png`);
    const { w, h } = size(g);
    magick([g, "-crop", `${w - 20}x${h - 52}+10+42`, "+repage", "-background", "black", "-alpha", "remove", "-alpha", "off", native]);
    if (!PAIRED.includes(theme) || !hasElectron) continue;
    const e = path.join(opts.electron, `${screen}-${theme}.png`);
    if (!fs.existsSync(e)) {
      missing.push(`${screen}-${theme}: no Electron capture`);
      rows.push({ screen, theme, pct: null });
      continue;
    }
    const electron = path.join(dir, `${theme}-electron.png`);
    const diff = path.join(dir, `${theme}-diff.png`);
    // An Electron page drawn as a whole window (`framed`) loses its 32 px title-bar band.
    const json = e.replace(/\.png$/, ".json");
    const framed = fs.existsSync(json) && JSON.parse(fs.readFileSync(json, "utf8"))?.framed === true;
    const es = size(e);
    magick([e, ...(framed ? ["-crop", `${es.w}x${es.h - 32}+0+32`, "+repage"] : []), "-background", "black", "-alpha", "remove", "-alpha", "off", electron]);
    const a = size(native);
    const b = size(electron);
    if (a.w !== b.w || a.h !== b.h) missing.push(`${screen}-${theme}: sizes differ (native ${a.w}×${a.h}, Electron ${b.w}×${b.h})`);
    const r = magick(["compare", "-metric", "AE", "-fuzz", opts.fuzz, native, electron, diff]);
    const ae = Number(/^\s*([\d.e+]+)/.exec(r.stderr)?.[1]);
    rows.push({ screen, theme, pct: (100 * ae) / (a.w * a.h) });
  }
}

// The table (markdown): the paired themes' differences.
const cell = (r) => (r?.pct == null ? "–" : r.pct.toFixed(2));
const table = [
  `| screen | ${PAIRED.join(" | ")} |`,
  `|---|${PAIRED.map(() => "--:").join("|")}|`,
  ...SCREENS.filter((s) => s.electron).map(({ name }) => `| \`${name}\` | ${PAIRED.map((t) => cell(rows.find((r) => r.screen === name && r.theme === t))).join(" | ")} |`),
].join("\n");
fs.writeFileSync(path.join(opts.out, "table.md"), `${table}\n`);

// The page: per screen, the four themes; the paired ones with Electron and the difference.
const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
const fig = (src, label) => `<figure><figcaption>${label}</figcaption><a href="${esc(src)}"><img src="${esc(src)}" alt="${label}" loading="lazy"></a></figure>`;
const sections = SCREENS.map(({ name: s }) => {
  const items = THEMES.map((t) => {
    const r = rows.find((x) => x.screen === s && x.theme === t);
    const figs = [fig(`${s}/${t}-native.png`, "native")];
    if (fs.existsSync(path.join(opts.out, s, `${t}-electron.png`))) figs.push(fig(`${s}/${t}-electron.png`, "Electron 0.9.4"), fig(`${s}/${t}-diff.png`, "difference"));
    const note = r?.pct != null ? `${r.pct.toFixed(2)} % of pixels differ` : PAIRED.includes(t) ? "no Electron counterpart" : "native only";
    return `<div class="pair" id="${esc(`${s}-${t}`)}"><h3>${esc(t)} <span>${esc(note)}</span></h3><div class="row">${figs.join("")}</div></div>`;
  }).join("\n");
  return `<section id="${esc(s)}"><h2>${esc(s)}</h2>\n${items}\n</section>`;
}).join("\n");
fs.writeFileSync(
  path.join(opts.out, "index.html"),
  `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>The capture set in four themes</title>
<style>
  :root { color-scheme: light dark; --bg: #f4f4f6; --fg: #1d1d22; --muted: #6b6b76; --line: #d6d6de; --card: #fff; }
  @media (prefers-color-scheme: dark) { :root { --bg: #131317; --fg: #e6e6ea; --muted: #9a9aa6; --line: #2c2c34; --card: #1b1b21; } }
  body { margin: 0; padding: 16px; background: var(--bg); color: var(--fg); font: 14px/1.45 system-ui, sans-serif; }
  h1 { font-size: 18px; margin: 0 0 4px; }
  .sub { color: var(--muted); margin: 0 0 16px; }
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
<h1>The capture set: four themes, Nocturne and Matinee beside Electron 0.9.4</h1>
<p class="sub">Content area 1280 × 768, the same fixture on both sides; a pixel differs when a channel is off by more than ${esc(opts.fuzz)} (red in the difference). Click an image for full size.</p>
${sections}
</body>
</html>
`,
);

// The JPEGs docs/captures.md links: the native capture alone, or native | Electron.
if (opts.jpegs) {
  fs.mkdirSync(opts.jpegs, { recursive: true });
  for (const f of fs.readdirSync(opts.jpegs)) if (f.endsWith(".jpg")) fs.rmSync(path.join(opts.jpegs, f));
  for (const { name: s } of SCREENS) {
    for (const t of THEMES) {
      const native = path.join(opts.out, s, `${t}-native.png`);
      if (!fs.existsSync(native)) continue;
      const electron = path.join(opts.out, s, `${t}-electron.png`);
      const sides = fs.existsSync(electron) ? [native, electron] : [native];
      const args = [];
      for (const f of sides) args.push("(", f, "-resize", `${opts.tile}!`, ")");
      args.push(...(sides.length > 1 ? ["-background", "#808088", "-splice", "0x0", "+append"] : []));
      magick([...args, "-strip", "-quality", "72", path.join(opts.jpegs, `${s}-${t}.jpg`)]);
    }
  }
}
for (const m of missing) console.log(`final-set: ${m}`);
console.log(`final-set: ${SCREENS.length} screens × ${THEMES.length} themes, ${rows.filter((r) => r.pct != null).length} pairs → ${opts.out}/index.html${opts.jpegs ? `, JPEGs → ${opts.jpegs}` : ""}`);
