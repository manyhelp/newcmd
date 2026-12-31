"""Run with python -B -s tests/native_layout.py path/to/NewCmd.exe.

Exercise the native tab dialogs, layout commands and workers in a private profile.
Only send messages to windows of the exact test instance. No global input.
"""
import ctypes as C
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui

from native_perf import (ALL_START, ALL_STOP, ENUM, LOG_IDS, WM_CLOSE, WM_COMMAND,
                         WORK, ctrl_id, enum_children, log_text, main_window, owns,
                         require, send, visible, wait_for)


LAYOUT = {1: 1010, 2: 1011, 3: 1005, 4: 1006}
TASK = """import os, time
from pathlib import Path
key = Path(__file__).stem
assert Path.cwd() == Path(__file__).parent
Path(f'{key}-{os.getpid()}.started').touch()
print('READY', key, os.getpid(), flush=True)
time.sleep(120)
"""


def setup(binary):
    folder = WORK / ('native-layout-' + str(time.time_ns()))
    folder.mkdir()
    exe = folder / 'layout-test.exe'
    shutil.copyfile(binary, exe)
    profile = exe.parent / 'workspaces.json'
    panes = []
    for i in range(4):
        key = f'slot{i}'
        script = folder / (key + '.py')
        script.write_text(TASK, encoding='utf-8')
        panes.append(dict(id=key, name=f'任务 {i + 1}', script=str(script),
                          cwd=str(folder), python=sys.executable, args=[],
                          conda=False, user_site='inherit',
                          prefer_env=False, check_external=False, check_ports=[]))
    tab = dict(id='jobs', name='布局验证', layout=4, panes=panes)
    profile.write_text(json.dumps(dict(active='jobs', font_size=14, tabs=[tab])),
                       encoding='utf-8')
    return exe, profile, panes


def geometry(window, controls):
    """Compare actual on-screen Rich Edit bounds with the main client rectangle."""
    boxes = [gui.GetWindowRect(w) for w in controls]
    _, _, width, height = gui.GetClientRect(window)
    x, y = gui.ClientToScreen(window, (0, 0))
    count = len(boxes)
    for i, (left, top, right, bottom) in enumerate(boxes):
        is_right = i % 2 == 1 or (count == 3 and i == 2)
        is_bottom = i >= 2
        full_height = count < 3 or (count == 3 and i == 0)
        # Account for borders, a taller header at small widths, the tab bar
        # and input lines. The tests do not require a fixed DPI or screen size.
        expected_left = 0.5 if is_right else 0
        expected_right = 1 if is_right or count == 1 else 0.5
        require(abs((left - x) / width - expected_left) < .06 and
                abs((right - x) / width - expected_right) < .06,
                f'Incorrect columns in layout {count}: {boxes}')
        expected_top = .5 if is_bottom else 0
        expected_bottom = 1 if full_height or is_bottom else .5
        require(0 <= (top - y) / height - expected_top < .26 and
                abs((bottom - y) / height - expected_bottom) < .15 and
                left < right and top < bottom, f'Incorrect rows in layout {count}: {boxes}')
        for l, t, r, b in boxes[:i]:
            require(left >= r or top >= b or right <= l or bottom <= t,
                    f'Overlapping controls in layout {count}: {boxes}')


