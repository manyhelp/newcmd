"""Isolated multi-tab endurance test: python -B native_many.py path-to-exe [--tasks 48] [--cycles 100] [--hours N].
Uses unique LOCALAPPDATA, no network, desktop-wide keys, configured services or production job control.
"""
from native_tray import *
from native_compare import Gpu
import argparse

WORKER=r'''import os,sys,time
name=sys.argv[1]
print('READY',name,os.getpid(),flush=True)
while not os.path.exists('emit.flag'):time.sleep(.12)
if name=='slot000':
    raise RuntimeError('ISOLATED_FAILURE')
for i in range(12):
    print((name+' 一条中文日志 0123456789abcdefgh\n')*40,end='',flush=True)
    time.sleep(.035)
print('DONE',name,os.getpid(),flush=True)
if sys.argv[2]=='watch':
    while True:
        time.sleep(5)
        print('ALIVE',name,os.getpid(),flush=True)
else:input()
'''

def run(args):
    tasks=args.tasks
    assert 4<=tasks<=48 and tasks%4==0 and 0<=args.hours<=72 and 1<=args.cycles<=1000
    assert psutil.virtual_memory().available>max(tasks*16,512)*2**20
    root=WORK/('native-many-'+str(time.time_ns()))
    root.mkdir()
    exe=root/'many-test.exe'
    shutil.copyfile(args.exe,exe)
    cfg=exe.parent / 'workspaces.json'
    src=root/'sample.py'
    src.write_text(WORKER,encoding='utf-8')
    names=[f'slot{i:03d}' for i in range(tasks)]
    panes=[dict(id=k,name=k,python=sys.executable,script=str(src),cwd=str(root),python_args=['-S'],args=[k,'watch' if args.hours else 'idle']) for k in names]
    tabs=[dict(id=f'tab{i}',name=f'测试组 {i+1}',panes=panes[i*4:i*4+4],layout=4) for i in range(tasks//4)]
    cfg.write_text(json.dumps(dict(active='tab0',tabs=tabs,font_size=14)),encoding='utf-8')
    report=dict(sha256=hashlib.sha256(exe.read_bytes()).hexdigest(),tasks=tasks,cycles=args.cycles,hours=args.hours,points=[])
    path=root/'many.json'
    def save():path.write_text(json.dumps(report,indent=2),encoding='utf-8')
    p=subprocess.Popen([str(exe)],cwd=root,env=dict(os.environ,LOCALAPPDATA=str(root)),creationflags=subprocess.CREATE_NO_WINDOW)
    app=psutil.Process(p.pid)
    handle=gpu=None
    def wait(fn,why,timeout=15):
        end=time.monotonic()+timeout
        while time.monotonic()<end:
            assert app.is_running()
            if (value:=fn()):return value
            time.sleep(.025)
        raise TimeoutError(why)
    def sample(title):
        assert owns(app,h)
        m=app.memory_info()
        info=dict(title=title,elapsed=round(time.monotonic()-started,2),threads=app.num_threads(),handles=app.num_handles(),private=round(m.private/2**20,3),rss=round(m.rss/2**20,3),gdi=RES(int(handle),0),user=RES(int(handle),1),gpu=gpu.sample())
        report['points'].append(info)
        save()
        print(info,flush=True)
    def logs_ready(expected,required):
        windows=log_windows(app,h)
        return windows and all((required+' '+n) in log_text(app,hwnd) for n,hwnd in zip(expected,windows))
    def act(cmd):send(app,h,WM_COMMAND,cmd)
    def hide():
        act(1009)
        wait(lambda:not visible(h) and icon(h),'tray registered')
    def restore():
        send(app,h,EVENT,0,(1<<16)|0x400)
        wait(lambda:visible(h) and not icon(h) and log_windows(app,h),'restore all controls')
    def children():return sorted(proc.pid for proc in app.children())
    try:
        started=time.monotonic()
        h=wait(lambda:main_window(app),'test UI')
        assert Path(app.exe())==exe and Path(app.environ()['LOCALAPPDATA'])==root
        handle=win32api.OpenProcess(0x0400,False,p.pid)
        gpu=Gpu(p.pid)
        viewport(app,h,True)
        print('Many workers test',report['sha256'],path,flush=True)
        for i in range(len(tabs)):
            if i:
                act(1100+i)
                wait(lambda:(wins:=log_windows(app,h)) and all('sample.py' in log_text(app,w) and 'READY' not in log_text(app,w) for w in wins),'tab ready')
            act(ALL_START)
            wait(lambda:len(children())==(i+1)*4,'four new jobs')
            wait(lambda:logs_ready(names[i*4:i*4+4],'READY'),'pane identity')
            assert psutil.virtual_memory().available>400*2**20
        ids={}
        for child in app.children():
            cmd=child.cmdline()
            assert Path(child.cwd())==root and str(src) in cmd and cmd[-2] in names and Path(child.exe())==Path(sys.executable)
            ids[cmd[-2]]=child.pid
        assert len(ids)==tasks
        app_cpu=lambda:sum(app.cpu_times()[:2])
        time.sleep(1)
        sample('all visible tab plus background tabs')
        hide()
        time.sleep(2.3)
        sample('all in tray')
        start=time.monotonic()
        before=app_cpu()
        (root/'emit.flag').touch()
        failed=ids.pop('slot000')
        wait(lambda:len(children())==tasks-1 and not psutil.pid_exists(failed),'one isolated failure')
        time.sleep(2)
        report['hidden_output_cpu_seconds']=round(app_cpu()-before,6)
        report['hidden_output_seconds']=round(time.monotonic()-start,3)
        assert children()==sorted(ids.values())
        sample('after fault')
        restore()
        for i in range(len(tabs)-1,-1,-1):
            if i!=len(tabs)-1:act(1100+i)
            def done():
                wins=log_windows(app,h)
                if not wins:return False
                for j,w in enumerate(wins):
                    k=names[i*4+j]
                    marker=f'DONE {k} {ids[k]}' if k in ids else 'ISOLATED_FAILURE'
                    # With --hours a later heartbeat may have displaced the DONE line.
                    if marker not in log_text(app,w) and not (args.hours and ('ALIVE '+k) in log_text(app,w)):return False
                return True
            wait(done,'all markers in tab '+str(i))
        print('PASS all tab markers, one expected failure and survivors',len(ids),flush=True)
        sample('all tabs inspected')
        lat=[]
        for cycle in range(1,args.cycles+1):
            hide()
            if cycle in [1,10,args.cycles] or cycle%25==0:sample(f'hidden {cycle}')
            t=time.monotonic()
            restore()
            wait(done,'history after restore')
            lat.append(1000*(time.monotonic()-t))
            if cycle in [1,10,args.cycles] or cycle%25==0:
                assert children()==sorted(ids.values())
                sample(f'restored {cycle}')
        report['restore_ms']={'median':round(statistics.median(lat),2),'max':round(max(lat),2)}
        hide()
        time.sleep(3)
        sample('settled')
        if args.hours:
            start=time.monotonic()
            while (remaining:=args.hours*3600-(time.monotonic()-start))>0:
                time.sleep(min(60,remaining))
                assert children()==sorted(ids.values()) and icon(h)
                send(app,h,0)
                sample('long run')
        restore()
        assert children()==sorted(ids.values())
        for i in range(len(tabs)):
            if i:act(1100+i)
            wait(done,'final tab '+str(i))
            act(ALL_STOP)
            wait(lambda:len(children())==tasks-(i+1)*4,'remaining jobs')
        wait(lambda:not app.children(recursive=True),'no remaining test process')
        assert not any(psutil.pid_exists(v) for v in ids.values())
        time.sleep(.5)
        sample('stopped')
        send(app,h,WM_CLOSE)
        assert p.wait(timeout=8)==0
        report.update(survivors=len(ids),complete=True,cleanup=True)
        save()
        print('PASS',report['restore_ms'],path,flush=True)
    finally:
        if gpu:gpu.close()
        if handle:handle.Close()
        if p.poll() is None:
            p.terminate()
            p.wait(timeout=6)

if __name__=='__main__':
    parser=argparse.ArgumentParser()
    parser.add_argument('exe')
    parser.add_argument('--tasks',type=int,default=48)
    parser.add_argument('--cycles',type=int,default=100)
    parser.add_argument('--hours',type=float,default=0)
    run(parser.parse_args())
