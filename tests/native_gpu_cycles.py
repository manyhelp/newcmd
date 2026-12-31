"""python -B tests/native_gpu_cycles.py path/to/NewCmd.exe

Exercise four GPU release cycles in a private portable workspace.
Only the test host is sampled, never the workers or a running service.
"""
import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

import psutil
import win32gui as gui

from native_perf import (ALL_START, ALL_STOP, CLASS_NAME, LOG_IDS, WM_CLOSE, WM_COMMAND,
                         WORK, log_text, main_window, owns, require, send, viewport,
                         visible, wait_for)
from native_tray import EVENT, GET_PROP, TASK, gpu_info


def run(binary):
    require(not gui.FindWindow(CLASS_NAME, None), 'Another instance is already running')
    root = WORK / 'gpu-cycles'
    root.mkdir()
    exe = root / 'cycles-test.exe'
    shutil.copyfile(binary, exe)
    scripts = [root / f'work{i}.py' for i in range(3)]
    panes = []
    for script in scripts:
        script.write_text(TASK, encoding='utf-8')
        panes.append(dict(id=script.stem, name=script.stem, python=sys.executable,
                          script=str(script), cwd=str(root),
                          python_args=['-I', '-S', '-B', '-X', 'utf8']))
    tab = dict(name='托盘循环', id='cycles', layout=3, panes=panes + [dict(id='empty')])
    cfg = dict(active='cycles', tabs=[tab], font_size=14, gpu_logs=True, close_to_tray=False)
    profile = root / 'workspaces.json'
    profile.write_text(json.dumps(cfg), encoding='utf-8')
    result = root / 'cycles.json'
    report = dict(sha256=hashlib.sha256(exe.read_bytes()).hexdigest(), cycles=[])
    proc = subprocess.Popen([str(exe)], cwd=root, env=dict(os.environ, LOCALAPPDATA=str(root)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        h = wait_for(app, lambda: main_window(app), 'private host')
        require(Path(app.exe()) == exe and Path(app.cwd()) == root and
                Path(app.environ()['LOCALAPPDATA']) == root and not app.children() and
                json.loads(profile.read_text(encoding='utf-8')) == cfg and
                all(p.read_text(encoding='utf-8') == TASK for p in scripts), 'Isolation failed')
        report['viewport'] = viewport(app, h, True)

        def controls():
            handles = []
            gui.EnumChildWindows(h, lambda w, _: handles.append(w) if owns(app, w) else None, None)
            return handles

        def modes():
            logs = {gui.GetDlgCtrlID(w): w for w in controls() if visible(w)}
            return [GET_PROP(logs[k], 'NewCmd.TailBackend') or 0 if k in logs else 0
                    for k in LOG_IDS[:3]]

        def counts():
            # TASK rewrites each file every ten batches. Retry during truncation.
            try:
                return [int(p.with_suffix('.count').read_text()) for p in scripts]
            except (OSError, ValueError):
                return None

        def sample(start, cpu):
            send(app, h, 0)
            elapsed = time.perf_counter() - start
            end = app.cpu_times()
            mem = app.memory_info()
            used = end.user + end.system - cpu.user - cpu.system
            item = dict(seconds=round(elapsed, 3), cpu_one_core_pct=round(used * 100 / elapsed, 3),
                        private_mib=round(mem.private / 2**20, 3),
                        working_set_mib=round(mem.rss / 2**20, 3),
                        gpu_dedicated_shared_mib=gpu_info(app.pid), child_windows=len(controls()))
            try:
                dlls = {'d2d1.dll', 'dwrite.dll', 'd3d11.dll'}
                item['mapped_graphics_dlls'] = sorted(dlls.intersection(
                    Path(m.path).name.lower() for m in app.memory_maps()))
            except (psutil.AccessDenied, OSError, NotImplementedError):
                item['mapped_graphics_dlls'] = None
            require(set(app.children()) == workers and all(p.is_running() for p in workers),
                    'Worker identity changed')
            item['batches'] = wait_for(app, counts, 'worker counters')
            return item

        send(app, h, WM_COMMAND, ALL_START)
        wait_for(app, lambda: len(app.children()) == 3, 'three workers')
        workers = set(app.children())
        require(len(workers) == 3 and all(Path(p.exe()) == Path(sys.executable) and
                Path(p.cwd()) == root for p in workers) and
                {Path(arg) for p in workers for arg in p.cmdline() if Path(arg) in scripts}
                == set(scripts), 'Unexpected workers')
        report['worker_pids'] = sorted(p.pid for p in workers)
        (root / 'output').touch()
        wait_for(app, counts, 'all streams active')
        for cycle in range(1, 5):
            wait_for(app, lambda: visible(h) and modes() == [2, 2, 2], 'three GPU targets')
            start, cpu = time.perf_counter(), app.cpu_times()
            time.sleep(1.5)
            front = sample(start, cpu)
            front['modes'] = modes()
            require(front['modes'] == [2, 2, 2], 'GPU fallback')
            send(app, h, WM_COMMAND, 1009)
            wait_for(app, lambda: not visible(h) and not controls(), 'tray release')
            start, cpu = time.perf_counter(), app.cpu_times()
            time.sleep(2.5)
            tray = sample(start, cpu)
            require(not visible(h) and not tray['child_windows'], 'Tray retained controls')
            require(all(y > x for x, y in zip(front['batches'], tray['batches'])),
                    'Output stalled in tray')
            record = dict(cycle=cycle, visible=front, tray=tray)
            report['cycles'].append(record)
            result.write_text(json.dumps(report, indent=2), encoding='utf-8')
            print(record, flush=True)
            send(app, h, EVENT, 0, (1 << 16) | 0x400)
            wait_for(app, lambda: visible(h) and len(controls()) == 9, 'restore panes')

        (root / 'quiet').touch()
        logs = {gui.GetDlgCtrlID(w): w for w in controls() if visible(w)}
        wait_for(app, lambda: all('END ' + p.stem in log_text(app, logs[k])
                                 for p, k in zip(scripts, LOG_IDS)), 'final stream markers')
        send(app, h, WM_COMMAND, ALL_STOP)
        wait_for(app, lambda: not app.children(), 'workers stopped')
        time.sleep(.4)
        send(app, h, WM_CLOSE)
        require(proc.wait(timeout=6) == 0, 'Unclean exit')
        report['complete'] = True
        result.write_text(json.dumps(report, indent=2), encoding='utf-8')
        print('PASS four GPU cycles, continuous output, clean exit', flush=True)
        print('SAVED', result, flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
