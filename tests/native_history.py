"""Run with python -B tests/native_history.py NewCmd.exe on a Windows desktop.

Only the test process and its four generated workers are addressed. Marker
lines allow the native filter to inspect retained text without the clipboard.
"""
import ctypes as C
import hashlib
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui
from native_perf import (ALL_START, ALL_STOP, LOG_IDS, WM_CLOSE, WM_COMMAND,
                         WORK, log_text, log_windows, main_window, owns, require,
                         send, visible, wait_for, workers)

TASK = r'''
import time
from pathlib import Path
slot = Path(__file__).stem
def gate(name):
    end = time.monotonic() + 120
    while not Path(name).exists():
        if time.monotonic() > end:
            raise TimeoutError(name)
        time.sleep(.03)

Path(slot + '.ready').touch()
gate('flood')
for batch in range(120):
    print(''.join(f'\x1b[32m{slot} {n:06d}\x1b[0m 快速输出 {n:08x} 0123456789abcdef\n'
                  for n in range(batch * 250, batch * 250 + 250)), end='', flush=True)
    time.sleep(.015)
print('FLOOD_END', slot, flush=True)
Path(slot + '.done').touch()

for phase in ('first', 'small', 'medium', 'large'):
    gate(phase)
    # A line longer than the largest budget also evicts the preceding phase.
    print('大🙂' * 22000)
    # From the end these markers are ~93, ~46 and ~15 KiB away. All are
    # beyond the 10 KiB preview and safely inside 8 KiB block boundaries.
    for size, count in [(128, 6900), (64, 4500), (32, 2200)]:
        print(f'MARK-{phase}-{slot}-{size}')
        print('中🙂' * count)
    print(f'MARK-{phase}-{slot}-END', flush=True)
    Path(f'{phase}-{slot}.done').touch()
time.sleep(120)
'''


