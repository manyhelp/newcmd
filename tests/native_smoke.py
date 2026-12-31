r"""python -B -s work/native_smoke.py [label] path\to\native.exe

Isolated real-window test. Never sends keyboard input or clipboard commands.
All control handles must belong to the process launched by this test.
"""
import ctypes as C
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

import psutil

from native_perf import (WORK, LOG_IDS, ENUM, ALL_START, ALL_STOP, WM_CLOSE, WM_COMMAND,
                         ctrl_id, enum_children, log_text, main_window, owns, require,
                         send, visible, wait_for)


WM_SETTEXT = 0x000C
WM_VSCROLL = 0x0115
SB_TOP = 6
EM_GETFIRSTVISIBLELINE = 0x00CE
THREE = 1005
FOUR = 1006

FIXTURE = r'''
import os
from pathlib import Path
import subprocess
import sys
import time

slot = Path(__file__).stem
assert Path.cwd() == Path(__file__).parent
assert sys.argv[1:] == ["参数 空格", "a=b&c"]
assert os.environ["NEWCMD_SMOKE"] == "中文=1"
assert sys.flags.utf8_mode
if slot != "burst":
    print("READY", slot, os.getpid(), "环境参数正常", flush=True)
if slot == "tree":
    child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(120)"],
                             creationflags=subprocess.CREATE_NO_WINDOW)
    print("GRANDCHILD", child.pid, flush=True)
elif slot == "burst":
    for batch in range(500):
        print("".join(f"日志模拟 {n:05d} 0123456789 ABCD\n"
                      for n in range(100*batch, 100*batch+100)), end="", flush=True)
    print("BATCH_END", "50000", flush=True)
    print("FILTER_KEEP", "中文筛选", flush=True)
    print("FILTER_MISS", "另一条记录", flush=True)
    print("READY", slot, os.getpid(), "环境参数正常", flush=True)
elif slot == "interactive":
    print("等待输入", end="", flush=True)
for line in sys.stdin:
    message = line.rstrip("\r\n")
    if slot == "failure" and message == "FAIL":
        print("预期标准错误", file=sys.stderr, flush=True)
        raise RuntimeError("EXPECTED_FAILURE")
    print("REPLY", slot, message, flush=True)
'''


def setup(folder, binary):
    folder.mkdir()
    exe = folder / 'native-smoke.exe'
    shutil.copyfile(binary, exe)
    workspace = folder / '中文 路径 & 测试'
    workspace.mkdir()
    panes = []
    for key, name in zip(('tree', 'burst', 'interactive', 'failure'),
                         ('子进程', '批量日志', '交互输入', '异常隔离')):
        path = workspace / (key + '.py')
        path.write_text(FIXTURE, encoding='utf-8')
        panes.append(dict(id=key, name=name, script=str(path), cwd=str(workspace),
                          python=sys.executable, conda=False,
                          args=['参数 空格', 'a=b&c'], python_args=['-X', 'utf8'],
                          env={'NEWCMD_SMOKE': '中文=1'}))
    config = exe.parent / 'workspaces.json'
    tab = dict(id='smoke', name='原生隔离验收', layout=3, panes=panes)
    config.write_text(json.dumps(dict(active='smoke', font_size=14, tabs=[tab])), encoding='utf-8')
    return exe, config, panes


