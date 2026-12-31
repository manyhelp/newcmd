"""python -s work/native_perf.py <label> <path-to-native-exe>

Reproduce the perf.py four-pane timings in a fresh per-run LOCALAPPDATA.
The control channel only targets HWNDs owned by the exact child we launched.
Use a label starting with gdi- to disable Direct2D. Requires Windows, Python 3.9+, psutil, pywin32. No browser or debugger.
"""
import ctypes as C
from ctypes import wintypes as W
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import time
import tempfile

import psutil

# Run even the installed test suite outside the program and source directories.
WORK = Path(tempfile.mkdtemp(prefix='newcmd-tests-')).resolve()
print('Test artifacts:', WORK, flush=True)
FIXTURE = '''
import time, sys
from pathlib import Path
slot = Path(__file__).stem
gate = Path("go")
Path(slot + ".ready").touch()
while not gate.is_file():
    time.sleep(.05)
start = float(gate.read_text(encoding="ascii"))
for batch in range(400):
    time.sleep(max(0, start + batch * .05 - time.monotonic()))
    print("".join(f"{slot} {i:07d}  实时输出  sample data  0123456789abcdef  abcdef0123456789  tail\\n"
                  for i in range(batch * 60, batch * 60 + 60)), end="", flush=True)
print("FINISHED", slot, flush=True)
Path(slot + ".done").touch()
time.sleep(60)
'''

CLASS_NAME = 'NewCmd.Native.v2'
LOG_IDS = (2000, 2100, 2200, 2300)
WM_GETTEXT = 0x000D
WM_COMMAND = 0x0111
WM_CLOSE = 0x0010
ALL_START = 1003
ALL_STOP = 1004
USER = C.WinDLL('user32', use_last_error=True)
ENUM = C.WINFUNCTYPE(W.BOOL, W.HWND, W.LPARAM)


def bind(name, result, *args):
    fn = getattr(USER, name)
    fn.restype = result
    fn.argtypes = args
    return fn


enum_windows = bind('EnumWindows', W.BOOL, ENUM, W.LPARAM)
enum_children = bind('EnumChildWindows', W.BOOL, W.HWND, ENUM, W.LPARAM)
window_pid = bind('GetWindowThreadProcessId', W.DWORD, W.HWND, C.POINTER(W.DWORD))
window_class = bind('GetClassNameW', C.c_int, W.HWND, W.LPWSTR, C.c_int)
ctrl_id = bind('GetDlgCtrlID', C.c_int, W.HWND)
visible = bind('IsWindowVisible', W.BOOL, W.HWND)
iconic = bind('IsIconic', W.BOOL, W.HWND)
client_rect = bind('GetClientRect', W.BOOL, W.HWND, C.POINTER(W.RECT))
set_pos = bind('SetWindowPos', W.BOOL, W.HWND, W.HWND, C.c_int, C.c_int,
               C.c_int, C.c_int, W.UINT)
get_dpi = bind('GetDpiForWindow', W.UINT, W.HWND)
send_timeout = bind('SendMessageTimeoutW', C.c_ssize_t, W.HWND, W.UINT,
                    W.WPARAM, W.LPARAM, W.UINT, W.UINT, C.POINTER(C.c_size_t))


def require(ok, why):
    if not ok:
        raise RuntimeError(why)


def comparison_profiles(exe, spec):
    # The same isolated test data must be available to pre-2.4 executables.
    # Their LOCALAPPDATA is the disposable copy's directory.
    data = json.dumps(spec)
    portable = exe.parent / 'workspaces.json'
    legacy = exe.parent / 'NewCmd' / 'workspaces.json'
    legacy.parent.mkdir(exist_ok=True)
    portable.write_text(data, encoding='utf-8')
    legacy.write_text(data, encoding='utf-8')
    return portable


def setup(directory, binary):
    directory.mkdir()
    exe = directory / 'native-bench.exe'
    shutil.copyfile(binary, exe)
    panes = []
    for index in range(4):
        key = f'bench{index}'
        script = directory / (key + '.py')
        script.write_text(FIXTURE, encoding='utf-8')
        panes.append(dict(id=key, name=key, script=str(script), cwd=str(directory),
                          python=sys.executable, args=[], conda=False, compat=False))
    tab = dict(id='perf', name='NewCmd benchmark', layout=4, panes=panes)
    expected = dict(active='perf', tabs=[tab], font_size=14)
    config = comparison_profiles(exe, expected)
    return exe, config, expected


