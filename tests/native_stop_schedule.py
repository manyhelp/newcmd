"""python -B tests/native_stop_schedule.py path/to/NewCmd.exe

One isolated local clock boundary. All commands target our private HWNDs.
No modifications to system time, installed tasks or global desktop input.
"""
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

from native_perf import (ALL_START, LOG_IDS, WORK, log_text, owns, require,
                         send, visible, wait_for)
from native_schedule import AT, CLEAR, DAILY, OFF, UI, WEEKLY, free_namespace


MODE, TIME, MONDAY = 142, 143, 144
PROFILE = WORK / 'workspaces.json'
TASK = """import os, subprocess, sys, time
from pathlib import Path
root = Path(__file__).parent
assert root == Path.cwd()
name = sys.argv[1] if len(sys.argv) > 1 else Path(__file__).stem
if name == 'daily':
    subprocess.Popen([sys.executable, __file__, 'leaf'], creationflags=subprocess.CREATE_NO_WINDOW)
(root / f'{name}.{os.getpid()}.{time.time_ns()}.started').touch()
deadline = time.monotonic() + 120
while not (root / 'finish').exists() and time.monotonic() < deadline:
    time.sleep(.1)
"""


def edit(ui):
    app = ui.app
    now = time.time()
    start, stop = [time.strftime('%H:%M', time.localtime(now + h * 3600)) for h in (5, 8)]
    days = [2, 5, 7]
    weekly = dict(time=stop, weekdays=days)
    daily = dict(time=start, weekdays=[])

    def saved(a, b):
        def matches():
            try:
                p = json.loads(PROFILE.read_text(encoding='utf-8'))['tabs'][0]['panes'][0]
            except PermissionError:
                return False
            return (p.get('schedule'), p.get('stop_schedule')) == (a, b) and not p['auto_start']
        wait_for(app, matches, f'saved start {a}, stop {b}')

    def put(key, value):
        buf = C.create_unicode_buffer(value)
        send(app, ui.item(form, key), wc.WM_SETTEXT, 0, C.addressof(buf))

    def check(mode):
        require(send(app, ui.item(form, MODE), wc.CB_GETCURSEL) == mode, 'Stop mode')
        for key in range(TIME, MONDAY + 7):
            enabled = mode != OFF if key == TIME else mode == WEEKLY
            require(bool(gui.IsWindowEnabled(ui.item(form, key))) == enabled, f'Stop field {key}')

    def select(mode):
        combo = ui.item(form, MODE)
        send(app, combo, wc.CB_SETCURSEL, mode)
        send(app, form, wc.WM_COMMAND, MODE | (wc.CBN_SELCHANGE << 16), combo)
        check(mode)

    def both():
        ui.check_mode(form, DAILY)
        check(WEEKLY)
        require(log_text(app, ui.item(form, AT)) == start, 'Start time lost')
        require(log_text(app, ui.item(form, TIME)) == stop, 'Stop time lost')
        selected = [i + 1 for i in range(7)
                    if send(app, ui.item(form, MONDAY + i), wc.BM_GETCHECK)]
        require(selected == days, f'Wrong stop weekday mapping: {selected}')

    editor = ui.editor()
    form = ui.conditions(editor)
    check(OFF)
    ui.select(form, DAILY)
    put(AT, start)
    select(DAILY)
    put(TIME, '24:00')
    ui.reject(form, ('HH:MM', '时间', '时刻'))
    put(TIME, start)
    select(WEEKLY)
    for i in range(7):
        send(app, ui.item(form, MONDAY + i), wc.BM_SETCHECK, 0)
    ui.reject(form, ('至少选择', '至少选', '星期'))
    for day in days:
        send(app, ui.item(form, MONDAY + day - 1), wc.BM_CLICK)
    ui.reject(form, ('同一', '同时', '冲突', '重叠', '不能相同', '重合'))
    put(TIME, stop)
    both()
    ui.close(form)
    form = ui.conditions(editor)
    both()
    send(app, ui.item(form, CLEAR), wc.BM_CLICK)
    check(OFF)
    ui.check_mode(form, OFF)
    ui.close(form, ok=False)
    ui.close(editor)
    saved(daily, weekly)

    editor = ui.editor()
    form = ui.conditions(editor)
    both()
    select(OFF)
    ui.close(form)
    ui.close(editor, ok=False)
    saved(daily, weekly)
    editor = ui.editor()
    form = ui.conditions(editor)
    both()
    select(OFF)
    ui.close(form)
    ui.close(editor)
    saved(daily, None)

    editor = ui.editor()
    form = ui.conditions(editor)
    check(OFF)
    ui.select(form, OFF)
    select(DAILY)
    put(TIME, stop)
    ui.close(form)
    ui.close(editor)
    saved(None, dict(time=stop, weekdays=[]))
    editor = ui.editor()
    form = ui.conditions(editor)
    check(DAILY)
    ui.check_mode(form, OFF)
    send(app, ui.item(form, CLEAR), wc.BM_CLICK)
    ui.close(form)
    ui.close(editor)
    saved(None, None)
    require(not app.children() and not list(WORK.glob('*.started')), 'Edit launched a task')
    print('PASS start/stop validation, conflict, weekdays, cancels, roundtrip, clear', flush=True)


