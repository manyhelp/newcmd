"""Exercise real native dialogs with an isolated profile, Conda and a throwaway venv."""
from native_perf import *
from native_options import SCRIPT, check_task_types
import win32gui as gui
import win32con as wc

root=WORK/('native-mixed-'+str(time.time_ns()))
root.mkdir()
exe=root/'mixed-test.exe'
shutil.copyfile(sys.argv[-1],exe)
profile=exe.parent / 'workspaces.json'
project=root/'中文项目'
project.mkdir()
# Resolve the base interpreter's user site without installing any dependencies.
user_base = root / 'user'
site_dir = Path(subprocess.check_output(
    [sys.executable, '-S', '-X', 'utf8', '-c', 'import site; print(site.getusersitepackages())'],
    env=dict(os.environ, PYTHONUSERBASE=str(user_base), PYTHONIOENCODING='utf-8'),
    creationflags=subprocess.CREATE_NO_WINDOW, encoding='utf-8').strip())
require(user_base in site_dir.parents, 'expected a disposable user site')
site_dir.mkdir(parents=True)
(site_dir / 'newcmd_sample.py').write_text('VALUE = 42', encoding='utf-8')
subprocess.run([sys.executable,'-m','venv','--without-pip',str(project/'.venv')],check=True,creationflags=subprocess.CREATE_NO_WINDOW)
scripts = ('simple', 'explicit', 'base', 'venv')
for name in scripts:
    target = name + '.py'
    (project/target).write_text("""import os,sys,pathlib,time
assert sys.argv[1:]==['中文 参数','A=B']
assert os.environ['LABEL'] == '中文=值'
assert sys.flags.utf8_mode
name=pathlib.Path(__file__).stem
assert __spec__ is None
if name in ('explicit','venv'):
    assert sys.prefix!=sys.base_prefix
    assert pathlib.Path(os.environ['VIRTUAL_ENV'])==pathlib.Path(sys.prefix)
if name=='base':
    assert os.environ['CONDA_DEFAULT_ENV']=='base'
    import site, newcmd_sample
    assert newcmd_sample.VALUE == 42
    assert pathlib.Path(newcmd_sample.__file__).parent == pathlib.Path(site.getusersitepackages())
print('SUCCESS', name)
time.sleep(75)
""",encoding='utf-8')
# 1.0 files omit the new optional fields, and the original tab is empty.
profile.write_text(json.dumps(dict(active='old',font_size=14,tabs=[dict(id='old',name='旧配置',layout=3,panes=[dict(id='old'+str(j),name='',python='python',script='',cwd='',args=[],conda=False,compat=False) for j in range(4)])])),encoding='utf-8')

def settings():
    return json.loads(profile.read_text(encoding='utf-8'))

def run(reopen):
    proc=subprocess.Popen([str(exe)],cwd=root,env=dict(os.environ,LOCALAPPDATA=str(root)),creationflags=subprocess.CREATE_NO_WINDOW)
    a=psutil.Process(proc.pid)
    main=None
    try:
        main=wait_for(a,lambda:main_window(a),'main native window')
        require(a.environ()['LOCALAPPDATA']==str(root) and Path(a.exe())==exe,'isolated instance')
        def call(n):send(a,main,WM_COMMAND,n)
        def form(n):
            call(n)
            def find():
                wins=[]
                gui.EnumWindows(lambda w,_:wins.append(w) if owns(a,w) and visible(w) and gui.GetClassName(w)=='#32770' else None,None)
                return wins[0] if wins else None
            return wait_for(a,find,'native dialog')
        def field(i):return gui.GetDlgItem(d,i)
        def put(i,s):
            value=C.create_unicode_buffer(s)
            send(a,field(i),wc.WM_SETTEXT,0,C.addressof(value))
        def combo(i,idx):
            send(a,field(i),wc.CB_SETCURSEL,idx)
            send(a,d,WM_COMMAND,i+(1<<16),field(i))
        def accept():
            send(a,d,WM_COMMAND,1,field(1))
            wait_for(a,lambda:not gui.IsWindow(d),'dialog close')
            time.sleep(.15)
        if not reopen:
            d=form(1000)
            put(101,'原生多环境');combo(102,3);accept()
            wait_for(a,lambda:len(settings()['tabs'])==2,'saved new tab')
            d=form(1001)
            put(101,'混合解释器');accept()
            d=form(1002);combo(102,4);accept()
            assert settings()['font_size']==15
            print('PASS native dialogs: new, rename, typography')
            for k,name in enumerate(scripts):
                d=form(LOG_IDS[k]+6)
                check_task_types(a, d)
                require(send(a,field(113),wc.CB_GETCURSEL)==SCRIPT, 'New task should default to script')
                put(104,str(project))
                put(103,str(project/(name+'.py')))
                if name=='venv':
                    wait_for(a,lambda:'.venv' in log_text(a,field(105)),'automatic .venv')
                else:
                    put(105,{'simple':'python','base':sys.executable,'explicit':'.venv'}[name])
                send(a,field(107),wc.BM_SETCHECK,int(name=='base'))
                if name=='base':
                    combo(108,1)
                    combo(121,1)
                put(109,'中文 参数\r\nA=B')
                put(110,'-X\r\nutf8')
                put(111,'LABEL=中文=值' + ('\r\nPYTHONUSERBASE='+str(user_base) if name=='base' else ''))
                accept()
            print('PASS native editor: scripts, options, env, explicit and automatic venv')
        saved=settings()
        assert saved['tabs'][1]['name']=='混合解释器' and saved['tabs'][1]['layout']==4
        assert saved['active']==saved['tabs'][1]['id'] and saved['font_size']==15
        panes = saved['tabs'][1]['panes']
        require([p['script'] for p in panes] == [str(project/(name+'.py')) for name in scripts],
                'Wrong script paths after saving')
        require(all('module' not in p and p.get('kind', 'python') == 'python' for p in panes),
                'Unexpected task kind or module field')
        base=saved['tabs'][1]['panes'][2]
        assert base['conda'] and base['user_site']=='enable'
        assert 'priority_modules' not in base and base['prefer_env']
        assert 'compat' not in base and not base['check_external'] and not base['check_ports']
        assert all(p['cwd']==str(project) for p in saved['tabs'][1]['panes'])
        logs=wait_for(a,lambda:log_windows(a,main),'four controls')
        call(ALL_START)
        try:
            wait_for(a,lambda:all('SUCCESS ' in log_text(a,l) for l in logs),'four environments',timeout=30)
        except Exception:
            print([log_text(a,l)[-400:] for l in logs])
            raise
        assert not (root/'modules').exists() and not (root/'NewCmd'/'modules').exists()
        print('PASS 4 mixed workers', 'after reopen' if reopen else 'after editing')
        call(1100)
        wait_for(a,lambda:settings()['active']=='old','switch back')
        call(1101)
        wait_for(a,lambda:settings()['active']!='old','restore')
        assert all('SUCCESS' in log_text(a,l) for l in logs)
        call(ALL_STOP)
        wait_for(a,lambda:not a.children(),'all children stopped')
        time.sleep(.4)
        send(a,main,WM_CLOSE)
        assert proc.wait(timeout=5)==0
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=4)
run(False)
run(True)

