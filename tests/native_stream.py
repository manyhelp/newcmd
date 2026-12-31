"""Interactive integration for NewCmd hardware/compact log renderers.
Run in a 100% scaling Windows desktop with Python, pywin32, psutil and Pillow.
Uses only a temporary profile and three/four synthetic workers.
"""
from native_perf import *
from native_visual import shot
import win32gui as gui
import win32con as wc

def test(binary):
    root=WORK/("native-render-"+str(time.time_ns()))
    exe,config,expected=setup(root,Path(binary))
    process=subprocess.Popen([str(exe)],cwd=root,env=dict(os.environ,LOCALAPPDATA=str(root)),
                             creationflags=subprocess.CREATE_NO_WINDOW)
    a=psutil.Process(process.pid)
    finished=False
    try:
        h=wait_for(a,lambda:main_window(a),'test window')
        viewport(a,h,True)
        check_isolation(a,h,exe,config,expected)
        logs=log_windows(a,h)
        prop=bind('GetPropW',W.HANDLE,W.HWND,W.LPCWSTR)
        def mode():return [prop(x,'NewCmd.TailBackend') or 0 for x in logs]
        def request(n):send(a,h,WM_COMMAND,n)
        def form():
            request(1002)
            def find():
                matches=[]
                gui.EnumWindows(lambda w,_:matches.append(w) if owns(a,w) and visible(w) and gui.GetClassName(w)=='#32770' else None,None)
                return matches[0] if matches else None
            return wait_for(a,find,'display dialog')
        def change(want,save):
            d=form()
            b=gui.GetDlgItem(d,117)
            assert send(a,b,wc.BM_GETCHECK)==int(want)
            if not save:shot(d,'native-preferences')
            if save:
                send(a,b,wc.BM_SETCHECK,int(not want))
                assert send(a,b,wc.BM_GETCHECK)==int(not want)
            send(a,d,WM_COMMAND,1 if save else 2)
            wait_for(a,lambda:not gui.IsWindow(d),'close display dialog')
            if save:
                # The modal window closes before the owner saves. Wait for the
                # owner to process another message before opening the JSON.
                send(a,h,0)
                wait_for(a,lambda:json.loads(config.read_text(encoding='utf-8'))['gpu_logs']==(not want),'renderer preference saved')
        change(True,False)
        check_isolation(a,h,exe,config,expected)
        request(ALL_START)
        wait_for(a,lambda:len(list(root.glob('*.ready')))==4,'workers',timeout=22)
        before=workers(a,expected['tabs'][0]['panes'])
        (root/'go.tmp').write_text(str(time.monotonic()+.25),encoding='ascii')
        (root/'go.tmp').rename(root/'go')
        last=None
        for _ in range(60):
            m=mode()
            if m!=last:
                print('mode',m,'minimized',iconic(h),'workers',len(a.children()),flush=True)
                last=m
            if m==[2]*4:break
            time.sleep(.09)
        if m!=[2]*4:
            print('tail', [log_text(a,k)[-220:] for k in logs])

        wait_for(a,lambda:mode()==[2]*4,'hardware output',timeout=8)
        shot(h,'native-hardware')
        print('PASS all four Direct2D renderers',mode(),flush=True)
        send(a,logs[0],wc.WM_VSCROLL,wc.SB_TOP)
        wait_for(a,lambda:mode()[0]==0 and send(a,logs[0],0x00CE)==0,'expand history')
        first=log_text(a,logs[0])
        time.sleep(.55)
        assert len(first)>10000 and first==log_text(a,logs[0])
        request(LOG_IDS[0]+11)
        wait_for(a,lambda:mode()[0]==2,'return to GPU')
        print('PASS pause on history; resume tail',flush=True)
        change(True,True)
        wait_for(a,lambda:mode()==[1]*4,'GDI fallback')
        shot(h,'native-gdi')
        request(LOG_IDS[1]+8)
        field=gui.GetDlgItem(h,LOG_IDS[1]+2)
        for value in ['nevermatches','实时输出']:
            s=C.create_unicode_buffer(value)
            send(a,field,wc.WM_SETTEXT,0,C.addressof(s))
            expected_text='没有匹配的日志' if value=='nevermatches' else value
            wait_for(a,lambda:expected_text in log_text(a,logs[1]),'filter '+value)
            assert mode()[1]==0
        request(LOG_IDS[1]+8)
        change(False,True)
        wait_for(a,lambda:mode()==[2]*4,'GPU after toggle')
        gui.ShowWindow(h,wc.SW_MINIMIZE)
        wait_for(a,lambda:iconic(h) and mode()==[0]*4,'release when minimized')
        gui.ShowWindow(h,wc.SW_RESTORE)
        wait_for(a,lambda:mode()==[2]*4,'GPU after restore')
        print('PASS GPU toggle, filter, minimize and restore',flush=True)
        wait_for(a,lambda:len(list(root.glob('*.done')))==4 and mode()==[0]*4,'native mode after burst',timeout=24)
        assert workers(a,expected['tabs'][0]['panes'])==before
        assert all(('FINISHED bench'+str(i)) in log_text(a,x) for i,x in enumerate(logs))
        print('PASS all panes caught up. Private MiB after burst',round(a.memory_info().private/2**20,2))
        request(ALL_STOP)
        wait_for(a,lambda:not a.children(recursive=True),'stop test workers')
        time.sleep(.4)
        send(a,h,WM_CLOSE)
        assert process.wait(timeout=6)==0
        finished=True
    finally:
        if not finished and process.poll() is None:
            if 'mode' in locals():print('Last state',mode(),len(a.children()),iconic(h),flush=True)
            process.terminate()
            process.wait(timeout=6)

if __name__=='__main__':test(sys.argv[1])

