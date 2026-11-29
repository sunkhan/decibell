// Voice and stream watching in the Electron client over CDP, for scenarios.sh electron watch-1 / watch-2 (README:
// "Live streams on the local stack"). Drives the unmodified packaged client the way a user does: element.click() on
// the real controls (no input events, nothing takes keyboard focus), the E2EE prompt's own input and submit button.
// Reads the stream player's counters from React's fiber tree (read only; production React keeps __reactFiber$ on
// every DOM node): StreamVideoPlayer holds them in refs, not in any store.
//   node electron-voice.mjs <port> join <server> <channel> <passphrase> [s]
//        server tile; if the "Unlock encrypted messages" prompt is up, the passphrase into it and its submit button (any
//        other mode of the prompt, set up / reset, is refused: it would make new keys); the user panel's Mute and
//        Deafen BEFORE joining; then the voice channel's row; waits until in the channel, still muted + deafened
//   node electron-voice.mjs <port> watch <uid> [s]      the stream tile's "Watch stream": the stream large (focused)
//   node electron-voice.mjs <port> watch-too <uid> [s]  back to the grid, that tile's "Watch too", then the focused
//                                                       stream's "Focus" again: it stays large, this one plays in the
//                                                       filmstrip (both decoding)
//   node electron-voice.mjs <port> stats <uid>          the player's counters (one JSON line, same keys as the GPUI
//                                                       client's video-stats: received / decoded / dropped are
//                                                       cumulative; presented / replaced are null, see below)
//   node electron-voice.mjs <port> leave                the user panel's Disconnect
//   node electron-voice.mjs <port> state                voice controls, prompt, stream tiles, players
// Counters (StreamVideoPlayer.tsx): received = frames that reached the player from native (before any drop), decoded
// = VideoDecoder outputs (each is drawn to the player's canvas while it is laid out), dropped = deltas shed by the
// player's backpressure (decode queue > 3). Which drawn frames Chromium composited is not observable per stream
// (the window's frames to the compositor are measure.sh's frames_s), so presented is null.
// Node >= 22 (global WebSocket).
const [, , port, cmd, ...args] = process.argv;
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

async function connect() {
  let pages = [];
  for (let i = 0; i < 120 && !pages.length; i++) {
    try {
      pages = (await (await fetch(`http://127.0.0.1:${port}/json`)).json()).filter((x) => x.type === 'page' && !x.url.startsWith('devtools://'));
    } catch {}
    if (!pages.length) await sleep(250);
  }
  if (!pages.length) throw new Error(`no CDP page target on port ${port}`);
  const ws = new WebSocket(pages[0].webSocketDebuggerUrl);
  await new Promise((res, rej) => { ws.onopen = res; ws.onerror = rej; });
  let id = 0;
  const pending = new Map();
  const events = [];
  ws.onmessage = (m) => {
    const msg = JSON.parse(m.data);
    if (msg.id && pending.has(msg.id)) { pending.get(msg.id)(msg); pending.delete(msg.id); } else if (msg.method) events.push(msg);
  };
  const send = (method, params = {}) => new Promise((res) => {
    const n = ++id;
    pending.set(n, res);
    ws.send(JSON.stringify({ id: n, method, params }));
  });
  const evaluate = async (expression) => {
    const msg = await send('Runtime.evaluate', { expression, awaitPromise: true, returnByValue: true });
    if (msg.result?.exceptionDetails) throw new Error(JSON.stringify(msg.result.exceptionDetails).slice(0, 800));
    return msg.result?.result?.value;
  };
  return { send, evaluate, events, close: () => ws.close() };
}

