#!/usr/bin/env python3
"""The two clients side by side, from scenarios.sh's result directories (read only; nothing is run).

  compare.py watch-table --results DIR [--quick] [--out FILE]
      every watch-1 / watch-2 run of every client: the newest run of each client side by side per scenario (CPU, private
      memory, wakeups, GPU, frames, each stream's received / decoded / presented / dropped, the audio check), then
      one row per run
  compare.py compare --results DIR [--quick] [--ship PATH] [--driver-mb N] [--out FILE]
      one row per target of gpui-client/HANDOFF.md §4 (idle RAM first): Electron's number, the target derived from it,
      the native client's number, met / not met. From the newest full results of each client (--quick: the quick
      ones). --ship: the install-size row measures the ship build (a binary: a stripped copy of it; a directory: every
      file in it) instead of the dev-local binary's install-size run. --driver-mb: the GPU driver's own memory in the
      native client, measured with a minimal Vulkan window on the same driver; when the RAM row is over its target it
      is shown beside the total and the row is judged on what is ours (CLAUDE.md, "Native client: GPUI, judged by
      resources first").
"""
import argparse
import datetime
import glob
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile

CLIENTS = ('electron', 'gpui')
NAMES = {'electron': 'Electron', 'gpui': 'Native (GPUI)'}
STAMP = re.compile(r'-(\d{8}-\d{6})(-quick)?$')
REPO = os.path.abspath(os.path.join(os.path.dirname(os.path.abspath(__file__)), '..', '..', '..'))


