"""Exercise the native tab strip in a private profile. No global input or worker scripts."""
from pywinauto import Desktop
from native_perf import *
import win32gui as gui
import win32con as wc
import win32ui
from PIL import Image


def strip(hwnd, name):
    # Capture the header directly from this test window's client DC.
    gui.UpdateWindow(hwnd)
    width, height = gui.GetClientRect(hwnd)[2], 44
    dc = gui.GetDC(hwnd)
    src = win32ui.CreateDCFromHandle(dc)
    dest = src.CreateCompatibleDC()
    image = win32ui.CreateBitmap()
    image.CreateCompatibleBitmap(src, width, height)
    dest.SelectObject(image)
    try:
        dest.BitBlt((0, 0), (width, height), src, (0, 0), wc.SRCCOPY)
        frame = Image.frombuffer('RGB', (width, height), image.GetBitmapBits(True), 'raw', 'BGRX', 0, 1)
        frame.save(WORK / (name + '.png'))
        return frame
    finally:
        dest.DeleteDC()
        src.DeleteDC()
        gui.ReleaseDC(hwnd, dc)
        gui.DeleteObject(image.GetHandle())


def run(binary):
    folder = WORK / ('native-tabs-' + str(time.time_ns()))
    folder.mkdir()
    exe = folder / 'tabs-test.exe'
    shutil.copyfile(binary, exe)
    profile = exe.parent / 'workspaces.json'
    names = ['本地开发', '状态监控', '汇总报表', '批量任务', '测试 & QA', '数据采集',
             '后端服务', '数据分析', '批量导出', '日志监控', '接口测试', '项目调试',
             '长标签名称用于检查完整菜单', '运行概览']
    tabs = [dict(id='t'+str(i), name=name, layout=i % 4 + 1,
                 panes=[dict(id=f'p{i}-{k}') for k in range(4)])
            for i, name in enumerate(names)]
    profile.write_text(json.dumps(dict(active='t13', font_size=14, tabs=tabs)), encoding='utf-8')
    proc = subprocess.Popen([str(exe)], cwd=folder, env=dict(os.environ, LOCALAPPDATA=str(folder)),
                            creationflags=subprocess.CREATE_NO_WINDOW)
    app = psutil.Process(proc.pid)
    try:
        h = wait_for(app, lambda: main_window(app), 'tab test window')
        require(Path(app.exe()) == exe and Path(app.environ()['LOCALAPPDATA']) == folder, 'isolation')
        require(get_dpi(h) == 96, 'This coordinate test needs 100% scaling')
        viewport(app, h, True)

        def selected(idx):
            def active():
                try:
                    return json.loads(profile.read_text(encoding='utf-8'))['active'] == f't{idx}'
                except PermissionError:
                    return False
            wait_for(app, active, f'select tab {idx + 1}')
            time.sleep(.15)
            require(not app.children(), 'unexpected worker')

        def click(x):
            for m, flag in [(wc.WM_LBUTTONDOWN, 1), (wc.WM_LBUTTONUP, 0)]:
                send(app, h, m, flag, (22 << 16) + x)
            time.sleep(.18)

        def resize(width):
            r = gui.GetWindowRect(h)
            current = gui.GetClientRect(h)[2]
            set_pos(h, None, 0, 0, r[2]-r[0]+width-current, r[3]-r[1], 0x16)
            time.sleep(.2)
            require(gui.GetClientRect(h)[2] == width, 'size')

        def popup():
            wins = []
            gui.EnumWindows(lambda w, _: wins.append(w) if owns(app, w)
                            and gui.GetClassName(w) == '#32768' else None, None)
            return wins[0] if wins else None

        def choose(idx):
            click(759)  # x=6, nine 77px tabs plus two arrows
            menu = wait_for(app, popup, 'all-tabs menu')
            handle = send(app, menu, 0x1e1)
            assert handle and gui.GetMenuItemCount(handle) == len(tabs)
            elements = Desktop(backend='uia').window(handle=menu).wrapper_object().descendants(control_type='MenuItem')
            require(len(elements) == len(tabs) and owns(app, menu), 'wrong popup')
            require(names[12] in elements[12].window_text(), 'truncated full name')
            require(names[idx] in elements[idx].window_text(), 'wrong entry')
            # Ask the native menu loop to select the item. Some UI Automation
            # providers dismiss TrackPopupMenu on Invoke without choosing it.
            # Only post to this fixture's popup, never to the global input queue.
            state = bind('GetMenuState', C.c_uint, W.HANDLE, C.c_uint, C.c_uint)
            def highlighted():
                require(owns(app, menu) and popup() == menu, 'test popup closed')
                for pos in range(len(tabs)):
                    flags = state(handle, pos, wc.MF_BYPOSITION)
                    require(flags != 0xffffffff, 'invalid test menu')
                    if flags & wc.MF_HILITE:
                        return pos
                return None

            for _ in range(len(tabs)):
                current = highlighted()
                if current == idx:
                    break
                down = idx == 0 if current is None else current < idx
                key, scan = (wc.VK_DOWN, 0x150) if down else (wc.VK_UP, 0x148)
                gui.PostMessage(menu, wc.WM_KEYDOWN, key, (scan << 16) | 1)
                wait_for(app, lambda: highlighted() != current, 'menu highlight', 3)
            require(highlighted() == idx, 'wrong menu selection')
            gui.PostMessage(menu, wc.WM_KEYDOWN, wc.VK_RETURN, (0x1c << 16) | 1)
            wait_for(app, lambda: not gui.IsWindow(menu), 'menu selection')
            selected(idx)

        def verify(width, slot, pitch, tag):
            resize(width)
            send(app, h, wc.WM_MOUSELEAVE)
            frame = strip(h, tag)
            require(frame.getpixel((6 + slot*pitch + 10, 35)) == (115,174,255),
                    f'active tab hidden in {width} px')

        selected(13)
        verify(1250, 8, 77, 'tabs-wide')
        verify(880, 3, 82, 'tabs-small')
        verify(1250, 8, 77, 'tabs-restored')
        choose(0)
        print('PASS last tab on open, narrow and wide, full 14-item menu, jump to first', flush=True)
        click(735)
        click(40)
        selected(1)
        x, y = gui.ClientToScreen(h, (46, 22))
        send(app, h, wc.WM_MOUSEWHEEL, (65536-120)<<16, ((y & 65535)<<16) | (x & 65535))
        time.sleep(.17)
        click(40)
        selected(2)
        click(711)
        click(40)
        selected(1)
        choose(13)
        verify(1250, 8, 77, 'tabs-last')
        print('PASS arrow scrolling both ways, wheel, mouse selection and jump to last', flush=True)
        click(798 + 11)  # compact edit button
        def dialog():
            found = []
            gui.EnumWindows(lambda w, _: found.append(w) if owns(app, w)
                            and gui.GetClassName(w)=='#32770' else None, None)
            return found[0] if found else None
        d = wait_for(app, dialog, 'edit tab')
        require(log_text(app, gui.GetDlgItem(d,101)) == names[-1], 'wrong edit target')
        send(app, d, WM_COMMAND, 2)
        wait_for(app, lambda: not gui.IsWindow(d), 'cancel editor')
        click(785)
        d = wait_for(app, dialog, 'add tab')
        require(log_text(app, gui.GetDlgItem(d,101)) == '新标签', 'wrong create form')
        send(app, d, WM_COMMAND, 2)
        wait_for(app, lambda: not gui.IsWindow(d), 'cancel create')
        send(app, h, WM_CLOSE)
        require(proc.wait(timeout=6)==0, 'clean exit')
        print('PASS compact edit and add controls, clean exit', flush=True)
    finally:
        if proc.poll() is None:
            proc.terminate()
            proc.wait(timeout=6)


if __name__ == '__main__':
    run(sys.argv[1])
