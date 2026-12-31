"""Test only a private copy. Moves the pointer over test fields, never clicks
or types globally. Stops on outside input and restores the previous position.
python -B tests/native_hints.py path/to/NewCmd.exe
"""
import json
import os
import subprocess
import sys
import time
import psutil
import win32api
import win32con as wc
import win32gui as gui
from native_conditions import conditions, close
from native_layout import setup, Window
from native_options import Editor
from native_perf import owns, require, send, log_text, wait_for, WM_CLOSE
from native_visual import shot


def windows(app, klass, shown=True):
    result = []
    def collect(h, _):
        if owns(app, h) and gui.GetClassName(h) == klass and (not shown or gui.IsWindowVisible(h)):
            result.append(h)
        return True
    gui.EnumWindows(collect, None)
    return result


class Hover:
    def __init__(self, win):
        self.app = win.app
        self.start = self.last = win32api.GetCursorPos()
        self.visits = 0

    def move(self, point):
        require(self.last == win32api.GetCursorPos(), 'Pointer taken over, stopping')
        target = gui.WindowFromPoint(point)
        require(target and owns(self.app, target), 'Test control obscured')
        win32api.SetCursorPos(point)
        self.last = point

    def restore(self):
        if win32api.GetCursorPos() == self.last:
            win32api.SetCursorPos(self.start)

    def read(self, point, marker, label, picture=None):
        self.move(point)
        time.sleep(.16)
        def current():
            for h in windows(self.app, 'tooltips_class32'):
                text = log_text(self.app, h)
                if text and (not marker or marker in text):
                    return h, text
        try:
            h, text = wait_for(self.app, current, 'hover ' + str(label), 1.9)
        except TimeoutError:
            require(self.last == win32api.GetCursorPos(), 'Pointer taken over, stopping')
            print('Visible tips', [log_text(self.app, t) for t in windows(
                self.app, 'tooltips_class32')], 'registered', [
                    send(self.app, t, wc.WM_USER + 13) for t in windows(
                        self.app, 'tooltips_class32', False)], flush=True)
            raise
        if picture:
            shot(h, picture)
        self.visits += 1
        print('PASS hover', label, text[:15], flush=True)

    def field(self, form, key, marker, picture=None):
        child = gui.GetDlgItem(form, key)
        require(owns(self.app, child), 'Wrong control')
        left, top, right, bottom = gui.GetWindowRect(child)
        self.read((left + min((right-left)//2, 46), (top + bottom)//2),
                  marker, key, picture)


def run(binary):
    # Do not bring up a hover test until the pointer has been idle.
    pos = win32api.GetCursorPos()
    for _ in range(16):
        time.sleep(.15)
        require(win32api.GetCursorPos() == pos, 'Pointer is in use, skipped test')
    require(win32api.GetTickCount()-win32api.GetLastInputInfo() >= 2200, 'Desktop is busy, skipped test')
    exe, profile, panes = setup(binary)
    fixture = json.loads(profile.read_text(encoding='utf8'))
    first = fixture['tabs'][0]
    first['name'] = '演示'
    first['panes'][0].update(name='数据采集', python=r'D:\demo\.venv\Scripts\python.exe',
                             cwd=r'D:\demo', script=r'D:\demo\collect.py')
    profile.write_text(json.dumps(fixture), encoding='utf8')
    before = profile.read_bytes()
    p = subprocess.Popen([str(exe)], cwd=exe.parent, env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                         creationflags=subprocess.CREATE_NO_WINDOW)
    hover = None
    try:
        app = psutil.Process(p.pid)
        win = Window(app, exe, profile, panes)
        time.sleep(.35)
        def simple(cmd):
            win.command(cmd)
            return wait_for(app, lambda: windows(app, '#32770'), 'settings form')[0]
        ed = Editor(win)
        time.sleep(.3)
        gate = conditions(ed)
        time.sleep(.25)
        shot(gate.dialog, 'disabled-json')
        checkbox = gui.GetDlgItem(gate.dialog, 130)
        require(not gui.IsWindowEnabled(checkbox), 'JSON option should be disabled')
        require(pos==win32api.GetCursorPos(), 'Pointer in use, skipped test')
        hover = Hover(win)
        hover.field(gate.dialog, 130, 'HTTP 200', 'json-tip')
        hover.field(gate.dialog, 128, '延迟')
        hover.field(gate.dialog, 131, '120')
        gate.put(129, 'http://127.0.0.1:8080/ready')
        require(gui.IsWindowEnabled(checkbox), 'JSON option did not enable')
        gate.msg(130, wc.BM_CLICK)
        require(gate.msg(130, wc.BM_GETCHECK) == 1, 'Lost checkbox behavior')
        hover.field(gate.dialog, 130, 'HTTP 200')
        close(gate, False)
        hover.field(ed.dialog, 121, '整个环境优先', 'priority-tip')
        hover.field(ed.dialog, 5121, 'Python 默认')
        hover.field(ed.dialog, 123, 'TCP')
        hover.field(ed.dialog, 124, 'main.py')
        hover.field(ed.dialog, 112, 'Conda')
        hover.field(ed.dialog, 126, '延迟')
        close(ed, False)
        for cmd, fields in [(1002, [(102,'字号'),(117,'显卡'),(118,'最小化'),(119,'退出'),(120,'64 KiB')]),
                            (1001, [(101,'名字'),(102,'窗格')])]:
            h = simple(cmd)
            time.sleep(.25)
            for key, marker in fields:
                hover.field(h, key, marker)
            send(app, h, WM_CLOSE)
            wait_for(app, lambda: not gui.IsWindow(h), 'close settings')
        require(not app.children(), 'A worker unexpectedly started')
        require(profile.read_bytes() == before, 'Editor cancellation changed workspace')
        print('Total verified hover locations:', hover.visits, flush=True)
        send(app, win.main, WM_CLOSE)
        require(p.wait(6) == 0, 'Test UI did not exit')
    finally:
        if hover:
            hover.restore()
        if p.poll() is None:
            p.terminate()
            p.wait(6)


if __name__ == '__main__':
    run(sys.argv[1])

