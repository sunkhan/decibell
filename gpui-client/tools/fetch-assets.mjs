#!/usr/bin/env node
// Fetches and verifies the GPUI client's third-party assets in gpui-client/assets/, pinned and hash-checked.
// Zero dependencies (Node >= 18: global fetch, zlib).
//
//   node gpui-client/tools/fetch-assets.mjs           fetch what's missing or stale, verify
//   node gpui-client/tools/fetch-assets.mjs --check   verify only: no network, no writes; exit 1 if anything is stale
//   node gpui-client/tools/fetch-assets.mjs --print   also print the sha256 of every pinned file (to update the pins)
//
// Committed (see assets/README.md): fonts/ (TTF + OFL), icons/lucide/ (SVG + manifest + licence),
// sounds/ (WAV). Fetched and gitignored: twemoji/ (SVGs + index.json), emoji-data/ (emoji-mart's dataset).
// `--check` reports a missing gitignored folder as "not fetched" without failing.
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import zlib from 'node:zlib';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const GPUI = path.resolve(here, '..');
const REPO = path.resolve(GPUI, '..');
const ASSETS = path.join(GPUI, 'assets');

const CHECK = process.argv.includes('--check');
const PRINT = process.argv.includes('--print');
const problems = [];
const notes = [];
const say = (s) => console.log(s);

// ── pins ──────────────────────────────────────────────────────────────────────────────────────────────
const GF = 'https://raw.githubusercontent.com/google/fonts/8b0a1d0f5983c89bc2b93f1b5fb55f9e252744b5/ofl';
const GS = 'https://fonts.gstatic.com/s/jetbrainsmono/v24';
const FONTS = [
  { out: 'fonts/IBMPlexSansVariable.ttf', url: `${GF}/ibmplexsans/IBMPlexSans%5Bwdth%2Cwght%5D.ttf`, sha256: '3b031aa4216174205bd8471f88a49b91f093169e9e87bd5262242bc5967fe2e3' },
  { out: 'fonts/JetBrainsMono-Regular.ttf', url: `${GS}/tDbY2o-flEEny0FZhsfKu5WU4zr3E_BX0PnT8RD8yKxjPQ.ttf`, sha256: '44ce4a84f20d60f24539bd0cef11f79c29e38609e0f8adf18551c9794a5d9dc3' },
  { out: 'fonts/JetBrainsMono-Medium.ttf', url: `${GS}/tDbY2o-flEEny0FZhsfKu5WU4zr3E_BX0PnT8RD8-qxjPQ.ttf`, sha256: '3386a05f6ece969e4537de6be894170d20558e82f7d56c8c5d332972ef172160' },
  { out: 'fonts/JetBrainsMono-SemiBold.ttf', url: `${GS}/tDbY2o-flEEny0FZhsfKu5WU4zr3E_BX0PnT8RD8FqtjPQ.ttf`, sha256: 'df54dbfafba61d4911eb3dab9bba2d20531fb009f01d64dd42fa96ab862584d8' },
  { out: 'fonts/JetBrainsMono-Bold.ttf', url: `${GS}/tDbY2o-flEEny0FZhsfKu5WU4zr3E_BX0PnT8RD8L6tjPQ.ttf`, sha256: 'a1d92abc6b02a87faed23d98067ab1027e8e95242fd7c9978a072ea383b89d1a' },
  { out: 'fonts/OFL-IBMPlexSans.txt', url: `${GF}/ibmplexsans/OFL.txt`, sha256: '7e6b2818edbd8f6a01ae80641cc8f16a51080d08fb4e532be3a0b6f74adb07da' },
  { out: 'fonts/OFL-JetBrainsMono.txt', url: `${GF}/jetbrainsmono/OFL.txt`, sha256: 'b2fe5e8987594e9ffd1d2ca52a2f5d73eb8335243893c5d6254b5ad69269591d' },
];

