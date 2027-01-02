"""Run python -B tests/native_drag.py path/to/NewCmd.exe with NewCmd closed.

Only the disposable test window receives mouse messages. Never move the
desktop pointer or send global input. The sole worker is native_layout.TASK.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui

from native_layout import TASK, Window, setup
from native_perf import (ALL_START, ALL_STOP, CLASS_NAME, WM_CLOSE, get_dpi,
                         log_text, owns, require, send, set_pos, wait_for)


def exercise(exe, profile, panes, reopened):
    # FindWindow includes hidden tray windows. Do this before each launch.
    require(not gui.FindWindow(CLASS_NAME, None), 'NewCmd already open. Skipping drag test.')
    proc = subprocess.Popen([str(exe)], cwd=exe.parent,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        win = Window(app, exe, profile, panes)
        h = win.main
        require(owns(app, h) and get_dpi(h) == 96, 'This check requires 100% scaling')
        left, top, right, bottom = gui.GetWindowRect(h)
        set_pos(h, None, 0, 0, right - left + 1250 - gui.GetClientRect(h)[2],
                bottom - top, 0x16)
        wait_for(app, lambda: gui.GetClientRect(h)[2] == 1250, 'window resize')
        require(not app.children(), 'Unexpected auto-start')

        def saved(order, active='b'):
            def read():
                try:
                    doc = json.loads(profile.read_text(encoding='utf-8'))
                except PermissionError:
                    return None
                ids = [tab['id'] for tab in doc['tabs']]
                return doc if ids == list(order) and doc['active'] == active else None
            doc = wait_for(app, read, 'saved order ' + order + ' with active ' + active, 5)
            gui.UpdateWindow(h)
            return doc

        def mouse(msg, x, y=22):
            send(app, h, msg, 0 if msg == wc.WM_LBUTTONUP else 1, y << 16 | x)

        def click(slot):
            x = 6 + slot * 144 + 60
            mouse(wc.WM_LBUTTONDOWN, x)
            mouse(wc.WM_LBUTTONUP, x)

        def drag(src, dst, after, cancel=False):
            # A three-tab strip at this width uses a 144 DIP pitch.
            origin, target = 6 + src * 144 + 60, 6 + dst * 144 + (110 if after else 30)
            original = profile.read_bytes()
            mouse(wc.WM_LBUTTONDOWN, origin)
            mouse(wc.WM_MOUSEMOVE, (origin + target) // 2)
            mouse(wc.WM_MOUSEMOVE, target)
            gui.UpdateWindow(h)
            require(profile.read_bytes() == original, 'Drag wrote configuration before release')
            if cancel:
                mouse(wc.WM_MOUSEMOVE, target, 100)
            mouse(wc.WM_LBUTTONUP, target, 100 if cancel else 22)
            if cancel:
                time.sleep(.22)
                require(profile.read_bytes() == original, 'Outside release changed configuration')

        initial = 'cba' if reopened else 'abc'
        saved(initial)
        logs = wait_for(app, lambda: win.controls(1), 'selected single-pane tab B')
        if reopened:
            click(0)
            saved('cba', 'c')
            click(2)
            saved('cba', 'a')
            click(1)
            saved('cba', 'b')
            print('PASS restart restores order, selection and actual click targets', flush=True)
        else:
            click(0)
            saved('abc', 'a')
            click(1)
            before = saved('abc')
            logs = wait_for(app, lambda: win.controls(1), 'return to tab B')
            script = Path(panes[0]['script'])
            require(script.parent == exe.parent and script.read_text(encoding='utf-8') == TASK,
                    'Unexpected fixture')
            win.command(ALL_START)
            wait_for(app, lambda: len(app.children()) == 1, 'test worker')
            child = app.children()[0]
            require(str(script) in child.cmdline(), 'Wrong worker')
            marker = f'READY {script.stem} {child.pid}'
            wait_for(app, lambda: marker in log_text(app, logs[0]), 'worker output')

            drag(0, 2, True, cancel=True)
            saved('abc')
            drag(0, 2, True)
            saved('bca')
            drag(0, 2, True)
            saved('cab')
            drag(2, 1, False)
            after = saved('cba')
            require(after == dict(before, tabs=before['tabs'][::-1]),
                    'Reorder changed IDs, tasks, dependencies or settings')
            require(app.children() == [child] and child.is_running(), 'Worker changed during drag')
            logs = wait_for(app, lambda: win.controls(1), 'selected tab after reordering')
            require(marker in log_text(app, logs[0]), 'Lost worker output during reorder')
            win.command(ALL_STOP)
            wait_for(app, lambda: not app.children(recursive=True) and not child.is_running(),
                     'test worker exit')
            time.sleep(.35)
            print('PASS cancel, save on release, active/inactive drag, unchanged worker', flush=True)
        send(app, h, WM_CLOSE)
        require(proc.wait(timeout=6) == 0, 'Test did not exit cleanly')
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)


def check_scroll(binary):
    # At 880 DIPs the strip shows seven 77-DIP tabs. Holding the pointer
    # near its edge must reveal more tabs without committing an edit.
    require(not gui.FindWindow(CLASS_NAME, None), 'NewCmd already open')
    exe, profile, panes = setup(binary)
    tabs = [dict(id=f't{i}', name=f'开发组 {i+1}', layout=1,
                 panes=[dict(id=f'p{i}-{k}') for k in range(4)]) for i in range(11)]
    profile.write_text(json.dumps(dict(active='t0', tabs=tabs, font_size=14,
                                       close_to_tray=False)), encoding='utf8')
    before = profile.read_bytes()
    proc = subprocess.Popen([str(exe)], cwd=exe.parent,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        win = Window(app, exe, profile, panes)
        h = win.main
        require(owns(app, h) and get_dpi(h) == 96, 'This check requires 100% scaling')
        left, top, right, bottom = gui.GetWindowRect(h)
        set_pos(h, None, 0, 0, right-left+880-gui.GetClientRect(h)[2], bottom-top, 0x16)
        wait_for(app, lambda: gui.GetClientRect(h)[2] == 880, 'narrow tab strip')
        time.sleep(.2)
        gui.UpdateWindow(h)

        edge = 6 + 7 * 77 - 4

        def start():
            send(app, h, wc.WM_LBUTTONDOWN, 1, (22 << 16) + 44)
            send(app, h, wc.WM_MOUSEMOVE, 1, (22 << 16) + edge)

        def release():
            send(app, h, wc.WM_LBUTTONUP, 0, (22 << 16) + edge)

        start()
        if '--capture' in sys.argv:
            from native_tabs import strip
            strip(h, 'tabs-drag')
        gui.PostMessage(h, wc.WM_KEYDOWN, wc.VK_ESCAPE, 0)
        time.sleep(.12)
        release()
        require(profile.read_bytes() == before, 'Esc changed the workspace')
        start()
        send(app, h, wc.WM_CANCELMODE)
        release()
        require(profile.read_bytes() == before, 'Cancellation saved changes')
        start()
        time.sleep(.75)
        require(profile.read_bytes() == before, 'Edge scrolling wrote before mouse-up')
        release()
        cfg = json.loads(profile.read_text(encoding='utf8'))
        order = [t['id'] for t in cfg['tabs']]
        require(order.index('t0') >= 7 and cfg['active'] == 't0', f'Edge scroll failed: {order}')
        require([x for x in order if x != 't0'] == [f't{i}' for i in range(1, len(tabs))],
                'Unrelated tabs changed order')
        require(not app.children(), 'Unexpected process')
        send(app, h, WM_CLOSE)
        require(proc.wait(6) == 0, 'Unclean tab-scroll test exit')
        print('PASS Esc, WM_CANCELMODE and edge scrolling across hidden tabs', flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(6)


def run(binary):
    exe, profile, panes = setup(binary)
    # Cross-tab dependency C -> B must keep its target after both tabs move.
    tabs = []
    for key, layout, slot in [('a', 2, 1), ('b', 1, 0), ('c', 3, 2)]:
        slots = [panes[slot]] + [dict(id=f'{key}-{i}') for i in range(1, 4)]
        tabs.append(dict(id=key, name='任务 ' + key.upper(), layout=layout, panes=slots))
    tabs[2]['panes'][0]['depends_on'] = panes[0]['id']
    profile.write_text(json.dumps(dict(active='b', tabs=tabs, font_size=14,
                                       history_kib=64, close_to_tray=False)), encoding='utf-8')
    for reopened in (False, True):
        exercise(exe, profile, panes, reopened)
    check_scroll(binary)


if __name__ == '__main__':
    run(sys.argv[1])
