"""python -B tests/native_options.py path/to/NewCmd.exe

Exercise legacy option removal, the task editor and an occupied loopback port.
Only the private copy and its generated slot0.py task receive commands.
"""
import ctypes as C
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui

from native_layout import TASK, Window, setup
from native_perf import (ALL_START, ALL_STOP, LOG_IDS, WM_CLOSE, WM_COMMAND,
                         W, bind, log_text, owns, require, send, visible, wait_for)

get_item = bind('GetDlgItem', W.HWND, W.HWND, C.c_int)
TASK_TYPES = ('Python 脚本', '程序 .exe', '批处理 .bat/.cmd')
SCRIPT, PROGRAM, BATCH = range(len(TASK_TYPES))


def check_task_types(app, dialog):
    combo = gui.GetDlgItem(dialog, 113)
    require(send(app, combo, wc.CB_GETCOUNT) == len(TASK_TYPES), 'Expected three launch types')
    for index, expected in enumerate(TASK_TYPES):
        size = send(app, combo, wc.CB_GETLBTEXTLEN, index)
        require(0 < size < 256, f'Invalid launch type length at {index}')
        label = C.create_unicode_buffer(size + 1)
        send(app, combo, wc.CB_GETLBTEXT, index, C.addressof(label))
        require(label.value == expected, f'Launch type {index}: {label.value!r} != {expected!r}')


class Editor:
    def __init__(self, win):
        self.app = win.app
        self.profile = win.profile

        def find():
            dialogs = []

            def collect(hwnd, _):
                if owns(self.app, hwnd) and visible(hwnd) and gui.GetClassName(hwnd) == '#32770':
                    dialogs.append(hwnd)
                return True

            gui.EnumWindows(collect, None)
            return dialogs[0] if len(dialogs) == 1 else None

        win.command(LOG_IDS[0] + 6)
        self.dialog = wait_for(self.app, find, 'isolated task editor')
        check_task_types(self.app, self.dialog)
        for key, count in ((108, 3), (121, 2)):
            require(self.msg(key, wc.CB_GETCOUNT) == count, 'Missing option list')
        require(not get_item(self.dialog, 122), 'Removed module list still present')

    def msg(self, key, code, wp=0, lp=0):
        return send(self.app, gui.GetDlgItem(self.dialog, key), code, wp, lp)

    def select(self, key, value):
        self.msg(key, wc.CB_SETCURSEL, value)
        send(self.app, self.dialog, WM_COMMAND, key | (wc.CBN_SELCHANGE << 16),
             gui.GetDlgItem(self.dialog, key))

    def put(self, key, value):
        require(gui.IsWindowEnabled(gui.GetDlgItem(self.dialog, key)), f'Disabled field {key}')
        text = C.create_unicode_buffer(value)
        self.msg(key, wc.WM_SETTEXT, 0, C.addressof(text))

    def read(self, key):
        return log_text(self.app, gui.GetDlgItem(self.dialog, key))

    def verify_script(self, port):
        require(self.msg(113, wc.CB_GETCURSEL) == SCRIPT, 'Expected Python script')
        require(self.msg(108, wc.CB_GETCURSEL) == 2, 'User-site choice lost')
        require(self.msg(121, wc.CB_GETCURSEL) == 1, 'Environment priority lost')
        require(self.read(123) == str(port), 'Port setting lost')
        require(self.msg(124, wc.BM_GETCHECK) == 1, 'External worker check lost')

    def save(self, **expected):
        send(self.app, self.dialog, WM_COMMAND, 1, gui.GetDlgItem(self.dialog, 1))
        wait_for(self.app, lambda: not gui.IsWindow(self.dialog), 'editor closed')

        def saved():
            try:
                cfg = json.loads(self.profile.read_text(encoding='utf-8'))
            except PermissionError:
                return False
            task = cfg['tabs'][0]['panes'][0]
            require('compat' not in task, 'Saved deprecated compatibility flag')
            require('module' not in task, 'Unexpected module field on a non-module target')
            return ('priority_modules' not in task
                    and all(task.get(k) == v for k, v in expected.items()))

        wait_for(self.app, saved, 'new pane settings persisted')


