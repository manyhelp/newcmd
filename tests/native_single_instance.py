"""python -B tests/native_single_instance.py path/to/NewCmd.exe

Run alone in the current Windows session. Only disposable copies are launched.
Include hidden tray windows in the ownership checks. No global input.
"""
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
from threading import Barrier
import time

import psutil
import win32gui as gui
import win32process

from native_layout import TASK
from native_perf import (ALL_STOP, CLASS_NAME, WM_CLOSE, WM_COMMAND, WORK,
                         main_window, require, send, wait_for)


def windows(children):
    active = {p.pid for p in children if p.poll() is None}
    found = []

    def collect(hwnd, _):
        if gui.GetClassName(hwnd) == CLASS_NAME:
            found.append((hwnd, win32process.GetWindowThreadProcessId(hwnd)[1]))
        return True

    gui.EnumWindows(collect, None)
    require(all(pid in active for _, pid in found),
            'Another NewCmd is open (possibly in the tray). Stop this test.')
    return found


def configure(exe, automatic):
    script = exe.with_name('probe.py')
    script.write_text(TASK, encoding='utf8')
    panes = [dict(id='probe', name='Probe', script=str(script), cwd=str(script.parent),
                  python=sys.executable, conda=False, auto_start=automatic)]
    panes.extend(dict(id=f'blank{i}') for i in range(3))
    cfg = dict(active='tab', tabs=[dict(id='tab', name='Test', layout=1, panes=panes)],
               font_size=14, close_to_tray=False)
    exe.with_name('workspaces.json').write_text(json.dumps(cfg), encoding='utf8')


def run(binary):
    processes = []
    windows(processes)
    copies = [WORK / '目录 A' / 'NewCmd.exe', WORK / '目录 B' / 'renamed.exe']
    for exe in copies:
        exe.parent.mkdir()
        shutil.copyfile(binary, exe)

    def spawn(exe, *args, gate=None):
        if gate is not None:
            gate.wait(timeout=5)
        else:
            windows(processes)
        p = subprocess.Popen([str(exe), *args], cwd=exe.parent,
                             env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                             creationflags=subprocess.CREATE_NO_WINDOW)
        processes.append(p)
        return p

    def close(p):
        app = psutil.Process(p.pid)
        h = wait_for(app, lambda: main_window(app), 'test window before closing')
        require(windows(processes) == [(h, p.pid)], 'Expected only the test window')
        send(app, h, WM_COMMAND, ALL_STOP)
        wait_for(app, lambda: not app.children(), 'stop private worker')
        time.sleep(.35)
        send(app, h, WM_CLOSE)
        require(p.wait(8) == 0, 'Unclean test shutdown')
        require(not windows(processes), 'Window remained after shutdown')

    try:
        # No profile in either directory. The losing process must never load one.
        gate = Barrier(4)
        windows(processes)
        with ThreadPoolExecutor(max_workers=4) as pool:
            launches = [pool.submit(spawn, exe, gate=gate) for exe in copies * 2]
            group = [f.result() for f in launches]
        deadline = time.monotonic() + 10
        while time.monotonic() < deadline:
            found = windows(processes)
            live = [p for p in group if p.poll() is None]
            if len(live) == 1 and len(found) == 1:
                break
            time.sleep(.08)
        require(len(live) == 1 and len(found) == 1, 'Concurrent launches did not converge')
        p = live[0]
        require(all(q.returncode == 0 for q in group if q != p), 'Duplicate failed')
        first = Path(p.args[0])
        other = next(e for e in copies if e != first)
        unused = other.with_name('workspaces.json')
        require(first.with_name('workspaces.json').is_file() and not unused.exists(),
                'Only the winning copy may initialize a workspace')
        close(p)
        print('PASS four concurrent launches, two folders, one window and one profile', flush=True)

        configure(first, False)
        p = spawn(first, '--tray')
        app = psutil.Process(p.pid)
        h = wait_for(app, lambda: windows(processes), 'hidden window')[0][0]
        require(not gui.IsWindowVisible(h), 'Tray launch became visible')

        def duplicate(exe, *args):
            require(p.poll() is None and windows(processes) == [(h, p.pid)], 'Lost owner')
            require(spawn(exe, *args).wait(8) == 0, 'Second copy did not exit cleanly')
            wait_for(app, lambda: main_window(app) == h, 'restore original window')
            require(windows(processes) == [(h, p.pid)], 'Owner changed on duplicate')

        duplicate(other)
        require(not unused.exists(), 'Second folder was initialized on restore')
        duplicate(other, '--start')
        time.sleep(.6)
        require(not unused.exists() and not app.children() and not list(WORK.rglob('*.started')),
                'Foreign --start created a profile or ran the original manual task')
        configure(other, True)
        original = unused.read_bytes()
        duplicate(other)
        time.sleep(.6)
        require(unused.read_bytes() == original and not list(WORK.rglob('*.started')),
                'The non-owner profile was changed or auto-started')
        print('PASS tray restore, foreign --start ignored, no foreign auto-start', flush=True)

        duplicate(first, '--start')
        wait_for(app, lambda: list(first.parent.glob('probe-*.started')), 'local --start')
        duplicate(first)
        time.sleep(.4)
        require(len(list(WORK.rglob('*.started'))) == 1, 'Worker started twice')
        close(p)

        p = spawn(other)
        app = psutil.Process(p.pid)
        wait_for(app, lambda: main_window(app), 'new owner')
        wait_for(app, lambda: list(other.parent.glob('probe-*.started')), 'new owner auto-start')
        close(p)
        print('PASS local explicit start, duplicate suppression, next owner after exit', flush=True)
    finally:
        for p in processes:
            if p.poll() is None:
                p.terminate()
                p.wait(6)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