class Window:
    def __init__(self, app, exe, profile, panes):
        self.app, self.exe, self.profile, self.panes = app, exe, profile, panes
        self.main = wait_for(app, lambda: main_window(app), 'private test window')
        require(Path(app.exe()) == exe and Path(app.cwd()) == exe.parent and
                Path(app.environ()['LOCALAPPDATA']) == exe.parent, 'Wrong test environment')

    def command(self, cmd):
        send(self.app, self.main, WM_COMMAND, cmd)

    def saved(self, active, count):
        try:
            cfg = json.loads(self.profile.read_text(encoding='utf-8'))
        except PermissionError:
            return False
        if len(cfg['tabs']) <= active or cfg['active'] != cfg['tabs'][active]['id']:
            return False
        if cfg['tabs'][active]['layout'] != count:
            return False
        jobs = cfg['tabs'][0]
        require(jobs['id'] == 'jobs' and len(jobs['panes']) == 4, 'Missing task slots')
        for original, current in zip(self.panes, jobs['panes']):
            require(all(current.get(k) == v for k, v in original.items()),
                    f'Lost configuration for {original["id"]}')
        return cfg

    def tab_dialog(self, tab_index, count, previous=None):
        def find():
            found = []

            def collect(hwnd, _):
                if owns(self.app, hwnd) and visible(hwnd) and gui.GetClassName(hwnd) == '#32770':
                    found.append(hwnd)
                return True

            gui.EnumWindows(collect, None)
            return found[0] if len(found) == 1 else None

        self.command(1000 if previous is None else 1001)
        dialog = wait_for(self.app, find, 'tab dialog')
        combo = gui.GetDlgItem(dialog, 102)
        require(send(self.app, combo, wc.CB_GETCOUNT) == 4, 'Expected four layout options')
        if previous is not None:
            require(send(self.app, combo, wc.CB_GETCURSEL) == previous - 1,
                    'Edit dialog did not reflect current layout')
        title = f'新建 {count} 屏' if previous is None else f'编辑 {count} 屏'
        text = C.create_unicode_buffer(title)
        send(self.app, gui.GetDlgItem(dialog, 101), wc.WM_SETTEXT, 0, C.addressof(text))
        send(self.app, combo, wc.CB_SETCURSEL, count - 1)
        send(self.app, dialog, WM_COMMAND, 102 | (wc.CBN_SELCHANGE << 16), combo)
        send(self.app, dialog, WM_COMMAND, 1, gui.GetDlgItem(dialog, 1))
        wait_for(self.app, lambda: not gui.IsWindow(dialog), 'tab dialog closed')
        cfg = wait_for(self.app, lambda: self.saved(tab_index, count), 'saved tab and layout')
        require(cfg['tabs'][tab_index]['name'] == title, 'Tab name was not saved')

    def controls(self, count):
        found = {}

        @ENUM
        def collect(hwnd, _):
            if owns(self.app, hwnd) and visible(hwnd) and ctrl_id(hwnd) in LOG_IDS:
                found[ctrl_id(hwnd)] = hwnd
            return True

        enum_children(self.main, collect, 0)
        if set(found) == set(LOG_IDS[:count]):
            return [found[key] for key in LOG_IDS[:count]]
        return None

    def check(self, count):
        cfg = wait_for(self.app, lambda: self.saved(0, count), f'saved {count} panes')
        controls = wait_for(self.app, lambda: self.controls(count), f'{count} visible logs')
        send(self.app, self.main, 0)
        geometry(self.main, controls)
        return cfg, controls

    def run_jobs(self, count, auto=False):
        _, controls = self.check(count)
        for pane in self.panes:
            path = Path(pane['script'])
            require(path.parent == self.exe.parent and path.read_text(encoding='utf-8') == TASK,
                    'Unexpected test fixture')
        if not auto:
            require(not self.app.children(), 'Unexpected workers before start')
            self.command(ALL_START)
        wait_for(self.app, lambda: len(self.app.children()) == count, f'{count} child processes')
        children = self.app.children()
        expected = set()
        for pane, hwnd in zip(self.panes[:count], controls):
            key = pane['id']
            worker = next((p for p in children if pane['script'] in p.cmdline()), None)
            require(worker and Path(worker.exe()) == Path(sys.executable), 'Unexpected interpreter')
            expected.add(worker.pid)
            marker = self.exe.parent / f'{key}-{worker.pid}.started'
            wait_for(self.app, lambda: marker.is_file() and
                     f'READY {key} {worker.pid}' in log_text(self.app, hwnd), f'Output of {key}')
        require(len(expected) == count and {p.pid for p in self.app.children()} == expected,
                'Hidden or duplicate task started')
        self.command(ALL_STOP)
        wait_for(self.app, lambda: not self.app.children(recursive=True)
                 and all(not p.is_running() for p in children), 'isolated children stopped')
        time.sleep(.35)
        print('PASS', count, 'visible logs, geometry, tasks and cleanup', flush=True)


def run(exe, profile, panes, reopen):
    command = [str(exe)] + (['--start'] if reopen else [])
    proc = subprocess.Popen(command, cwd=exe.parent, creationflags=subprocess.CREATE_NO_WINDOW,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)))
    try:
        win = Window(psutil.Process(proc.pid), exe, profile, panes)
        if not reopen:
            win.check(4)
            for n in range(1, 5):
                win.tab_dialog(n, n)
                win.tab_dialog(n, n % 4 + 1, previous=n)
            win.command(1100)
            win.check(4)
            print('PASS create/edit four independent tab layouts', flush=True)
            for n, cmd in LAYOUT.items():
                win.command(cmd)
                win.run_jobs(n)
            win.tab_dialog(0, 2, previous=4)
            win.check(2)
        else:
            cfg, _ = win.check(2)
            require([t['layout'] for t in cfg['tabs']] == [2, 2, 3, 4, 1],
                    'Independent tab layouts were not restored')
            win.run_jobs(2, auto=True)
            win.command(LAYOUT[4])
            win.run_jobs(4)
            print('PASS reopen, --start and recover all four configured tasks', flush=True)
        send(win.app, win.main, WM_CLOSE)
        require(proc.wait(timeout=6) == 0, 'Clean test shutdown')
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)


if __name__ == '__main__':
    args = setup(sys.argv[1])
    run(*args, reopen=False)
    run(*args, reopen=True)