def load(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def runs(results, client, scenario, quick):
    """Result directories of one client's scenario that finished (scenario.json has `ended`), oldest first."""
    out = []
    for d in glob.glob(os.path.join(results, '%s-%s-*' % (client, scenario))):
        m = STAMP.search(d)
        if not m or not os.path.isdir(d) or bool(m.group(2)) != quick:
            continue
        if not (load(os.path.join(d, 'scenario.json')) or {}).get('ended'):
            continue   # a run that failed half-way
        if os.path.basename(d)[:-len(m.group(0))] != '%s-%s' % (client, scenario):
            continue   # idle-channel vs idle-channel-hidden
        out.append(d)
    return sorted(out, key=lambda d: STAMP.search(d).group(1))


def newest(results, client, scenario, quick):
    r = runs(results, client, scenario, quick)
    return r[-1] if r else None


def f(v, nd=1, unit=''):
    if v is None:
        return '–'
    if isinstance(v, (int, float)):
        return ('%.' + str(nd) + 'f%s') % (v, unit)
    return str(v)


def stat(summary, key, st='mean'):
    return ((summary or {}).get(key) or {}).get(st)


def video_rows(d):
    v = load(os.path.join(d, 'video-rates.json')) if d else None
    return v if isinstance(v, list) else []


def audio_line(d):
    """What the audio check saw: the client's playback / capture streams, where they went, which carried sound."""
    if not d:
        return '–'
    parts = []
    for name in ('audio-join.json', 'audio-end.json'):
        a = load(os.path.join(d, name))
        if not a:
            continue
        play = [s for s in a.get('streams', []) if s['kind'] == 'sink-input']
        cap = [s for s in a.get('streams', []) if s['kind'] == 'source-output']
        sound = [s for s in play if (s.get('peak_dbfs') or -1e9) > -90]
        where = ('on real devices: %s' % ', '.join(a['on_real_devices'])) if a.get('on_real_devices') else \
            ('all on the null sink' if a.get('null_sink') else 'no null sink')
        parts.append('%s: %d playback (%d with sound%s), %d capture; %s%s%s' % (
            'join' if 'join' in name else 'end', len(play), len(sound),
            (', peak %s dBFS' % max(s['peak_dbfs'] for s in sound)) if sound else '', len(cap), where,
            ' — **AUDIBLE**' if a.get('audible') else '', ' — **REAL CAPTURE**' if a.get('real_capture') else ''))
    return '; '.join(parts) or '(no audio check)'


# ---------------------------------------------------------------------------------------------------- watch table

def watch_table(a):
    lines = ['# Watching live streams: both clients (Linux)%s' % (' — QUICK validation runs, not for conclusions' if a.quick else ''), '',
             'Generated %s from `tools/perf/scenarios.sh <client> watch-1 | watch-2%s` (streambot.sh streams through the '
             'local stack; the client in voice as perf3, muted and deafened, the stream(s) watched — the first large, '
             'the second in the filmstrip —, the desktop focused, the client visible; `measure.sh --gpu pmon`). Video: '
             'the client\'s own counters over the measured window. Electron draws every decoded frame to its canvas; '
             'which of them Chromium composited is not observable per stream, so its "presented" is –.' % (
                 datetime.datetime.now().astimezone().isoformat(timespec='seconds'), ' --quick' if a.quick else ''), '']
    for scen in ('watch-1', 'watch-2'):
        picks = {c: newest(a.results, c, scen, a.quick) for c in CLIENTS}
        if not any(picks.values()):
            continue
        lines += ['## %s: newest run of each client' % scen, '', '| | %s |' % ' | '.join(NAMES[c] for c in CLIENTS),
                  '|---|' + '---|' * len(CLIENTS)]
        data = {}
        for c, d in picks.items():
            data[c] = (load(os.path.join(d, 'summary.json')) or {}, load(os.path.join(d, 'scenario.json')) or {}, video_rows(d)) if d else ({}, {}, [])

        def row(label, fn):
            lines.append('| %s | %s |' % (label, ' | '.join(fn(c, *data[c]) if picks[c] else '(no run)' for c in CLIENTS)))

        row('Run', lambda c, j, m, v: '`%s` (%s; settle %s s, %s samples)' % (
            os.path.basename(picks[c]), m.get('started', '?'), m.get('settle_s', '?'), (j.get('meta') or {}).get('samples', '?')))
        row('Recordings; streamers', lambda c, j, m, v: '%s; %s' % (
            ', '.join(os.path.basename(x) for x in (m.get('dbv') or '').split()) or '–', m.get('streamers') or '–'))
        row('CPU, % of one core: window (p95)', lambda c, j, m, v: '**%s** (%s)' % (
            f((j.get('window') or {}).get('cpu_core_pct'), 2), f(stat(j.get('summary'), 'cpu_core_pct', 'p95'), 2)))
        row('Private memory MB, mean (private dirty / PSS)', lambda c, j, m, v: '**%s** (%s / %s)' % (
            f(stat(j.get('summary'), 'private_mb')), f(stat(j.get('summary'), 'private_dirty_mb')), f(stat(j.get('summary'), 'pss_mb'))))
        row('Wakeups / s, own threads: window (p50); driver; unnamed', lambda c, j, m, v: '**%s** (%s); %s; %s' % (
            f((j.get('window') or {}).get('own_wakeups_s'), 0), f(stat(j.get('summary'), 'own_wakeups_s', 'p50'), 0),
            f((j.get('window') or {}).get('driver_wakeups_s'), 0), f((j.get('window') or {}).get('unnamed_wakeups_s'), 0)))
        row('GPU SM % / decoder % (mean); GPU memory MB', lambda c, j, m, v: '%s / %s; %s' % (
            f(stat(j.get('summary'), 'gpu_sm_pct')), f(stat(j.get('summary'), 'gpu_dec_pct')), f(stat(j.get('summary'), 'gpu_fb_mb'), 0)))
        row('Frames to the compositor / s (window)', lambda c, j, m, v: f((j.get('window') or {}).get('frames_s')))
        n = max([len(data[c][2]) for c in CLIENTS] + [0])
        for i in range(n):
            def vid(c, j, m, v, i=i):
                if i >= len(v):
                    return '–'
                r = v[i]
                return '%s %s %s: received **%s** / decoded %s / presented %s per s; dropped %s, replaced %s' % (
                    r.get('codec'), r.get('size'), r.get('path'), f(r.get('received')), f(r.get('decoded')), f(r.get('presented')),
                    f(r.get('dropped'), 0), f((r.get('frames') or {}).get('replaced'), 0))
            row('Stream %d (uid %s)' % (i + 1, next((data[c][2][i].get('uid') for c in CLIENTS if i < len(data[c][2])), '?')), vid)
        row('Audio (pactl: the client\'s streams while joining / at the end; playback peaks)', lambda c, j, m, v: audio_line(picks[c]))
        row('Load average at the start', lambda c, j, m, v: f(((m.get('load_at_start') or {}).get('loadavg') or [None])[0], 2))
        lines.append('')
    lines += ['## Every run', '',
              '| Client | Scenario | Recording(s) | Private MB mean (p95) | CPU % core window / p95 | Wakeups/s own window / '
              'driver / all voluntary p50 | GPU dec % / SM % | Frames/s | Video: received / decoded / presented per s, dropped '
              '| Load | Result |', '|---|---|---|---|---|---|---|---|---|---|---|']
    for c in CLIENTS:
        for scen in ('watch-1', 'watch-2'):
            for d in runs(a.results, c, scen, a.quick):
                j = load(os.path.join(d, 'summary.json')) or {}
                m = load(os.path.join(d, 'scenario.json')) or {}
                s, w = j.get('summary') or {}, j.get('window') or {}
                vid = '; '.join('%s %s: %s / %s / %s, %s' % (r.get('codec'), r.get('size'), f(r.get('received')), f(r.get('decoded')),
                                                            f(r.get('presented')), f(r.get('dropped'), 0)) for r in video_rows(d)) or '–'
                lines.append('| %s | %s | %s | %s (%s) | %s / %s | %s / %s / %s | %s / %s | %s | %s | %s | `%s` |' % (
                    c, scen, ', '.join(os.path.basename(x) for x in (m.get('dbv') or '').split()) or '–',
                    f(stat(s, 'private_mb')), f(stat(s, 'private_mb', 'p95')), f(w.get('cpu_core_pct'), 2), f(stat(s, 'cpu_core_pct', 'p95'), 2),
                    f(w.get('own_wakeups_s'), 0), f(w.get('driver_wakeups_s'), 0), f(stat(s, 'ctxsw_vol_s', 'p50'), 0),
                    f(stat(s, 'gpu_dec_pct')), f(stat(s, 'gpu_sm_pct')), f(w.get('frames_s')), vid,
                    f(((m.get('load_at_start') or {}).get('loadavg') or [None])[0], 2), os.path.basename(d)))
    text = '\n'.join(lines) + '\n'
    if a.out:
        with open(a.out, 'w') as fh:
            fh.write(text)
    print(text)
    return 0


# ---------------------------------------------------------------------------------------------------- compare

def ship_size(path):
    """Disk MB (2^20) of the ship build: a binary is measured as a stripped copy, a directory file by file."""
    def disk(p):
        st = os.lstat(p)
        return st.st_blocks * 512, st.st_size
    if os.path.isdir(path):
        tot = app = n = 0
        for root, _, files in os.walk(path):
            for fn in files:
                b, s = disk(os.path.join(root, fn))
                tot, app, n = tot + b, app + s, n + 1
        return tot / 2**20, '%s: %d files, %.1f MB apparent' % (path, n, app / 2**20)
    scratch = os.path.join(os.environ.get('DECIBELL_DEV_DIR') or os.path.expanduser('~/.cache/decibell-dev'), 'scratch')
    os.makedirs(scratch, exist_ok=True)
    tmp = tempfile.mkdtemp(prefix='compare-strip.', dir=scratch)
    try:
        out = os.path.join(tmp, os.path.basename(path))
        r = subprocess.run(['strip', '--strip-all', '-o', out, path], capture_output=True, text=True)
        if r.returncode != 0:
            raise SystemExit('compare: strip %s: %s' % (path, r.stderr.strip()))
        b, s = disk(out)
        b0, s0 = disk(path)
        return b / 2**20, '%s stripped (%.1f MB as given)' % (path, s0 / 2**20)
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def compare(a):
    q = a.quick
    pick = {(c, s): newest(a.results, c, s, q) for c in CLIENTS
            for s in ('install-size', 'startup', 'idle-channel', 'watch-2', 'scroll')}
    rows = []

    def add(target, e_num, tgt, n_num, verdict):
        rows.append('| %s | %s | %s | %s | %s |' % (target, e_num, tgt, n_num, verdict))

    def summ(c, s):
        d = pick[(c, s)]
        return (load(os.path.join(d, 'summary.json')) or {}) if d else None

    def yes(ok):
        return '–' if ok is None else ('**met**' if ok else '**not met**')

    # Idle private memory
    e, n = summ('electron', 'idle-channel'), summ('gpui', 'idle-channel')
    em, nm = stat((e or {}).get('summary'), 'private_mb'), stat((n or {}).get('summary'), 'private_mb')
    t = em / 3 if em is not None else None
    cell = lambda j, v: '–' if v is None else '%s MB (dirty %s, PSS %s)' % (
        f(v), f(stat(j.get('summary'), 'private_dirty_mb')), f(stat(j.get('summary'), 'pss_mb')))
    verdict = None if (nm is None or t is None) else nm <= t
    ncell = cell(n, nm)
    vtext = yes(verdict)
    if verdict is False:
        if a.driver_mb is not None:
            ours = nm - a.driver_mb
            ncell += '; GPU driver %s MB (`--driver-mb`) → **ours %s MB**' % (f(a.driver_mb), f(ours))
            vtext = '**met** on what is ours' if ours <= t else '**not met** (ours too)'
        else:
            vtext = '**not met** (total; give the driver\'s share with `--driver-mb` to judge what is ours)'
    add('Idle private memory, `#general` open, visible, unfocused (idle-channel, mean)', cell(e, em) if e else '–',
        '≤ 1/3: ≤ %s MB' % f(t), ncell, vtext)

    # Idle CPU
    ec, nc = ((e or {}).get('window') or {}).get('cpu_core_pct'), ((n or {}).get('window') or {}).get('cpu_core_pct')
    t = ec / 10 if ec is not None else None
    add('Idle CPU, same (% of one core, whole window)', f(ec, 3, ' %'), '≤ 1/10: ≤ %s' % f(t, 3, ' %'), f(nc, 3, ' %'),
        yes(None if nc is None or t is None else nc <= t))

    # Own wakeups
    ew, nw = ((e or {}).get('window') or {}).get('own_wakeups_s'), ((n or {}).get('window') or {}).get('own_wakeups_s')
    add('Idle wakeups, own threads (/ s, whole window; driver threads apart)', f(ew, 1),
        '≤ 30 / s', '%s (driver %s, unnamed %s)' % (f(nw, 1), f(((n or {}).get('window') or {}).get('driver_wakeups_s'), 1),
                                                   f(((n or {}).get('window') or {}).get('unnamed_wakeups_s'), 1)) if n else '–',
        yes(None if nw is None else nw <= 30))

    # Frames at idle
    ef, nf = ((e or {}).get('window') or {}), ((n or {}).get('window') or {})
    fr = lambda w: '–' if not w else '%s / s (%s frames in %s s)' % (f(w.get('frames_s'), 2), w.get('frames'), f(w.get('seconds'), 0))
    add('Frames at idle (to the compositor, same window)', fr(ef), '0 while nothing on screen changes', fr(nf),
        yes(None if not nf else nf.get('frames') == 0))

    # Startup
    def startup(c):
        d = pick[(c, 'startup')]
        return ((load(os.path.join(d, 'startup.json')) or {}).get('summary') or {}) if d else {}
    es, ns = startup('electron'), startup('gpui')
    ev, nv = es.get('visible_ms_median'), ns.get('visible_ms_median')
    t = ev / 3 if ev is not None else None
    add('Startup to a visible window (warm, saved sign-in, median)', f(ev, 0, ' ms') + ('' if ev is None else ' (settled %s)' % f(es.get('settled_ms_median'), 0, ' ms')),
        '≤ 1/3: ≤ %s' % f(t, 0, ' ms'), f(nv, 0, ' ms') + ('' if nv is None else ' (first frame %s)' % f(ns.get('first_frame_ms_median'), 0, ' ms')),
        yes(None if nv is None or t is None else nv <= t))

    # Install size
    def install(c):
        d = pick[(c, 'install-size')]
        j = load(os.path.join(d, 'install-size.json')) if d else None
        m = load(os.path.join(d, 'scenario.json')) if d else None
        if not j or not j.get('paths'):
            return None, None
        p = j['paths'][0]
        return p['disk_mb'], ((m or {}).get('labels') or [p['path']])[0]
    ei, elab = install('electron')
    if a.ship:
        ni, nlab = ship_size(a.ship)
        nlab = 'ship build: ' + nlab
    else:
        ni, nlab = install('gpui')
        nlab = (nlab or '') + (' — not the ship build: give `--ship <binary>`' if ni is not None else '')
    t = ei / 4 if ei is not None else None
    add('Install size (on disk)', '–' if ei is None else '%s MB (%s)' % (f(ei), elab), '≤ 1/4: ≤ %s MB' % f(t),
        '–' if ni is None else '%s MB (%s)' % (f(ni), nlab), yes(None if ni is None or t is None else ni <= t))

    # Watching two streams
    ew2, nw2 = summ('electron', 'watch-2'), summ('gpui', 'watch-2')
    ecpu, ncpu = ((ew2 or {}).get('window') or {}).get('cpu_core_pct'), ((nw2 or {}).get('window') or {}).get('cpu_core_pct')
    t = ecpu / 3 if ecpu is not None else None
    add('Watching 2 streams: CPU (% of one core, whole window)', f(ecpu, 2, ' %'), '≤ 1/3: ≤ %s' % f(t, 2, ' %'), f(ncpu, 2, ' %'),
        yes(None if ncpu is None or t is None else ncpu <= t))
    gs = lambda j: (stat((j or {}).get('summary'), 'gpu_sm_pct'), stat((j or {}).get('summary'), 'gpu_dec_pct'))
    (esm, edec), (nsm, ndec) = gs(ew2), gs(nw2)
    ev2, nv2 = video_rows(pick[('electron', 'watch-2')]), video_rows(pick[('gpui', 'watch-2')])
    e_sw = bool(ev2) and all('software' in (r.get('path') or '') for r in ev2)
    gv = None
    note = ''
    if None not in (esm, nsm):
        gv = nsm <= esm
        if None not in (edec, ndec) and ndec > edec:
            if e_sw:
                note = ' (decoder above Electron\'s: Electron decoded in software, its CPU paid for it; judged on SM)'
            else:
                gv = False
    add('Watching 2 streams: GPU (SM % / decoder %, mean)', '%s / %s' % (f(esm), f(edec)) if ew2 else '–', '≤ Electron\'s',
        '%s / %s' % (f(nsm), f(ndec)) if nw2 else '–', yes(gv) + note)

    def lost(rows, presented_key):
        out, ok = [], True
        for r in rows:
            fr_ = r.get('frames') or {}
            rec, pres = fr_.get('received'), fr_.get(presented_key)
            if rec is None or pres is None:
                out.append('–')
                ok = None
                continue
            l = rec - pres
            out.append('%s lost of %s received (%s / s received; dropped %s%s)' % (
                l, rec, f(r.get('received')), r.get('dropped'),
                '' if fr_.get('replaced') is None else ', replaced %s' % fr_.get('replaced')))
            if ok is not None and not (l <= 3 and (r.get('dropped') or 0) == 0):
                ok = False
        return '; '.join(out) or '–', (ok if rows else None)
    etxt, _ = lost(ev2, 'decoded')
    ntxt, nok = lost(nv2, 'presented')
    add('Watching 2 streams: frames lost beyond the source\'s (per stream, measured window)',
        etxt + (' (received − decoded: Electron draws each decoded frame)' if ev2 else ''),
        'none (received − presented ≤ 3 in flight, 0 dropped)', ntxt + (' (received − presented)' if nv2 else ''), yes(nok))

    # Scrolling
    def scroll(c):
        d = pick[(c, 'scroll')]
        s = load(os.path.join(d, 'scroll.json')) if d else None
        if not s or not s.get('missed_vsyncs'):
            return None, '–'
        m = sum(x or 0 for x in s['missed_vsyncs'])
        return m, '%d missed vsyncs of %d frames (%d runs, %s Hz; interval p50 / p99 %s / %s ms)' % (
            m, sum(x or 0 for x in s.get('frames') or []), s.get('ok_runs') or 0, f(s.get('refresh_hz'), 0),
            f((s.get('interval_ms_median_over_runs') or {}).get('p50'), 2), f((s.get('interval_ms_median_over_runs') or {}).get('p99'), 2))
    _, esc = scroll('electron')
    nmiss, nsc = scroll('gpui')
    add('Scrolling the 10k channel, 1000 px/s', esc, 'every frame in the refresh interval: 0 missed vsyncs', nsc,
        yes(None if nmiss is None else nmiss == 0))

    head = ['# The native client against Electron (Linux)%s' % (' — QUICK validation runs, not for conclusions' if q else ''), '',
            'Generated %s by `tools/perf/scenarios.sh compare%s` from `%s`: the newest %s result of each scenario. '
            'Targets: `gpui-client/HANDOFF.md` §4.' % (datetime.datetime.now().astimezone().isoformat(timespec='seconds'),
                                                      ' --quick' if q else '', os.path.relpath(a.results, REPO), 'quick' if q else 'full (non-quick)'), '']
    facts = None
    head.append('Results read:')
    for (c, s), d in sorted(pick.items()):
        if not d:
            head.append('- %s %s: **none**' % (c, s))
            continue
        m = load(os.path.join(d, 'scenario.json')) or {}
        j = load(os.path.join(d, 'summary.json')) or {}
        facts = facts or m.get('machine')
        extra = (' (settle %s s, %s samples)' % (m.get('settle_s'), (j.get('meta') or {}).get('samples'))) if j else ''
        notes = '; '.join(m.get('notes') or [])
        head.append('- %s %s: `%s`, taken %s%s%s' % (c, s, os.path.basename(d), m.get('started', '?'), extra,
                                                  (' — ' + notes) if notes else ''))
    descs = {}
    for (c, s), d in pick.items():
        if d and c not in descs:
            descs[c] = (load(os.path.join(d, 'scenario.json')) or {}).get('client_describe')
    for c in CLIENTS:
        if descs.get(c):
            head.append('- %s: %s' % (NAMES[c], descs[c]))
    if facts:
        g = (facts.get('gpus') or [{}])[0]
        head.append('- Machine: %s, %s GB; %s (driver %s); %s, kernel %s' % (
            facts.get('cpu'), facts.get('memory_gb'), g.get('name'), g.get('driver'), facts.get('os'), facts.get('kernel')))
    head += ['', '| Target | Electron | Target for the native client | Native client | |', '|---|---|---|---|---|']
    text = '\n'.join(head + rows) + '\n'
    if a.out:
        with open(a.out, 'w') as fh:
            fh.write(text)
    print(text)
    return 0


def main(argv):
    ap = argparse.ArgumentParser(prog='compare.py', description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest='cmd', required=True)
    for name in ('watch-table', 'compare'):
        p = sub.add_parser(name)
        p.add_argument('--results', required=True)
        p.add_argument('--quick', action='store_true')
        p.add_argument('--out')
        if name == 'compare':
            p.add_argument('--ship')
            p.add_argument('--driver-mb', type=float)
    a = ap.parse_args(argv)
    return watch_table(a) if a.cmd == 'watch-table' else compare(a)


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