// Runs in the page with every command (an expression: the helpers object; nothing is left on the page).
const HELPERS = `(() => {
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  const until = async (fn, ms) => { const t = performance.now(); while (performance.now() - t < ms) { const v = fn(); if (v) return v; await sleep(200); } return null; };
  const fiberOf = (el) => { const k = el && Object.keys(el).find((x) => x.startsWith('__reactFiber$')); return k ? el[k] : null; };
  const refsOf = (f) => {
    const out = [];
    for (let h = f.memoizedState; h; h = h.next) {
      const m = h.memoizedState;
      if (h.queue === null && m && typeof m === 'object' && !Array.isArray(m) && Object.keys(m).length === 1 && 'current' in m) out.push(m);
    }
    return out;
  };
  const isWH = (r) => r && r.current && typeof r.current === 'object' && typeof r.current.w === 'number' && typeof r.current.h === 'number';
  const CODECS = { 0: 'unknown', 1: 'H.264', 2: 'H.264 (sw)', 3: 'HEVC', 4: 'AV1' };
  // Every StreamVideoPlayer on the page: its canvas, its streamerUid prop, its refs (StreamVideoPlayer.tsx, in hook order:
  // canvas, decoder, ctx, description, needsKeyframe, lastKeyframeRequest, activeCodec, configured, hidden, displaySize,
  // framesReceived, framesDecoded, framesDropped, srcDims, lastFrameAt, lastHardReset, hasDecoded, stalled, preferHw, usingHw).
  const players = () => {
    const out = [];
    for (const c of document.querySelectorAll('canvas')) {
      let f = fiberOf(c);
      while (f && !(typeof f.type === 'function' && f.memoizedProps && 'streamerUid' in f.memoizedProps)) f = f.return;
      if (!f) continue;
      const r = refsOf(f);
      const ok = r.length >= 20 && r[0].current === c && isWH(r[9]) && isWH(r[13]) && [6, 10, 11, 12].every((i) => typeof r[i].current === 'number')
        && typeof r[18].current === 'boolean' && typeof r[19].current === 'boolean';
      if (!ok) throw new Error('StreamVideoPlayer refs do not have the expected layout (' + r.length + ' refs): this client build differs from the one electron-voice.mjs reads');
      out.push({ uid: Number(f.memoizedProps.streamerUid), canvas: c, r });
    }
    return out;
  };
  const stats = (p) => {
    const r = p.r, dec = r[1].current, c = p.canvas;
    return { uid: p.uid, monotonicMs: Math.round(performance.timeOrigin + performance.now()),
      received: r[10].current, decoded: r[11].current, dropped: r[12].current, presented: null, replaced: null,
      codec: CODECS[r[6].current] ?? String(r[6].current), path: r[19].current ? 'WebCodecs prefer-hardware' : 'WebCodecs software',
      width: r[13].current.w, height: r[13].current.h, queue: dec ? dec.decodeQueueSize : null, decoder_state: dec ? dec.state : null,
      first_frame: r[16].current, stalled: r[17].current, page_hidden: r[8].current,
      canvas: { w: c.width, h: c.height, css_w: c.clientWidth, css_h: c.clientHeight, connected: c.isConnected },
      visibility: document.visibilityState, has_focus: document.hasFocus() };
  };
  // Stream tiles (StageTiles.tsx StreamTile: role=button, aria-label "<name>'s screen"), by the stream's owner uid.
  const tiles = () => {
    const out = [];
    for (const el of document.querySelectorAll('[role="button"][aria-label]')) {
      let f = fiberOf(el);
      while (f && !(f.memoizedProps && f.memoizedProps.stream && 'ownerUid' in f.memoizedProps.stream)) f = f.return;
      if (!f) continue;
      const p = f.memoizedProps;
      out.push({ el, uid: Number(p.stream.ownerUid), mini: !!p.mini, watching: !!p.isWatching, label: el.getAttribute('aria-label') });
    }
    return out;
  };
  const buttonIn = (el, text) => [...el.querySelectorAll('button')].find((b) => (b.textContent || '').trim() === text);
  const titled = (t) => [...document.querySelectorAll('button[title]')].filter((b) => b.title === t);
  const dialog = () => document.querySelector('[role="dialog"][aria-label]');
  const backToGrid = () => titled('Back to the grid (Esc)')[0] || null;
  const focusedUid = () => {
    if (!backToGrid()) return null;
    let best = null;
    for (const p of players()) {
      const a = p.canvas.clientWidth * p.canvas.clientHeight;
      if (!best || a > best.a) best = { uid: p.uid, a };
    }
    return best ? best.uid : null;
  };
  const voiceState = () => ({
    in_voice: titled('Disconnect').length > 0,
    muted: titled('Unmute').length > 0 || titled("You can't speak in this channel").length > 0,
    deafened: titled('Undeafen').length > 0,
    prompt: dialog() ? dialog().getAttribute('aria-label') : null,
    focused: focusedUid(),
    tiles: tiles().map((t) => ({ uid: t.uid, mini: t.mini, watching: t.watching, label: t.label })),
    players: players().map((p) => ({ uid: p.uid, received: p.r[10].current, decoded: p.r[11].current, css: [p.canvas.clientWidth, p.canvas.clientHeight] })),
    visibility: document.visibilityState, active_element: document.activeElement ? document.activeElement.tagName : null,
  });
  // The E2EE prompt: unlock only. Set up / reset / change would publish new keys for the account: refused.
  const unlock = async (passphrase) => {
    const d = dialog();
    if (!d) return { prompt: null };
    const label = d.getAttribute('aria-label');
    if (label !== 'Unlock encrypted messages') throw new Error('the E2EE prompt says "' + label + '": refusing (only unlocking existing keys is allowed; the account must have keys on the stack)');
    const input = d.querySelector('input[type="password"]');
    const submit = d.querySelector('button[type="submit"]');
    if (!input || !submit) throw new Error('the unlock prompt has no passphrase input / submit button');
    Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(input, passphrase);
    input.dispatchEvent(new Event('input', { bubbles: true }));
    await sleep(100);
    submit.click();
    const t0 = performance.now();
    while (performance.now() - t0 < 60000) {
      const now = dialog();
      if (!now || now.getAttribute('aria-label') !== label) break;
      const err = now.querySelector('.text-error');
      if (err && err.textContent.trim()) throw new Error('unlock refused: ' + err.textContent.trim());
      await sleep(200);
    }
    if (dialog()) throw new Error('the unlock prompt is still up after 60 s');
    if (document.activeElement && document.activeElement !== document.body && document.activeElement.blur) document.activeElement.blur();
    return { prompt: label, unlocked: true };
  };
  return { sleep, until, players, stats, tiles, buttonIn, titled, dialog, backToGrid, focusedUid, voiceState, unlock };
})()`;

