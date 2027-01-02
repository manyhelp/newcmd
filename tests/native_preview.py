from native_layout import setup as layout_setup,Window,gui
from native_visual import change_layout, shot
from native_perf import *
exe, profile, panes=layout_setup(sys.argv[1])
config=json.loads(profile.read_text('utf-8'))
config["tabs"][0]["name"]="本地任务"
for index,title in enumerate(["数据采集","报表处理","运行监控","调度中心"]):
    panes[index]["name"]=title
    Path(panes[index]["script"]).write_text(
        "import time\nprint('"+title+"  ·  测试任务已就绪')\nfor n in range(1,7):\n print(f'[{time.strftime(\"%H:%M:%S\")}]  第 {n} 批数据处理完成')\n time.sleep(0.05)\ntime.sleep(50)\n",encoding="utf-8")
config["tabs"][0]["panes"]=panes
config["tabs"][0]["layout"]=2
profile.write_text(json.dumps(config),encoding='utf-8')
p=subprocess.Popen([str(exe)],cwd=exe.parent,creationflags=subprocess.CREATE_NO_WINDOW,env=dict(os.environ,LOCALAPPDATA=str(exe.parent)))
try:
    w=Window(psutil.Process(p.pid),exe,profile,panes)
    a,h=w.app,w.main
    viewport(a,h,True)
    require(get_dpi(h)==96, 'This coordinate check requires 100% scaling')
    pencil=6+144+26+13  # One tab without the all-tabs menu.
    def click(x,y):
        require(owns(a,h),'not test instance')
        send(a,h,0x201,1,(y<<16)+x)
        send(a,h,0x202,0,(y<<16)+x)
        time.sleep(.2)
    def dialog():
        wins=[]
        gui.EnumWindows(lambda wh,_:wins.append(wh) if owns(a,wh) and visible(wh) and gui.GetClassName(wh)=='#32770' else None,None)
        return wins[0] if len(wins)==1 else None
    def inspect(x,y,key,tag):
        click(x,y)
        d=wait_for(a,dialog,tag)
        require(owns(a,gui.GetDlgItem(d,key)),tag)
        if key == 103:
            # Illustrate a portable example, without sharing the local account
            # or project paths. Cancel the edit without running these values.
            def put(key, value):
                buf=C.create_unicode_buffer(value)
                send(a,gui.GetDlgItem(d,key),0x000C,0,C.addressof(buf))
            def choose(key, idx):
                item=gui.GetDlgItem(d,key)
                send(a,item,0x014E,idx)
                send(a,d,WM_COMMAND,key | (1<<16),item)
            put(103,r"D:\demo\collector.py")
            put(104,r"D:\demo")
            put(105,r"D:\demo\.venv\Scripts\python.exe")
            choose(108,2)
            choose(121,1)
            put(123,"8080, 8081")
            put(109,"--mode\r\nsample")
            put(111,"APP_MODE=demo")
            send(a,gui.GetDlgItem(d,124),0x00F1,1)
            time.sleep(.6)
        shot(d,tag)
        send(a,d,WM_COMMAND,2)
        wait_for(a,lambda:not dialog(),'return')
    w.check(2)
    for n in [1,2,3,4,2]:
        change_layout(a,h,pencil,n)
        w.check(n)
    inspect(pencil,20,102,'tab233')
    w.command(1003)
    wait_for(a,lambda:len(a.children())==2,'two processes')
    time.sleep(.8)
    shot(h,'two231')
    inspect(565,65,103,'edit232')
    inspect(1250-18,22,120,'limits231')
    change_layout(a,h,pencil,1)
    w.check(1)
    shot(h,'one231')
    change_layout(a,h,pencil,2)
    w.check(2)
    require(len(a.children())==2,'workers changed')
    w.command(1004)
    wait_for(a,lambda:not a.children(),'cleanup')
    time.sleep(.6)
    send(a,h,WM_CLOSE)
    require(p.wait(timeout=4)==0,'exit')
    print('PASS four layouts via pencil, tab settings, editor while running, history settings and visible-only toggle')
finally:
    if p.poll() is None:
        p.terminate()
        p.wait(timeout=5)

