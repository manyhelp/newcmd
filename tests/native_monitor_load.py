"""python -B tests/native_monitor_load.py path/to/NewCmd.exe [--cycles 2]

Measure only the disposable NewCmd process. Five four-pane tabs, a separate
ephemeral loopback endpoint per network monitor, no global input or real jobs.
"""
import argparse
from contextlib import ExitStack, contextmanager
import json
import os
from pathlib import Path
import shutil
from socketserver import BaseRequestHandler, TCPServer
import statistics
import subprocess
import sys
from threading import Thread
import time

import psutil
import win32con as wc

from native_monitor import Session
from native_perf import ALL_START, ALL_STOP, WORK, require, send, visible, wait_for
from native_schedule import free_namespace
from native_sequence import endpoint


TABS = 5
INTERVAL = 5
WINDOW = 11
WORKER = """import os, time
from pathlib import Path
assert Path.cwd() == Path(__file__).parent
key = Path(__file__).stem
Path(f'{key}.{os.getpid()}.{time.monotonic_ns()}.started').touch()
for _ in range(70):
    if os.path.exists('cleanup'):
        break
    time.sleep(1)
"""
BATCH = """@echo off
start "" /b "%FIXTURE_PY%" -I -S -B "%~dp0{key}.py" <nul >nul 2>&1
exit /b 0
"""


class Accept(BaseRequestHandler):
    def handle(self):
        self.server.calls.append(time.monotonic())


@contextmanager
def tcp_endpoint():
    with TCPServer(('127.0.0.1', 0), Accept) as server:
        server.calls = []
        thread = Thread(target=server.serve_forever, args=(.05,), daemon=True)
        thread.start()
        try:
            yield server
        finally:
            server.shutdown()
            thread.join(2)


def setup(root, stack):
    tabs, probes = [], {}
    for i in range(TABS):
        panes = []
        for mode in ('tree', 'exe', 'tcp', 'http'):
            key = f'{mode}{i}'
            script = root / f'{key}.py'
            script.write_text(WORKER, encoding='utf8')
            pane = dict(id=key, name=key, cwd=str(root), monitor_mode=mode,
                        monitor_interval_secs=INTERVAL, monitor_timeout_secs=15,
                        check_external=False)
            if mode in ('tree', 'exe'):
                wrapper = root / f'{key}.bat'
                wrapper.write_text(BATCH.format(key=key), encoding='ascii')
                pane.update(kind='batch', script=str(wrapper), env={'FIXTURE_PY': sys.executable})
                if mode == 'exe':
                    pane.update(monitor_target=Path(sys.executable).name)
            else:
                # A network worker starting also proves that its prerequisite
                # reached Ready. In EXE mode the BAT itself cannot match.
                if mode == 'tcp':
                    server = stack.enter_context(tcp_endpoint())
                    target, upstream = f'127.0.0.1:{server.server_address[1]}', f'tree{i}'
                else:
                    server = stack.enter_context(endpoint('ready'))
                    target, upstream = server.url, f'exe{i}'
                probes[key] = server.calls
                pane.update(script=str(script), python=sys.executable, python_args=['-I', '-S', '-B'],
                            monitor_target=target, depends_on=upstream, wait_timeout_secs=15)
            panes.append(pane)
        tabs.append(dict(id=f'tab{i}', name=f'监控测试 {i+1}', layout=4, panes=panes))
    config = dict(active='tab0', font_size=14, tabs=tabs, close_to_tray=False)
    (root / 'workspaces.json').write_text(json.dumps(config), encoding='utf8')
    return config, probes


def snapshot(app):
    mem = app.memory_info()
    return dict(private_bytes=mem.private, working_set_bytes=mem.rss,
                threads=app.num_threads(), handles=app.num_handles())


def counts(probes):
    return {key: len(calls) for key, calls in probes.items()}


def measure(win, probes):
    app = win.app
    before = counts(probes)
    send(app, win.main, wc.WM_NULL)
    start = time.monotonic()
    cpu = sum(app.cpu_times()[:2])
    samples = []
    for i in range(WINDOW * 2 + 1):
        time.sleep(max(0, start + i / 2 - time.monotonic()))
        require(not visible(win.main), 'Test window left the tray')
        samples.append(snapshot(app))
    used = sum(app.cpu_times()[:2]) - cpu
    elapsed = time.monotonic() - start
    send(app, win.main, wc.WM_NULL)
    delta = {key: len(calls) - before[key] for key, calls in probes.items()}
    require(min(delta.values()) >= 1, f'Missing periodic probe: {delta}')
    medians = {k: statistics.median(s[k] for s in samples) for k in samples[0]}
    return dict(seconds=round(elapsed, 3), cpu_seconds=round(used, 6),
                one_core_pct=round(100 * used / elapsed, 4),
                system_pct=round(100 * used / elapsed / (psutil.cpu_count() or 1), 5),
                samples=len(samples), median=medians, probes=delta)


