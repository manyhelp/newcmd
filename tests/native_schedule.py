"""python -B tests/native_schedule.py path/to/NewCmd.exe

Run a disposable copy alone in its session namespace (Native or ScheduleQA).
One real local minute boundary, no clock changes, global input or real tasks.
Requires Windows, psutil and pywin32, as in native_layout.py.
"""
from collections import Counter
import ctypes as C
from datetime import datetime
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

from native_perf import (ENUM, LOG_IDS, W, WORK, bind, log_text, owns, require,
                         send, visible, wait_for)


CONDITIONS, CLEAR, MODE, AT, MONDAY = 126, 132, 133, 134, 135
OFF, DAILY, WEEKLY = range(3)
enum_thread = bind('EnumThreadWindows', W.BOOL, W.DWORD, ENUM, W.LPARAM)

TASK = """import os, time
from pathlib import Path
root = Path(__file__).parent
assert Path.cwd() == root
name = Path(__file__).stem
(root / f'{name}.{os.getpid()}.{time.time_ns()}.started').touch()
if name == "busy":
    deadline = time.monotonic() + 100
    while not (root / 'finish').exists() and time.monotonic() < deadline:
        time.sleep(.1)
"""


def free_namespace(exe):
    # A second instance would ask the existing one to restore its window.
    # Detect the namespace of the *copy*, and refuse a collision before Popen.
    data = exe.read_bytes()
    names = [s for s in ('NewCmd.Native', 'NewCmd.ScheduleQA')
             if all(any((s + suffix).encode(enc) in data for enc in ('ascii', 'utf-16-le'))
                    for suffix in ('.SingleInstance', '.v2'))]
    require(len(names) == 1, 'Unknown or ambiguous NewCmd instance namespace')
    name = names[0]
    kernel = C.WinDLL('kernel32', use_last_error=True)
    kernel.OpenMutexW.argtypes = [W.DWORD, W.BOOL, W.LPCWSTR]
    kernel.OpenMutexW.restype = W.HANDLE
    lock = kernel.OpenMutexW(wc.SYNCHRONIZE, False, rf'Local\{name}.SingleInstance')
    if lock:
        kernel.CloseHandle(W.HANDLE(lock))
        raise RuntimeError(f'{name} is already running')
    require(C.get_last_error() == 2, 'Unable to check session mutex')
    cls = name + '.v2'
    require(not gui.FindWindow(cls, None), f'{cls} is already open (possibly in the tray)')
    return cls


class UI:
    def __init__(self, app, cls):
        self.app = app
        self.main = self.window(cls)

    def window(self, cls, owner=None):
        def find():
            found = []

            @ENUM
            def collect(hwnd, _):
                if owns(self.app, hwnd) and gui.GetClassName(hwnd) == cls:
                    if owner is None or (visible(hwnd) and gui.GetWindow(hwnd, wc.GW_OWNER) == owner):
                        found.append(hwnd)
                return True

            for thread in self.app.threads():
                enum_thread(thread.id, collect, 0)
            return found[0] if len(found) == 1 else None

        return wait_for(self.app, find, f'test window {cls} owned by {owner}')

    def item(self, form, key):
        require(self.app.is_running() and owns(self.app, form), 'Lost private dialog')
        handle = gui.GetDlgItem(form, key)
        require(owns(self.app, handle), f'Unexpected control {key}')
        return handle

    def post(self, form, key):
        control = self.item(form, key)
        gui.PostMessage(form, wc.WM_COMMAND, key, control)

    def editor(self):
        send(self.app, self.main, wc.WM_COMMAND, LOG_IDS[0] + 6)
        return self.window('#32770', self.main)

    def conditions(self, editor):
        self.post(editor, CONDITIONS)
        return self.window('#32770', editor)

    def close(self, form, ok=True):
        self.post(form, wc.IDOK if ok else wc.IDCANCEL)
        wait_for(self.app, lambda: not gui.IsWindow(form), 'dismiss private dialog')

    def reject(self, form, words):
        self.post(form, wc.IDOK)
        warning = self.window('#32770', form)
        messages = []

        def collect(hwnd, _):
            if (owns(self.app, hwnd) and gui.GetClassName(hwnd).lower() == 'static'
                    and gui.GetWindowLong(hwnd, wc.GWL_STYLE) & wc.SS_TYPEMASK != wc.SS_ICON):
                messages.append(log_text(self.app, hwnd))
            return True

        gui.EnumChildWindows(warning, collect, None)
        require(any(word in text for text in messages for word in words),
                f'Unexpected warning: {messages}')
        send(self.app, warning, wc.WM_CLOSE)
        wait_for(self.app, lambda: not gui.IsWindow(warning), 'dismiss error')
        require(owns(self.app, form) and visible(form), 'Invalid schedule accepted')

    def select(self, form, mode):
        combo = self.item(form, MODE)
        send(self.app, combo, wc.CB_SETCURSEL, mode)
        send(self.app, form, wc.WM_COMMAND, MODE | (wc.CBN_SELCHANGE << 16), combo)
        self.check_mode(form, mode)

    def check_mode(self, form, mode):
        require(send(self.app, self.item(form, MODE), wc.CB_GETCURSEL) == mode,
                f'Expected schedule mode {mode}')
        for key in range(AT, MONDAY + 7):
            enabled = mode != OFF if key == AT else mode == WEEKLY
            require(bool(gui.IsWindowEnabled(self.item(form, key))) == enabled,
                    f'Wrong enabled state for field {key} in mode {mode}')


