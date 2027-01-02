"""python -B tests/native_monitor.py path/to/NewCmd.exe

Private Windows GUI copies, generated workers and ephemeral loopback endpoints.
Never send global input, connect to real services or terminate a process by name.
"""
from contextlib import ExitStack, contextmanager
import ctypes as C
import json
import os
from pathlib import Path
import shutil
import socket
import subprocess
import sys
import tempfile
import time

import psutil
import win32con as wc
import win32gui as gui

from native_perf import ALL_STOP, LOG_IDS, WORK, require, send, visible, wait_for
from native_rapid import CMD
from native_schedule import UI, free_namespace
from native_sequence import endpoint


WORKER = """import os, time
from pathlib import Path
root = Path(__file__).parent
assert Path.cwd() == root
key = Path(__file__).stem
(root / f'{key}.{os.getpid()}.{time.monotonic_ns()}.started').touch()
deadline = time.monotonic() + 40
while time.monotonic() < deadline:
    if (root / f'{key}.finish').exists() or (root / 'cleanup').exists():
        (root / f'{key}.{os.getpid()}.finished').touch()
        break
    time.sleep(.05)
"""

# Explicitly redirect all three handles. The child must outlive its launcher
# because of the monitor, not because NewCmd is still draining an inherited pipe.
# Hold the shell until the driver has captured both real process identities.
BATCH = """@echo off
start "" /b "%FIXTURE_PY%" -I -S -B "%~dp0service.py" <nul >nul 2>&1
set /p "release="
exit /b 0
"""


class Session(UI):
    def __init__(self, app, cls, root):
        super().__init__(app, cls)
        self.root = root
        self.workers = []
        self.seen = set()

    def command(self, key):
        send(self.app, self.main, CMD, key)

    def start(self, slot):
        self.command(LOG_IDS[slot] + 13)

    def markers(self, key):
        return list(self.root.glob(f'{key}.*.started'))

    def worker(self, key, count=1):
        def find():
            files = self.markers(key)
            require(len(files) <= count, f'Duplicate {key} launch')
            if len(files) == count:
                marker, = set(files) - self.seen
                process = psutil.Process(int(marker.name.split('.')[1]))
                require(str(self.root / f'{key}.py') in process.cmdline(), 'Wrong test script')
                self.seen.add(marker)
                return process

        process = wait_for(self.app, find, f'{key} start #{count}', 7)
        self.workers.append(process)
        return process

    def release_shell(self, child):
        shell = child.parent()
        require(shell and shell.name().lower() == 'cmd.exe' and shell.parent() == self.app,
                'Expected a direct BAT child in the private instance')
        field = self.item(self.main, LOG_IDS[0] + 1)
        wait_for(self.app, lambda: gui.IsWindowEnabled(field), 'live shell stdin', 4)
        text = C.create_unicode_buffer('exit')
        send(self.app, field, wc.WM_SETTEXT, 0, C.addressof(text))
        self.command(LOG_IDS[0] + 3)
        wait_for(self.app, lambda: not shell.is_running(), 'BAT exit', 4)

    def tray(self):
        self.command(1009)
        wait_for(self.app, lambda: not visible(self.main), 'tray entry', 3)

    def restore(self):
        send(self.app, self.main, 0x8000 + 17, 0, (1 << 16) | 0x400)
        wait_for(self.app, lambda: visible(self.main), 'tray restore', 3)

    def stop_service(self, service, *survivors):
        self.command(LOG_IDS[0] + 12)
        wait_for(self.app, lambda: not service.is_running(), 'job termination', 5)
        require(all(p.is_running() for p in survivors), 'Stop affected another task')
        send(self.app, self.main, wc.WM_NULL)


