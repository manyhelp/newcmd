"""Compare installed release binaries using only disposable data and known script/GUI PIDs.
Usage: python -B native_compare.py path-to-exe label [--gdi]
Requires a Windows desktop, pywin32, Pillow, psutil. Units: MiB and percent of one logical CPU.
"""
from native_tray import *
import math

TASK = r'''import sys,time
from pathlib import Path
k=Path(__file__).stem
print("READY",k,flush=True)
for phase in ("filter","stream","busy"):
    gate=Path(phase+".go")
    while not gate.exists(): time.sleep(.04)
    start,count=gate.read_text(encoding='ascii').split()
    start=float(start)
    for batch in range(int(count)):
        time.sleep(max(0,start+batch*.05-time.monotonic()))
        print(''.join(f'{k} {i:07} 模拟日志  数据刷新  {"Needle" if i%307==0 else "sample"} 0123456789abcdef 0123456789abcdef\n' for i in range(batch*60,(batch+1)*60)),end='',flush=True)
    print("Needle END",phase,k,flush=True)
    Path(k+'.'+phase).touch()
input()
'''

class Gpu:
    def __init__(self,pid):
        self.pid=f'pid_{pid}_'
        self.q=pdh.OpenQuery()
        self.c=[]
        for name in ['Dedicated Usage','Shared Usage']:
            self.c.append(pdh.AddEnglishCounter(self.q,'\\GPU Process Memory(*)\\'+name))
        pdh.CollectQueryData(self.q)
    def sample(self):
        pdh.CollectQueryData(self.q)
        result=[]
        for c in self.c:
            data=pdh.GetFormattedCounterArray(c,pdh.PDH_FMT_DOUBLE)
            if isinstance(data,tuple):data=data[-1]
            if not data:raise RuntimeError('GPU counters unavailable')
            values=[v for n,v in data.items() if n.startswith(self.pid)]
            result.append(round(sum(values)/2**20,5) if values else None)
        return result
    def close(self):pdh.CloseQuery(self.q)