def edit(ui, profile):
    app = ui.app
    at = time.strftime('%H:%M', time.localtime(time.time() + 7200))
    days = [1, 3, 7]
    weekly = dict(time=at, weekdays=days)

    def saved(expected):
        def matches():
            try:
                pane = json.loads(profile.read_text(encoding='utf-8'))['tabs'][0]['panes'][0]
            except PermissionError:
                return False
            return pane.get('schedule') == expected and not pane.get('auto_start')
        wait_for(app, matches, f'saved schedule {expected}')

    def put(value):
        buf = C.create_unicode_buffer(value)
        send(app, ui.item(form, AT), wc.WM_SETTEXT, 0, C.addressof(buf))

    def check_weekly():
        ui.check_mode(form, WEEKLY)
        require(log_text(app, ui.item(form, AT)) == at, 'Weekly time lost')
        selected = [i + 1 for i in range(7)
                    if send(app, ui.item(form, MONDAY + i), wc.BM_GETCHECK)]
        require(selected == days, f'Wrong weekday mapping: {selected}')

    editor = ui.editor()
    form = ui.conditions(editor)
    ui.check_mode(form, OFF)
    ui.select(form, DAILY)
    put('24:60')
    ui.reject(form, ('HH:MM', '时间', '时刻'))
    put(at)
    ui.select(form, WEEKLY)
    for i in range(7):
        send(app, ui.item(form, MONDAY + i), wc.BM_SETCHECK, 0)
    ui.reject(form, ('至少选择', '至少选', '星期'))
    for day in days:
        send(app, ui.item(form, MONDAY + day - 1), wc.BM_CLICK)
    check_weekly()
    ui.close(form)
    form = ui.conditions(editor)
    check_weekly()
    send(app, ui.item(form, CLEAR), wc.BM_CLICK)
    ui.check_mode(form, OFF)
    ui.close(form, ok=False)
    ui.close(editor)
    saved(weekly)

    editor = ui.editor()
    form = ui.conditions(editor)
    check_weekly()
    ui.select(form, DAILY)
    ui.close(form)
    ui.close(editor, ok=False)
    saved(weekly)
    editor = ui.editor()
    form = ui.conditions(editor)
    check_weekly()
    ui.select(form, DAILY)
    ui.close(form)
    ui.close(editor)
    saved(dict(time=at, weekdays=[]))
    editor = ui.editor()
    form = ui.conditions(editor)
    ui.check_mode(form, DAILY)
    send(app, ui.item(form, CLEAR), wc.BM_CLICK)
    ui.check_mode(form, OFF)
    ui.close(form)
    ui.close(editor)
    saved(None)
    require(not app.children() and not list(WORK.glob('*.started')), 'Edit started a task')
    print('PASS validation, weekdays, nested/outer cancel, reopen, daily, clear', flush=True)