class Window:
    def __init__(self, app, exe, config, panes):
        self.app, self.exe, self.config, self.panes = app, exe, config, panes
        self.hwnd = self.wait(lambda: main_window(app), 'Isolated native window')
        require(Path(app.exe()) == exe and Path(app.cwd()) == exe.parent, 'Unexpected executable')
        require(Path(app.environ()['LOCALAPPDATA']) == exe.parent, 'Unexpected app profile')

    def wait(self, predicate, reason, timeout=15):
        return wait_for(self.app, predicate, reason, timeout)

    def controls(self):
        found = {}

        @ENUM
        def collect(child, _):
            if owns(self.app, child) and visible(child):
                found[ctrl_id(child)] = child
            return True

        enum_children(self.hwnd, collect, 0)
        return found

    def layout(self, slots):
        ids = {LOG_IDS[n] for n in slots}
        self.wait(lambda: ids == set(self.controls()).intersection(LOG_IDS),
                  f'Visible log controls {slots}')

    def verified_config(self, count):
        try:
            saved = json.loads(self.config.read_text(encoding='utf-8'))
        except PermissionError:
            return False
        if saved['active'] != 'smoke' or len(saved['tabs']) != 1:
            return False
        tab = saved['tabs'][0]
        if tab['layout'] != count or len(tab['panes']) != 4:
            return False
        for original, current in zip(self.panes, tab['panes']):
            if any(current.get(k) != v for k, v in original.items()):
                return False
            if Path(current['script']).read_text(encoding='utf-8') != FIXTURE:
                return False
        return True

    def verify_idle(self, count):
        self.layout(range(count))
        self.wait(lambda: self.verified_config(count), f'Saved {count}-pane config')
        for index in range(count):
            name = Path(self.panes[index]['script']).name
            self.wait(lambda: name in self.text(index), 'Isolated script ' + name)
        require(not self.app.children(), 'Unexpected worker before first launch')

    def command(self, cmd):
        require(cmd not in [n + 9 for n in LOG_IDS], 'Clipboard commands are excluded')
        send(self.app, self.hwnd, WM_COMMAND, cmd)

    def input(self, slot, text, search=False):
        base = LOG_IDS[slot]
        ctl = self.wait(lambda: self.controls().get(base + (2 if search else 1)),
                        f'Edit control for {slot}')
        value = C.create_unicode_buffer(text)
        send(self.app, ctl, WM_SETTEXT, 0, C.addressof(value))
        require(log_text(self.app, ctl) == text, 'WM_SETTEXT mismatch')
        if not search:
            self.command(base + 3)

    def text(self, slot):
        handle = self.controls().get(LOG_IDS[slot])
        return log_text(self.app, handle) if handle else ''

    def expect(self, slot, marker):
        return self.wait(lambda: marker in self.text(slot), f'Log {slot} contains {marker}')

    def second_start(self, env):
        require(main_window(self.app) == self.hwnd and self.verified_config(4),
                'Isolated four-pane window required')
        secondary = subprocess.Popen([str(self.exe), '--start'], cwd=self.exe.parent,
                                     env=env, creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            require(secondary.wait(timeout=8) == 0, 'Second instance return code')
        finally:
            if secondary.poll() is None:
                secondary.terminate()
                secondary.wait(timeout=5)
        require(main_window(self.app) == self.hwnd, 'Primary instance must remain alive')

    def workers(self):
        expected = {Path(p['script']): i for i, p in enumerate(self.panes)}
        found = {}
        for proc in self.app.children():
            try:
                require(Path(proc.exe()) == Path(sys.executable), 'Unexpected child process')
                args = proc.cmdline()
                match = [expected[Path(a)] for a in args if Path(a) in expected]
                require(len(match) == 1 and match[0] not in found, 'Unexpected or repeated script')
                found[match[0]] = proc
            except psutil.NoSuchProcess:
                continue
        return found

    def await_running(self, slots):
        self.wait(lambda: set(self.workers()) == set(slots), f'Running slots {slots}')
        procs = self.workers()
        for i, proc in procs.items():
            self.expect(i, f'READY {self.panes[i]["id"]} {proc.pid} 环境参数正常')
        return procs

    def await_stopped(self, old):
        self.wait(lambda: not self.app.children(recursive=True)
                  and all(not p.is_running() for p in old), 'All test jobs stopped')


def exercise(win, env, passed):
    def ok(what):
        print('OK', what, flush=True)
        passed.append(what)

    win.verify_idle(3)
    for command, count in [(FOUR, 4), (THREE, 3), (FOUR, 4)]:
        win.command(command)
        win.verify_idle(count)
    ok('3/4 layouts and saved fourth script')

    win.second_start(env)
    first = win.await_running(range(4))
    win.expect(0, 'GRANDCHILD')
    grandchild = win.wait(lambda: first[0].children(), 'Descendant of slot 0')[0]
    win.expect(1, 'BATCH_END 50000')
    win.expect(2, '等待输入')
    win.second_start(env)
    time.sleep(.45)
    require(win.workers() == first, 'Duplicate --start replaced one or more workers')
    ok('single-instance --start, four workers, repeated --start stable')
    ok('Chinese working path, arguments, interpreter flags, environment and partial prompt')

    require(len(win.text(1)) < 140000, 'Burst must have bounded history')
    win.expect(1, '日志模拟 49999')
    win.command(LOG_IDS[1] + 7)
    win.layout([1])
    win.command(LOG_IDS[1] + 7)
    win.layout(range(4))
    win.expect(1, 'BATCH_END 50000')
    ok('50000-line bounded burst, zoom and restore')

    log = win.controls()[LOG_IDS[1]]
    send(win.app, log, WM_VSCROLL, SB_TOP)
    win.wait(lambda: send(win.app, log, EM_GETFIRSTVISIBLELINE) == 0, 'Scroll to start')
    win.command(LOG_IDS[1] + 11)
    win.wait(lambda: send(win.app, log, EM_GETFIRSTVISIBLELINE) > 0, 'Scroll to tail')
    ok('manual scroll and follow tail')

    win.command(LOG_IDS[1] + 8)
    win.input(1, 'FILTER_KEEP', search=True)
    win.wait(lambda: win.text(1).strip() == 'FILTER_KEEP 中文筛选', 'Filtered copy source')
    win.command(LOG_IDS[1] + 8)
    win.expect(1, 'FILTER_MISS')
    win.command(LOG_IDS[1] + 10)
    win.wait(lambda: 'FILTER_KEEP' not in win.text(1), 'Clear history')
    win.input(1, '清空后')
    win.expect(1, 'REPLY burst 清空后')
    require('FILTER_KEEP' not in win.text(1), 'Old output returned after clear')
    ok('log filter, visible copy source without touching clipboard, clear, subsequent writes')

    win.input(2, '你好，原生界面 & 123')
    win.expect(2, 'REPLY interactive 你好，原生界面 & 123')
    win.input(3, 'FAIL')
    win.expect(3, '预期标准错误')
    win.expect(3, 'RuntimeError: EXPECTED_FAILURE')
    win.wait(lambda: not first[3].is_running(), 'Failed worker exits')
    require(win.workers() == {i: first[i] for i in range(3)}, 'Exception affected other workers')
    win.input(2, '异常后仍可输入')
    win.expect(2, 'REPLY interactive 异常后仍可输入')
    ok('Chinese stdin, stderr traceback, failed worker isolated')

    win.command(LOG_IDS[0] + 5)
    win.wait(lambda: not first[0].is_running() and not grandchild.is_running(),
             'Restart reaps old worker and descendant')
    win.wait(lambda: set(win.workers()) == {0, 1, 2}, 'Replacement process running')
    replacement = win.workers()
    win.expect(0, f'READY tree {replacement[0].pid} 环境参数正常')
    require(replacement[0].pid != first[0].pid and replacement[1] == first[1]
            and replacement[2] == first[2], 'Restart must replace only slot 0')
    win.expect(0, 'GRANDCHILD')
    child = win.wait(lambda: replacement[0].children(), 'New descendant')[0]
    ok('per-pane restart and descendant cleanup')

    win.command(LOG_IDS[0] + 5)
    win.command(ALL_STOP)
    win.await_stopped([*replacement.values(), child])
    time.sleep(1.2)
    require(not win.app.children(recursive=True), 'Delayed launch after immediate stop')
    ok('restart followed by immediate stop all')

    win.command(LOG_IDS[0] + 4)
    last = win.await_running([0])
    win.expect(0, 'GRANDCHILD')
    child = win.wait(lambda: last[0].children(), 'Last descendant')[0]
    win.command(LOG_IDS[0] + 4)
    win.await_stopped([last[0], child])
    ok('single start and stop reaps descendant')
    win.command(ALL_START)
    win.command(ALL_STOP)
    time.sleep(1.2)
    win.await_stopped([])
    ok('group launch immediately cancelled')


def main(binary, label='smoke'):
    require(label.replace('-', '').isalnum(), 'Invalid label')
    folder = WORK / f'native-{label}-{time.time_ns()}'
    exe, config, panes = setup(folder, Path(binary))
    env = dict(os.environ, LOCALAPPDATA=str(folder))
    process = subprocess.Popen([str(exe)], cwd=folder, env=env, creationflags=subprocess.CREATE_NO_WINDOW)
    print('Smoke PID', process.pid, 'directory', folder, flush=True)
    app, win = psutil.Process(process.pid), None
    result = dict(file=str(exe), sha256=hashlib.sha256(exe.read_bytes()).hexdigest(),
                  passed=[], clean_exit=False)
    try:
        win = Window(app, exe, config, panes)
        exercise(win, env, result['passed'])
        send(app, win.hwnd, WM_CLOSE)
        require(process.wait(timeout=6) == 0, 'Unexpected close status')
        result['clean_exit'] = True
        print('OK normal close after all test jobs exited', flush=True)
    finally:
        if process.poll() is None:
            if win is not None:
                try:
                    if app.children(recursive=True):
                        win.command(ALL_STOP)
                        win.await_stopped([])
                    send(app, win.hwnd, WM_CLOSE)
                    process.wait(timeout=3)
                except Exception:
                    pass
            if process.poll() is None:
                # Only this test's explicitly launched executable and its own jobs.
                process.terminate()
                process.wait(timeout=5)
        (folder / 'smoke.json').write_text(json.dumps(result, indent=2), encoding='utf-8')


if __name__ == '__main__':
    if len(sys.argv) == 2:
        main(sys.argv[1])
    elif len(sys.argv) == 3:
        main(sys.argv[2], sys.argv[1])
    else:
        raise SystemExit(__doc__)