def exercise(ui, due):
    app = ui.app

    def rows(name):
        return list(WORK.glob(name + '.*.started'))

    def running(name):
        marker = wait_for(app, lambda: rows(name), name + ' started')[0]
        return psutil.Process(int(marker.name.split('.')[1]))

    def workers():
        return {p for p in app.children(recursive=True) if p.name().casefold() != 'conhost.exe'}

    send(app, ui.main, wc.WM_COMMAND, LOG_IDS[2] + 13)  # Manual start, then shrink away.
    stopped = [running(n) for n in ('daily', 'leaf', 'manual', 'weekly')]
    keep = [running(n) for n in ('wrong', 'unrelated')]
    require(stopped[1].ppid() == stopped[0].pid, 'Missing worker descendant')
    require(set(stopped + keep) == workers(), 'Unexpected startup')
    send(app, ui.main, wc.WM_COMMAND, 1010)
    wait_for(app, lambda: json.loads(PROFILE.read_text('utf-8'))['tabs'][0]['layout'] == 1,
             'shrink to one pane')
    send(app, ui.main, wc.WM_COMMAND, 1009)
    wait_for(app, lambda: not visible(ui.main), 'enter tray')
    require(time.time() < due - 1, 'Insufficient initialization time')
    print('Waiting for local', datetime.fromtimestamp(due), flush=True)
    time.sleep(max(0, due - time.time() - .5))
    require(all(p.is_running() for p in stopped + keep), 'Task stopped early')
    wait_for(app, lambda: not any(p.is_running() for p in stopped), 'stop workers and descendant')
    require(time.time() >= due, 'Premature timed stop')
    keep.append(running('simultaneous'))
    time.sleep(.5)  # Allow the host exit notifications to reach the tray window.
    # Run the first pane again in the same minute. Rechecking the clock must
    # neither stop it again nor start another copy of the background worker.
    send(app, ui.main, wc.WM_COMMAND, ALL_START)
    wait_for(app, lambda: len(rows('daily')) == len(rows('leaf')) == 2, 'manual restart')
    for _ in range(2):
        send(app, ui.main, wc.WM_TIMECHANGE)
    time.sleep(max(.8, due + 9 - time.time()))  # Past the canceled delay.
    require(owns(app, ui.main) and not visible(ui.main), 'Unexpected tray restore')
    require(not rows('delayed'), 'Delayed worker was not canceled')
    require(all(p.is_running() for p in keep), 'Wrong task stopped or replaced')
    require(len(rows('simultaneous')) == 1 and len(workers()) == 5,
            'Repeated stop, duplicate launch, or leaked process')
    (WORK / 'finish').touch()
    wait_for(app, lambda: not app.children(), 'finish remaining workers')
    print('PASS tray daily+weekly stop, descendant, shrunk manual pane, separate tab, '
          'cancel delay, weekday exclusion, same-minute start and deduplication', flush=True)


def run(binary):
    exe = WORK / 'stop-schedule-test.exe'
    shutil.copyfile(binary, exe)

    def pane(name, **opts):
        script = WORK / (name + '.py')
        script.write_text(TASK, encoding='utf-8')
        return dict(id=name, name=name, python=sys.executable, script=str(script),
                    cwd=str(WORK), **opts)

    def launch(tabs, test, *args):
        PROFILE.write_text(json.dumps(dict(active='jobs', font_size=14, tabs=tabs)), 'utf-8')
        cls = free_namespace(exe)
        proc = subprocess.Popen([str(exe)], cwd=WORK, creationflags=subprocess.CREATE_NO_WINDOW,
                                env=dict(os.environ, LOCALAPPDATA=str(WORK)))
        try:
            app = psutil.Process(proc.pid)
            ui = UI(app, cls)
            require(Path(app.exe()) == exe and Path(app.cwd()) == WORK and
                    Path(app.environ()['LOCALAPPDATA']) == WORK, 'Wrong test environment')
            test(ui, *args)
            send(app, ui.main, wc.WM_CLOSE)
            require(proc.wait(8) == 0, 'Unclean exit')
        finally:
            if proc.poll() is None:
                (WORK / 'finish').touch()
                proc.terminate()
                proc.wait(6)

    jobs = dict(id='jobs', name='定时停止', layout=4,
                panes=[pane(n) for n in ('daily', 'wrong', 'manual', 'delayed')])
    launch([jobs], edit)
    now = int(time.time())
    due = (now + 12) // 60 * 60 + 60
    local = datetime.fromtimestamp(due)
    at, day = local.strftime('%H:%M'), local.isoweekday()
    daily, weekly = dict(time=at), dict(time=at, weekdays=[day])
    jobs['panes'][0].update(auto_start=True, stop_schedule=daily)
    jobs['panes'][1].update(auto_start=True, stop_schedule=dict(time=at, weekdays=[day % 7 + 1]))
    jobs['panes'][2].update(stop_schedule=weekly)
    jobs['panes'][3].update(auto_start=True, start_delay_secs=due - now + 3, stop_schedule=daily)
    other = dict(id='other', name='后台停止', layout=3,
                 panes=[pane('weekly', auto_start=True, stop_schedule=weekly),
                        pane('unrelated', auto_start=True), pane('simultaneous', schedule=daily),
                        dict(id='empty')])
    launch([jobs, other], exercise, due)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