@contextmanager
def session(binary, mode, target='', batch='', timeout=6):
    root = Path(tempfile.mkdtemp(prefix=mode + '-', dir=WORK))
    exe = root / 'monitor-test.exe'
    shutil.copyfile(binary, exe)
    cls = free_namespace(exe)
    panes = []
    for key in ('service', 'first', 'second', 'sentinel'):
        script = root / f'{key}.py'
        script.write_text(WORKER, encoding='utf8')
        pane = dict(id=key, name=key, script=str(script), cwd=str(root),
                    python=sys.executable, python_args=['-I', '-S', '-B'])
        if key in ('first', 'second'):
            pane.update(depends_on='service', wait_timeout_secs=15)
        panes.append(pane)
    if batch:
        wrapper = root / 'start service.bat'
        wrapper.write_text(batch, encoding='ascii')
        panes[0].update(kind='batch', python='', python_args=[], script=str(wrapper),
                        env={'FIXTURE_PY': sys.executable})
    # Missing fields exercise the original 2.12.x default, including cleanup.
    if mode != 'main':
        panes[0].update(monitor_mode=mode, monitor_target=target,
                        monitor_interval_secs=1, monitor_timeout_secs=timeout)
    tab = dict(id='test', name=mode, layout=4, panes=panes)
    cfg = dict(active='test', tabs=[tab], font_size=14, close_to_tray=False)
    profile = root / 'workspaces.json'
    profile.write_text(json.dumps(cfg), encoding='utf8')
    proc = subprocess.Popen([str(exe)], cwd=root, env=dict(os.environ, LOCALAPPDATA=str(root)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        win = Session(app, cls, root)
        require(Path(app.exe()) == exe and Path(app.cwd()) == root and not app.children()
                and Path(app.environ()['LOCALAPPDATA']) == root
                and json.loads(profile.read_text(encoding='utf8')) == cfg, 'Isolation failed')
        win.start(3)
        sentinel = win.worker('sentinel')
        yield win, sentinel
        require(sentinel.is_running() and len(win.markers('sentinel')) == 1,
                'Unrelated same-name process changed')
        win.command(ALL_STOP)
        # psutil.children() alone misses descendants of an exited BAT shell.
        wait_for(app, lambda: not any(p.is_running() for p in win.workers)
                 and not app.children(recursive=True), 'complete cleanup', 6)
        time.sleep(.35)
        send(app, win.main, wc.WM_CLOSE)
        require(proc.wait(6) == 0, 'Unclean test exit')
    finally:
        (root / 'cleanup').touch()
        if proc.poll() is None:
            proc.terminate()
            proc.wait(6)


def launcher(binary, mode):
    target = Path(sys.executable).name if mode == 'exe' else ''
    with session(binary, mode, target, batch=BATCH) as (win, sentinel):
        win.start(0)
        child = win.worker('service')
        win.release_shell(child)
        if mode == 'main':
            wait_for(win.app, lambda: not child.is_running(), 'default child cleanup', 5)
        else:
            win.tray()
            time.sleep(1.3)
            require(child.is_running(), 'BAT exit reaped a monitored child')
            win.restore()
            win.start(1)
            first = win.worker('first')
            if mode == 'tree':
                finish = win.root / 'service.finish'
                finish.touch()
                wait_for(win.app, lambda: not child.is_running(), 'natural child exit', 4)
                require((win.root / f'service.{child.pid}.finished').is_file(),
                        'The worker was killed instead of exiting normally')
                finish.unlink()
                # A new launch must be accepted only once the previous tree has ended.
                time.sleep(1.4)
                win.start(0)
                child = win.worker('service', 2)
                win.release_shell(child)
            win.stop_service(child, sentinel, first)
    print('PASS', mode, 'BAT launcher exit, child lifetime, cleanup', flush=True)


def unrelated_exe(binary):
    # The sentinel has the requested executable name but is in another Job.
    # The only process in the monitored Job is a waiting cmd.exe.
    batch = '@echo off\nset /p "release="\nexit /b 0\n'
    with session(binary, 'exe', Path(sys.executable).name, batch) as (win, sentinel):
        win.start(0)
        shell = wait_for(win.app, lambda: next((p for p in win.app.children()
                         if p.name().lower() == 'cmd.exe'), None), 'waiting BAT', 4)
        win.start(1)
        time.sleep(1.3)
        require(shell.is_running() and not win.markers('first'),
                'Unrelated same-name worker satisfied the EXE monitor')
        win.stop_service(shell, sentinel)
    print('PASS EXE scope and stop while waiting for a target', flush=True)


EMPTY_BATCH = '@echo off\n>>attempts.txt echo launched\nexit /b 0\n'


def launch_empty(win, sentinel, attempt):
    # A finished BAT and no remaining child give an unambiguous handoff point.
    log = win.root / 'attempts.txt'
    win.start(0)
    wait_for(win.app, lambda: log.is_file() and sentinel.is_running()
             and set(win.app.children()) == set(win.workers)
             and len(log.read_text(encoding='ascii').splitlines()) == attempt,
             f'launcher #{attempt} exited, Job empty', 4)


@contextmanager
def external_worker(image):
    # A private copy of sort.exe sleeps on our stdin pipe until EOF. Its parent
    # is this driver, and its lifetime is independent of all NewCmd Job objects.
    proc = subprocess.Popen([str(image)], cwd=image.parent, stdin=subprocess.PIPE,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        p = psutil.Process(proc.pid)
        require(p.ppid() == os.getpid() and Path(p.exe()) == image, 'Wrong external fixture')
        yield proc
    finally:
        proc.stdin.close()
        try:
            proc.wait(3)
        except subprocess.TimeoutExpired:
            proc.terminate()  # Only the handle returned by this fixture's Popen.
            proc.wait(3)


def external_exe(binary):
    directory = Path(tempfile.mkdtemp(prefix='external-', dir=WORK))
    target = directory / (directory.name + '.exe')
    other = directory / 'other' / target.name
    other.parent.mkdir()
    for image in (target, other):
        shutil.copyfile(Path(os.environ['SystemRoot']) / 'System32' / 'sort.exe', image)
    with ExitStack() as helpers:
        old = helpers.enter_context(external_worker(target))
        with session(binary, 'exe', str(target), EMPTY_BATCH) as (win, sentinel):
            launch_empty(win, sentinel, 1)
            win.start(1)
            wrong = helpers.enter_context(external_worker(other))
            time.sleep(2.3)  # Include a full external discovery retry.
            require(old.poll() is None and wrong.poll() is None and not win.markers('first'),
                    'Attached to an older process or a different path with the same name')
            current = helpers.enter_context(external_worker(target))
            first = win.worker('first')
            win.command(LOG_IDS[0] + 12)
            time.sleep(.3)
            win.start(2)
            time.sleep(.6)
            require(first.is_running() and not win.markers('second'),
                    'Stop failed to detach the observer or affected the first dependent')
            launch_empty(win, sentinel, 2)
            with external_worker(target):
                win.worker('second')
            # A naturally exiting external target must also release the slot.
            time.sleep(.6)
            launch_empty(win, sentinel, 3)
        require(all(p.poll() is None for p in (old, wrong, current)),
                'Explicit stop or application exit terminated an external worker')
    print('PASS EXE path, creation time, external handoff, detach and natural exit', flush=True)


def empty_timeout(binary):
    with session(binary, 'exe', 'absent.exe', EMPTY_BATCH, timeout=1) as (win, sentinel):
        launch_empty(win, sentinel, 1)
        win.start(1)
        win.start(0)
        time.sleep(.3)
        log = win.root / 'attempts.txt'
        require(len(log.read_text(encoding='ascii').splitlines()) == 1,
                'Second launch allowed while waiting for a target')
        time.sleep(1.2)
        launch_empty(win, sentinel, 2)
        require(not win.markers('first'), 'Timeout released an unmet dependency')
    print('PASS empty Job timeout, duplicate prevention and relaunch', flush=True)


def tcp(binary):
    with socket.socket() as server:
        server.bind(('127.0.0.1', 0))  # Reserve the port but do not accept yet.
        server.settimeout(6)
        with session(binary, 'tcp', f'127.0.0.1:{server.getsockname()[1]}') as (win, sentinel):
            win.start(0)
            service = win.worker('service')
            win.start(1)
            time.sleep(1.3)
            require(not win.markers('first'), 'TCP dependency released before listen')
            win.tray()
            server.listen()
            server.accept()[0].close()
            first = win.worker('first')
            win.restore()
            win.stop_service(service, sentinel, first)
            require(server.getsockopt(socket.SOL_SOCKET, socket.SO_ACCEPTCONN),
                    'External TCP endpoint interrupted')
    print('PASS TCP gating, tray probe and independent endpoint', flush=True)


def http(binary):
    with endpoint('unavailable') as api, session(binary, 'http', api.url) as (win, sentinel):
        win.start(0)
        service = win.worker('service')
        win.start(1)
        wait_for(win.app, lambda: len(api.calls) >= 2, 'initial HTTP failures', 5)
        require(not win.markers('first'), 'HTTP dependency released on 503')
        api.mode = 'ready'
        first = win.worker('first')
        api.mode = 'unavailable'
        start = len(api.calls)
        win.tray()
        wait_for(win.app, lambda: sum(m == 'unavailable' for m, _ in api.calls[start:]) >= 4,
                 'repeated HTTP failures in tray', 8)
        win.restore()
        require(service.is_running() and first.is_running(), 'Probe failure terminated a job')
        win.start(2)
        time.sleep(.7)
        require(not win.markers('second'), 'Dependency released while unhealthy')
        api.mode = 'ready'
        second = win.worker('second')
        require(service.is_running() and len(win.markers('service')) == 1,
                'Recovery replaced the live service')
        win.stop_service(service, sentinel, first, second)
        time.sleep(.25)
        count = len(api.calls)
        time.sleep(1.3)
        require(len(api.calls) == count, 'Probe leaked after explicit stop')
    print('PASS HTTP gating, failure, recovery, no probes after stop', flush=True)


def repeated_http(binary):
    # Exercise teardown of the *last* monitor, where a session per request
    # used to accumulate one Windows event handle on almost every cycle.
    with endpoint('ready') as api, session(binary, 'http', api.url) as (win, sentinel):
        counts = []
        for n in range(1, 33):
            before = len(api.calls)
            win.start(0)
            worker = win.worker('service', n)
            wait_for(win.app, lambda: len(api.calls) > before, 'first HTTP check', 4)
            win.stop_service(worker, sentinel)
            time.sleep(.12)
            counts.append(win.app.num_handles())
        require(min(counts[-4:]) <= max(counts[6:10])+12,
                f'Sustained HTTP handle growth after warmup: {counts}')
        print('PASS 32 HTTP launches, handle counts after stop', counts, flush=True)


def late_reply(binary):
    # A healthy response belonging to the old launcher must never release
    # a dependency waiting on its replacement.
    with endpoint('blocked') as api, session(binary, 'http', api.url) as (win, sentinel):
        win.start(0)
        service = win.worker('service')
        wait_for(win.app, lambda: api.calls, 'blocked first request', 5)
        begin = time.monotonic()
        win.stop_service(service, sentinel)
        require(time.monotonic() - begin < 1, 'Stop waited on a network worker')
        api.mode = 'unavailable'
        time.sleep(.2)
        win.start(0)
        service = win.worker('service', 2)
        win.start(1)
        wait_for(win.app, lambda: any(m == 'unavailable' for m, _ in api.calls),
                 'replacement check', 4)
        api.release.set()
        time.sleep(1.25)
        require(not win.markers('first'), 'Stale success released replacement dependency')
        api.mode = 'ready'
        first = win.worker('first')
        win.stop_service(service, sentinel, first)
    print('PASS stop during blocked HTTP and stale result after replacement', flush=True)


if __name__ == '__main__':
    image = Path(sys.argv[1]).resolve(strict=True)
    for name in ('main', 'tree', 'exe'):
        launcher(image, name)
    unrelated_exe(image)
    external_exe(image)
    empty_timeout(image)
    tcp(image)
    http(image)
    late_reply(image)
    repeated_http(image)