def wait_for(app, predicate, reason, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        require(app.is_running(), f'Isolated process exited while waiting for {reason}')
        item = predicate()
        if item:
            return item
        time.sleep(.13)
    raise TimeoutError(reason)


def owns(app, handle):
    pid = W.DWORD()
    return window_pid(handle, C.byref(pid)) and pid.value == app.pid


def main_window(app):
    found = []

    @ENUM
    def collect(hwnd, _):
        if owns(app, hwnd) and visible(hwnd):
            name = C.create_unicode_buffer(256)
            if window_class(hwnd, name, len(name)) and name.value == CLASS_NAME:
                found.append(hwnd)
        return True

    enum_windows(collect, 0)
    return found[0] if len(found) == 1 else None


def log_windows(app, hwnd):
    found = {}

    @ENUM
    def collect(child, _):
        key = ctrl_id(child)
        if key in LOG_IDS and owns(app, child) and visible(child):
            found[key] = child
        return True

    enum_children(hwnd, collect, 0)
    if len(found) == len(LOG_IDS):
        return [found[key] for key in LOG_IDS]
    return None


def send(app, hwnd, message, wparam=0, lparam=0):
    require(app.is_running() and owns(app, hwnd), 'Refusing non-benchmark window')
    result = C.c_size_t()
    # Abort instead of blocking the driver on an unresponsive UI.
    if not send_timeout(hwnd, message, wparam, lparam, 0x0002, 4000, C.byref(result)):
        raise RuntimeError(f'Window timeout: {message:#x} / {wparam} / {C.get_last_error()}')
    return result.value


def log_text(app, child):
    buffer = C.create_unicode_buffer(262144)
    send(app, child, WM_GETTEXT, len(buffer), C.addressof(buffer))
    return buffer.value


def check_isolation(app, hwnd, exe, config, expected):
    require(owns(app, hwnd) and main_window(app) == hwnd, 'Unexpected window')
    require(Path(app.exe()) == exe and Path(app.cwd()) == exe.parent, 'Unexpected binary or cwd')
    require(Path(app.environ()['LOCALAPPDATA']) == exe.parent, 'Unexpected LOCALAPPDATA')
    require(json.loads(config.read_text(encoding='utf-8')) == expected, 'Config changed')
    require(not app.children(), 'Unexpected child processes before start')
    logs = wait_for(app, lambda: log_windows(app, hwnd), 'Four visible log controls')
    for pane, child in zip(expected['tabs'][0]['panes'], logs):
        path = Path(pane['script'])
        require(path.parent == exe.parent and path.read_text(encoding='utf-8') == FIXTURE,
                'Fixture changed')
        require(path.name in log_text(app, child), f'Config not loaded for {pane["id"]}')


def viewport(app, hwnd, resize=False):
    require(owns(app, hwnd) and visible(hwnd) and not iconic(hwnd), 'Window not visible')
    rect = W.RECT()
    require(client_rect(hwnd, C.byref(rect)), 'GetClientRect failed')
    scale = get_dpi(hwnd) / 96
    target = round(1250 * scale), round(800 * scale)
    actual = rect.right, rect.bottom
    if resize and actual != target:
        outer = W.RECT()
        get_rect = bind('GetWindowRect', W.BOOL, W.HWND, C.POINTER(W.RECT))
        require(get_rect(hwnd, C.byref(outer)), 'GetWindowRect failed')
        width = outer.right - outer.left + target[0] - rect.right
        height = outer.bottom - outer.top + target[1] - rect.bottom
        require(set_pos(hwnd, None, 0, 0, width, height, 0x16), 'SetWindowPos failed')
        return viewport(app, hwnd)
    require(actual == target, f'Incomparable client size: {actual} vs {target}')
    return [1250, 800, scale, 'visible']


def workers(app, panes):
    children = app.children()
    print('test children:', [(pr.name(),pr.pid,pr.ppid()) for pr in children],flush=True)
    require(len(children) == 4, 'Expected exactly four worker processes')
    expected = {Path(p['script']) for p in panes}
    seen = set()
    for child in children:
        require(Path(child.exe()) == Path(sys.executable), 'Unexpected non-Python child')
        seen.update(expected.intersection(Path(a) for a in child.cmdline()))
    require(seen == expected, 'Unexpected worker commands')
    return sorted(child.pid for child in children)


def read_sample(app, hwnd, expected_children):
    viewport(app, hwnd)
    children = app.children()
    names = [p.name().lower() for p in children]
    require('msedgewebview2.exe' not in names, 'Unexpected WebView2 child')
    require(sorted(p.pid for p in children) == expected_children, 'Process tree changed')
    with app.oneshot():
        cpu = app.cpu_times()
        private = app.memory_info().private
    return time.monotonic(), cpu.user + cpu.system, private


def measure(app, hwnd, phase, seconds, children):
    import win32gui
    prop = bind('GetPropW', W.HANDLE, W.HWND, W.LPCWSTR)
    controls = [win32gui.GetDlgItem(hwnd, i) for i in LOG_IDS]
    frames = []
    samples = [read_sample(app, hwnd, children)]
    begin = samples[0][0]
    while time.monotonic() < begin + seconds:
        time.sleep(.5)
        samples.append(read_sample(app, hwnd, children))
        frames.append([prop(win, 'NewCmd.TailBackend') or 0 for win in controls])
    duration = samples[-1][0] - begin
    consumed = sum(max(0, b[1] - a[1]) for a, b in zip(samples, samples[1:]))
    memory = [s[2] / 2**20 for s in samples]
    report = dict(seconds=round(duration, 2), cpu_seconds=round(consumed, 3),
                  cpu_one_core_pct=round(100 * consumed / duration, 2),
                  mean_private_mib=round(statistics.mean(memory), 2),
                  peak_private_mib=round(max(memory), 2), processes=[1, 1])
    report['backend_counts'] = {name: sum(n == i for frame in frames for n in frame)
                               for i, name in enumerate(('native_text', 'gdi', 'direct2d'))}
    print(phase, json.dumps(report), flush=True)
    report['samples'] = [dict(elapsed=round(t - begin, 6), cumulative_cpu_seconds=cpu,
                              private_bytes=private) for t, cpu, private in samples]
    return report


def main(label, binary):
    require(label.replace('-', '').isalnum(), 'Invalid label')
    directory = WORK / f'perf-{label}-{time.time_ns()}'
    exe, config, expected = setup(directory, Path(binary))
    if label.startswith('gdi-'):
        expected['gpu_logs'] = False
        comparison_profiles(exe, expected)
    panes = expected['tabs'][0]['panes']
    result = dict(file=str(exe), sha256=hashlib.sha256(exe.read_bytes()).hexdigest(),
                  fixture_sha256=hashlib.sha256(FIXTURE.encode()).hexdigest())
    print('Benchmark', label, result, flush=True)
    env = dict(os.environ, LOCALAPPDATA=str(directory))
    env.pop('WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS', None)
    env.pop('WEBVIEW2_USER_DATA_FOLDER', None)
    process = subprocess.Popen([str(exe)], cwd=directory, env=env,
                               creationflags=subprocess.CREATE_NO_WINDOW)
    app = psutil.Process(process.pid)
    hwnd = None
    starting = False
    try:
        hwnd = wait_for(app, lambda: main_window(app), CLASS_NAME)
        result['viewport'] = viewport(app, hwnd, resize=True)
        print('Viewport', result['viewport'], 'PID', app.pid, flush=True)
        time.sleep(3)
        check_isolation(app, hwnd, exe, config, expected)
        result['idle'] = measure(app, hwnd, 'idle', 7, [])
        check_isolation(app, hwnd, exe, config, expected)
        import win32gui
        print('Window enabled',win32gui.IsWindowEnabled(hwnd),flush=True)
        starting = True
        send(app, hwnd, WM_COMMAND, ALL_START)
        try:
            wait_for(app, lambda: len(list(directory.glob('*.ready'))) == 4, 'Workers ready',timeout=23)
        except Exception:
            print('Window enabled',win32gui.IsWindowEnabled(hwnd))
            win32gui.EnumWindows(lambda h,_: print('test window',win32gui.GetWindowText(h)) if owns(app,h) and visible(h) else None,None)
            print('Tail',[log_text(app,h)[-190:] for h in log_windows(app,hwnd) or []])
            raise
        children = workers(app, panes)
        result['workers'] = children
        consoles=[p for p in app.children(recursive=True) if p.name().lower()=='conhost.exe']
        result['python_consoles']={'count':len(consoles),'private_mib':round(sum(p.memory_info().private for p in consoles)/2**20,2)}
        require(all(p.ppid() in children for p in consoles),'Unexpected main console')
        require(not any(p.name().lower()=='msedgewebview2.exe' for p in app.children(recursive=True)),'WebView2 present')
        time.sleep(2)
        result['quiet'] = measure(app, hwnd, 'quiet', 8, children)
        gate = directory / 'start.tmp'
        gate.write_text(str(time.monotonic() + .25), encoding='ascii')
        gate.rename(directory / 'go')
        time.sleep(4.25)
        result['load'] = measure(app, hwnd, 'load', 14, children)
        wait_for(app, lambda: len(list(directory.glob('*.done'))) == 4, 'Workers finished output')

        def completed():
            logs = log_windows(app, hwnd)
            if logs:
                texts = [log_text(app, child) for child in logs]
                if all('FINISHED ' + p['id'] in t for p, t in zip(panes, texts)):
                    return list(map(len, texts))

        result['verified'] = wait_for(app, completed, 'FINISHED markers in all four controls')
        result['webview2_children'] = 0
        require(workers(app, panes) == children, 'Worker PID drift')
        print('All 4 markers visible', result['verified'], flush=True)
        time.sleep(2)
        result['after_burst_private_mib']=round(app.memory_info().private/2**20,2)
        print('Consoles',result['python_consoles'],'NewCmd after burst',result['after_burst_private_mib'],flush=True)
    finally:
        if process.poll() is None:
            try:
                if hwnd:
                    if starting:
                        send(app, hwnd, WM_COMMAND, ALL_STOP)
                        wait_for(app, lambda: not app.children(recursive=True), 'Stopped workers')
                        time.sleep(.4)
                    send(app, hwnd, WM_CLOSE)
                    process.wait(timeout=6)
            finally:
                if process.poll() is None:
                    # Only our Popen handle. Its private job objects own its fixtures.
                    process.terminate()
                    process.wait(timeout=5)
    require(process.returncode == 0, f'Unexpected exit {process.returncode}')
    result['clean_exit'] = True
    path = directory / 'result.json'
    path.write_text(json.dumps(result, indent=2), encoding='utf-8')
    print('Saved', path, flush=True)


if __name__ == '__main__':
    main(*sys.argv[1:])
