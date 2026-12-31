from native_perf import *
import win32gui as gui
import win32ui as ui
import win32con as con
from PIL import Image

def shot(hwnd,name):
    time.sleep(.35)
    _,_,w,h=gui.GetClientRect(hwnd)
    dc=gui.GetDC(hwnd)
    screen=ui.CreateDCFromHandle(dc)
    dev=screen.CreateCompatibleDC()
    bitmap=ui.CreateBitmap()
    bitmap.CreateCompatibleBitmap(screen,w,h)
    dev.SelectObject(bitmap)
    dev.BitBlt((0,0),(w,h),screen,(0,0),con.SRCCOPY)
    picture=Image.frombuffer('RGB',(w,h),bitmap.GetBitmapBits(True),'raw','BGRX',0,1)
    picture.save(str(WORK/(name+'.png')))
    dev.DeleteDC()
    screen.DeleteDC()
    gui.ReleaseDC(hwnd,dc)
    gui.DeleteObject(bitmap.GetHandle())

if __name__=='__main__':
    project=WORK/("native-layout-"+str(time.time_ns()))
    project.mkdir()
    exe=project/'native-layout.exe'
    shutil.copyfile(sys.argv[-1],exe)
    config=exe.parent / 'workspaces.json'
    panes=[]
    for i,(title,filename,task) in enumerate([('示例服务','server.py','本地服务模拟'),('实时输出','worker.py','输出流模拟'),('批量任务','report.py','批量任务模拟'),('日志监控','logwatch.py','监控模拟')]):
        file=project/filename
        file.write_text('''import time,sys
print("测试进程已启动",sys.argv[1])
for i in range(1, int(sys.argv[2])+1):
    print(f"[{time.strftime('%H:%M:%S')}]  {sys.argv[1]}  ·  第 {i:02d} 批数据处理完成")
    time.sleep(.04)
print("就绪，等待下一批数据")
time.sleep(100)
''',encoding='utf-8')
        panes.append(dict(id='s'+str(i),name=title,python=sys.executable,script=str(file),cwd=str(project),args=[task,str((19,10,5,8)[i])],compat=False,conda=False))
    tabs=[dict(id='preview',name='服务测试',layout=3,panes=panes)]
    for n in range(3):
        tabs.append(dict(id='group'+str(n),name=['数据分析','本地开发','批量任务'][n],layout=4,panes=[dict(id=f't{n}-{j}') for j in range(4)]))
    config.write_text(json.dumps(dict(active='preview',font_size=14,tabs=tabs)),encoding='utf-8')
    process=subprocess.Popen([str(exe)],env=dict(os.environ,LOCALAPPDATA=str(project)),cwd=str(project),creationflags=subprocess.CREATE_NO_WINDOW)
    app=psutil.Process(process.pid)
    hwnd=None
    try:
        hwnd=wait_for(app,lambda:main_window(app),'main')
        viewport(app,hwnd,True)
        def click(x,y):
            send(app,hwnd,0x201,1,(y<<16)+x)
            send(app,hwnd,0x202,0,(y<<16)+x)
            time.sleep(.18)
        def command(id):send(app,hwnd,WM_COMMAND,id)
        def children():return [c for c in app.children() if c.name().lower()=='python.exe']
        assert app.environ()['LOCALAPPDATA']==str(project)
        time.sleep(.3)
        shot(hwnd,'native-idle')
        click(1170,22)
        wait_for(app,lambda:len(children())==3,"click group start")
        time.sleep(1.8)
        shot(hwnd,'native-three')
        click(1005,22)
        wait_for(app,lambda:log_windows(app,hwnd),'four')
        click(1170,22)
        wait_for(app,lambda:len(children())==4,'start fourth')
        wait_for(app,lambda:(logs:=log_windows(app,hwnd)) and all('就绪' in log_text(app,w) for w in logs),'four tails')
        shot(hwnd,'native-four')
        click(200,21)
        time.sleep(.25)
        assert not log_windows(app,hwnd) and len(children())==4
        shot(hwnd,'native-blank')
        click(70,21)
        wait_for(app,lambda:log_windows(app,hwnd),'restore')
        assert all('就绪' in log_text(app,w) for w in log_windows(app,hwnd))
        print('Tab switch during 4 processes and history restored')
        for w,h in ((880,580),(1024,680),(1156,675),(1170,720),(1550,900),(1250,800)):
            r=gui.GetWindowRect(hwnd)
            c=gui.GetClientRect(hwnd)
            set_pos(hwnd,None,0,0,r[2]-r[0]+w-c[2],r[3]-r[1]+h-c[3],0x16)
            time.sleep(.22)
            windows=log_windows(app,hwnd)
            assert windows
            print('Viewport',gui.GetClientRect(hwnd), 'logs', [gui.GetClientRect(a)[2:] for a in windows])
            if w==880:shot(hwnd,'native-small')
        click(1080,22)
        wait_for(app,lambda:not children(),"toolbar stop")
        print('Native pointer test passed')
    finally:
        if process.poll() is None:
            try:
                if hwnd:
                    send(app,hwnd,WM_COMMAND,ALL_STOP)
                    time.sleep(.6)
                    send(app,hwnd,WM_CLOSE)
                    process.wait(timeout=3)
            finally:
                if process.poll() is None:
                    process.terminate()
                    process.wait(timeout=5)

