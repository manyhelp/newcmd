"""Exercise --start in disposable profiles. Pass the path to the release EXE."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

import psutil
from native_perf import (WORK, ALL_STOP, WM_CLOSE, WM_COMMAND, main_window,
                         require, send, wait_for)

TASK = """import os, sys, time
from pathlib import Path
name = Path(__file__).stem
assert Path(__file__).parent.resolve() == Path.cwd()
assert sys.argv[1:] == [name, '参数 1']
assert os.environ['JOB_NAME'] == name and sys.flags.utf8_mode
Path(name + '.ok').write_text(str(os.getpid()))
time.sleep(45)
"""


def run(exe, root, auto, expected, *, via_venv=False):
    profile = exe.parent / 'workspaces.json'
    env = dict(os.environ, LOCALAPPDATA=str(root))
    cmd = [str(exe), '--start'] if auto else [str(exe)]
    proc = subprocess.Popen(cmd, cwd=root, env=env, creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        window = wait_for(app, lambda: main_window(app), 'private window')
        require(Path(app.exe()) == exe and exe.parent == root and Path(app.environ()['LOCALAPPDATA']) == root,
                'profile isolation')
        if not auto:
            # Persist a layout change and inspect the default BEFORE testing --start.
            send(app, window, WM_COMMAND, 1006)
            wait_for(app, lambda: profile.exists() and
                     json.loads(profile.read_text(encoding='utf-8'))['tabs'][0]['layout'] == 4,
                     'empty workspace saved')
            cfg = json.loads(profile.read_text(encoding='utf-8'))
            require(len(cfg['tabs']) == 1 and len(cfg['tabs'][0]['panes']) == 4
                    and all(not p['script'] and not p['cwd'] for p in cfg['tabs'][0]['panes']),
                    'unexpected built-in tasks')
        if expected:
            wait_for(app, lambda: all((root / (name + '.ok')).exists() for name in expected),
                     'all expected jobs')
        time.sleep(0.65)
        markers = {p.stem: int(p.read_text()) for p in root.glob('*.ok')}
        workers = app.children()
        require(set(markers) == expected and len(workers) == len(expected) == len(set(markers.values())),
                'unexpected launch count')
        # Some Windows venv interpreters are redirectors. Each configured
        # interpreter must own exactly one successful worker, even in that case.
        pids = set(markers.values())
        redirects = 0
        for worker in workers:
            if worker.pid in pids:
                continue
            children=worker.children()
            print("Checking redirector",worker.pid,worker.name(),
                  "venv",Path(worker.exe()) == root / '.venv' / 'Scripts' / 'python.exe',
                  [(p.name(),p.pid,p.pid in pids) for p in children],flush=True)
            actual=[p for p in children if p.name().casefold() != 'conhost.exe']
            require(via_venv and Path(worker.exe()) == root / '.venv' / 'Scripts' / 'python.exe'
                    and len(actual)==1 and actual[0].pid in pids,
                    'unexpected launch targets')
            redirects += 1
        if via_venv:
            print('Verified venv interpreter roots', len(workers), 'redirectors', redirects)
        jobs = app.children(recursive=True)
        if expected:
            send(app, window, WM_COMMAND, ALL_STOP)
            wait_for(app, lambda: not app.children() and not any(p.is_running() for p in jobs),
                     'stop only private tasks')
            time.sleep(0.4)
        require(not (root / 'NewCmd' / 'workspaces.json').exists(),
                'Unexpected legacy profile write')
        send(app, window, WM_CLOSE)
        require(proc.wait(timeout=6) == 0, 'clean exit')
        print('PASS', root.name, sorted(markers), flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)


def main(binary):
    base = WORK / ('native-config-' + str(time.time_ns()))
    base.mkdir()
    for name in ['first-open', 'no-config', 'custom']:
        root = base / name
        root.mkdir()
        exe = root / 'config-test.exe'
        shutil.copyfile(binary, exe)
        if name != 'custom':
            run(exe, root, name == 'no-config', set())
            continue

        def pane(job):
            (root / (job + '.py')).write_text(TASK, encoding='utf-8')
            return dict(id=job, name=job, python=sys.executable, script=job + '.py',
                        cwd=str(root), args=[job, '参数 1'], python_args=['-X', 'utf8'],
                        env={'JOB_NAME': job})

        other = dict(id='other', name='后台', layout=3,
                     panes=[pane('inactive'), dict(id='e1'), dict(id='e2'), dict(id='e3')])
        jobs = ['alpha', '中文', 'gamma']
        active = dict(id='demo', name='选中', layout=3,
                      panes=[pane(job) for job in jobs + ['fourth']])
        profile = exe.parent / 'workspaces.json'
        profile.write_text(json.dumps(dict(active='demo', tabs=[other, active], font_size=14)),
                           encoding='utf-8')
        run(exe, root, True, set(jobs))


if __name__ == '__main__':
    main(sys.argv[1])
