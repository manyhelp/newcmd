r"""Exercise a private 3-pane profile. No global input and no real service scripts.
Usage: python -B native_tray.py .\NewCmd.exe
"""
from native_perf import *
import win32gui as gui
import win32con as wc
import win32api
import win32pdh as pdh
from native_visual import shot

TASK=r'''import os,time,sys
from pathlib import Path
key=Path(__file__).stem
print("INITIAL",key,os.getpid())
started=False
n=0
while not Path("output").exists():
    if Path("change").exists() and not started:
        print("KEEP",key,os.getpid())
        started=True
    time.sleep(.05)
while not Path("quiet").exists():
    print("".join(f"task {key} {n:07}  实时输出  hello world  {'X'*22}\n" for k in range(80)),end="")
    n+=1
    if n%10==0:Path(key+'.count').write_text(str(n))
    time.sleep(.05)
print("END",key,n,os.getpid())
while True:
    a=input()
    print("REPLY",a)
'''

EVENT=0x8000+17
GET_PROP=bind('GetPropW',W.HANDLE,W.HWND,W.LPCWSTR)
RES=bind('GetGuiResources',W.DWORD,W.HANDLE,W.DWORD)

class IconIdentifier(C.Structure):
    _fields_=[('size',W.DWORD),('window',W.HWND),('uid',W.UINT),('guid',C.c_ubyte*16)]
def icon(h):
    data=IconIdentifier(C.sizeof(IconIdentifier),h,1)
    rc=W.RECT()
    hr=C.windll.shell32.Shell_NotifyIconGetRect(C.byref(data),C.byref(rc))
    return hr>=0

def gpu_info(pid):
    q=pdh.OpenQuery()
    try:
        fields=['Dedicated Usage','Shared Usage']
        handles=[pdh.AddEnglishCounter(q,'\\GPU Process Memory(*)\\'+n) for n in fields]
        pdh.CollectQueryData(q)
        result=[]
        for k in handles:
            a=pdh.GetFormattedCounterArray(k,pdh.PDH_FMT_DOUBLE)
            if isinstance(a,tuple):a=a[-1]
            values=[v for n,v in a.items() if n.startswith('pid_'+str(pid)+'_')]
            result.append(round(sum(values)/2**20,2) if values else None)
        return result
    except Exception as e:
        print('GPU counters unavailable',type(e).__name__,str(e)[:100])
        return None
    finally:pdh.CloseQuery(q)

