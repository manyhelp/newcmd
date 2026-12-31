"""python -B tests/native_four_types.py path/to/NewCmd.exe

Run four generated, short-lived fixtures in a private workspace. The EXE is
the test interpreter invoked directly. The two cmd.exe wrappers are expected
to own one Python child each. No production configuration or global input.
"""
import json
from pathlib import Path
import sys
import time

from native_layout import TASK, setup
from native_perf import ALL_START, ALL_STOP, LOG_IDS, log_text, require, wait_for
from native_programs import session


def configure(binary):
    exe, profile, panes = setup(binary)
    base = exe.parent
    for i, pane in enumerate(panes):
        script = base / f'slot{i}.py'
        require(script.read_text(encoding='utf8') == TASK, 'Unexpected Python fixture')
        pane.update(auto_start=i in (0, 2), check_external=False)
        if i == 1:
            pane.update(kind='exe', python='', script=sys.executable,
                        args=['-I', '-u', str(script)])
        elif i >= 2:
            wrapper = base / ('first job.bat' if i == 2 else 'second job.cmd')
            wrapper.write_text('@echo off\n'
                               f'"%FIXTURE_PY%" -I -u "%~dp0slot{i}.py"\n'
                               'exit /b %errorlevel%\n', encoding='ascii')
            pane.update(kind='batch', python='', script=str(wrapper),
                        env={'FIXTURE_PY': sys.executable})
    # This second tab checks name collisions within the workspace. Only
    # the candidate opts in; the first four tasks never scan other workers.
    other = base / 'another'
    other.mkdir()
    duplicate = other / 'first job.bat'
    duplicate.write_text('@echo DUPLICATE_RAN\n', encoding='ascii')
    extra = [dict(id='duplicate', name='同名测试', kind='batch', script=str(duplicate),
                  cwd=str(other), check_external=True, auto_start=False)]
    extra.extend(dict(id=f'spare{i}') for i in range(3))
    tabs = [dict(id='main', name='四种任务', layout=4, panes=panes),
            dict(id='test', name='冲突检查', layout=1, panes=extra)]
    profile.write_text(json.dumps(dict(active='main', tabs=tabs, font_size=14,
                                       close_to_tray=False)), encoding='utf8')
    return exe, profile, panes


def running(win, slots):
    logs = wait_for(win.app, lambda: win.controls(4), 'four visible panes')

    def ready():
        children = {p.pid: p for p in win.app.children(recursive=True)}
        result = {}
        for i in slots:
            text = log_text(win.app, logs[i])
            for pid, process in children.items():
                if f'READY slot{i} {pid}' not in text:
                    continue
                if not (win.exe.parent / f'slot{i}-{pid}.started').is_file():
                    continue
                require(str(win.exe.parent / f'slot{i}.py') in process.cmdline(),
                        'Unexpected child script')
                parent = process.parent()
                if i >= 2:
                    require(parent and parent.ppid() == win.app.pid
                            and parent.name().lower() == 'cmd.exe', 'Wrong batch parent')
                else:
                    require(parent == win.app, 'Unexpected wrapper for Python/EXE')
                result[i] = process
                break
        return result if len(result) == len(slots) else None

    return wait_for(win.app, ready, f'workers {slots} and corresponding logs')


def run(binary):
    with session(*configure(binary)) as win:
        auto = running(win, [0, 2])
        time.sleep(.2)
        require(len(win.app.children()) == 2 and
                not any(list(win.exe.parent.glob(f'slot{i}-*.started')) for i in [1, 3]),
                'A manual task started on open')
        win.command(ALL_START)
        all_jobs = running(win, range(4))
        require(all(all_jobs[i] == p for i, p in auto.items()), 'Auto tasks restarted')
        require('-I' in all_jobs[1].cmdline(), 'EXE arguments missing')
        print('PASS four concurrent types, mixed auto/manual, output in four panes', flush=True)

        win.command(1101)
        log = wait_for(win.app, lambda: win.controls(1), 'conflict tab')[0]
        win.command(ALL_START)
        wait_for(win.app, lambda: '同名检查' in log_text(win.app, log), 'duplicate BAT blocked')
        require('DUPLICATE_RAN' not in log_text(win.app, log), 'Duplicate was launched')
        win.command(1100)
        require(running(win, range(4)) == all_jobs, 'Original tasks were interrupted')
        print('PASS same-name batch blocked across tabs, original workers intact', flush=True)

        old = all_jobs[3]
        shell = old.parent()
        win.command(LOG_IDS[3] + 12)
        wait_for(win.app, lambda: not old.is_running() and not shell.is_running(),
                 'CMD and its child stopped')
        time.sleep(.35)
        win.command(LOG_IDS[3] + 13)
        updated = running(win, range(4))
        require(updated[3] != old and all(updated[i] == all_jobs[i] for i in range(3)),
                'CMD restart disturbed other panes')
        tree = win.app.children(recursive=True)
        win.command(ALL_STOP)
        wait_for(win.app, lambda: not win.app.children(recursive=True)
                 and all(not p.is_running() for p in tree), 'all fixture processes reaped')
        time.sleep(.35)
        print('PASS single CMD stop/start, descendants and full group cleanup', flush=True)


if __name__ == '__main__':
    run(Path(sys.argv[1]).resolve(strict=True))