def configure(win, port):
    form = Editor(win)
    require(form.msg(121, wc.CB_GETCURSEL) == 0, 'Legacy list changed Python default')
    form.select(108, 2)
    form.select(121, 1)
    form.put(123, str(port))
    form.msg(124, wc.BM_SETCHECK, 1)
    form.verify_script(port)
    target = win.panes[0]['script']
    for mode in (PROGRAM, BATCH):
        form.select(113, mode)
        require(form.msg(113, wc.CB_GETCURSEL) == mode, 'Wrong external task type')
        form.msg(124, wc.BM_SETCHECK, 0)
        form.select(113, SCRIPT)
        form.verify_script(port)
        require(form.read(103) == target and form.read(105) == sys.executable,
                'Script or interpreter changed while switching types')
    form.save(script=target, python=sys.executable, user_site='disable', prefer_env=True,
              check_external=True, check_ports=[port])
    print('PASS three launch types, Python preferences and guards preserved', flush=True)


def check_guard(win, port):
    form = Editor(win)
    form.verify_script(port)
    form.select(108, 1)
    form.msg(124, wc.BM_SETCHECK, 0)
    form.save(user_site='enable', prefer_env=True,
              check_external=False, check_ports=[port])

    path = Path(win.panes[0]['script'])
    require(path.parent == win.exe.parent and path.read_text(encoding='utf-8') == TASK,
            'Unexpected test script')
    form = Editor(win)
    require(form.msg(121, wc.CB_GETCURSEL) == 1, 'Environment priority not restored')
    require(form.msg(113, wc.CB_GETCURSEL) == SCRIPT, 'Script selection not restored')
    form.put(103, str(path))
    form.put(104, str(path.parent))
    form.select(108, 0)
    form.select(121, 0)
    form.save(script=str(path), cwd=str(path.parent), python=sys.executable,
              user_site='inherit', prefer_env=False,
              check_external=False, check_ports=[port])

    # Saving changes on a stopped pane rebuilds its log control.
    def output_text():
        controls = win.controls(1)
        return log_text(win.app, controls[0]) if controls else ''

    def refused():
        output = output_text()
        return str(port) in output and '端口' in output and '占用' in output

    win.command(ALL_START)
    wait_for(win.app, refused, 'configured TCP port collision reported')
    require(not win.app.children() and not list(path.parent.glob('*.started')),
            'Task ran despite port conflict')
    print('PASS reopened options, environment priority and independent port guard', flush=True)

    # The listener stays open throughout. Only the explicit pane rule changes.
    form = Editor(win)
    form.put(123, '')
    form.save(user_site='inherit', prefer_env=False,
              check_external=False, check_ports=[])
    win.command(ALL_START)
    wait_for(win.app, lambda: len(win.app.children()) == 1, 'one private worker')
    worker = win.app.children()[0]
    marker = path.parent / f'slot0-{worker.pid}.started'
    wait_for(win.app, lambda: marker.exists() and
             f'READY slot0 {worker.pid}' in output_text(), 'unblocked test task')
    win.command(ALL_STOP)
    wait_for(win.app, lambda: not worker.is_running() and not win.app.children(),
             'test worker stopped')
    time.sleep(.35)
    print('PASS cleared options allow startup while test port remains occupied', flush=True)


def run(binary):
    exe, profile, panes = setup(binary)
    cfg = json.loads(profile.read_text(encoding='utf-8'))
    cfg['tabs'][0]['layout'] = 1
    cfg['tabs'][0]['panes'][0]['priority_modules'] = ['retired_demo']
    profile.write_text(json.dumps(cfg), encoding='utf-8')
    with socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen()
        port = listener.getsockname()[1]
        for reopen in (False, True):
            proc = subprocess.Popen([str(exe)], cwd=exe.parent,
                                    env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                                    creationflags=subprocess.CREATE_NO_WINDOW)
            try:
                win = Window(psutil.Process(proc.pid), exe, profile, panes)
                wait_for(win.app, lambda: win.controls(1), 'single private pane')
                if reopen:
                    check_guard(win, port)
                else:
                    configure(win, port)
                send(win.app, win.main, WM_CLOSE)
                require(proc.wait(timeout=6) == 0, 'Clean private shutdown')
            finally:
                if proc.poll() is None:
                    proc.terminate()
                    proc.wait(timeout=6)


if __name__ == '__main__':
    run(sys.argv[1])