def all_tabs(win, command):
    for index in range(TABS):
        win.command(1100 + index)
        win.command(command)


def cycle(win, config, probes, number):
    before = counts(probes)
    win.restore()
    all_tabs(win, ALL_START)
    win.tray()
    workers = {p['id']: win.worker(p['id'], number)
               for tab in config['tabs'] for p in tab['panes']}
    wait_for(win.app, lambda: all(len(calls) > before[k] for k, calls in probes.items()),
             'all initial probes', 7)
    direct = {workers[k].pid for k in probes}
    wait_for(win.app, lambda: {p.pid for p in win.app.children()} == direct,
             'all BAT launchers exited', 5)
    require(len({p.pid for p in workers.values()}) == 4 * TABS and
            all(Path(p.cwd()) == win.root and Path(p.exe()) == Path(sys.executable)
                for p in workers.values()), 'Unexpected worker identity')
    time.sleep(1)
    active = measure(win, probes)
    require(all(p.is_running() and len(win.markers(k)) == number for k, p in workers.items()),
            'Worker lost or replaced in tray')
    win.restore()
    all_tabs(win, ALL_STOP)
    win.tray()
    # Parent-child enumeration alone misses the workers of the exited BATs.
    wait_for(win.app, lambda: not any(p.is_running() for p in workers.values())
             and not win.app.children(recursive=True), 'all direct and handed-off jobs stopped', 6)
    time.sleep(1)
    stopped = snapshot(win.app)
    require(stopped['handles'] < active['median']['handles']
            and stopped['threads'] <= active['median']['threads'],
            f'Monitor resources did not decline: {active}, {stopped}')
    report = dict(cycle=number, active=active, stopped=stopped)
    print(json.dumps(report), flush=True)
    return report


def run(binary, cycles):
    root = WORK / 'monitor-load'
    root.mkdir()
    exe = root / 'load-test.exe'
    shutil.copyfile(binary, exe)
    require(psutil.virtual_memory().available > 512 * 2**20, 'Insufficient test headroom')
    with ExitStack() as stack:
        config, probes = setup(root, stack)
        cls = free_namespace(exe)
        proc = subprocess.Popen([str(exe), '--tray'], cwd=root,
                                env=dict(os.environ, LOCALAPPDATA=str(root)),
                                creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            app = psutil.Process(proc.pid)
            win = Session(app, cls, root)
            require(Path(app.exe()) == exe and Path(app.cwd()) == root and not app.children()
                    and Path(app.environ()['LOCALAPPDATA']) == root
                    and json.loads((root / 'workspaces.json').read_text(encoding='utf8')) == config,
                    'Isolation failed')
            time.sleep(.6)
            require(not visible(win.main), 'Expected cold tray start')
            report = dict(tabs=TABS, tasks=4 * TABS, handoffs=2 * TABS, interval=INTERVAL,
                          logical_cpus=psutil.cpu_count(), baseline=snapshot(app), cycles=[])
            for n in range(1, cycles + 1):
                report['cycles'].append(cycle(win, config, probes, n))
            before = counts(probes)
            time.sleep(INTERVAL + .5)
            require(counts(probes) == before and not app.children(recursive=True)
                    and not any(p.is_running() for p in win.workers), 'Activity after stop')
            report['recovered'] = snapshot(app)
            send(app, win.main, wc.WM_CLOSE)
            require(proc.wait(6) == 0, 'Unclean exit')
            path = root / 'monitor-load.json'
            path.write_text(json.dumps(report, indent=2), encoding='utf8')
            print('PASS all jobs stopped, probes idle, clean exit', report['recovered'], path,
                  flush=True)
        finally:
            (root / 'cleanup').touch()
            if proc.poll() is None:
                proc.terminate()
                proc.wait(6)


if __name__ == '__main__':
    parser = argparse.ArgumentParser()
    parser.add_argument('exe', type=Path)
    parser.add_argument('--cycles', type=int, choices=range(1, 4), default=2)
    args = parser.parse_args()
    run(args.exe.resolve(strict=True), args.cycles)