def test(binary):
    root=WORK/('native-tray-'+str(time.time_ns()))
    root.mkdir()
    exe=root/'tray-fixture.exe'
    shutil.copyfile(binary,exe)
    config=exe.parent / 'workspaces.json'
    panes=[]
    for i in range(3):
        py=root/f'work{i}.py'
        py.write_text(TASK,encoding='utf-8')
        panes.append(dict(id='w'+str(i),name='测试任务 '+str(i),python=sys.executable,script=str(py),cwd=str(root)))
    cfg=dict(active='tray',tabs=[dict(name='托盘验证',id='tray',layout=3,panes=panes+[dict(id='empty')])],font_size=14)
    config.write_text(json.dumps(cfg),encoding='utf-8')
    env=dict(os.environ,LOCALAPPDATA=str(root))
    proc=subprocess.Popen([str(exe),'--tray','--start'],cwd=root,env=env,creationflags=subprocess.CREATE_NO_WINDOW)
    a=psutil.Process(proc.pid)
    report=dict(sha256=hashlib.sha256(exe.read_bytes()).hexdigest(),phases={})
    process_handle=win32api.OpenProcess(0x0400,False,proc.pid)
    def main():
        found=[]
        gui.EnumWindows(lambda w,_: found.append(w) if owns(a,w) and gui.GetClassName(w)==CLASS_NAME else None,None)
        return found[0] if found else None
    def wait(f,title,t=13):
        return wait_for(a,f,title,timeout=t)
    h=None
    def controls():
        result=[]
        gui.EnumChildWindows(h,lambda w,_:result.append(w) if owns(a,w) else None,None)
        return result
    def logs():return [gui.GetDlgItem(h,k) for k in LOG_IDS[:3]]
    def modes():return [GET_PROP(x,'NewCmd.TailBackend') or 0 for x in logs()]
    def text_at(i):return log_text(a,logs()[i])
    def cmd(i):send(a,h,WM_COMMAND,i)
    def workers():
        return sorted(p.pid for p in a.children() if p.name().lower()=='python.exe' and Path(p.cwd())==root)
    def bounds():
        wait(lambda:not visible(h) and not controls(),'hide and destroy widgets')
        assert icon(h),'shell icon not registered'
        assert workers()==ids
    def back():
        send(a,h,EVENT,0,(1<<16)|0x400)
        wait(lambda:visible(h) and len(controls())==9,'restore widgets')
        assert not icon(h)
        assert workers()==ids
    def click_tray():
        # Toolbar now includes four layout buttons. Locate the tray button
        # relative to the right edge at the two toolbar breakpoints.
        scale=get_dpi(h)/96
        width=gui.GetClientRect(h)[2]
        x=width-round(((497 if width/scale>=1100 else 409)-25)*scale)
        y=round(22*scale)
        for message,b in [(wc.WM_LBUTTONDOWN,1),(wc.WM_LBUTTONUP,0)]:
            send(a,h,message,b,(y<<16)+x)
        bounds()
    def edit(i,t):
        buf=C.create_unicode_buffer(t)
        send(a,gui.GetDlgItem(h,i),wc.WM_SETTEXT,0,C.addressof(buf))
    def again(*args):
        p=subprocess.Popen([str(exe),*args],cwd=root,env=env,creationflags=subprocess.CREATE_NO_WINDOW)
        assert p.wait(timeout=5)==0
    def measure(title,duration):
        time.sleep(.6)
        send(a,h,0)
        cpu=a.cpu_times()
        t=time.monotonic()
        data=[]
        for i in range(duration*2+1):
            time.sleep(max(0,t+i*.5-time.monotonic()))
            m=a.memory_info()
            data.append((m.private/2**20,m.rss/2**20))
        dt=time.monotonic()-t
        end=a.cpu_times()
        usage=(end.user+end.system-cpu.user-cpu.system)*100/dt
        send(a,h,0)
        assert workers()==ids
        item=dict(seconds=round(dt,3),cpu_one_core_pct=round(usage,3),mean_private_mib=round(statistics.mean(v[0] for v in data),2),mean_working_set_mib=round(statistics.mean(v[1] for v in data),2),gdi=RES(int(process_handle),0),user=RES(int(process_handle),1),child_windows=len(controls()),gpu_dedicated_shared_mib=gpu_info(a.pid))
        print(title,item,flush=True)
        report['phases'][title]=item
        (root/'tray.json').write_text(json.dumps(report,indent=2),encoding='utf-8')
    def dialog():
        matches=[]
        gui.EnumWindows(lambda w,_:matches.append(w) if owns(a,w) and visible(w) and gui.GetClassName(w)=='#32770' else None,None)
        return matches[0] if matches else None
    try:
        h=wait(main,'hidden main')
        assert a.environ()['LOCALAPPDATA']==str(root) and Path(a.exe())==exe
        ids=wait(lambda:workers() if len(workers())==3 else None,'background workers')
        print('START',a.pid,h,ids,'visible',visible(h),'icon',icon(h),'children',controls(),flush=True)
        bounds()
        assert not any('msftedit.dll' in m.path.lower() for m in a.memory_maps())
        measure('cold_tray',5)
        # Restore on shell selection, check active PIDs, manual clear and drafts.
        back()
        viewport(a,h,True)
        wait(lambda:all('INITIAL work'+str(i) in text_at(i) for i in range(3)),'original output')
        shot(h,'tray-main')
        measure('quiet_visible',4)
        cmd(2010)
        wait(lambda:'INITIAL' not in text_at(0),'clear output')
        edit(2001,'未发送的中文草稿')
        cmd(2108)
        wait(lambda:visible(gui.GetDlgItem(h,2102)),'search field')
        edit(2102,'KEEP')
        wait(lambda:'没有匹配' in text_at(1),'filter')
        click_tray()
        (root/'change').touch()
        send(a,h,gui.RegisterWindowMessage('TaskbarCreated'))
        time.sleep(.6)
        bounds()
        again('--tray','--start')
        time.sleep(.4)
        bounds()
        again()
        wait(lambda:visible(h) and len(controls())==9 and 'KEEP' in text_at(0),'second invocation restores')
        assert 'INITIAL' not in text_at(0) and 'INITIAL' not in text_at(1)
        assert 'KEEP' in text_at(1) and 'INITIAL' in text_at(2) and 'KEEP' in text_at(2)
        assert log_text(a,gui.GetDlgItem(h,2001))=='未发送的中文草稿'
        assert log_text(a,gui.GetDlgItem(h,2102))=='KEEP'
        cmd(2108)
        wait(lambda:'INITIAL' in text_at(1),'unfilter')
        click_tray()
        measure('quiet_tray',4)
        back()
        print('PASS cold launch, button, icon, single instance, clear, filter and draft',flush=True)
        (root/'output').touch()
        wait(lambda:modes()==[2,2,2],'three hardware targets',15)
        measure('gpu_visible',6)
        click_tray()
        def counts():
            return [int((root/f'work{i}.count').read_text() or 0) for i in range(3)]
        c1=counts()
        measure('busy_tray',7)
        c2=counts()
        assert all(y>x for x,y in zip(c1,c2))
        bounds()
        print('PASS output while hidden',c1,c2,flush=True)
        (root/'quiet').touch()
        measure('settled_tray',5)
        measure('tray_after_30s',18)
        bounds()
        back()
        wait(lambda:all('END work'+str(i) in text_at(i) for i in range(3)),'all tail markers')
        assert sorted(int(text_at(i).split('END work'+str(i))[1].split()[1]) for i in range(3))==ids
        cmd(2003)
        wait(lambda:'REPLY 未发送的中文草稿' in text_at(0),'input after release')
        for i in range(6):
            cmd(1009)
            bounds()
            back()
        measure('restored',2)
        assert 'REPLY 未发送的中文草稿' in text_at(0)
        print('PASS continued logging, stdin, repeated transitions',flush=True)
        cmd(1002)
        d=wait(dialog,'display preferences')
        for i in [118,119]:
            box=gui.GetDlgItem(d,i)
            assert send(a,box,wc.BM_GETCHECK)==0
            send(a,box,wc.BM_SETCHECK,1)
        shot(d,'tray-options')
        send(a,d,WM_COMMAND,1)
        wait(lambda:not dialog(),'save')
        saved=json.loads(config.read_text(encoding='utf-8'))
        assert saved['minimize_to_tray'] and saved['close_to_tray']
        send(a,h,wc.WM_SYSCOMMAND,wc.SC_MINIMIZE)
        bounds()
        back()
        send(a,h,WM_CLOSE)
        bounds()
        # Explicit exit command dispatched by the tray menu.
        gui.PostMessage(h,0x8000+18,0,0)
        d=wait(dialog,'confirmation')
        send(a,d,WM_COMMAND,wc.IDNO)
        wait(lambda:not dialog(),'cancel exit')
        bounds()
        gui.PostMessage(h,0x8000+18,0,0)
        d=wait(dialog,'confirmation')
        send(a,d,WM_COMMAND,wc.IDYES)
        assert proc.wait(timeout=8)==0
        time.sleep(.25)
        assert not any(psutil.pid_exists(pid) for pid in ids)
        print('PASS minimize and close preferences, cancel exit, explicit quit',flush=True)
        report.update(complete=True,same_pids=True,counts_before=c1,counts_after=c2)
        (root/'tray.json').write_text(json.dumps(report,indent=2),encoding='utf-8')
        print('SAVED',root/'tray.json')
    finally:
        process_handle.Close()
        if proc.poll() is None:
            print('Cleanup test instance',proc.pid,'visible',visible(h) if h else None,flush=True)
            proc.terminate()
            proc.wait(timeout=6)
if __name__=='__main__':test(sys.argv[1])