const NPM_PINS = {
  '@twemoji/svg': {
    version: '15.0.0',
    resolved: 'https://registry.npmjs.org/@twemoji/svg/-/svg-15.0.0.tgz',
    integrity: 'sha512-ZSPef2B6nBaYnfgdTbAy4jgW95o7pi2xPGwGCU+WMTxo7J6B1lMPTWwSq/wTuiMq+N0khQ90CcvYp1wFoQpo/w==',
  },
  '@emoji-mart/data': {
    version: '1.2.1',
    resolved: 'https://registry.npmjs.org/@emoji-mart/data/-/data-1.2.1.tgz',
    integrity: 'sha512-no2pQMWiBy6gpBEiqGeU77/bFejDqUTRY7KX+0+iur13op3bqUsXdnwoZs6Xb1zbv0gAj5VvS1PWoUUckSr5Dw==',
  },
};

// ── helpers ───────────────────────────────────────────────────────────────────────────────────────────
const sha256 = (buf) => crypto.createHash('sha256').update(buf).digest('hex');

async function download(url) {
  const r = await fetch(url);
  if (!r.ok) throw new Error(`${url}: HTTP ${r.status}`);
  return Buffer.from(await r.arrayBuffer());
}

async function npmTarball(url, integrity) {
  const tgz = await download(url);
  const [algo, want] = integrity.split('-');
  if (crypto.createHash(algo).update(tgz).digest('base64') !== want) throw new Error(`${url}: integrity mismatch`);
  return untar(zlib.gunzipSync(tgz));
}

// Minimal tar reader (ustar + pax `path` + GNU long names): regular files only, as a Map name -> bytes.
function untar(buf) {
  const out = new Map();
  let longName = null;
  for (let off = 0; off + 512 <= buf.length; ) {
    const h = buf.subarray(off, off + 512);
    if (h.every((b) => b === 0)) break;
    const str = (a, b) => h.subarray(a, b).toString('utf8').replace(/\0.*$/s, '');
    const size = parseInt(str(124, 136).trim() || '0', 8);
    const type = String.fromCharCode(h[156] || 48);
    const body = buf.subarray(off + 512, off + 512 + size);
    const prefix = str(345, 500);
    let name = longName ?? (prefix ? prefix + '/' : '') + str(0, 100);
    longName = null;
    if (type === 'x') {
      const m = body.toString('utf8').match(/^\d+ path=(.*)$/m);
      if (m) longName = m[1];
    } else if (type === 'L') longName = body.toString('utf8').replace(/\0.*$/s, '');
    else if (type === '0' || type === '\0') out.set(name, Buffer.from(body));
    off += 512 + Math.ceil(size / 512) * 512;
  }
  return out;
}

// ── 1. fonts (committed) ──────────────────────────────────────────────────────────────────────────────
for (const f of FONTS) {
  const p = path.join(ASSETS, f.out);
  if (!fs.existsSync(p)) {
    if (CHECK) { problems.push(`${f.out}: missing`); continue; }
    const buf = await download(f.url);
    fs.mkdirSync(path.dirname(p), { recursive: true });
    fs.writeFileSync(p, buf);
    say(`fetched ${f.out}`);
  }
  const h = sha256(fs.readFileSync(p));
  if (PRINT) say(`${h}  ${f.out}`);
  if (h !== f.sha256) problems.push(`${f.out}: sha256 ${h}, pinned ${f.sha256}`);
}

