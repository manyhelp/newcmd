"""python -B tests/native_schedule_modal.py path/to/NewCmd.exe

Check both calendar edges in the nested exit-confirmation message loop.
Use only a disposable profile, private HWNDs and real local time.
"""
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

from native_perf import WORK, owns, require, visible, wait_for
from native_schedule import UI, free_namespace
from native_stop_schedule import TASK


def run(binary):
    exe = WORK / 'schedule-modal-test.exe'
    shutil.copyfile(binary, exe)
    due = (int(time.time()) + 10) // 60 * 60 + 60
    minute = datetime.fromtimestamp(due)
    rule = dict(time=minute.strftime('%H:%M'))

    def pane(key, **options):
        path = WORK / (key + '.py')
        path.write_text(TASK, encoding='utf-8')
        return dict(id=key, name=key, python=sys.executable, script=str(path),
                    cwd=str(WORK), **options)

    panes = [pane('stopping', auto_start=True, stop_schedule=rule),
             pane('unchanged', auto_start=True), pane('starting', schedule=rule),
             dict(id='empty')]
    tab = dict(id='jobs', name='定时与退出确认', layout=3, panes=panes)
    profile = dict(active='jobs', font_size=14, close_to_tray=False, tabs=[tab])
    (WORK / 'workspaces.json').write_text(json.dumps(profile), encoding='utf-8')
    cls = free_namespace(exe)
    proc = subprocess.Popen([str(exe)], cwd=WORK, creationflags=subprocess.CREATE_NO_WINDOW,
                            env=dict(os.environ, LOCALAPPDATA=str(WORK)))
    try:
        app = psutil.Process(proc.pid)
        ui = UI(app, cls)
        require(Path(app.exe()) == exe and Path(app.cwd()) == WORK and
                Path(app.environ()['LOCALAPPDATA']) == WORK, 'Wrong test environment')

        def worker(name):
            files = list(WORK.glob(name + '.*.started'))
            require(len(files) <= 1, f'Duplicate {name} worker')
            if files:
                child = psutil.Process(int(files[0].name.split('.')[1]))
                require(child.ppid() == proc.pid, 'Foreign worker')
                return child

        stop = wait_for(app, lambda: worker('stopping'), 'worker with timed stop')
        keep = wait_for(app, lambda: worker('unchanged'), 'unrelated worker')
        print('Waiting for local', minute, flush=True)
        # Minimize time showing the modal. Never send input to the desktop.
        time.sleep(max(0, due - time.time() - 4))
        require(owns(app, ui.main), 'Lost private main window')
        gui.PostMessage(ui.main, wc.WM_CLOSE, 0, 0)
        dialog = ui.window('#32770', ui.main)
        ui.item(dialog, wc.IDNO)
        require(time.time() < due and stop.is_running() and not worker('starting'),
                'Missed boundary or early calendar event')

        def during_prompt():
            require(owns(app, dialog) and visible(dialog) and not gui.IsWindowEnabled(ui.main),
                    'Exit confirmation ended before both triggers')
            require(keep.is_running(), 'Unrelated worker stopped')
            return not stop.is_running() and worker('starting')

        started = wait_for(app, during_prompt, 'start and stop during exit prompt',
                           timeout=due - time.time() + 10)
        require(time.time() >= due, 'Premature scheduled action')
        ui.post(dialog, wc.IDNO)
        wait_for(app, lambda: not gui.IsWindow(dialog) and gui.IsWindowEnabled(ui.main),
                 'dismiss exit confirmation without quitting')
        require(started.is_running() and keep.is_running() and
                len(list(WORK.glob('*.started'))) == 3, 'Unexpected exit or relaunch')
        (WORK / 'finish').touch()
        wait_for(app, lambda: not app.children(), 'private worker cleanup')
        require(owns(app, ui.main), 'Lost main window after cancel')
        gui.PostMessage(ui.main, wc.WM_CLOSE, 0, 0)
        require(proc.wait(8) == 0, 'Unclean test exit')
        print('PASS scheduled stop and start while exit confirmation remained open, '
              'unrelated worker preserved, cancellation and clean shutdown', flush=True)
    finally:
        if proc.poll() is None:
            (WORK / 'finish').touch()
            proc.terminate()
            proc.wait(6)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
