#!/usr/bin/env python3
"""The audio streams a measured client holds, and whether its playback is silent (read only).

  audio_streams.py check --pid ROOT [--null-sink NAME] [--seconds 1]
                                                        one JSON object: every sink input (playback) and source output
                                                        (capture) whose PipeWire / PulseAudio client is ROOT or one of
                                                        its descendants, each sink input's peak over --seconds
  audio_streams.py watch --pid ROOT --out FILE [--seconds 3]
                                                        until SIGTERM / SIGINT: every such stream that appears (pactl
                                                        subscribe: event-driven, no polling), each new sink input's peak
                                                        over its first --seconds (or until it closes); FILE on exit

A sink input's peak is read from that one stream (`pw-record --target <its serial>` with node.dont-reconnect and
node.dont-fallback, float32): it plays nothing, changes no device or default, and ends when the stream closes instead of
falling back to another source. `audible` is true when a sink input that is not muted
and not on the --null-sink carried a sample above -90 dBFS; `real_capture` when a source output records anything but
the null sink's monitor (both with --null-sink). Needs pactl and pw-record (PipeWire with pipewire-pulse).
"""
import argparse
import json
import math
import os
import select
import signal
import subprocess
import sys
import time

SILENT_DBFS = -90.0
# Our own subprocesses never follow the routing scenarios.sh gives the measured client (PIPEWIRE_NODE & co.).
ENV = {k: v for k, v in os.environ.items() if k not in ('PIPEWIRE_NODE', 'PIPEWIRE_PROPS', 'PULSE_SINK', 'PULSE_SOURCE')}


def tree(root):
    """root and every descendant (re-read from /proc each call)."""
    kids = {}
    for p in os.listdir('/proc'):
        if not p.isdigit():
            continue
        try:
            with open('/proc/%s/stat' % p) as f:
                st = f.read()
            ppid = int(st[st.rindex(')') + 2:].split()[1])
        except (OSError, ValueError):
            continue
        kids.setdefault(ppid, []).append(int(p))
    out, todo = set(), [root]
    while todo:
        p = todo.pop()
        if p in out:
            continue
        out.add(p)
        todo.extend(kids.get(p, []))
    return out


def pactl_json(*what):
    r = subprocess.run(['pactl', '-f', 'json', 'list'] + list(what), capture_output=True, text=True, timeout=10, env=ENV)
    if r.returncode != 0:
        raise RuntimeError('pactl list %s: %s' % (' '.join(what), r.stderr.strip()))
    return json.loads(r.stdout or '[]')


def client_pids():
    out = {}
    for c in pactl_json('clients'):
        p = c.get('properties') or {}
        pid = p.get('application.process.id') or p.get('pipewire.sec.pid')
        try:
            out[int(c['index'])] = (int(pid), p.get('application.name'), p.get('application.process.binary'))
        except (TypeError, ValueError):
            pass
    return out


def streams(pids):
    """The sink inputs and source outputs of these pids."""
    cl = client_pids()
    sources = {int(s['index']): s.get('name') for s in pactl_json('sources')}
    sinks = {int(s['index']): s.get('name') for s in pactl_json('sinks')}
    out = []
    for kind, items in (('sink-input', pactl_json('sink-inputs')), ('source-output', pactl_json('source-outputs'))):
        for s in items:
            try:
                c = cl.get(int(s.get('client')))   # pactl prints the client index as a string here
            except (TypeError, ValueError):
                c = None
            props = s.get('properties') or {}
            pid = c[0] if c else None
            try:
                pid = pid or int(props.get('application.process.id'))
            except (TypeError, ValueError):
                pass
            if pid not in pids:
                continue
            dev = sinks.get(int(s.get('sink', -1))) if kind == 'sink-input' else sources.get(int(s.get('source', -1)))
            out.append({'kind': kind, 'index': s['index'], 'pid': pid, 'app': (c[1] if c else None) or props.get('application.name'),
                        'media': props.get('media.name'), 'node': props.get('node.name'), 'device': dev,
                        'mute': s.get('mute'), 'corked': s.get('corked'), 'format': s.get('sample_specification')})
    return out


