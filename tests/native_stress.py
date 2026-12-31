"""Isolated 4 x 75k lines, launch guard, and Windows Job cleanup checks."""
from native_perf import *
import win32gui

def run(guard=False):
    folder=WORK/('native-stress-'+str(time.time_ns()))
    folder.mkdir()
    exe=folder/'native-load.exe'
    shutil.copyfile(sys.argv[-1],exe)
    scripts=folder/'workers'
    scripts.mkdir()
    names=[f'worker_{folder.name[-12:]}_{i}' for i in range(4)] if guard else ['w1','w2','w3','w4']
    panes=[]
    for i,n in enumerate(names):
        path=scripts/(n+'.py')
        source='raise SystemExit(70)' if guard else """import os,time
payload='实时输出 | 工作线程正常 | 中文字符 | 0123456789\\\\n'*150
print('READY',os.getpid())
for n in range(500):
    print(payload+'batch='+str(n))
    time.sleep(.03)
print("COMPLETE",os.getpid())
time.sleep(60)
"""
        path.write_text(source.replace('\\\\n','\\n'),encoding='utf-8')
        panes.append(dict(id='worker'+str(i),name=n,script=str(path),cwd=str(scripts),python=sys.executable,conda=False,check_external=guard))
    tab=dict(id='example',name='模拟压力测试',layout=3 if guard else 4,panes=panes)
    config=exe.parent / 'workspaces.json'
    config.write_text(json.dumps(dict(active='example',font_size=14,tabs=[tab])),encoding='utf-8')
    p=subprocess.Popen([str(exe)],cwd=folder,env=dict(os.environ,LOCALAPPDATA=str(folder)),creationflags=subprocess.CREATE_NO_WINDOW)
    a=psutil.Process(p.pid)
    external=[]
    try:
        if guard:
            other=folder/'external'
            other.mkdir()
            for name in names[:3]:
                target=other/(name+'.py')
                target.write_text('import time\ntime.sleep(60)\n',encoding='utf-8')
                external.append(subprocess.Popen([sys.executable,'-S',str(target)],cwd=other,creationflags=subprocess.CREATE_NO_WINDOW))
        main=wait_for(a,lambda:main_window(a),'native window')
        assert a.environ()['LOCALAPPDATA']==str(folder)
        logs=[win32gui.GetDlgItem(main,i) for i in LOG_IDS[:tab['layout']]]
        wait_for(a,lambda:all(n+'.py' in log_text(a,h) for n,h in zip(names,logs)),'fixture names')
        send(a,main,WM_COMMAND,ALL_START)
        if guard:
            wait_for(a,lambda:all('已在运行' in log_text(a,h) for h in logs),'duplicate guard')
            assert not a.children()
            assert all(worker.poll() is None and str(worker.pid) in log_text(a,h) for worker,h in zip(external,logs))
            print('PASS duplicate check blocked 3 private tasks by name across directories')
            send(a,main,WM_CLOSE)
            assert p.wait(timeout=5)==0
            return
        wait_for(a,lambda:len(a.children())==4,'four workers')
        procs=a.children()
        times=[]
        mark=time.monotonic()
        while time.monotonic()-mark<42:
            start=time.perf_counter()
            send(a,main,0)
            texts=[log_text(a,h) for h in logs]
            times.append(1000*(time.perf_counter()-start))
            if all('COMPLETE' in line for line in texts):break
            time.sleep(.12)
        assert all('COMPLETE' in line and 'batch=499' in line for line in texts)
        assert max(times)<2000 and len(times)>20
        print('PASS 300,000 output lines, samples',len(times),'max ms',round(max(times),2),'median ms',round(statistics.median(times),2))
        assert owns(a,main)
        win32gui.PostMessage(main,WM_CLOSE,0,0)
        def confirm():
            found=[]
            win32gui.EnumWindows(lambda w,_:found.append(w) if owns(a,w) and visible(w) and win32gui.GetClassName(w)=='#32770' else None,None)
            return found[0] if found else None
        d=wait_for(a,confirm,'active job confirmation')
        send(a,d,WM_COMMAND,7)
        time.sleep(.3)
        assert a.is_running() and all(proc.is_running() for proc in procs)
        p.terminate()
        p.wait(timeout=5)
        gone,alive=psutil.wait_procs(procs,timeout=6)
        assert not alive
        print('PASS cancel close, forced termination cleanup of 4 test workers')
    finally:
        for worker in external:
            if worker.poll() is None:
                worker.terminate()
            worker.wait(timeout=5)
        if p.poll() is None:
            p.terminate()
            p.wait(timeout=5)

if __name__=='__main__':
    if '--check-existing' in sys.argv[1:]:run(True)
    run()