def check_tray(ui, due):
    app = ui.app

    def markers():
        require(owns(app, ui.main) and not visible(ui.main), 'Tray window restored')
        return [p.name.split('.') for p in WORK.glob('*.started')]

    first = wait_for(app, markers, 'automatic busy worker')
    require(len(first) == 1 and first[0][0] == 'busy' and time.time() < due,
            f'Unexpected startup or missed test boundary: {first}')
    busy = next(p for p in app.children() if p.pid == int(first[0][1]))
    print('Waiting for local', datetime.fromtimestamp(due), 'busy PID', busy.pid, flush=True)
    wait_for(app, lambda: {'weekly', 'daily'} <= {m[0] for m in markers()},
             'weekly and daily launches in tray', timeout=due - time.time() + 15)
    require(busy.is_running(), 'Running task was replaced')
    (WORK / 'finish').touch()
    wait_for(app, lambda: not app.children() and not busy.is_running(), 'all tasks exited')
    # Re-evaluate the same minute after exiting. Notify only this test HWND,
    # without changing the clock or broadcasting anything to the desktop.
    for _ in range(2):
        send(app, ui.main, wc.WM_TIMECHANGE)
    time.sleep(4)
    rows = markers()
    require(Counter(m[0] for m in rows) == Counter(['busy', 'weekly', 'daily']),
            f'Duplicate, hidden, manual, or wrong weekday launch: {rows}')
    for name, pid, stamp, _ in rows:
        if name != 'busy':
            earliest = due + (2 if name == 'weekly' else 0)
            require(earliest <= int(stamp) / 1e9 < due + 60, f'Bad launch time: {rows}')
    require(not app.children(), 'Unexpected live test workers')
    print('PASS tray, cross-tab, delay, weekday, manual, layout, busy, once per minute',
          rows, flush=True)


def run(binary):
    exe = WORK / 'schedule-test.exe'
    shutil.copyfile(binary, exe)
    profile = WORK / 'workspaces.json'

    def pane(name, **options):
        script = WORK / (name + '.py')
        script.write_text(TASK, encoding='utf-8')
        return dict(id=name, name=name, python=sys.executable, script=str(script),
                    cwd=str(WORK), **options)

    def launch(tabs, due=None):
        profile.write_text(json.dumps(dict(active='jobs', font_size=14, tabs=tabs)), encoding='utf-8')
        cls = free_namespace(exe)
        args = [str(exe)] + (['--tray'] if due else [])
        proc = subprocess.Popen(args, cwd=WORK, creationflags=subprocess.CREATE_NO_WINDOW,
                                env=dict(os.environ, LOCALAPPDATA=str(WORK)))
        try:
            app = psutil.Process(proc.pid)
            ui = UI(app, cls)
            require(Path(app.exe()) == exe and Path(app.cwd()) == WORK and
                    Path(app.environ()['LOCALAPPDATA']) == WORK, 'Wrong test environment')
            if due:
                check_tray(ui, due)
            else:
                edit(ui, profile)
            send(app, ui.main, wc.WM_CLOSE)
            require(proc.wait(8) == 0, 'Unclean exit')
        finally:
            if proc.poll() is None:
                (WORK / 'finish').touch()
                proc.terminate()
                proc.wait(6)

    jobs = dict(id='jobs', name='定时测试', layout=4,
                panes=[pane(key) for key in ('weekly', 'excluded', 'manual', 'busy')])
    launch([jobs])
    # Allow startup time even when the editor finishes just before xx:xx:00.
    due = (int(time.time()) + 8) // 60 * 60 + 60
    local = datetime.fromtimestamp(due)
    at = local.strftime('%H:%M')
    day = local.isoweekday()
    daily = dict(time=at, weekdays=[])
    weekly, excluded, _, busy = jobs['panes']
    weekly.update(schedule=dict(time=at, weekdays=[day]), start_delay_secs=2, depends_on='busy')
    excluded.update(schedule=dict(time=at, weekdays=[day % 7 + 1]))
    busy.update(schedule=daily, auto_start=True)
    other = dict(id='other', name='后台标签', layout=1,
                 panes=[pane('daily', schedule=daily), pane('hidden', schedule=daily),
                        dict(id='blank1'), dict(id='blank2')])
    launch([jobs, other], due)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
