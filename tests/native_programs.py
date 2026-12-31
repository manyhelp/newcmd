"""python -B tests/native_programs.py path/to/NewCmd.exe

Only operate a disposable copy. Test targets are Windows where.exe and two
small batch files generated in this test's folder. No global keyboard or
pointer input. The example paths shown in screenshots are never saved.
"""
from contextlib import contextmanager
import json
import os
from pathlib import Path
import subprocess
import sys
import time

import psutil
import win32api
import win32con as wc
import win32gui as gui

from native_conditions import close
from native_layout import Window, setup
from native_options import BATCH, PROGRAM, SCRIPT, Editor
from native_perf import (ALL_START, CLASS_NAME, WM_CLOSE, log_text,
                         owns, require, send, visible, wait_for)
from native_visual import shot


@contextmanager
def session(exe, profile, panes):
    require(not gui.FindWindow(CLASS_NAME, None), 'Another instance is open, including in the tray')
    proc = subprocess.Popen([str(exe)], cwd=exe.parent,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        win = Window(psutil.Process(proc.pid), exe, profile, panes)
        count = json.loads(profile.read_text(encoding='utf8'))['tabs'][0]['layout']
        wait_for(win.app, lambda: win.controls(count), 'visible panes')
        yield win
        require(not win.app.children(recursive=True), 'Unexpected child at shutdown')
        send(win.app, win.main, WM_CLOSE)
        require(proc.wait(6) == 0, 'Unclean shutdown')
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(6)


def compact(form, mode, full_height):
    def control(key):
        h = gui.GetDlgItem(form.dialog, key)
        require(owns(form.app, h), f'Foreign control {key}')
        return h

    require(form.msg(113, wc.CB_GETCURSEL) == mode, 'Wrong mode')
    require(gui.GetClientRect(form.dialog)[3] < full_height, 'Expected compact form')
    for key in (105, 106, 107, 108, 110, 112, 115, 121):
        require(not visible(control(key)), f'Python field {key} still visible')
    for key in (101, 103, 104, 109, 111, 113, 114, 123, 124, 125, 126, 1, 2):
        require(visible(control(key)), f'Missing common field {key}')
    args = gui.GetWindowRect(control(109))
    env = gui.GetWindowRect(control(111))
    require((args[0], args[2]) == (env[0], env[2]) and args[3] <= env[1],
            'Arguments must span the form without overlapping environment variables')


def previews(win):
    form = Editor(win)
    require(form.msg(113, wc.CB_GETCURSEL) == SCRIPT, 'Expected a Python script')
    height = gui.GetClientRect(form.dialog)[3]
    target, python = form.read(103), form.read(105)
    form.put(110, '-B')
    form.select(108, 2)
    form.select(121, 1)
    form.select(113, PROGRAM)
    compact(form, PROGRAM, height)
    form.put(101, '接口服务')
    form.put(103, r'D:\服务工具\接口服务.exe')
    form.put(104, r'D:\服务工具')
    form.put(109, '--port\r\n8080')
    form.put(111, 'LOG_LEVEL=info')
    form.put(123, '8080')
    form.msg(124, wc.BM_SETCHECK, 1)
    form.msg(125, wc.BM_SETCHECK, 1)
    shot(form.dialog, 'task-exe')
    form.select(113, BATCH)
    compact(form, BATCH, height)
    form.put(101, '生成报表')
    form.put(103, r'D:\报表工具\生成报表.cmd')
    form.put(104, r'D:\报表工具')
    form.put(109, 'daily')
    form.put(111, r'OUTPUT_DIR=D:\报表工具\输出')
    form.put(123, '')
    form.msg(125, wc.BM_SETCHECK, 0)
    shot(form.dialog, 'task-batch')
    form.select(113, PROGRAM)
    require(form.read(103) == r'D:\服务工具\接口服务.exe', 'EXE draft lost')
    form.select(113, SCRIPT)
    require(form.read(103) == target and form.read(105) == python and form.read(110) == '-B'
            and form.msg(108, wc.CB_GETCURSEL) == 2 and form.msg(121, wc.CB_GETCURSEL) == 1
            and visible(gui.GetDlgItem(form.dialog, 105))
            and gui.GetClientRect(form.dialog)[3] == height, 'Python draft or layout lost')
    close(form, False)
    print('PASS compact EXE/BAT forms, Python fields restored, example dialogs captured', flush=True)
    return height


def save_target(win, height, path, cwd, args, automatic):
    form = Editor(win)
    mode = {'.exe': PROGRAM, '.bat': BATCH, '.cmd': BATCH}[path.suffix.lower()]
    if form.msg(113, wc.CB_GETCURSEL) != mode:
        form.select(113, mode)
    compact(form, mode, height)
    form.put(101, '验证任务')
    # Windows file-manager copies can include an invisible directional mark.
    form.put(103, '\u202a' + str(path))
    form.put(104, str(cwd))
    form.put(109, '\r\n'.join(args))
    form.put(111, 'SAMPLE_VALUE=Demo')
    form.msg(124, wc.BM_SETCHECK, 0)
    form.msg(125, wc.BM_SETCHECK, int(automatic))
    form.save(kind='exe' if mode == PROGRAM else 'batch', script=str(path), args=args,
              cwd=str(cwd), auto_start=automatic, env={'SAMPLE_VALUE': 'Demo'})
    saved = json.loads(win.profile.read_text(encoding='utf8'))['tabs'][0]['panes'][0]
    require(not any(saved.get(k) for k in ('python_args', 'conda', 'prefer_env')),
            'Hidden Python options leaked into external task')
    reopened = Editor(win)
    compact(reopened, mode, height)
    require(reopened.read(103) == str(path) and reopened.read(109).splitlines() == args
            and reopened.msg(125, wc.BM_GETCHECK) == int(automatic), 'Saved task did not reopen')
    close(reopened, False)


def check_output(win, marker):
    def ready():
        logs = win.controls(1)
        return logs and marker in log_text(win.app, logs[0])
    wait_for(win.app, ready, 'console output ' + marker)
    wait_for(win.app, lambda: not win.app.children(recursive=True), 'fixture exit')
    time.sleep(.35)


def run(binary):
    exe, profile, panes = setup(binary)
    cfg = json.loads(profile.read_text(encoding='utf8'))
    cfg['tabs'][0]['layout'] = 1
    profile.write_text(json.dumps(cfg), encoding='utf8')
    where = Path(win32api.GetSystemDirectory()) / 'where.exe'
    require(where.is_file(), 'System where.exe unavailable')
    work = exe.parent / '临时 测试'
    work.mkdir()
    marker = work / 'test-marker-730.txt'
    marker.touch()
    bat, cmd = work / 'manual test.BAT', work / 'auto test.cmd'
    for file, key in ((bat, 'BAT'), (cmd, 'CMD')):
        file.write_text('@echo off\nif not exist test-marker-730.txt exit /b 7\n'
                        f'echo {key}-%SAMPLE_VALUE%-%~1\n'
                        f'echo {key}>>"%~dp0runs.txt"\nexit /b 0\n', encoding='ascii')
    runs = work / 'runs.txt'
    with session(exe, profile, panes) as win:
        before = profile.read_bytes()
        height = previews(win)
        require(profile.read_bytes() == before, 'Cancelled examples changed the workspace')
        save_target(win, height, where, work, ['/r', str(work), marker.name], False)
        win.command(ALL_START)
        check_output(win, marker.name)
        save_target(win, height, bat, work, ['one argument'], False)
        win.command(ALL_START)
        check_output(win, 'BAT-Demo-one argument')
        save_target(win, height, cmd, work, ['two words'], True)
        require(runs.read_text(encoding='ascii').splitlines() == ['BAT'], 'Unexpected auto-start')
        print('PASS save/reopen, manual EXE and BAT output, path and argument spaces', flush=True)
    with session(exe, profile, panes) as win:
        check_output(win, 'CMD-Demo-two words')
        require(runs.read_text(encoding='ascii').splitlines() == ['BAT', 'CMD'],
                'Wrong cold-start count')
        print('PASS automatic CMD, environment variable, working directory and clean exit', flush=True)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
