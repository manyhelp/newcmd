"""Exercise the task condition dialog without launching any jobs."""
from pathlib import Path
import os
import sys
import time
import json
import subprocess
import psutil
import win32gui as gui
import win32con as wc
from native_layout import setup, Window
from native_options import Editor
from native_perf import wait_for, require, send, owns, WM_CLOSE, WM_COMMAND
from native_visual import shot


def conditions(editor):
    app = editor.app
    parent = editor.dialog
    require(owns(app, parent), 'wrong parent')
    gui.PostMessage(parent, WM_COMMAND, 126, gui.GetDlgItem(parent, 126))

    def found():
        handle = gui.FindWindow('#32770', '启动条件')
        return handle if handle and owns(app, handle) else None

    form = Editor.__new__(Editor)
    form.app = app
    form.dialog = wait_for(app, found, 'startup conditions form')
    return form


def close(form, ok=True):
    key = 1 if ok else 2
    gui.PostMessage(form.dialog, WM_COMMAND, key, gui.GetDlgItem(form.dialog, key))
    wait_for(form.app, lambda: not gui.IsWindow(form.dialog), 'close form')


def main(binary):
    exe, profile, panes = setup(binary)
    doc = json.loads(profile.read_text(encoding='utf-8'))
    first = doc['tabs'][0]
    first['name'] = '本地服务'
    first['panes'][0].update(name='数据采集', python=r'D:\demo\.venv\Scripts\python.exe',
                             cwd=r'D:\demo', script=r'D:\demo\collect.py')
    first['panes'][1]['name'] = 'Web 服务'
    profile.write_text(json.dumps(doc), encoding='utf-8')
    proc = subprocess.Popen([str(exe)], cwd=exe.parent,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        win = Window(app, exe, profile, panes)
        editor = Editor(win)
        editor.msg(125, wc.BM_CLICK)
        shot(editor.dialog, 'task-form')
        gate = conditions(editor)
        require(gate.msg(127, wc.CB_GETCOUNT) == 4, 'self should be excluded')
        require(gate.read(128) == '0' and gate.read(131) == '120', 'bad defaults')
        gate.select(127, 1)
        url = 'http://127.0.0.1:8080/ready'
        gate.put(129, url)
        gate.msg(130, wc.BM_CLICK)
        gate.put(128, '3')
        gate.put(131, '90')
        shot(gate.dialog, 'conditions-form')
        close(gate)
        gate = conditions(editor)
        require(gate.read(128) == '3' and gate.read(129) == url, 'draft lost')
        gate.msg(132, wc.BM_CLICK)
        require(gate.read(128) == '0' and gate.read(129) == '', 'clear failed')
        close(gate, False)
        editor.save(auto_start=True, depends_on='slot1', ready_url=url, ready_json_array=True,
                    wait_timeout_secs=90, start_delay_secs=3)
        print('PASS set, reopen, nested cancel, save, all fields on disk', flush=True)
        editor = Editor(win)
        gate = conditions(editor)
        require(gate.msg(127, wc.CB_GETCURSEL) == 1 and gate.msg(130, wc.BM_GETCHECK) == 1,
                'dependency lost on reopen')
        gate.msg(132, wc.BM_CLICK)
        close(gate)
        editor.save(auto_start=True, depends_on='', ready_url='', ready_json_array=False,
                    wait_timeout_secs=120, start_delay_secs=0)
        require(not app.children(), 'changed preferences started a job')
        send(app, win.main, WM_CLOSE)
        require(proc.wait(5) == 0, 'did not close')
        print('PASS clear settings and preserve automatic flag', flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(6)


if __name__ == '__main__':
    main(sys.argv[1])

