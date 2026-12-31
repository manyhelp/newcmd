"""Run python -B tests/native_pane_drag.py path/to/NewCmd.exe with NewCmd closed.

Use a disposable workspace and messages addressed only to its own windows.
The test never moves the desktop pointer or injects keyboard input.
"""
import ctypes as C
import json
import os
from pathlib import Path
import subprocess
import sys
import time

import psutil
import win32con as wc
import win32gui as gui

from native_layout import LAYOUT, Window, geometry, setup
from native_perf import (ALL_START, ALL_STOP, CLASS_NAME, LOG_IDS, WM_CLOSE,
                         ctrl_id, log_text, owns, require, send, viewport,
                         visible, wait_for)


CONTROL_IDS = {base + offset for base in LOG_IDS for offset in (0, 1, 2)}
WORKER = """import os, sys
from pathlib import Path
key = Path(__file__).stem
assert Path.cwd() == Path(__file__).parent
print('READY', key, os.getpid(), flush=True)
print('DATA', key, 'row-' + key[-1], flush=True)
for line in sys.stdin:
    print('ACK', key, line.strip(), flush=True)
"""


def fixture(binary):
    exe, profile, panes = setup(binary)
    for pane in panes:
        Path(pane['script']).write_text(WORKER, encoding='utf-8')
        pane['python_args'] = ['-I', '-S', '-B']
    # The second tab has an empty target, a third pane revealed by resizing
    # and a cross-tab dependency that must still reference the same worker.
    spare = [dict(panes[0], id='other0', depends_on=panes[0]['id']),
             dict(id='empty'), dict(panes[2], id='other2'), dict(id='hidden')]
    tabs = [dict(id='jobs', name='四屏', layout=4, panes=panes),
            dict(id='other', name='部分留空', layout=2, panes=spare)]
    cfg = dict(active='jobs', tabs=tabs, font_size=14, history_kib=64,
               gpu_logs=False, close_to_tray=False)
    profile.write_text(json.dumps(cfg), encoding='utf-8')
    return exe, profile, panes, cfg


def read(win):
    try:
        return json.loads(win.profile.read_text(encoding='utf-8'))
    except PermissionError:
        return None  # Atomic replacement by the selection writer.


def controls(win):
    found = []

    def collect(h, _):
        if owns(win.app, h) and visible(h) and ctrl_id(h) in CONTROL_IDS:
            found.append((ctrl_id(h), h))
        return True

    gui.EnumChildWindows(win.main, collect, None)
    require(len(dict(found)) == len(found), f'Duplicate visible control IDs: {found}')
    return dict(found)


def drag(win, scale, src, dst, cancel=None):
    app, h = win.app, win.main
    expected = wait_for(app, lambda: read(win), 'saved state before drag')
    tab = next(t for t in expected['tabs'] if t['id'] == expected['active'])
    before = win.profile.stat().st_mtime_ns, win.profile.read_bytes()

    def unchanged(reason):
        require((win.profile.stat().st_mtime_ns, win.profile.read_bytes()) == before, reason)

    def point(slot, dx, dy):
        # 1250 x 800 DIPs, five-DIP gaps. In three-pane mode the left
        # pane spans both rows and the third pane is on the lower right.
        right = slot % 2 == 1 or (tab['layout'] == 3 and slot == 2)
        return (627 if right else 5) + dx, (415 if slot >= 2 else 49) + dy

    def mouse(msg, xy):
        x, y = [round(v * scale) for v in xy]
        send(app, h, msg, int(msg != wc.WM_LBUTTONUP), (y << 16) | x)

    require(owns(app, h), 'Lost disposable window')
    gui.UpdateWindow(h)
    start = point(src, 46, 16)
    target = point(dst, 188, 128)
    mouse(wc.WM_LBUTTONDOWN, start)
    mouse(wc.WM_MOUSEMOVE, point(src, 60, 16))
    mouse(wc.WM_MOUSEMOVE, target)
    unchanged('Workspace written before mouse release')
    if cancel == 'escape':
        require(owns(app, h), 'Lost disposable window')
        gui.PostMessage(h, wc.WM_KEYDOWN, wc.VK_ESCAPE, 0)
        time.sleep(.12)  # Escape is handled by the queued keyboard loop.
    elif cancel == 'cancelmode':
        send(app, h, wc.WM_CANCELMODE)
    elif cancel == 'outside':
        target = (500, 790)  # Status bar, outside all panes.
        mouse(wc.WM_MOUSEMOVE, target)
    mouse(wc.WM_LBUTTONUP, target)
    if cancel or src == dst:
        time.sleep(.28)
        unchanged(f'Unexpected save on {cancel or "same-pane drop"}')
    else:
        slots = tab['panes']
        slots[src], slots[dst] = slots[dst], slots[src]
        wait_for(app, lambda: read(win) == expected, f'Only swap {src} and {dst}', 4)
    return expected