def main(binary,label):
    assert label.replace('-','').isalnum()
    root=WORK/('compare-'+label+'-'+str(time.time_ns()))
    root.mkdir()
    exe=root/'test-ui.exe'
    shutil.copyfile(binary,exe)
    panes=[]
    for i in range(4):
        py=root/f'synth{i}.py'
        py.write_text(TASK,encoding='utf-8')
        panes.append(dict(name=py.stem,script=str(py),python=sys.executable,python_args=['-S'],cwd=str(root),id=py.stem))
    spec=dict(active='only',font_size=14,gpu_logs='--gdi' not in sys.argv,tabs=[dict(id='only',name='NewCmd 测试',layout=4,panes=panes)])
    comparison_profiles(exe, spec)
    report=dict(label=label,sha256=hashlib.sha256(exe.read_bytes()).hexdigest(),fixture=hashlib.sha256(TASK.encode()).hexdigest(),cores=psutil.cpu_count(),gpu=spec['gpu_logs'],phases={})
    file=root/'result.json'
    def save():
        file.write_text(json.dumps(report,indent=2),encoding='utf-8')
    proc=subprocess.Popen([str(exe),'--tray','--start'],cwd=root,env=dict(os.environ,LOCALAPPDATA=str(root)),creationflags=subprocess.CREATE_NO_WINDOW)
    app=psutil.Process(proc.pid)
    def main_handle():
        matches=[]
        gui.EnumWindows(lambda w,_:matches.append(w) if owns(app,w) and gui.GetClassName(w)==CLASS_NAME else None,None)
        return matches[0] if len(matches)==1 else None
    def check():
        return sorted(c.pid for c in app.children() if Path(c.cwd())==root)==ids
    def act(key):send(app,h,WM_COMMAND,key)
    def wait(fn,why):return wait_for(app,fn,why,timeout=16)
    def restore():
        send(app,h,EVENT,0,(1<<16)|0x400)
        wait(lambda:visible(h) and log_windows(app,h),'four restored')
        viewport(app,h,True)
        assert check()
    def hide():
        act(1009)
        wait(lambda:not visible(h) and icon(h),'hidden tray')
        assert check()
    def toggle_filter(enable):
        for i in LOG_IDS:
            act(i+8)
            field=wait(lambda:gui.GetDlgItem(h,i+2),'search field')
            wait(lambda:bool(visible(field))==enable,'filter toggle')
            if enable:
                query=C.create_unicode_buffer('nEEdLe')
                send(app,field,wc.WM_SETTEXT,0,C.addressof(query))
        print('filter',enable,gui.GetClientRect(h),[bool(visible(gui.GetDlgItem(h,i))) for i in LOG_IDS],flush=True)
        if enable:
            def ready():
                logs=log_windows(app,h)
                return logs and all('没有匹配' in log_text(app,w) for w in logs)
            wait(ready,'filter ready')
    def begin(phase,count):
        tmp=root/'start.tmp'
        tmp.write_text(f'{time.monotonic()+.2} {count}',encoding='ascii')
        tmp.rename(root/(phase+'.go'))
        time.sleep(2.25)
    def finish(phase,verify=True):
        wait(lambda:len(list(root.glob('synth*.'+phase)))==4,phase+' workers done')
        if verify:verify_all(phase)
    def verify_all(phase):
        wait(lambda:(wins:=log_windows(app,h)) and all('Needle END '+phase+' synth'+str(i) in log_text(app,w) for i,w in enumerate(wins)),phase+' end markers')
        if phase=='filter':
            for w in log_windows(app,h):
                lines=log_text(app,w).splitlines()
                assert len(lines)>2 and all('Needle' in s for s in lines if s),lines[-2:]
    def measure(key,secs,hover=False):
        is_hidden=not visible(h)
        if not is_hidden:viewport(app,h)
        assert check()
        windows=[] if is_hidden else log_windows(app,h)
        samples=[]
        lag=[]
        counts=[0,0,0]
        def stamp():
            t=app.cpu_times()
            return t.user+t.system
        def read():
            m=app.memory_info()
            d,s=gpu.sample()
            for w in windows:counts[GET_PROP(w,'NewCmd.TailBackend') or 0]+=1
            samples.append([round(time.perf_counter()-start,5),round(m.private/1048576,5),round(m.rss/1048576,5),d,s])
            t=time.perf_counter()
            send(app,h,0)
            lag.append(round((time.perf_counter()-t)*1000,4))
        start=time.perf_counter()
        cpu=stamp()
        if hover:
            # Exactly 240 toolbar changes with synchronous redraw. Never move the system cursor.
            for i in range(240):
                if i%24==0:read()
                time.sleep(max(0,start+i/40-time.perf_counter()))
                send(app,h,wc.WM_MOUSEMOVE,0,(22<<16)+(1110 if i%2 else 1228))
                gui.UpdateWindow(h)
            send(app,h,wc.WM_MOUSELEAVE)
            gui.UpdateWindow(h)
            read()
        else:
            for i in range(secs*2+1):
                time.sleep(max(0,start+i*.5-time.perf_counter()))
                read()
        elapsed=time.perf_counter()-start
        consumed=stamp()-cpu
        assert check() and (bool(visible(h))!=is_hidden)
        if is_hidden:assert icon(h)
        def avg(i):
            v=[s[i] for s in samples if s[i]!=None]
            return round(statistics.mean(v),4) if v else None
        def peak(i):
            v=[s[i] for s in samples if s[i]!=None]
            return max(v) if v else None
        item=dict(seconds=round(elapsed,4),cpu_seconds=consumed,core_pct=round(consumed/elapsed*100,4),private=avg(1),peak_private=peak(1),rss=avg(2),dedicated=avg(3),shared=avg(4),peak_dedicated=peak(3),peak_shared=peak(4),gpu_matches=sum(s[3]!=None for s in samples),backends=counts,threads=app.num_threads(),handles=app.num_handles(),gdi=RES(int(handle),0),user=RES(int(handle),1),max_ms=max(lag))
        print(key,item,flush=True)
        item.update(samples=samples,ping_ms=lag)
        report['phases'][key]=item
        save()
    gpu=handle=None
    print('TEST',label,report['sha256'],file,flush=True)
    try:
        h=wait(main_handle,'private tray instance')
        assert Path(app.exe())==exe and Path(app.environ()['LOCALAPPDATA'])==root and not visible(h)
        wait(lambda:len(app.children())==4,'four workers')
        ids=workers(app,panes)
        report['workers']=ids
        handle=win32api.OpenProcess(0x0400,False,proc.pid)
        gpu=Gpu(proc.pid)
        time.sleep(2.3)
        measure('cold_tray',4)
        restore()
        wait(lambda:all('READY' in log_text(app,w) for w in log_windows(app,h)),'ready')
        time.sleep(1)
        measure('quiet',4)
        measure('hover',4,True)
        toggle_filter(True)
        begin('filter',225)
        measure('filter',8)
        finish('filter')
        toggle_filter(False)
        time.sleep(.7)
        begin('stream',270)
        measure('stream',10)
        finish('stream')
        assert report['phases']['stream']['backends'][2 if spec['gpu_logs'] else 1]>0
        hide()
        begin('busy',185)
        measure('busy_tray',6)
        finish('busy',False)
        time.sleep(3)
        measure('settled_tray',5)
        restore()
        verify_all('busy')
        assert workers(app,panes)==ids
        act(ALL_STOP)
        wait(lambda:not app.children(recursive=True),'stop fixtures')
        time.sleep(.35)
        send(app,h,WM_CLOSE)
        assert proc.wait(timeout=7)==0
        report['complete']=True
        save()
        print('PASS',file,flush=True)
    finally:
        if gpu:gpu.close()
        if handle:handle.Close()
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)

if __name__=='__main__':main(sys.argv[1],sys.argv[2])
