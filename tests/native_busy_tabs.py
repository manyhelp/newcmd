"""python -B tests/native_busy_tabs.py path/to/NewCmd.exe [--paint]

Measure synchronous switches between live tabs, excluding verification and
configuration parsing from the timer. Only the isolated child gets messages.
With --paint flush pending paints, including child windows, before timing ends.
This measures UI thread work, not presentation by the desktop compositor.
"""
import argparse
import ctypes as C
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui

from native_perf import (ALL_START, W, WM_CLOSE, WORK, bind, log_text, log_windows,
                         main_window, owns, require, send, send_timeout,
                         viewport, visible, wait_for)
from native_rapid import CMD, check_instance

TABS = 3
ORDER = [0, 1, 2] * 40
WORKER = r'''
import sys
key = sys.argv[1]
out = sys.stdout.buffer
def show(msg):
    out.write(msg.encode())
    out.flush()
# 120 KiB body, with the first marker well outside a compact preview.
show('FIRST-' + key + '\r\n' + ('中文' + 'abcdef01' * 15 + '\r\n') * 960 +
     'TAIL-' + key + '\r\n')
for line in sys.stdin:
    data = line.strip()
    if data == 'end':
        break
    show('ACK-' + key + '-' + data + '\r\n')
'''


def run(binary, paint=False):
    redraw = bind('RedrawWindow', W.BOOL, W.HWND, C.c_void_p, W.HANDLE, W.UINT)
    root = WORK / 'active'
    root.mkdir()
    exe = root / 'live-tabs.exe'
    shutil.copyfile(binary, exe)
    image = exe.read_bytes()
    check_instance(image)
    script = root / 'feed.py'
    script.write_text(WORKER, encoding='utf8')
    tabs = []
    for tab in range(TABS):
        keys = [f'{tab}-{i}' for i in range(4)]
        panes = [dict(id=k, name=k, script=str(script), cwd=str(root),
                      python=sys.executable, python_args=['-B', '-I', '-S'],
                      args=[k]) for k in keys]
        tabs.append(dict(id=f't{tab}', name=f'Group {tab}', layout=4, panes=panes))
    cfg = dict(tabs=tabs, active='t0', font_size=14, history_kib=128)
    profile = root / 'workspaces.json'
    profile.write_text(json.dumps(cfg), encoding='utf8')
    proc = subprocess.Popen([str(exe)], cwd=root, env=dict(os.environ, LOCALAPPDATA=str(root)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        h = wait_for(app, lambda: main_window(app), 'own window')
        require(Path(app.exe()) == exe and Path(app.cwd()) == root and
                not app.children() and json.loads(profile.read_text(encoding='utf8')) == cfg,
                'Unexpected profile')
        size = viewport(app, h, True)

        def popup(key):
            wins = []
            gui.EnumChildWindows(h, lambda w, _: wins.append(w) if owns(app, w)
                                 and visible(w) and gui.GetDlgCtrlID(w) == key else None, None)
            require(len(wins) == 1, 'Expected a unique visible control')
            return wins[0]

        def set_text(key, data):
            text = C.create_unicode_buffer(data)
            send(app, popup(key), wc.WM_SETTEXT, 0, C.addressof(text))

        def ready(t):
            logs = log_windows(app, h)
            return logs and all(f'TAIL-{t}-{i}' in log_text(app, w) for i, w in enumerate(logs))

        def cpu():
            usage = app.cpu_times()
            return usage.user + usage.system

        for t in range(TABS):
            if t:
                send(app, h, CMD, 1100 + t)
            send(app, h, CMD, ALL_START)
            wait_for(app, lambda: ready(t), 'full outputs')
        children = app.children()
        require(len(children) == TABS * 4 and all(str(script) in p.cmdline() for p in children),
                'Expected 12 isolated live tasks')
        time.sleep(2)
        for i in ORDER[:9]:
            send(app, h, CMD, 1100 + i)
        result = C.c_size_t()
        durations = []
        start_cpu, start = cpu(), time.perf_counter()
        for i in ORDER:
            require(owns(app, h), 'Window changed')
            before = time.perf_counter_ns()
            ok = send_timeout(h, CMD, 1100 + i, 0, 0x2, 4000, C.byref(result))
            if paint:
                require(ok, 'Switch timed out')
                # RDW_UPDATENOW | RDW_ALLCHILDREN. Do not invalidate clean
                # regions. A final WM_NULL synchronizes with the UI thread.
                require(redraw(h, None, None, 0x180), 'Redraw failed')
                ok = send_timeout(h, wc.WM_NULL, 0, 0, 0x2, 4000, C.byref(result))
            durations.append((time.perf_counter_ns() - before) / 1e6)
            require(ok, 'Switch timed out')
            time.sleep(.015)
        seconds, used = time.perf_counter() - start, cpu() - start_cpu
        mem = app.memory_info()
        require(set(app.children()) == set(children), 'Worker PID changed')
        # Append before materializing. Search must find each marker exactly once.
        for i in range(TABS):
            send(app, h, CMD, 1100 + i)
            set_text(2001, 'again')
            send(app, h, CMD, 2003)
            expected = [f'FIRST-{i}-0', f'TAIL-{i}-0', f'ACK-{i}-0-again']
            wait_for(app, lambda: expected[2] in log_text(app, popup(2000)), 'new output')
            send(app, h, CMD, 2008)
            set_text(2002, f'-{i}-0')
            wait_for(app, lambda: log_text(app, popup(2000)).split() == expected,
                     'retained history including the new output')
            for slot in range(4):
                set_text(2001 + 100 * slot, 'end')
                send(app, h, CMD, 2003 + 100 * slot)
        wait_for(app, lambda: not app.children(), 'worker exit')
        time.sleep(.35)
        send(app, h, WM_CLOSE)
        require(proc.wait(6) == 0, 'Test copy failed to close')
        report = dict(complete=True, paint=paint, viewport=size, tabs=TABS, tasks=len(children),
                      switches=len(durations), sha256=hashlib.sha256(image).hexdigest(),
                      median_ms=round(statistics.median(durations), 4),
                      p95_ms=round(sorted(durations)[113], 4), max_ms=round(max(durations), 4),
                      private_mib=round(mem.private / 2**20, 3),
                      working_set_mib=round(mem.rss / 2**20, 3),
                      cpu_seconds=used, seconds=seconds, cpu_one_core_pct=100 * used / seconds)
        print(report, flush=True)
        dest = root / 'live.json'
        dest.write_text(json.dumps(dict(report, timings_ms=durations), indent=2), encoding='utf8')
        print('SAVED', dest, flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(6)


if __name__ == '__main__':
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('binary', type=Path)
    parser.add_argument('--paint', action='store_true')
    args = parser.parse_args()
    run(args.binary.resolve(strict=True), args.paint)