// ── 2. twemoji + emoji data (fetched, gitignored) ─────────────────────────────────────────────────────
async function npmPackage({ name, dir, extract }) {
  const e = NPM_PINS[name];
  const outDir = path.join(ASSETS, dir);
  const marker = path.join(outDir, '.integrity');
  if (fs.existsSync(marker) && fs.readFileSync(marker, 'utf8') === e.integrity) return say(`${dir}/: ${name}@${e.version} ok`);
  if (CHECK) return notes.push(`${dir}/ (gitignored): ${fs.existsSync(marker) ? `not ${name}@${e.version}` : 'not fetched'}; run the script without --check`);
  const files = await npmTarball(e.resolved, e.integrity);
  fs.rmSync(outDir, { recursive: true, force: true });
  fs.mkdirSync(outDir, { recursive: true });
  const n = extract(files, outDir, e);
  fs.writeFileSync(marker, e.integrity);
  say(`${dir}/: unpacked ${n} files from ${name}@${e.version}`);
}

await npmPackage({
  name: '@twemoji/svg',
  dir: 'twemoji',
  extract(files, outDir, e) {
    const seqs = [];
    for (const [name, data] of files) {
      const m = name.match(/^package\/([0-9a-f]+(?:-[0-9a-f]+)*)\.svg$/);
      if (!m) continue;
      fs.writeFileSync(path.join(outDir, `${m[1]}.svg`), data);
      seqs.push(m[1]);
    }
    fs.writeFileSync(path.join(outDir, 'LICENSE-package.txt'), files.get('package/license'));
    seqs.sort();
    const index = {
      package: `@twemoji/svg@${e.version}`,
      count: seqs.length,
      file: '<sequence>.svg',
      note: 'Code points in lower-case hex joined by "-".',
      sequences: seqs,
    };
    fs.writeFileSync(path.join(outDir, 'index.json'), JSON.stringify(index, null, 1) + '\n');
    return seqs.length + 2;
  },
});

await npmPackage({
  name: '@emoji-mart/data',
  dir: 'emoji-data',
  extract(files, outDir) {
    const main = JSON.parse(files.get('package/package.json')).main;
    fs.writeFileSync(path.join(outDir, 'native.json'), files.get(`package/${main}`));
    fs.writeFileSync(path.join(outDir, 'LICENSE'), files.get('package/LICENSE'));
    return 2;
  },
});

// ── 3. lucide (committed, verified against manifest.json) ─────────────────────────────────────────────
{
  const LUCIDE_DIR = path.join(ASSETS, 'icons/lucide');
  const MANIFEST = path.join(LUCIDE_DIR, 'manifest.json');
  if (!fs.existsSync(MANIFEST)) {
    problems.push('icons/lucide/manifest.json: missing');
  } else {
    const manifest = JSON.parse(fs.readFileSync(MANIFEST, 'utf8'));
    const icons = manifest.icons ?? {};
    for (const [icon, meta] of Object.entries(icons)) {
      const p = path.join(LUCIDE_DIR, `${icon}.svg`);
      if (!fs.existsSync(p)) {
        problems.push(`icons/lucide/${icon}.svg: missing`);
      } else if (meta.sha256 && sha256(fs.readFileSync(p)) !== meta.sha256) {
        problems.push(`icons/lucide/${icon}.svg: sha256 mismatch`);
      }
    }
    if (!fs.existsSync(path.join(LUCIDE_DIR, 'LICENSE'))) {
      problems.push('icons/lucide/LICENSE: missing');
    }
    say(`icons/lucide/: ${Object.keys(icons).length} committed icons verified`);
  }
}

// ── 4. UI sounds (native client owns assets/sounds/, generated by tools/gen-sounds.py) ───────────────
{
  const dst = path.join(ASSETS, 'sounds');
  const names = fs.existsSync(dst) ? fs.readdirSync(dst).filter((f) => f.endsWith('.wav')).sort() : [];
  if (names.length === 0) problems.push('sounds/: missing WAV files (run python gpui-client/tools/gen-sounds.py)');
  say(`sounds/: ${names.length} WAV files (native Velvet Rhodes set)`);
}

for (const n of notes) console.error(`note: ${n}`);
if (problems.length) {
  for (const p of problems) console.error(`error: ${p}`);
  process.exit(1);
}
say(CHECK ? 'assets current' : 'assets ok');
