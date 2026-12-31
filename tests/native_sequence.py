"""python -B tests/native_sequence.py path/to/NewCmd.exe

Use private GUI copies and a random loopback HTTP port. The handler starts before
the upstream task, so the absence of early HTTP calls tests process ordering too.
"""
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
from threading import Event, Thread
import time

import psutil
import win32gui as gui

from native_layout import Window, setup
from native_perf import (ALL_START, ALL_STOP, LOG_IDS, WM_CLOSE, log_text,
                         main_window, require, send, wait_for)


WORKER = """import os, time
from pathlib import Path
assert Path.cwd() == Path(__file__).parent
name = Path(__file__).stem
stamp = Path(f'{name}-{os.getpid()}-{time.monotonic_ns()}.started')
stamp.touch()
print('READY', name, os.getpid(), flush=True)
time.sleep(60)
"""


class Probe(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path != '/ready?test=1':
            self.send_error(404)
            return
        mode = self.server.mode
        self.server.calls.append((mode, time.monotonic()))
        if mode == 'blocked':
            self.server.release.wait(4)
        code = 503 if mode == 'unavailable' else 200
        data = b'{"ok":true}' if mode == 'object' else b'[{"ok":true}]'
        try:
            self.send_response(code)
            self.send_header('Content-Type', 'application/json')
            self.send_header('Content-Length', str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError, ConnectionAbortedError):
            pass  # Cancellation may close an in-flight HTTP request.


@contextmanager
def endpoint(mode):
    with ThreadingHTTPServer(('127.0.0.1', 0), Probe) as api:
        api.mode, api.calls, api.release = mode, [], Event()
        api.url = f'http://127.0.0.1:{api.server_port}/ready?test=1'
        thread = Thread(target=api.serve_forever, args=(.05,), daemon=True)
        thread.start()
        try:
            yield api
        finally:
            api.release.set()
            api.shutdown()
            thread.join(2)


@contextmanager
def instance(binary, settings, *args):
    exe, profile, panes = setup(binary)
    for p, options in zip(panes, settings):
        script = Path(p['script'])
        require(script.parent == exe.parent, 'Unexpected worker location')
        script.write_text(WORKER, encoding='utf-8')
        p.update(options)
    tab = dict(id='jobs', name='启动顺序', layout=len(settings), panes=panes)
    profile.write_text(json.dumps(dict(active='jobs', tabs=[tab], font_size=14)),
                       encoding='utf-8')
    started = time.monotonic()
    proc = subprocess.Popen([str(exe), *args], cwd=exe.parent,
                            env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        win = Window(psutil.Process(proc.pid), exe, profile, panes)
        yield win, started
        win.command(ALL_STOP)
        wait_for(win.app, lambda: not win.app.children(recursive=True), 'workers stopped')
        # The OS removes the PIDs before the process host finishes draining its pipes.
        time.sleep(.35)
        send(win.app, win.main, WM_CLOSE)
        require(proc.wait(6) == 0, 'test copy did not close cleanly')
    finally:
        if proc.poll() is None:
            # The test copy's Job object reaps only its own worker tree.
            proc.terminate()
            proc.wait(6)


def responsive(win):
    begin = time.monotonic()
    require(main_window(win.app) == win.main, 'Lost private window')
    send(win.app, win.main, 0)  # WM_NULL, sent with a bounded timeout.
    require(time.monotonic() - begin < 1, 'UI blocked while waiting for a task')


def stamps(win):
    out = {}
    for marker in win.exe.parent.glob('*.started'):
        job, pid, nanos = marker.stem.split('-')
        require(job not in out, f'Repeated start of {job}')
        out[job] = (int(pid), int(nanos) / 1e9)
    return out


def ordered(binary):
    with endpoint('unavailable') as api:
        common = dict(auto_start=True, depends_on='slot3', ready_url=api.url,
                      ready_json_array=True, wait_timeout_secs=15)
        settings = [common, dict(common, start_delay_secs=1),
                    dict(auto_start=True, start_delay_secs=1),
                    dict(auto_start=True, start_delay_secs=1)]
        with instance(binary, settings) as (win, t0):
            for state in ('unavailable', 'object'):
                api.mode = state
                wait_for(win.app, lambda: any(m == state for m, _ in api.calls),
                         'HTTP probe ' + state, 7)
                responsive(win)
                time.sleep(.45)
                require(not {'slot0', 'slot1'}.intersection(stamps(win)),
                        'Downstream ran on 503 or non-array response')
            require(api.calls[0][1] - t0 >= .95, 'HTTP checked before upstream delay')
            wait_for(win.app, lambda: set(stamps(win)) == {'slot2', 'slot3'},
                     'independent task and upstream', 4)
            api.mode = 'ready'
            wait_for(win.app, lambda: len(stamps(win)) == 4, 'both dependents', 7)
            jobs = stamps(win)
            ready = min(t for m, t in api.calls if m == 'ready')
            require(jobs['slot2'][1] >= t0 + .95 and jobs['slot3'][1] >= t0 + .95,
                    'Startup delay ignored')
            require(jobs['slot0'][1] >= ready and jobs['slot1'][1] >= ready + .95,
                    'Delay must begin after HTTP readiness')
            require({p.pid for p in win.app.children()} == {p for p, _ in jobs.values()},
                    'Unexpected private worker PIDs')
            print('PASS reverse dependency order, HTTP 503 / 200 object / 200 array,',
                  'delays (seconds)', {k: round(t - t0, 3) for k, (_, t) in jobs.items()},
                  'first ready', round(ready - t0, 3), flush=True)


def cancelled(binary):
    with endpoint('blocked') as api:
        settings = [dict(ready_url=api.url, wait_timeout_secs=10), dict(start_delay_secs=2)]
        with instance(binary, settings, '--start') as (win, _):
            wait_for(win.app, lambda: api.calls, 'blocked HTTP request', 5)
            responsive(win)
            win.command(ALL_STOP)
            time.sleep(.2)
            api.mode = 'ready'
            api.release.set()
            time.sleep(2.2)
            responsive(win)
            require(not stamps(win) and not win.app.children(),
                    'Stopped job started after late HTTP success or delay')
            print('PASS --start, responsive during blocked GET, stop cancels HTTP and timer',
                  flush=True)


def cancelled_after_exit(binary):
    with instance(binary, [dict(start_delay_secs=1)]) as (win, _):
        script = Path(win.panes[0]['script'])
        script.write_text("""from pathlib import Path
folder = Path(__file__).parent
run = 1 + len(list(folder.glob('*.started')))
(folder / f'{run}.started').touch()
print(f'RUN-{run}', flush=True)
""", encoding='utf-8')

        def log():
            return log_text(win.app, gui.GetDlgItem(win.main, LOG_IDS[0]))

        win.command(ALL_START)
        wait_for(win.app, lambda: 'RUN-1' in log() and not win.app.children(), 'first exit')
        time.sleep(.35)  # Allow both output pipes to drain before the next start.
        win.command(ALL_START)
        wait_for(win.app, lambda: '延迟启动' in log(), 'second launch pending')
        win.command(ALL_STOP)
        wait_for(win.app, lambda: '已取消等待启动' in log(), 'delay cancelled')
        win.command(1009)
        wait_for(win.app, lambda: not main_window(win.app), 'tray hide')
        time.sleep(1.1)  # Past the cancelled launch deadline.
        send(win.app, win.main, 0x8000 + 17, 0, (1 << 16) | 0x400)
        wait_for(win.app, lambda: win.controls(1), 'tray restore')
        require('已取消等待启动' in log() and 'RUN-' not in log(), 'Old run replayed after cancel')
        win.command(ALL_START)
        wait_for(win.app, lambda: 'RUN-2' in log() and not win.app.children(), 'fresh run')
        require(log().split() == ['RUN-2'], 'Stale or duplicated output on rerun')
        print('PASS cancel after exit, tray restore and fresh rerun', flush=True)


def timed_out(binary):
    with endpoint('unavailable') as api:
        settings = [dict(ready_url=api.url, wait_timeout_secs=2)]
        with instance(binary, settings) as (win, _):
            require(not stamps(win) and not api.calls, 'Manual item auto-started')
            win.command(ALL_START)
            wait_for(win.app, lambda: api.calls, 'manual group probe', 4)
            responsive(win)
            time.sleep(2.1)
            wait_for(win.app, lambda: '超时' in log_text(
                win.app, gui.GetDlgItem(win.main, LOG_IDS[0])), 'timeout diagnostic', 5)
            api.mode = 'ready'
            time.sleep(1.2)
            responsive(win)
            require(not stamps(win) and not win.app.children(),
                    'Timed-out item started on a late success')
            print('PASS manual group, timeout diagnostic, no later restart', flush=True)


if __name__ == '__main__':
    ordered(sys.argv[1])
    cancelled(sys.argv[1])
    cancelled_after_exit(sys.argv[1])
    timed_out(sys.argv[1])