def run(binary):
    root = WORK / ('native-history-' + str(time.time_ns()))
    root.mkdir()
    exe = root / 'history-test.exe'
    shutil.copyfile(binary, exe)
    panes = []
    for i in range(4):
        key = f'channel{i}'
        script = root / (key + '.py')
        script.write_text(TASK, encoding='utf-8')
        panes.append(dict(id=key, name=key, script=str(script), python=sys.executable,
                          cwd=str(root)))
    config = exe.parent / 'workspaces.json'
    tab = dict(id='test', name='日志缓冲验证', layout=4, panes=panes)
    initial = dict(active='test', tabs=[tab], font_size=14)
    config.write_text(json.dumps(initial), encoding='utf-8')
    result = dict(sha256=hashlib.sha256(exe.read_bytes()).hexdigest(),
                  lines=120000, memory_mib={}, checks=[])
    latencies = []
    proc = subprocess.Popen([str(exe)], cwd=root, env=dict(os.environ, LOCALAPPDATA=str(root)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        h = wait_for(app, lambda: main_window(app), 'isolated window')
        require(Path(app.exe()) == exe and Path(app.environ()['LOCALAPPDATA']) == root
                and Path(app.cwd()) == root and not app.children(), 'isolation')
        require(json.loads(config.read_text(encoding='utf-8')) == initial, 'unexpected workspace')
        require(all(Path(p['script']).read_text(encoding='utf-8') == TASK for p in panes),
                'unexpected test script')

        def cmd(code):
            send(app, h, WM_COMMAND, code)

        def ping():
            start = time.perf_counter()
            send(app, h, 0)
            latencies.append(round(1000 * (time.perf_counter() - start), 3))
            require(sorted(p.pid for p in app.children()) == ids, 'workers changed')
            m = app.memory_info()
            return (m.private / 2**20, m.rss / 2**20)

        def memory(name, values=None):
            if values is None:
                values = []
                for _ in range(4):
                    time.sleep(.06)
                    values.append(ping())
            private, rss = zip(*values)
            result['memory_mib'][name] = dict(private_mean=round(statistics.mean(private), 3),
                                               private_max=round(max(private), 3),
                                               rss_mean=round(statistics.mean(rss), 3))

        def read():
            return [log_text(app, w) for w in log_windows(app, h) or []]

        def dialog():
            found = []
            gui.EnumWindows(lambda w, _: found.append(w) if owns(app, w) and visible(w)
                            and gui.GetClassName(w) == '#32770' else None, None)
            return found[0] if len(found) == 1 else None

        def select(old, new):
            cmd(1002)
            d = wait_for(app, dialog, 'display preferences')
            combo = gui.GetDlgItem(d, 120)
            options = [32, 64, 128]
            require(send(app, combo, wc.CB_GETCOUNT) == len(options), 'buffer options')
            require(send(app, combo, wc.CB_GETCURSEL) == options.index(old), 'current size')
            index = options.index(new)
            require(send(app, combo, wc.CB_SETCURSEL, index) == index, 'select size')
            send(app, d, WM_COMMAND, 120 + (wc.CBN_SELCHANGE << 16), combo)
            send(app, d, WM_COMMAND, 1, gui.GetDlgItem(d, 1))
            wait_for(app, lambda: not gui.IsWindow(d), 'save settings')
            require(json.loads(config.read_text(encoding='utf-8'))['history_kib'] == new,
                    'persisted history_kib')

        def check(phase, size):
            expected = []
            for p in panes:
                prefix = f'MARK-{phase}-{p["id"]}-'
                expected.append([prefix + str(k) for k in (128, 64, 32) if k <= size]
                                + [prefix + 'END'])
            try:
                wait_for(app, lambda: [s.split() for s in read()] == expected,
                         f'filtered {phase} at {size} KiB', timeout=10)
            except TimeoutError:
                print('Expected', expected, 'observed', [s[-160:] for s in read()], flush=True)
                raise
            ping()
            result['checks'].append([phase, size])
            print('PASS markers', phase, size, flush=True)

        def tray():
            def released():
                children = []
                gui.EnumChildWindows(h, lambda w, _: children.append(w) if owns(app, w)
                                     else None, None)
                return not visible(h) and not children

            cmd(1009)
            wait_for(app, released, 'release pane controls')
            ping()

        def restore():
            send(app, h, 0x8000 + 17, 0, (1 << 16) | 0x400)
            wait_for(app, lambda: visible(h) and log_windows(app, h), 'restore panes')
            ping()

        cmd(ALL_START)
        wait_for(app, lambda: len(list(root.glob('*.ready'))) == 4, 'workers')
        ids = workers(app, panes)
        memory('idle')
        (root / 'flood').touch()
        samples = []
        deadline = time.monotonic() + 45
        while len(list(root.glob('*.done'))) != 4:
            require(time.monotonic() < deadline, 'flood stalled')
            samples.append(ping())
            time.sleep(.075)
        memory('flood', samples or [ping()])
        wait_for(app, lambda: sum('FLOOD_END' in text for text in read()) == 4, 'final lines')
        (root / 'first').touch()
        wait_for(app, lambda: sum('-END' in text for text in read()) == 4, 'long line suffixes')
        for base in LOG_IDS:
            cmd(base + 8)
            field = wait_for(app, lambda: gui.GetDlgItem(h, base + 2)
                             if visible(gui.GetDlgItem(h, base + 2)) else None, 'filter field')
            buf = C.create_unicode_buffer('MARK-')
            send(app, field, wc.WM_SETTEXT, 0, C.addressof(buf))
        check('first', 128)
        memory('first_128')
        select(128, 64)
        check('first', 64)
        select(64, 32)
        check('first', 32)
        memory('reduced_32')
        tray()
        (root / 'small').touch()
        wait_for(app, lambda: len(list(root.glob('small-*.done'))) == 4, 'tray output')
        memory('tray_32')
        restore()
        check('small', 32)
        select(32, 64)
        tray()
        restore()
        check('small', 32)  # growing should not resurrect evicted backend history
        (root / 'medium').touch()
        check('medium', 64)
        select(64, 128)
        (root / 'large').touch()
        check('large', 128)
        memory('final_128')
        cmd(ALL_STOP)
        wait_for(app, lambda: not app.children(), 'test job cleanup')
        time.sleep(.5)
        send(app, h, WM_CLOSE)
        require(proc.wait(timeout=6) == 0, 'exit')
        result.update(complete=True, same_workers=True, probes=len(latencies),
                      max_ping_ms=max(latencies), median_ping_ms=statistics.median(latencies))
        (root / 'history.json').write_text(json.dumps(result, indent=2), encoding='utf-8')
        print('PASS history', root, result, flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)


if __name__ == '__main__':
    run(sys.argv[1])
