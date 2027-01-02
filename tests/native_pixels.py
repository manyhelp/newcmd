"""Compare actual rendered client areas in the same isolated workspace. No script is started."""
from native_tray import *
from PIL import Image

def compare(old,new):
    root=WORK/('native-pixels-'+str(time.time_ns()))
    root.mkdir()
    panes=[]
    for i in range(4):
        script=root/f'demo{i}.py'
        script.write_text('pass',encoding='ascii')
        panes.append(dict(id=f't{i}',name='任务 '+str(i+1),python=sys.executable,script=str(script),cwd=str(root)))
    profile=dict(active='a',tabs=[dict(name='本地测试',layout=3,id='a',panes=panes)],font_size=14)
    captures=[]
    for idx,binary in enumerate((old,new)):
        exe=root/f'preview{idx}.exe'
        shutil.copyfile(binary,exe)
        comparison_profiles(exe, profile)
        p=subprocess.Popen([str(exe)],cwd=root,env=dict(os.environ,LOCALAPPDATA=str(root)),creationflags=subprocess.CREATE_NO_WINDOW)
        a=psutil.Process(p.pid)
        phase={}
        captures.append(phase)
        try:
            h=wait_for(a,lambda:main_window(a),'main')
            assert a.environ()['LOCALAPPDATA']==str(root) and Path(a.exe())==exe and not a.children()
            viewport(a,h,True)
            def capture(name):
                send(a,h,wc.WM_MOUSELEAVE)
                filename=root.name+'/'+str(idx)+'-'+name
                shot(h,filename)
                with Image.open(WORK/(filename+'.png')) as img:
                    phase[name]=hashlib.sha256(img.tobytes()).hexdigest()
            time.sleep(.4)
            capture('three')
            send(a,h,WM_COMMAND,1006)
            wait_for(a,lambda:log_windows(a,h),'four')
            capture('four')
            for x,y in [(1232,20),(1185,20),(1065,20),(550,60),(1150,435),(189,20)]*5:
                send(a,h,wc.WM_MOUSEMOVE,0,(y<<16)|x)
                gui.UpdateWindow(h)
            capture('after_hover')
            assert phase['four']==phase['after_hover'],'hover artifact'
            send(a,h,WM_COMMAND,1002)
            def dialog():
                found=[]
                gui.EnumWindows(lambda w,_:found.append(w) if owns(a,w) and visible(w) and gui.GetClassName(w)=='#32770' else None,None)
                return found[0] if found else None
            dlg=wait_for(a,dialog,'options')
            name=root.name+'/'+str(idx)+'-options'
            shot(dlg,name)
            with Image.open(WORK/(name+'.png')) as im:phase['options']=hashlib.sha256(im.tobytes()).hexdigest()
            send(a,dlg,WM_COMMAND,2)
            wait_for(a,lambda:not dialog(),'close options')
            assert not a.children()
            send(a,h,WM_CLOSE)
            assert p.wait(timeout=6)==0
        finally:
            if p.poll() is None:p.terminate();p.wait(timeout=5)
    print('Pixel match', {k:v==captures[1][k] for k,v in captures[0].items()}, root)
    (root/'pixels.json').write_text(json.dumps(captures,indent=2),encoding='utf-8')
    assert captures[0]==captures[1]
if __name__=='__main__':compare(*sys.argv[1:])