const c = await connect();
const ev = (body) => c.evaluate(`(async () => { const V = ${HELPERS}; ${body} })()`);

try {
  switch (cmd) {
    case 'state':
      console.log(JSON.stringify(await ev('return V.voiceState();')));
      break;
    case 'join': {
      const [server, channel, passphrase, secs = '90'] = args;
      if (!server || !channel || !passphrase) throw new Error('join <server> <channel> <passphrase> [s]');
      const r = await ev(`
        const limit = ${Number(secs) * 1000}, t0 = performance.now(), steps = [];
        if (!await V.until(() => document.querySelector('button[title="Home"]'), limit)) throw new Error('not signed in (no main layout)');
        const tile = await V.until(() => { const b = document.querySelector('button[title=' + JSON.stringify(${JSON.stringify(server)}) + ']'); return b && !b.disabled ? b : null; }, limit);
        if (!tile) throw new Error('no connected server tile ' + ${JSON.stringify(server)});
        tile.click();
        // The first "locked" report after sign-in opens the unlock prompt by itself; give it a moment.
        await V.until(() => V.dialog(), 3000);
        if (V.dialog()) steps.push(await V.unlock(${JSON.stringify(passphrase)}));
        // Mute, then deafen, BEFORE joining (native keeps both for the engine it starts: nothing captured is sent,
        // nothing is played). The user panel's buttons; their titles follow the native state.
        for (const [want, done] of [['Mute', 'Unmute'], ['Deafen', 'Undeafen']]) {
          if (V.titled(done).length) { steps.push({ already: done }); continue; }
          const b = V.titled(want);
          if (b.length !== 1) throw new Error('expected one "' + want + '" button (the user panel), found ' + b.length);
          b[0].click();
          if (!await V.until(() => V.titled(done).length, 10000)) throw new Error('"' + want + '" did not take (no "' + done + '" button)');
          steps.push({ clicked: want });
        }
        const row = () => [...document.querySelectorAll('button[data-reorder-id]:not([data-channel-id])')]
          .find((b) => (b.querySelector('.font-channel')?.textContent || '').trim() === ${JSON.stringify(channel)});
        let joined = false;
        for (let attempt = 1; attempt <= 6 && !joined; attempt++) {
          const b = await V.until(row, 20000);
          if (!b) throw new Error('no voice channel row ' + ${JSON.stringify(channel)});
          b.click();
          steps.push({ clicked_row: ${JSON.stringify(channel)}, attempt });
          // Joined (the user panel's Disconnect), or the client asks for the keys first (status locked).
          const what = await V.until(() => V.titled('Disconnect').length ? 'joined' : V.dialog() ? 'prompt' : null, 8000);
          if (what === 'prompt') { steps.push(await V.unlock(${JSON.stringify(passphrase)})); continue; }
          if (what === 'joined') joined = true; else await V.sleep(2000);   // keys still loading: try again
        }
        if (!joined) throw new Error('not in the voice channel after 6 attempts');
        await V.sleep(1500);
        const s = V.voiceState();
        if (!s.muted || !s.deafened) throw new Error('in voice but not muted + deafened: ' + JSON.stringify(s));
        if (document.activeElement && document.activeElement !== document.body && document.activeElement.blur) document.activeElement.blur();
        return { voice: { server: ${JSON.stringify(server)}, channel: ${JSON.stringify(channel)} }, ms: Math.round(performance.now() - t0), steps, state: V.voiceState() };`);
      console.log(JSON.stringify(r));
      break;
    }
    case 'watch':
    case 'watch-too': {
      const uid = Number(args[0]);
      const secs = Number(args[1] ?? 60);
      if (!(uid > 0)) throw new Error(`${cmd} <uid> [s]`);
      await c.send('Media.enable');   // the WebCodecs decoders' own report (decoder name, platform decoder)
      const r = await ev(`
        const uid = ${uid}, limit = ${secs * 1000}, t0 = performance.now(), steps = [];
        const gridTile = () => V.tiles().find((t) => t.uid === uid && !t.mini);
        const decoding = (u) => { const p = V.players().find((x) => x.uid === u); return p && p.r[11].current > 0 ? p : null; };
        const toGrid = async () => {
          const b = V.backToGrid();
          if (b) { b.click(); steps.push({ clicked: 'Back to the grid' }); }
          if (!await V.until(() => !V.backToGrid() && V.tiles().some((t) => !t.mini), 10000)) throw new Error('the voice grid did not come back');
        };
        const prev = V.focusedUid();
        if (${cmd === 'watch' ? 'prev !== uid' : 'true'}) {
          if (V.backToGrid()) await toGrid();
          const t = await V.until(gridTile, limit);
          if (!t) throw new Error('no stream tile for uid ' + uid + ' (tiles: ' + JSON.stringify(V.voiceState().tiles) + ')');
          const label = ${cmd === 'watch' ? "t.watching ? 'Focus' : V.tiles().some((x) => x.watching) ? 'Watch too' : 'Watch stream'" : "t.watching ? null : 'Watch too'"};
          if (label) {
            const b = V.buttonIn(t.el, label);
            if (!b) throw new Error('no "' + label + '" on ' + t.label);
            b.click(); steps.push({ clicked: label, tile: t.label });
          }
          if (${cmd === 'watch' ? "label === 'Watch too'" : 'false'}) {
            const t2 = await V.until(() => { const x = gridTile(); return x && x.watching ? x : null; }, 10000);
            const f = t2 && V.buttonIn(t2.el, 'Focus');
            if (!f) throw new Error('no "Focus" on the tile after Watch too');
            f.click(); steps.push({ clicked: 'Focus', tile: t2.label });
          }
        }
        if (!await V.until(() => decoding(uid), limit)) throw new Error('the stream of uid ' + uid + ' did not decode within ' + (limit / 1000) + ' s');
        ${cmd === 'watch-too' ? `
        // Give the focus back to the stream that had it: it stays large, this one plays in the filmstrip.
        if (prev && prev !== uid) {
          const p = await V.until(() => { const x = V.tiles().find((t) => t.uid === prev && !t.mini); return x && x.watching ? x : null; }, 10000);
          const f = p && V.buttonIn(p.el, 'Focus');
          if (!f) throw new Error('no "Focus" on the stream that was focused (uid ' + prev + ')');
          f.click(); steps.push({ clicked: 'Focus', tile: p.label });
          if (!await V.until(() => V.focusedUid() === prev && decoding(uid) && decoding(prev), 15000)) throw new Error('not back to uid ' + prev + ' large with both streams playing');
        }` : `
        if (!await V.until(() => V.focusedUid() === uid, 15000)) throw new Error('uid ' + uid + ' is not the focused stream');`}
        await V.sleep(1500);
        if (document.activeElement && document.activeElement !== document.body && document.activeElement.blur) document.activeElement.blur();
        return { ${cmd === 'watch' ? 'watch' : 'watch_too'}: uid, ms: Math.round(performance.now() - t0), steps, focused: V.focusedUid(),
                 players: V.players().map(V.stats) };`);
      // The decoders as Chromium's media log names them (WebCodecs decoders are media players there).
      const decoders = [];
      for (const e of c.events) {
        if (e.method !== 'Media.playerPropertiesChanged') continue;
        for (const { name, value } of e.params.properties) {
          if (name === 'kVideoDecoderName' || name === 'kIsPlatformVideoDecoder' || name === 'kFrameUrl') decoders.push({ player: e.params.playerId, [name]: value });
        }
      }
      console.log(JSON.stringify({ ...r, media_log: decoders }));
      break;
    }
    case 'stats': {
      const uid = Number(args[0]);
      const r = await ev(`const p = V.players().find((x) => x.uid === ${uid}); if (!p) throw new Error('no player for uid ${uid}'); return V.stats(p);`);
      console.log(JSON.stringify(r));
      break;
    }
    case 'leave': {
      const r = await ev(`
        const b = V.titled('Disconnect')[0];
        if (!b) return { left: false, in_voice: false };
        b.click();
        const gone = await V.until(() => !V.titled('Disconnect').length, 10000);
        return { left: !!gone };`);
      console.log(JSON.stringify(r));
      break;
    }
    default:
      throw new Error(`unknown command ${cmd}`);
  }
} catch (e) {
  console.error(`electron-voice: ${e.message}`);
  process.exitCode = 1;
} finally {
  c.close();
}
