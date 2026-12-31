"""Test default and whole-environment imports with new and legacy profiles."""
import json
import shutil
import subprocess
import sys
import time

from native_config import run
from native_perf import WORK

CHECK = """import os, sys, time
from pathlib import Path
import first_demo, second_demo, demo_package
assert first_demo.SOURCE + second_demo.SOURCE + demo_package.SOURCE == sys.argv[1]
assert os.environ.get('PYTHONNOUSERSITE','absent') == sys.argv[2]
assert sys.prefix != sys.base_prefix
assert (__spec__ is not None) == (sys.argv[3] == 'module')
assert not (Path.cwd() / 'modules').exists()
Path(Path(__file__).stem + '.ok').write_text(str(os.getpid()))
time.sleep(60)
"""


def main(binary):
    root = WORK / ('native-imports-' + str(time.time_ns()))
    root.mkdir()
    exe = root / 'imports-test.exe'
    shutil.copyfile(binary, exe)
    venv = root / '.venv'
    subprocess.run([sys.executable, '-m', 'venv', '--without-pip', str(venv)],
                   creationflags=subprocess.CREATE_NO_WINDOW, check=True)
    override = root / 'other modules'
    for folder, tag in [(override, 'P'), (venv / 'Lib' / 'site-packages', 'E')]:
        (folder / 'demo_package').mkdir(parents=True)
        for file in ('first_demo.py', 'second_demo.py', 'demo_package/__init__.py'):
            (folder / file).write_text(f'SOURCE = "{tag}"\n', encoding='utf-8')
    panes = []
    cases = [
        ('plain', False, 'inherit', 'PPP', 'keep'),
        ('legacy_list', False, 'enable', 'PPP', 'absent'),
        ('whole_env', True, 'disable', 'EEE', '1'),
        ('import_user_site', False, 'inherit', 'PPP', 'absent'),
    ]
    for i, (name, all_env, mode, sources, user_var) in enumerate(cases):
        (root / (name + '.py')).write_text(CHECK, encoding='utf-8')
        panes.append(dict(id=name, name=name, cwd=str(root), python=str(venv),
                          script=name if i % 2 else name + '.py', module=bool(i % 2),
                          prefer_env=all_env, user_site=mode,
                          args=[sources, user_var, 'module' if i % 2 else 'script'],
                          env={'PYTHONPATH': str(override), 'PYTHONNOUSERSITE': 'keep'}))
    # Old options must neither change normal lookup nor re-create portable caches.
    panes[1]['priority_modules'] = ['first_demo', 'missing_old_module']
    panes[3]['compat'] = True
    profile = exe.parent / 'workspaces.json'
    profile.write_text(json.dumps(dict(active='demo', font_size=14, tabs=[
        dict(id='demo', name='imports', layout=4, panes=panes)])), encoding='utf-8')
    run(exe, root, True, {pane['id'] for pane in panes}, via_venv=True)
    if (root / 'modules').exists() or (root / 'NewCmd' / 'modules').exists():
        raise RuntimeError('A module cache was created')
    print('PASS old and current import settings, script and -m, no module cache')


if __name__ == '__main__':
    main(sys.argv[1])
