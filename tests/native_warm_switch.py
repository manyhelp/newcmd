"""python -B tests/native_warm_switch.py path/to/NewCmd.exe

Exercise live switches, parked views and tray release using a disposable
profile. No global keyboard or mouse input. All HWNDs belong to our copy.
"""
import ctypes as C
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui

from native_perf import (ALL_START, LOG_IDS, WORK, log_text, owns, require,
                         send, viewport, visible, wait_for)
from native_rapid import CMD
from native_schedule import UI, free_namespace


WORKER = r'''
from pathlib import Path
import sys, time
key = sys.argv[1]
assert Path.cwd() == Path(__file__).parent
out = sys.stdout.buffer
row = ('中文' + 'abcdef01' * 15 + '\r\n').encode()
out.write(f'FIRST-{key}\r\n'.encode() + row * 960 + f'TAIL-{key}\r\n'.encode())
out.flush()
sent = False
until = time.monotonic() + 120
while not Path('finish').exists() and time.monotonic() < until:
    if key.startswith('0-') and not sent and Path('pulse').exists():
        out.write(f'HIDDEN-{key}\r\n'.encode())
        out.flush()
        Path(f'{key}.done').touch()
        sent = True
    time.sleep(.05)
'''


def run(binary):
    exe = WORK / 'warm-switch-test.exe'
    shutil.copyfile(binary, exe)
    worker = WORK / 'worker.py'
    worker.write_text(WORKER, encoding='utf8')
    tabs = []
    for t in range(3):
        panes = [dict(id=k, name=k, script=str(worker), cwd=str(WORK),
                      python=sys.executable, python_args=['-I', '-S', '-B'], args=[k])
                 for k in (f'{t}-{i}' for i in range(4))]
        tabs.append(dict(id=f't{t}', name=f'Group {t}', layout=4, panes=panes))
    profile = dict(active='t0', tabs=tabs, font_size=14, history_kib=128, close_to_tray=False)
    (WORK / 'workspaces.json').write_text(json.dumps(profile), encoding='utf8')
    cls = free_namespace(exe)
    proc = subprocess.Popen([str(exe)], cwd=WORK, creationflags=subprocess.CREATE_NO_WINDOW,
                            env=dict(os.environ, LOCALAPPDATA=str(WORK)))
    try:
        app = psutil.Process(proc.pid)
        h = UI(app, cls).main
        require(Path(app.exe()) == exe and Path(app.cwd()) == WORK and not app.children()
                and Path(app.environ()['LOCALAPPDATA']) == WORK, 'Wrong private workspace')
        wait_for(app, lambda: visible(h), 'visible test window')
        viewport(app, h, True)

        def command(key):
            send(app, h, CMD, key)

        def children():
            require(owns(app, h), 'Lost test window')
            handles = []
            gui.EnumChildWindows(h, lambda w, _: handles.append(w) if owns(app, w) else None, None)
            return handles

        def item(key):
            child = gui.GetDlgItem(h, key)
            require(child and owns(app, child) and gui.GetDlgCtrlID(child) == key,
                    f'Wrong control {key}')
            return child

        def check_ids(search=False):
            found = {}
            for child in children():
                found.setdefault(gui.GetDlgCtrlID(child), []).append(child)
            for base in LOG_IDS:
                for offset in range(3):
                    key = base + offset
                    child = item(key)
                    require(found.get(key) == [child], f'Ambiguous control {key}')
                    expected = offset != 2 or (base == 2100 and search)
                    require(bool(visible(child)) == expected, f'Stale control {key}')

        def put(key, text):
            buf = C.create_unicode_buffer(text)
            send(app, item(key), wc.WM_SETTEXT, 0, C.addressof(buf))

        def text(key):
            return log_text(app, item(key))

        def ready(t):
            return all(f'TAIL-{t}-{i}' in text(base) for i, base in enumerate(LOG_IDS))

        drafts = [f'未发送草稿-{t}' for t in range(3)]
        for t in range(3):
            command(1100 + t)
            command(ALL_START)
            wait_for(app, lambda: ready(t), f'Tab {t} initial output')
            check_ids()
            require(not text(2001), 'Input leaked to a fresh tab')
            put(2001, drafts[t])
        jobs = set(app.children())
        require(len(jobs) == 12 and all(str(worker) in p.cmdline() for p in jobs),
                'Unexpected test workers')

        def switch(t, search=False):
            command(1100 + t)
            check_ids(search)
            require(text(2001) == drafts[t], f'Lost draft on tab {t}')
            require(ready(t), f'Wrong or missing live output on tab {t}')

        # A live burst should reuse the existing controls. Exercise both the
        # direct command and the IDs sent by the tab strip and Ctrl+Tab.
        controls = set(children())
        require(len(controls) == 12, 'Expected only four control triples')
        for t in [0, 1, 2] * 8:
            switch(t)
            require(set(children()) == controls, 'Control churn during live switches')
        for t in [0, 1, 2]:
            command(0x10000 + t)
            check_ids()
            require(ready(t) and text(2001) == drafts[t], 'Tab strip dispatch failed')
        # The first tab receives output while hidden; its retained prefix must
        # remain searchable and the delta must appear exactly once on return.
        (WORK / 'pulse').touch()
        wait_for(app, lambda: len(list(WORK.glob('*.done'))) == 4, 'hidden writes')
        require(all('HIDDEN' not in text(k) for k in LOG_IDS), 'Hidden output leaked')
        switch(0)
        wait_for(app, lambda: all(text(k).count(f'HIDDEN-0-{i}') == 1
                                  for i, k in enumerate(LOG_IDS)), 'hidden deltas')
        command(2108)
        put(2102, '-0-1')
        expected = ['FIRST-0-1', 'TAIL-0-1', 'HIDDEN-0-1']
        wait_for(app, lambda: text(2100).split() == expected, 'search retained prefix')
        send(app, item(2001), wc.EM_SETSEL, 1, 4)
        pinned = item(2300)
        send(app, pinned, wc.EM_SETSEL, 2, 7)
        switch(1)
        require(not text(2102) and send(app, item(2300), wc.EM_GETSEL) != 2 + (7 << 16),
                'Search or selection leaked across tabs')
        switch(2)
        switch(0, search=True)
        require(item(2300) == pinned and send(app, pinned, wc.EM_GETSEL) == 2 + (7 << 16)
                and send(app, item(2001), wc.EM_GETSEL) == 1 + (4 << 16),
                'Lost log or input selection')
        require(text(2102) == '-0-1' and text(2100).split() == expected, 'Lost filter')
        # Model a pending EN_CHANGE when the log selection keeps the view
        # alive but another tab already owns this slot's command IDs.
        filtered, query = item(2100), item(2102)
        send(app, filtered, wc.EM_SETSEL, 1, 5)
        switch(1)
        require(owns(app, query) and not visible(query), 'Expected a retained search')
        buf = C.create_unicode_buffer('TAIL-0-1')
        send(app, query, wc.WM_SETTEXT, 0, C.addressof(buf))
        require(not text(2102), 'Hidden query leaked across tabs')
        switch(0, search=True)
        require(text(2102) == 'TAIL-0-1' and text(2100).split() == ['TAIL-0-1'],
                'Restored filter does not match its edit')
        send(app, item(2100), wc.EM_SETSEL, 0, 0)
        send(app, pinned, wc.EM_SETSEL, 0, 0)
        command(2108)
        switch(1)
        switch(2)
        # After the selection has been released and the view settles, only
        # the four current log/input/search triples remain.
        wait_for(app, lambda: len(children()) == 12, 'park inactive views', timeout=7)
        require(set(app.children()) == jobs, 'Worker changed across switches')
        switch(0)
        require(all(text(k).count(f'HIDDEN-0-{i}') == 1 for i, k in enumerate(LOG_IDS)),
                'Replayed hidden output incorrectly')
        switch(1)
        switch(2)
        command(1009)
        wait_for(app, lambda: not visible(h) and not children(), 'tray release')
        require(set(app.children()) == jobs, 'Tray changed worker identity')
        send(app, h, 0x8000 + 17, 0, (1 << 16) | 0x400)
        wait_for(app, lambda: visible(h) and len(children()) == 12, 'tray restore')
        switch(2)
        switch(0)
        require(set(app.children()) == jobs, 'Worker changed on restore')
        (WORK / 'finish').touch()
        wait_for(app, lambda: not app.children(), 'private workers exit')
        time.sleep(.35)
        send(app, h, wc.WM_CLOSE)
        require(proc.wait(8) == 0, 'Unclean application exit')
        print('PASS 12 live tasks, control IDs, draft, selection, hidden delta, '
              'search, parked cleanup and tray release', flush=True)
    finally:
        if proc.poll() is None:
            (WORK / 'finish').touch()
            proc.terminate()
            proc.wait(6)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