def sparse(win, scale):
    # First switch also serializes the default values omitted in the fixture.
    win.command(1101)
    wait_for(win.app, lambda: (read(win) or {}).get('active') == 'other', 'second tab')
    drag(win, scale, 0, 1)
    require(set(controls(win)) == {2100, 2101}, 'Two-pane empty slot did not move')
    drag(win, scale, 0, 1)  # Drag the now empty pane back over the task.
    require(set(controls(win)) == {2000, 2001}, 'Empty pane title is not draggable')
    drag(win, scale, 0, 1)
    win.command(LAYOUT[3])
    wait_for(win.app, lambda: (doc := read(win)) and doc['tabs'][1]['layout'] == 3,
             'three-pane layout')
    require(set(controls(win)) == {2100, 2101, 2200, 2201}, 'Wrong revealed pane')
    drag(win, scale, 2, 1)
    drag(win, scale, 1, 0)
    fields = controls(win)
    require(set(fields) == {2000, 2001, 2200, 2201} and
            'slot2.py' in log_text(win.app, fields[2000]) and
            'slot0.py' in log_text(win.app, fields[2200]), 'Wrong three-pane drop mapping')
    win.command(1100)
    wait_for(win.app, lambda: (read(win) or {}).get('active') == 'jobs', 'four-pane tab')
    print('PASS two and three panes, empty destinations and hidden slots', flush=True)


def live(win, scale):
    app = win.app
    win.command(ALL_START)
    wait_for(app, lambda: len(app.children()) == 4, 'four disposable workers')
    children = app.children()
    logs = wait_for(app, lambda: win.controls(4), 'four log views')
    markers = {}
    for pane, log in zip(win.panes, logs):
        key = pane['id']
        worker = next((p for p in children if pane['script'] in p.cmdline()), None)
        require(worker and Path(worker.exe()) == Path(sys.executable), f'Wrong worker {key}')
        markers[key] = (f'READY {key} {worker.pid}', f'DATA {key} row-{key[-1]}')
        wait_for(app, lambda: markers[key][1] in log_text(app, log), f'Output from {key}')

    def put(hwnd, text):
        buf = C.create_unicode_buffer(text)
        send(app, hwnd, wc.WM_SETTEXT, 0, C.addressof(buf))

    win.command(2008)
    wait_for(app, lambda: 2002 in controls(win), 'first filter edit')
    original = controls(win)
    put(original[2002], 'slot0')
    for pane, base in zip(win.panes, LOG_IDS):
        put(original[base + 1], 'draft-' + pane['id'])

    def verify(cfg):
        require(set(app.children()) == set(children) and all(p.is_running() for p in children),
                'Worker replaced or stopped during drag')
        fields = controls(win)
        geometry(win.main, [fields[base] for base in LOG_IDS])
        order = [p['id'] for p in cfg['tabs'][0]['panes']]
        for base, key in zip(LOG_IDS, order):
            old = LOG_IDS[next(i for i, p in enumerate(win.panes) if p['id'] == key)]
            for offset in (0, 1, 2):
                require(fields.get(base + offset) == original.get(old + offset),
                        f'Wrong control ID for {key} at {base + offset}')
            text = log_text(app, fields[base])
            require(all(line in text for line in markers[key]) and
                    all(markers[k][0] not in text for k in order if k != key),
                    f'Missing or mixed worker output for {key}')
            require(log_text(app, fields[base + 1]) == 'draft-' + key, f'Lost draft {key}')
        require(log_text(app, original[2002]) == 'slot0', 'Lost search text')

    for reason in ('escape', 'cancelmode', 'outside'):
        verify(drag(win, scale, 0, 3, reason))
    verify(drag(win, scale, 1, 1))
    for src, dst in [(0, 3), (2, 1), (3, 2)]:
        cfg = drag(win, scale, src, dst)
        verify(cfg)

    # Sending each draft by its NEW command ID must reach only its own stdin.
    for base, pane in zip(LOG_IDS, cfg['tabs'][0]['panes']):
        key = pane['id']
        win.command(base + 3)
        log = controls(win)[base]
        wait_for(app, lambda: f'ACK {key} draft-{key}' in log_text(app, log),
                 f'Stdin and continued output routed to {key}')
    win.command(ALL_STOP)
    wait_for(app, lambda: not app.children(recursive=True) and
             all(not child.is_running() for child in children), 'worker shutdown')
    time.sleep(.35)
    print('PASS cancel, four live PIDs, logs, control IDs, filters, drafts and stdin', flush=True)
    return cfg


def run(binary):
    exe, profile, panes, expected = fixture(binary)
    for reopened in (False, True):
        require(not gui.FindWindow(CLASS_NAME, None), 'NewCmd already open, skipping test')
        proc = subprocess.Popen([str(exe)], cwd=exe.parent,
                                env=dict(os.environ, LOCALAPPDATA=str(exe.parent)),
                                creationflags=subprocess.CREATE_NO_WINDOW)
        try:
            app = psutil.Process(proc.pid)
            win = Window(app, exe, profile, panes)
            require(not app.children() and read(win) == expected, 'Unexpected test workspace')
            scale = viewport(app, win.main, True)[2]
            logs = wait_for(app, lambda: win.controls(4), 'initial four log views')
            for pane, log in zip(expected['tabs'][0]['panes'], logs):
                script = Path(pane['script'])
                require(script.parent == exe.parent and script.read_text(encoding='utf-8') == WORKER,
                        'Unexpected worker fixture')
                require(script.name in log_text(app, log), 'Wrong initial or restored pane order')
            if reopened:
                require(all(not log_text(app, controls(win)[base + 1]) for base in LOG_IDS),
                        'Unsent text persisted across restart')
                print('PASS restored pane order, active tab and manual startup', flush=True)
            else:
                sparse(win, scale)
                expected = live(win, scale)
            send(app, win.main, WM_CLOSE)
            require(proc.wait(timeout=6) == 0, 'Unclean test window exit')
            require(json.loads(profile.read_text(encoding='utf-8')) == expected,
                    'Unexpected workspace change at shutdown')
        finally:
            if proc.poll() is None:
                proc.terminate()
                proc.wait(timeout=6)


if __name__ == '__main__':
    run(sys.argv[1])
