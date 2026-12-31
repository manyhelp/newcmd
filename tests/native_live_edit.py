"""Live workspace edits in a disposable copy. Pass a NewCmd release EXE."""
import ctypes as C
import json
import os
from pathlib import Path
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui

from native_layout import LAYOUT, TASK, Window, setup
from native_perf import (ALL_START, ALL_STOP, LOG_IDS, WM_CLOSE, WM_COMMAND, ctrl_id,
                         log_text, owns, require, send, visible, wait_for)


def edit_running(win, updated, exiting=None):
    app = win.app

    def find_dialog():
        dialogs = []

        def collect(hwnd, _):
            if owns(app, hwnd) and visible(hwnd) and gui.GetClassName(hwnd) == '#32770':
                dialogs.append(hwnd)
            return True

        gui.EnumWindows(collect, None)
        return dialogs[0] if len(dialogs) == 1 else None

    win.command(LOG_IDS[0] + 6)
    dialog = wait_for(app, find_dialog, 'running task editor')
    fields = {}

    def collect_field(hwnd, _):
        if owns(app, hwnd):
            fields[ctrl_id(hwnd)] = hwnd
        return True

    gui.EnumChildWindows(dialog, collect_field, None)
    require(3 not in fields, 'Clear configuration must be unavailable for live tasks')
    require(log_text(app, fields[103]) == win.panes[0]['script'], 'Wrong running script')
    require(log_text(app, fields[109]).splitlines() == win.panes[0]['args'], 'Wrong running arguments')
    for key, value in [(103, updated['script']), (104, updated['cwd']),
                       (109, '\r\n'.join(updated['args']))]:
        text = C.create_unicode_buffer(value)
        send(app, fields[key], wc.WM_SETTEXT, 0, C.addressof(text))
    if exiting:
        (win.exe.parent / 'finish').touch()
        wait_for(app, lambda: not exiting.is_running(), 'worker finishes during edit')
        time.sleep(.4)
    send(app, dialog, WM_COMMAND, 1, fields[1])
    wait_for(app, lambda: not gui.IsWindow(dialog), 'saved task dialog')

    def persisted():
        try:
            cfg = json.loads(win.profile.read_text(encoding='utf-8'))
        except PermissionError:
            return False
        pane = cfg['tabs'][0]['panes'][0]
        return all(pane.get(k) == v for k, v in updated.items())

    wait_for(app, persisted, 'new script and arguments written to private profile')
    win.panes[0] = updated


def worker(win, pane, log):
    script = Path(pane['script'])
    child = wait_for(win.app, lambda: next((p for p in win.app.children()
                                            if str(script) in p.cmdline()), None),
                     'worker for ' + script.name)
    require(Path(child.exe()) == Path(sys.executable), 'Unexpected interpreter')
    argv = child.cmdline()
    require(argv[argv.index(str(script)) + 1:] == pane['args'], 'Wrong task arguments')
    marker = win.exe.parent / f'{script.stem}-{child.pid}.started'
    wait_for(win.app, lambda: marker.is_file() and
             f'READY {script.stem} {child.pid}' in log_text(win.app, log),
             'stdout and marker from ' + script.name)
    return child


def verify_workers(win, children):
    require(set(win.app.children()) == set(children) and all(p.is_running() for p in children),
            'Unexpected worker replacement, exit or duplicate')


def exercise(win, updated):
    app = win.app
    _, logs = win.check(3)
    require(not app.children(), 'Nonempty job group before start')
    win.command(ALL_START)
    initial = [worker(win, pane, log) for pane, log in zip(win.panes[:3], logs)]
    verify_workers(win, initial)
    win.command(LAYOUT[1])
    win.check(1)
    verify_workers(win, initial)
    edit_running(win, updated)
    _, logs = win.check(1)
    verify_workers(win, initial)
    require(worker(win, win.panes[3], logs[0]) == initial[0], 'Save restarted the first task')
    print('PASS shrink, edit running task, preserve three original PIDs', flush=True)

    win.command(LAYOUT[4])
    _, logs = win.check(4)
    verify_workers(win, initial)
    win.command(LOG_IDS[3] + 13)
    wait_for(app, lambda: any(s in log_text(app, logs[3]) for s in ('同一脚本', '已在', '重复')),
             'duplicate launch rejected using the running command')
    verify_workers(win, initial)
    require(len(list(win.exe.parent.glob('slot0-*.started'))) == 1, 'Duplicate actually ran')
    print('PASS fourth task cannot duplicate pre-edit command', flush=True)

    win.command(LOG_IDS[0] + 5)
    wait_for(app, lambda: not initial[0].is_running(), 'old first task stopped on restart')
    _, logs = win.check(4)
    replacement = worker(win, updated, logs[0])
    require(replacement != initial[0], 'Old worker persisted after explicit restart')
    remaining = initial[1:]
    verify_workers(win, [replacement, *remaining])
    print('PASS explicit restart applies edited script and arguments', flush=True)

    win.command(LAYOUT[1])
    win.check(1)
    revised = dict(updated, script=win.panes[3]['script'], args=['after exit'])
    edit_running(win, revised, exiting=replacement)
    _, logs = win.check(1)
    win.command(ALL_START)
    replacement = worker(win, revised, logs[0])
    verify_workers(win, [replacement, *remaining])
    print('PASS worker exited during modal edit, new task starts normally', flush=True)
    win.command(ALL_STOP)
    wait_for(app, lambda: not replacement.is_running(), 'stop only the visible worker')
    time.sleep(.35)
    verify_workers(win, remaining)
    win.command(LAYOUT[4])
    _, logs = win.check(4)
    for i, child in enumerate(remaining, start=1):
        require(worker(win, win.panes[i], logs[i]) == child, 'Hidden worker changed')
    win.command(ALL_STOP)
    wait_for(app, lambda: not app.children(recursive=True)
             and all(not p.is_running() for p in remaining), 'stop all remaining test workers')
    time.sleep(.35)
    print('PASS visible-only stop, hidden task continuity, cleanup', flush=True)


def main(binary):
    exe, profile, panes = setup(binary)
    # All four scripts are generated by native_layout in the fresh private folder.
    for pane in panes:
        path = Path(pane['script'])
        require(path.parent == exe.parent and path.read_text(encoding='utf-8') == TASK,
                'Unexpected test fixture')
    replacement_path = panes[3]['script']
    Path(replacement_path).write_text(
        TASK.replace('time.sleep(120)', "while not Path('finish').exists(): time.sleep(.03)"),
        encoding='utf-8')
    panes[0]['args'] = ['old value']
    panes[3] = dict(panes[0], id='duplicate', name='重复命令')
    updated = dict(panes[0], script=replacement_path, args=['新参数 1', 'second=value'])
    tab = dict(id='jobs', name='运行中编辑', layout=3, panes=panes)
    profile.write_text(json.dumps(dict(active='jobs', font_size=14, tabs=[tab])), encoding='utf-8')
    proc = subprocess.Popen([str(exe)], cwd=exe.parent, creationflags=subprocess.CREATE_NO_WINDOW,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)))
    try:
        win = Window(psutil.Process(proc.pid), exe, profile, panes)
        exercise(win, updated)
        send(win.app, win.main, WM_CLOSE)
        require(proc.wait(timeout=6) == 0, 'Clean shutdown')
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)


if __name__ == '__main__':
    main(sys.argv[1])
