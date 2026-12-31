"""python -B tests/native_rapid.py path/to/NewCmd.exe

Benchmark synchronous tab dispatch and persistence on immediate normal exit.
Use the matching build of native_perf.py for a private test window class.
No scripts, application settings, global input or foreground changes are used.
"""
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
import win32gui as gui

from native_perf import (CLASS_NAME, WM_CLOSE, WORK, main_window, owns, require,
                         send, send_timeout, viewport, wait_for)


CMD = 0x8000 + 13
TABS = 10
PANES = 4
# Each of the 10 tabs is selected exactly 20 times. Finish on a different
# tab from the initial one, even when the entire run is a single save burst.
ORDER = [*range(1, TABS), 0] * 19 + [*range(1, TABS - 1), 0, TABS - 1]


def check_instance(image):
    # A copy in a different directory still shares the session mutex. Check
    # the exact test class AND lock before starting any process, even hidden.
    lock = CLASS_NAME.rsplit('.', 1)[0] + '.SingleInstance'
    require(all(name.encode('ascii') in image for name in (CLASS_NAME, lock)),
            'Use the matching test build and native_perf.py')
    require(not gui.FindWindow(CLASS_NAME, None), 'Matching window already running')
    kernel = C.WinDLL('kernel32', use_last_error=True)
    kernel.OpenMutexW.argtypes = [C.c_ulong, C.c_int, C.c_wchar_p]
    kernel.OpenMutexW.restype = C.c_void_p
    kernel.CloseHandle.argtypes = [C.c_void_p]
    handle = kernel.OpenMutexW(0x00100000, 0, 'Local\\' + lock)
    if handle:
        kernel.CloseHandle(handle)
        raise RuntimeError('Matching instance already running')
    require(C.get_last_error() == 2, 'Could not verify instance lock absence')


def run(binary):
    root = WORK / 'rapid'
    root.mkdir()
    exe = root / 'rapid-test.exe'
    shutil.copyfile(binary, exe)
    image = exe.read_bytes()
    tabs = [dict(id=f'tab{i}', name=f'测试组 {i}', layout=PANES,
                 panes=[dict(id=f'p{i}-{j}') for j in range(PANES)])
            for i in range(TABS)]
    cfg = dict(active='tab0', tabs=tabs, font_size=14, close_to_tray=False)
    profile = root / 'workspaces.json'
    profile.write_text(json.dumps(cfg), encoding='utf8')
    expected = tabs[ORDER[-1]]['id']
    require(len(ORDER) == 200 and cfg['active'] != expected and
            all(a != b for a, b in zip([0] + ORDER, ORDER)), 'Invalid sequence')
    check_instance(image)
    proc = subprocess.Popen([str(exe)], cwd=root, env=dict(os.environ, LOCALAPPDATA=str(root)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        h = wait_for(app, lambda: main_window(app), 'private main window')
        require(Path(app.exe()) == exe and Path(app.cwd()) == root and
                Path(app.environ()['LOCALAPPDATA']) == root and not app.children() and
                json.loads(profile.read_text(encoding='utf8')) == cfg, 'Isolation failed')
        size = viewport(app, h, True)
        time.sleep(.25)
        timings = []
        previous = profile.stat().st_mtime_ns
        changes = 0
        result = C.c_size_t()
        start = time.perf_counter_ns()
        for index in ORDER:
            require(app.is_running() and owns(app, h), 'Unexpected target window')
            # Do not include polling, JSON parsing, or file timestamps in
            # dispatch time. The target handles CMD synchronously on both builds.
            begin = time.perf_counter_ns()
            ok = send_timeout(h, CMD, 1100 + index, 0, 0x0002, 4000, C.byref(result))
            end = time.perf_counter_ns()
            require(ok, f'Tab {index} timed out')
            timings.append((end - begin) / 1e6)
            current = profile.stat().st_mtime_ns
            changes += current != previous
            previous = current
        # No grace period for a delayed save. The real shutdown path must
        # persist the last selection before it releases the instance lock.
        close_start = time.perf_counter_ns()
        send(app, h, WM_CLOSE)
        require(proc.wait(timeout=8) == 0, 'Unclean exit')
        closed = time.perf_counter_ns()
        close_change = int(profile.stat().st_mtime_ns != previous)
        saved = json.loads(profile.read_text(encoding='utf8'))
        require(saved['active'] == expected, 'Final tab lost on immediate exit')
        require(not profile.with_suffix('.json.tmp').exists(), 'Pending workspace file')
        require([t['id'] for t in saved['tabs']] == [t['id'] for t in tabs] and
                all(t['layout'] == PANES and len(t['panes']) == PANES and
                    all(not p.get('script') for p in t['panes']) for t in saved['tabs']),
                'Workspace contents changed')
        # Sampled timestamp transitions are a lower bound, not a physical I/O count.
        summary = dict(complete=True, tabs=TABS, panes_per_tab=PANES, switches=len(ORDER),
                       viewport=size, sha256=hashlib.sha256(image).hexdigest(),
                       median_ms=round(statistics.median(timings), 4),
                       p95_ms=round(sorted(timings)[189], 4), max_ms=round(max(timings), 4),
                       burst_ms=round((end - start) / 1e6, 4),
                       close_gap_ms=round((close_start - end) / 1e6, 4),
                       close_ms=round((closed - close_start) / 1e6, 4),
                       mtime_changes_during=changes, mtime_changed_on_close=close_change,
                       mtime_changes_total=changes + close_change, saved_active=saved['active'])
        report = dict(summary, timings_ms=[round(t, 6) for t in timings], order=ORDER)
        dest = root / 'rapid.json'
        dest.write_text(json.dumps(report, indent=2), encoding='utf8')
        print(json.dumps(summary), flush=True)
        print('SAVED', dest, flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
