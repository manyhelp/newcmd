"""Use a real notification icon, native menu and a disposable profile."""
from pywinauto import Desktop
from native_tray import *
from ctypes import wintypes as W

def run(binary):
    root=WORK/('native-menu-'+str(time.time_ns()))
    root.mkdir()
    exe=root/'menu-test.exe'
    shutil.copyfile(binary,exe)
    cfg=exe.parent / 'workspaces.json'
    short=root/'normal.py'
    short.write_text("print('SHORT_WORKER_OK')",encoding='utf-8')
    fault=root/'fail.py'
    fault.write_text("raise ValueError('EXPECTED_TEST_ERROR')",encoding='utf-8')
    panes=[dict(id='k'+str(i),name=f'任务{i}',script=str(f),python=sys.executable,cwd=str(root)) for i,f in enumerate([short,fault,root/'missing.py'])]
    cfg.write_text(json.dumps(dict(active='demo',font_size=14,tabs=[dict(id='demo',layout=3,name='托盘回归',panes=panes+[dict(id='blank')])])),encoding='utf-8')
    proc=subprocess.Popen([str(exe),'--tray','--start'],cwd=root,env=dict(os.environ,LOCALAPPDATA=str(root)),creationflags=subprocess.CREATE_NO_WINDOW)
    app=psutil.Process(proc.pid)
    def window(cls):
        found=[]
        gui.EnumWindows(lambda w,_:found.append(w) if owns(app,w) and gui.GetClassName(w)==cls else None,None)
        return found[0] if found else None
    def popup():
        gui.PostMessage(h,EVENT,(200<<16)|200,(1<<16)|wc.WM_CONTEXTMENU)
        mw=wait_for(app,lambda:window('#32768'),'native menu',timeout=5)
        hm=send(app,mw,0x1E1)
        assert hm and gui.GetMenuItemCount(hm)==3
        for i in [0,2]:
            text=C.create_unicode_buffer(80)
            f=bind('GetMenuStringW',C.c_int,W.HMENU,W.UINT,W.LPWSTR,C.c_int,W.UINT)
            assert f(hm,i,text,len(text),0x400)>0
            print('menu',text.value,flush=True)
        return mw
    def invoke(m,idx):
        assert owns(app,m) and gui.GetClassName(m)=='#32768'
        ui=Desktop(backend='uia').window(handle=m).wrapper_object()
        elems=ui.descendants(control_type='MenuItem')
        print('menu actions', [obj.window_text() for obj in elems],flush=True)
        assert len(elems)==2 and owns(app,m) and 'NewCmd' in elems[idx].window_text()
        # Some UIA providers dismiss TrackPopupMenu on Invoke without
        # selecting anything. Target only this fixture's native popup, as
        # in native_tabs, and verify the selection before pressing Enter.
        hm=send(app,m,0x1E1)
        state=bind('GetMenuState',C.c_uint,W.HMENU,C.c_uint,C.c_uint)
        def highlighted():
            require(owns(app,m) and window('#32768')==m,'lost private menu')
            for pos in (0,2):
                flags=state(hm,pos,wc.MF_BYPOSITION)
                require(flags!=0xffffffff,'invalid menu handle')
                if flags & wc.MF_HILITE:
                    return pos
            return None
        want=(0,2)[idx]
        for _ in range(2):
            current=highlighted()
            if current==want:
                break
            down=want==0 if current is None else current<want
            key,scan=(wc.VK_DOWN,0x150) if down else (wc.VK_UP,0x148)
            gui.PostMessage(m,wc.WM_KEYDOWN,key,(scan<<16)|1)
            wait_for(app,lambda:highlighted()!=current,'menu highlight',3)
        require(highlighted()==want,'incorrect menu selection')
        gui.PostMessage(m,wc.WM_KEYDOWN,wc.VK_RETURN,(0x1c<<16)|1)

    try:
        h=wait_for(app,lambda:window(CLASS_NAME),'tray only')
        assert app.environ()['LOCALAPPDATA']==str(root) and Path(app.exe())==exe
        time.sleep(2)
        assert not visible(h) and icon(h) and not app.children()
        m=popup()
        invoke(m,0)
        wait_for(app,lambda:visible(h),'show through native popup',timeout=5)
        for _ in range(2):
            txt=[log_text(app,gui.GetDlgItem(h,i)) for i in LOG_IDS[:3]]
            assert 'SHORT_WORKER_OK' in txt[0] and 'EXPECTED_TEST_ERROR' in txt[1] and '找不到脚本' in txt[2],txt
            send(app,h,WM_COMMAND,1009)
            wait_for(app,lambda:not visible(h) and icon(h),'hide again')
            send(app,h,EVENT,0,(1<<16)|0x401)
            wait_for(app,lambda:visible(h),'keyboard restore')
        send(app,h,WM_COMMAND,1009)
        wait_for(app,lambda:not visible(h) and icon(h),'hide')
        m=popup()
        invoke(m,1)
        assert proc.wait(timeout=6)==0
        print('PASS right click menu show, keyboard restore, background script success, exception, missing file, menu quit')
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=5)
if __name__=='__main__':run(sys.argv[1])
