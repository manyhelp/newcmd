"""Run with python -B tests/native_startup.py path/to/NewCmd.exe.
Create an isolated copy. Both cwd and LOCALAPPDATA deliberately differ from the EXE folder.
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

from native_layout import setup, TASK
from native_options import Editor
from native_perf import (ALL_STOP, LOG_IDS, WM_CLOSE, WM_COMMAND, main_window,
                         require, send, wait_for)
from native_visual import shot


class Workspace:
    def __init__(self, binary):
        self.exe, self.profile, panes = setup(binary)
        self.root = self.exe.parent
        self.cwd = self.root / '启动目录'
        self.cwd.mkdir()
        local = self.root / 'isolated-local'
        self.legacy = local / 'NewCmd' / 'workspaces.json'
        self.legacy.parent.mkdir(parents=True)
        self.legacy.write_bytes(b'{ invalid legacy file')
        self.env = dict(os.environ, LOCALAPPDATA=str(local))
        self.process = None
        cfg = json.loads(self.profile.read_text(encoding='utf-8'))
        cfg['tabs'][0]['layout'] = 2
        # slot0 starts manual and is enabled via the editor. slot1 is manual.
        cfg['tabs'][0]['panes'][1]['auto_start'] = False
        cfg['tabs'][0]['panes'][2]['auto_start'] = True  # collapsed
        background = self.root / 'secondary.py'
        background.write_text(TASK, encoding='utf-8')
        hidden = dict(panes[0], id='secondary', name='另一标签任务',
                      script=str(background), auto_start=True)
        cfg['tabs'].append(dict(id='second', name='第二组', layout=2, panes=[
            hidden, dict(id='empty', auto_start=True), dict(id='s2'), dict(id='s3')]))
        self.profile.write_text(json.dumps(cfg), encoding='utf-8-sig')

    def command(self, cmd):
        send(self.app, self.main, WM_COMMAND, cmd)

    def spawn(self, *args):
        return subprocess.Popen([str(self.exe), *args], cwd=self.cwd, env=self.env,
                                creationflags=subprocess.CREATE_NO_WINDOW)

    def launch(self, *args):
        self.process = self.spawn(*args)
        self.app = psutil.Process(self.process.pid)
        require(Path(self.app.exe()) == self.exe, 'Wrong process')
        if '--tray' not in args:
            self.main = wait_for(self.app, lambda: main_window(self.app), 'startup window')

    def reopen(self, *args):
        proc = self.spawn(*args)
        try:
            require(proc.wait(8) == 0, 'second instance failed')
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(5)
        self.main = wait_for(self.app, lambda: main_window(self.app), 'restored window')

    def expect(self, *jobs):
        def running():
            workers = self.app.children()
            result = {}
            for child in workers:
                paths = [p for p in self.root.glob(f'*-{child.pid}.started')]
                if len(paths) != 1:
                    return None
                result[paths[0].stem.split('-')[0]] = child.pid
            return result if len(workers) == len(jobs) and set(result) == set(jobs) else None
        wait_for(self.app, lambda: running() is not None, f'expected {jobs}')
        time.sleep(.35)
        current = running()
        require(current is not None, f'unexpected launch after {jobs}')
        return current

    def close(self):
        self.command(1100)
        self.command(ALL_STOP)
        self.command(1101)
        self.command(ALL_STOP)
        self.command(1100)
        self.expect()
        send(self.app, self.main, WM_CLOSE)
        require(self.process.wait(6) == 0, 'clean exit')
        require(self.legacy.read_bytes() == b'{ invalid legacy file', 'touched legacy config')
        require(not (self.cwd / 'workspaces.json').exists(), 'wrote to working directory')

    def exercise(self):
        try:
            self.launch()
            initial = self.expect('secondary')
            editor = Editor(self)
            require(editor.msg(125, wc.BM_GETCHECK) == 0, 'default must be manual')
            check = gui.GetDlgItem(editor.dialog, 125)
            require(gui.IsWindowVisible(check) and gui.IsWindowEnabled(check), 'checkbox missing')
            editor.msg(125, wc.BM_CLICK)
            require(editor.msg(125, wc.BM_GETCHECK) == 1, 'checkbox click')
            shot(editor.dialog, 'auto-start')
            editor.save(auto_start=True)
            require(self.expect('secondary') == initial, 'save triggered autostart')
            self.command(LOG_IDS[1] + 4)
            self.expect('secondary', 'slot1')
            self.close()
            print('PASS cross-tab startup, collapsed/empty skipped, manual start, editor persistence', flush=True)

            self.launch('--tray')
            both = self.expect('slot0', 'secondary')
            require(not main_window(self.app), 'tray launch became visible')
            self.reopen()
            require(self.expect('slot0', 'secondary') == both, 'duplicate launch on restore')
            editor = Editor(self)
            require(editor.msg(125, wc.BM_GETCHECK) == 1, 'preference lost on reopen')
            editor.msg(125, wc.BM_CLICK)
            editor.save(auto_start=False)
            require(self.expect('slot0', 'secondary') == both, 'editing stopped a live task')
            self.command(1101)
            self.command(ALL_STOP)
            self.expect('slot0')
            self.command(1100)
            self.reopen()
            self.expect('slot0')
            self.close()
            print('PASS tray cold start, restore, live preference, no relaunch on repeated open', flush=True)

            self.launch('--start')
            self.expect('slot0', 'slot1')
            self.close()
            print('PASS explicit --start keeps active group scope, portable files only', flush=True)

            self.launch()
            self.expect('secondary')
            self.close()
            print('PASS disabled preference persists across restarts', flush=True)
        finally:
            if self.process is not None and self.process.poll() is None:
                self.process.terminate()
                self.process.wait(6)


if __name__ == '__main__':
    Workspace(sys.argv[1]).exercise()
