"""python -B tests/native_monitor_ui.py path/to/NewCmd.exe

Exercise native monitoring controls on a portable disposable profile. No global
input, task launch, clock change or attempt to use an existing instance.
"""
import ctypes as C
import json
import os
from pathlib import Path
import subprocess
import sys

import psutil
import win32con as wc
import win32gui as gui

from native_layout import setup
from native_perf import log_text, require, send, visible, wait_for
from native_schedule import UI, free_namespace


MONITOR, MODE, TARGET, INTERVAL, TIMEOUT, PICK = range(151, 157)
MAIN, TREE, EXE, TCP, HTTP = range(5)
NAMES = ('main', 'tree', 'exe', 'tcp', 'http')
ADDRESS = 'localhost:18123'
URL = 'https://127.0.0.1:18123/health'


class MonitorUI(UI):
    def monitor(self, editor, mode):
        self.post(editor, MONITOR)
        form = self.window('#32770', editor)
        require(send(self.app, self.item(form, MODE), wc.CB_GETCOUNT) == len(NAMES),
                'Expected five monitor modes')
        self.check(form, mode)
        return form

    def check(self, form, mode):
        require(send(self.app, self.item(form, MODE), wc.CB_GETCURSEL) == mode,
                f'Expected monitor mode {mode}')
        for key, expected in [(TARGET, mode >= EXE), (PICK, mode == EXE),
                              (INTERVAL, mode >= TCP), (TIMEOUT, mode >= EXE)]:
            require(bool(gui.IsWindowEnabled(self.item(form, key))) == expected,
                    f'Wrong enabled state for {key} in {NAMES[mode]}')

    def choose(self, form, mode, key=MODE):
        combo = self.item(form, key)
        send(self.app, combo, wc.CB_SETCURSEL, mode)
        send(self.app, form, wc.WM_COMMAND, key | (wc.CBN_SELCHANGE << 16), combo)
        if key == MODE:
            self.check(form, mode)

    def put(self, form, key, value):
        control = self.item(form, key)
        require(gui.IsWindowEnabled(control), f'Disabled control {key}')
        text = C.create_unicode_buffer(value)
        send(self.app, control, wc.WM_SETTEXT, 0, C.addressof(text))

    def read(self, form, key):
        return log_text(self.app, self.item(form, key))

    def row(self, form, keys):
        x, _ = gui.ClientToScreen(form, (0, 0))
        limit = x + gui.GetClientRect(form)[2]
        last = x
        for key in keys:
            ctrl = self.item(form, key)
            left, top, right, bottom = gui.GetWindowRect(ctrl)
            require(visible(ctrl) and last <= left < right <= limit and top < bottom,
                    f'Overlapping or missing field {key}')
            last = right


def exercise(ui, profile):
    def saved(mode, target='', interval=5, timeout=60):
        def matches():
            try:
                pane = json.loads(profile.read_text(encoding='utf-8'))['tabs'][0]['panes'][0]
            except PermissionError:
                return False
            return (pane.get('monitor_mode', 'main') == NAMES[mode]
                    and pane.get('monitor_target', '') == target
                    and pane.get('monitor_interval_secs', 5) == interval
                    and pane.get('monitor_timeout_secs', 60) == timeout
                    and pane.get('start_delay_secs') == 7 and not pane.get('auto_start'))
        wait_for(ui.app, matches, 'saved ' + NAMES[mode])

    before = profile.read_bytes()
    editor = ui.editor()
    for kind in (1, 2, 0):  # EXE, batch, then Python
        ui.choose(editor, kind, 113)
        ui.row(editor, (123, 124, MONITOR))
        form = ui.monitor(editor, MAIN)
        ui.row(form, (TARGET, PICK))
        ui.row(form, (INTERVAL, TIMEOUT))
        ui.choose(form, TREE)
        ui.close(form, ok=False)
    form = ui.monitor(editor, MAIN)
    ui.choose(form, TREE)
    ui.close(form)
    ui.close(editor, ok=False)
    require(profile.read_bytes() == before, 'Cancelled draft reached disk')

    editor = ui.editor()
    conditions = ui.conditions(editor)
    ui.put(conditions, 128, '7')
    ui.close(conditions)
    form = ui.monitor(editor, MAIN)
    ui.choose(form, EXE)
    ui.put(form, TARGET, '*.exe')
    ui.reject(form, ('监控', 'EXE'))
    ui.put(form, TARGET, 'worker.exe')
    ui.choose(form, TCP)
    require(not ui.read(form, TARGET), 'Stale EXE target in TCP mode')
    ui.put(form, TARGET, '127.0.0.1:0')
    ui.reject(form, ('TCP', '端口'))
    ui.put(form, TARGET, ADDRESS)
    ui.put(form, INTERVAL, '3601')
    ui.reject(form, ('间隔', '3600'))
    ui.put(form, INTERVAL, '11')
    ui.put(form, TIMEOUT, '0')
    ui.reject(form, ('超时', '86400'))
    ui.put(form, TIMEOUT, '42')
    ui.choose(form, HTTP)
    ui.put(form, TARGET, 'file:///invalid')
    ui.reject(form, ('HTTP', '地址'))
    ui.put(form, TARGET, URL)
    for mode, value in [(EXE, 'worker.exe'), (TCP, ADDRESS), (HTTP, URL)]:
        ui.choose(form, mode)
        require(ui.read(form, TARGET) == value, f'Lost target draft for {mode}')
    ui.close(form)
    conditions = ui.conditions(editor)
    require(ui.read(conditions, 128) == '7', 'Monitor overwrote startup settings')
    ui.close(conditions)
    form = ui.monitor(editor, HTTP)
    ui.choose(form, MAIN)
    ui.close(form, ok=False)
    ui.close(editor)
    saved(HTTP, URL, 11, 42)

    previous, last_target = HTTP, URL
    path = str(profile.parent / '测试 worker.exe')
    for mode, target, interval, timeout in [
        (TCP, ADDRESS, 11, 42), (EXE, 'worker.exe', 5, 42),
        (EXE, path, 5, 42), (TREE, '', 5, 60), (MAIN, '', 5, 60),
    ]:
        editor = ui.editor()
        form = ui.monitor(editor, previous)
        require(ui.read(form, TARGET) == last_target, 'Saved target missing on reopen')
        ui.choose(form, mode)
        if target:
            ui.put(form, TARGET, f'"{path}"' if target == path else target)
        ui.close(form)
        ui.close(editor)
        saved(mode, target, interval, timeout)
        previous, last_target = mode, target
    require(not ui.app.children(recursive=True), 'Configuration started a task')
    print('PASS all task types, monitoring modes, validation, cancel, drafts and save', flush=True)


def run(binary):
    exe, profile, _ = setup(binary)
    cls = free_namespace(exe)
    proc = subprocess.Popen([str(exe)], cwd=exe.parent,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        ui = MonitorUI(app, cls)
        require(Path(app.exe()) == exe and Path(app.cwd()) == exe.parent and
                Path(app.environ()['LOCALAPPDATA']) == exe.parent, 'Wrong test environment')
        exercise(ui, profile)
        send(app, ui.main, wc.WM_CLOSE)
        require(proc.wait(8) == 0, 'Unclean exit')
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(6)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
