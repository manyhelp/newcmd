"""python -B tests/native_reclaim.py path/to/NewCmd.exe

Compare two builds by running this same script separately against each.
Uses only a private workspace and PID-verified controls. No global input.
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

from native_perf import (ALL_START, CLASS_NAME, WM_CLOSE, WORK, log_text,
                         log_windows, main_window, owns, require, send, viewport,
                         visible, wait_for)
from native_tray import gpu_info


TABS = 12
HISTORY_KIB = 128
DRAFT = '未发送的输入-001'
FILTER = 'KEEP-00-1-'
# CMD is the synchronous dispatch target of WM_COMMAND on both builds.
# Time this rather than a posted request plus polling sleeps.
CMD = 0x8000 + 13
TASK = r'''
import sys
key = sys.argv[1]
row = ('中文' + 'abcd1234' * 7 + '\r\n').encode()
assert len(row) == 64
def mark(label):
    return ('\x1b[32mKEEP-' + key + '-' + label + '\x1b[0m\r\n').encode()
out = sys.stdout.buffer
# Early marker is ~96 KiB before the end, outside the visible tail.
out.write(mark("EVICT") + row * 1024 + mark("EARLY") + row * 1536 + mark("END"))
out.flush()
if key == '00-0':
    out.write(b'ACK-' + sys.stdin.buffer.readline().strip() + b'\n')
    out.flush()
'''


def setup(binary):
    root = WORK / 'reclaim'
    root.mkdir()
    exe = root / 'reclaim-test.exe'
    shutil.copyfile(binary, exe)
    script = root / 'worker.py'
    script.write_text(TASK, encoding='utf-8')
    tabs = []
    for index in range(TABS):
        panes = []
        for i in range(4):
            key = f'{index:02}-{i}'
            panes.append(dict(id=key, name=key, python=sys.executable, script=str(script),
                              cwd=str(root), args=[key], python_args=['-I', '-S', '-B']))
        tabs.append(dict(id=f'tab{index}', name=f'压力测试 {index}', layout=4, panes=panes))
    cfg = dict(active='tab0', tabs=tabs, font_size=14, history_kib=HISTORY_KIB,
               gpu_logs=True, close_to_tray=False)
    profile = root / 'workspaces.json'
    profile.write_text(json.dumps(cfg), encoding='utf-8')
    return exe, script, profile, cfg


def run(binary):
    require(not gui.FindWindow(CLASS_NAME, None), 'Another instance is already running')
    exe, script, profile, cfg = setup(binary)
    root = exe.parent
    report = dict(sha256=hashlib.sha256(exe.read_bytes()).hexdigest(), tabs=TABS,
                  panes_per_tab=4, history_kib=HISTORY_KIB, phases={}, timings={})
    dest = root / 'reclaim.json'
    proc = subprocess.Popen([str(exe)], cwd=root, env=dict(os.environ, LOCALAPPDATA=str(root)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    try:
        app = psutil.Process(proc.pid)
        h = wait_for(app, lambda: main_window(app), 'private main window')
        require(Path(app.exe()) == exe and Path(app.cwd()) == root and
                Path(app.environ()['LOCALAPPDATA']) == root and not app.children() and
                script.read_text(encoding='utf8') == TASK and
                json.loads(profile.read_text(encoding='utf8')) == cfg, 'Workspace mismatch')
        report['viewport'] = viewport(app, h, True)

        def windows():
            handles = []
            gui.EnumChildWindows(h, lambda w, _: handles.append(w) if owns(app, w) else None, None)
            return handles

        def control(key):
            # On older versions every hidden tab can reuse this control ID.
            matches = [w for w in windows() if visible(w) and gui.GetDlgCtrlID(w) == key]
            require(len(matches) == 1, f'Missing or ambiguous visible control {key}')
            return matches[0]

        def put(key, text):
            buf = C.create_unicode_buffer(text)
            send(app, control(key), wc.WM_SETTEXT, 0, C.addressof(buf))

        def cpu():
            c = app.cpu_times()
            return c.user + c.system

        def phase(name, start, cpu_start, durations=None):
            elapsed = time.perf_counter() - start
            used = cpu() - cpu_start
            # Report end-of-phase memory and window counts, not transient peaks.
            mem = app.memory_info()
            handles = windows()
            result = dict(seconds=round(elapsed, 3), cpu_seconds=round(used, 5),
                          cpu_one_core_pct=round(100 * used / elapsed, 3),
                          private_mib=round(mem.private / 2**20, 3),
                          working_set_mib=round(mem.rss / 2**20, 3),
                          child_windows=len(handles),
                          hidden_windows=sum(not visible(w) for w in handles),
                          gpu_dedicated_shared_mib=gpu_info(app.pid))
            if durations:
                result.update(median_ms=round(statistics.median(durations), 3),
                              max_ms=max(durations))
                report['timings'][name] = durations
            report['phases'][name] = result
            dest.write_text(json.dumps(report, indent=2), encoding='utf-8')
            print(name, result, flush=True)

        def check_tail(index, edited=False):
            logs = log_windows(app, h)
            if not logs:
                return False
            for i, child in enumerate(logs):
                data = log_text(app, child)
                key = f'KEEP-{index:02}-{i}-'
                if edited and index == 0 and i == 2:
                    if data:
                        return False
                elif edited and index == 0 and i == 1:
                    if data.split() != [key + 'EARLY', key + 'END']:
                        return False
                elif key + 'END' not in data or '\x1b' in data or key + 'EVICT' in data:
                    return False
            return True

        def verify_home():
            require(log_text(app, control(2001)) == DRAFT and
                    log_text(app, control(2102)) == FILTER, 'Lost draft or filter')
            require(check_tail(0, True), 'Cleared log returned or filtered history changed')
            require(survivor.is_running() and app.children() == [survivor], 'Worker changed')

        wait_for(app, lambda: log_windows(app, h), 'initial panes')
        start, used = time.perf_counter(), cpu()
        time.sleep(.5)
        phase('empty', start, used)
        start, used = time.perf_counter(), cpu()
        for index in range(TABS):
            if index:
                send(app, h, CMD, 1100 + index)
            send(app, h, CMD, ALL_START)
            wait_for(app, lambda: check_tail(index), f'four completed streams {index}')
            def saved_active():
                try:
                    return json.loads(profile.read_text(encoding='utf8'))['active'] == f'tab{index}'
                except PermissionError:
                    return False
            wait_for(app, saved_active, 'active tab persisted after launch')
            # Only the first worker blocks in readline. All other tasks exit
            # before the next group starts, limiting parallelism on the PC.
            wait_for(app, lambda: len(app.children()) == 1, 'short workers exit')
            if not index:
                survivor = app.children()[0]
                require(str(script) in survivor.cmdline() and '00-0' in survivor.cmdline(),
                        'Unexpected surviving worker')
                put(2001, DRAFT)
                send(app, h, CMD, 2108)
                put(2102, FILTER)
                send(app, h, CMD, 2210)
                wait_for(app, lambda: check_tail(0, True), 'apply filter and clear')
                verify_home()
            time.sleep(.08)
        phase('filled', start, used)
        start, used = time.perf_counter(), cpu()
        time.sleep(4)
        send(app, h, 0)
        phase('idle_after_12_tabs', start, used)

        # Interleave the first and second halves. Measure the dispatch itself,
        # excluding log export and the harness's own correctness checks.
        order = [i for pair in zip(range(TABS // 2), range(TABS // 2, TABS)) for i in pair]
        start, used = time.perf_counter(), cpu()
        timings = []
        for index in order * 2:
            t = time.perf_counter()
            send(app, h, CMD, 1100 + index)
            timings.append(round((time.perf_counter() - t) * 1000, 3))
            wait_for(app, lambda: check_tail(index, True), f'revisited tab {index}')
            if index == 0:
                verify_home()
            time.sleep(.08)
        wait_for(app, saved_active, 'last selection persisted')
        phase('revisit_24', start, used, timings)

        timings = []
        start, used = time.perf_counter(), cpu()
        for cycle in range(5):
            send(app, h, CMD, 1009)
            require(not visible(h) and not windows(), 'Tray did not release controls')
            hidden_start, hidden_cpu = time.perf_counter(), cpu()
            time.sleep(2.2)
            if cycle == 0:
                phase('in_tray', hidden_start, hidden_cpu)
            t = time.perf_counter()
            send(app, h, 0x8000 + 17, 0, (1 << 16) | 0x400)
            timings.append(round((time.perf_counter() - t) * 1000, 3))
            wait_for(app, lambda: check_tail(TABS - 1), 'restored four full histories')
            time.sleep(.15)
        phase('tray_restore_5', start, used, timings)
        # Expand previously hidden history by searching well beyond the tail.
        send(app, h, CMD, 2008)
        put(2002, f'KEEP-{TABS - 1:02}-0-')
        expected = [f'KEEP-{TABS - 1:02}-0-{k}' for k in ('EARLY', 'END')]
        wait_for(app, lambda: log_text(app, control(2000)).split() == expected,
                 'full history after restoring from tray')
        send(app, h, CMD, 1100)
        wait_for(app, lambda: check_tail(0, True), 'first tab after tray')
        verify_home()
        # A selected document must not be handed to another tab. A zoomed
        # pane, on the other hand, should allow unused controls to retire.
        send(app, control(2001), wc.EM_SETSEL, 1, 5)
        pinned = control(2300)
        send(app, pinned, wc.EM_SETSEL, 2, 7)
        send(app, h, CMD, 1101)
        wait_for(app, lambda: check_tail(1), 'replacement pane history')
        require(not log_text(app, control(2001)), 'Draft leaked to the next tab')
        send(app, control(2001), wc.WM_UNDO)
        require(not log_text(app, control(2001)), 'Draft leaked through edit undo')
        time.sleep(3.35)
        send(app, h, CMD, 1100)
        verify_home()
        require(control(2300) == pinned and send(app, pinned, wc.EM_GETSEL) == 2 + (7 << 16),
                'Lost text selection in hidden log')
        require(send(app, control(2001), wc.EM_GETSEL) == 1 + (5 << 16), 'Draft selection lost')
        send(app, pinned, wc.EM_SETSEL, 0, 0)
        send(app, h, CMD, 2007)
        time.sleep(3.35)
        send(app, h, 0)
        report['zoom_controls'] = len(windows())
        send(app, h, CMD, 2007)
        wait_for(app, lambda: check_tail(0, True), 'history after unzoom')
        verify_home()
        print('PASS selections, edit isolation and zoom, zoom controls', report['zoom_controls'])
        send(app, h, CMD, 2003)
        wait_for(app, lambda: 'ACK-' + DRAFT in log_text(app, control(2000)), 'stdin echo')
        wait_for(app, lambda: not app.children(), 'final worker exit')
        time.sleep(.4)
        send(app, h, WM_CLOSE)
        require(proc.wait(6) == 0, 'unclean exit')
        require(json.loads(profile.read_text(encoding='utf8'))['active'] == 'tab0',
                'Wrong tab restored after exit')
        report.update(complete=True, retained_draft=True, retained_filter=True,
                      clear_preserved=True, earlier_marker_found=True)
        dest.write_text(json.dumps(report, indent=2), encoding='utf-8')
        print('PASS 48 panes, 24 revisits, 5 restores, draft, filter, clear and stdin', flush=True)
        print('SAVED', dest, flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(6)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