def peak(index, seconds):
    """Peak |sample| of one sink input over `seconds` (its monitor, float32 stereo 48 kHz), and how much was read."""
    # pw-record linked to that stream's node only: no reconnect and no fallback, so when the stream closes the recording
    # ends instead of moving to a default source (parec --monitor-stream falls back to one: the desktop's microphone).
    p = subprocess.Popen(['pw-record', '--target', str(index), '-P',
                          '{ node.dont-reconnect = true, node.dont-fallback = true, node.passive = true, '
                          'media.name = "decibell-perf level check" }',
                          '--format', 'f32', '--rate', '48000', '--channels', '2', '--latency', '50ms', '--raw', '-'],
                         stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env=ENV)
    import array
    top, n, buf = 0.0, 0, b''
    t_end = time.monotonic() + seconds
    try:
        while True:
            left = t_end - time.monotonic()
            if left <= 0:
                break
            r, _, _ = select.select([p.stdout], [], [], left)
            if not r:
                break
            chunk = os.read(p.stdout.fileno(), 65536)
            if not chunk:
                break   # the stream closed
            buf += chunk
            k = len(buf) // 4 * 4
            a = array.array('f')
            a.frombytes(buf[:k])
            buf = buf[k:]
            n += len(a)
            for x in a:
                if x != x:
                    continue
                ax = abs(x)
                if ax > top:
                    top = ax
    finally:
        p.terminate()
        try:
            p.wait(2)
        except subprocess.TimeoutExpired:
            p.kill()
            p.wait()
    return {'peak': top, 'peak_dbfs': (round(20 * math.log10(top), 1) if top > 0 else None), 'samples': n,
            'seconds': seconds}


def judge(items, null_sink=None):
    """audible: a playback stream with sound on a real device (not the null sink); real_capture: a capture stream on
    anything but the null sink's monitor (with --null-sink)."""
    off = lambda s: null_sink is not None and s.get('device') in (null_sink, null_sink + '.monitor')
    loud = [s for s in items if s['kind'] == 'sink-input' and not off(s) and not s.get('mute')
            and (s.get('peak_dbfs') or -1e9) > SILENT_DBFS]
    real_cap = [s for s in items if s['kind'] == 'source-output' and null_sink is not None and not off(s)]
    out = {'audible': bool(loud), 'audible_streams': [s['index'] for s in loud],
           'sink_inputs': sum(1 for s in items if s['kind'] == 'sink-input'),
           'source_outputs': sum(1 for s in items if s['kind'] == 'source-output')}
    if null_sink is not None:
        out |= {'null_sink': null_sink, 'real_capture': bool(real_cap), 'real_capture_streams': [s['index'] for s in real_cap],
                'on_real_devices': sorted({s.get('device') for s in items if not off(s) and s.get('device')})}
    return out


def cmd_check(a):
    items = streams(tree(a.pid))
    for s in items:
        if s['kind'] == 'sink-input':
            s.update(peak(s['index'], a.seconds))
    out = {'when': time.strftime('%Y-%m-%dT%H:%M:%S%z'), 'pid': a.pid, 'streams': items} | judge(items, a.null_sink)
    print(json.dumps(out))
    return 0


def cmd_watch(a):
    seen = {}
    stop = []
    signal.signal(signal.SIGTERM, lambda *_: stop.append(1))
    signal.signal(signal.SIGINT, lambda *_: stop.append(1))
    sub = subprocess.Popen(['pactl', 'subscribe'], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, env=ENV)

    def scan():
        try:
            for s in streams(tree(a.pid)):
                key = (s['kind'], s['index'])
                if key in seen:
                    continue
                s['first_seen'] = time.strftime('%H:%M:%S')
                if s['kind'] == 'sink-input':
                    s.update(peak(s['index'], a.seconds))
                seen[key] = s
        except (RuntimeError, subprocess.TimeoutExpired, ValueError):
            pass

    scan()
    try:
        while not stop:
            r, _, _ = select.select([sub.stdout], [], [], 1.0)
            if not r:
                continue
            line = sub.stdout.readline()
            if not line:
                break
            if "'new'" in line and ('sink-input' in line or 'source-output' in line):
                scan()
    except InterruptedError:
        pass
    finally:
        sub.terminate()
        try:
            sub.wait(2)
        except subprocess.TimeoutExpired:
            sub.kill()
    items = list(seen.values())
    out = {'pid': a.pid, 'streams': items} | judge(items, a.null_sink)
    with open(a.out, 'w') as f:
        json.dump(out, f, indent=2)
    return 0


def main(argv):
    ap = argparse.ArgumentParser(prog='audio_streams.py', description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest='cmd', required=True)
    p = sub.add_parser('check')
    p.add_argument('--pid', type=int, required=True)
    p.add_argument('--null-sink')
    p.add_argument('--seconds', type=float, default=1.0)
    p = sub.add_parser('watch')
    p.add_argument('--pid', type=int, required=True)
    p.add_argument('--null-sink')
    p.add_argument('--out', required=True)
    p.add_argument('--seconds', type=float, default=3.0)
    a = ap.parse_args(argv)
    return cmd_check(a) if a.cmd == 'check' else cmd_watch(a)


if __name__ == '__main__':
    sys.exit(main(sys.argv[1:]))
