//! One native tooltip per visible window. Common Controls handles tracking and
//! delay timers. No mouse polling, worker thread or permanent UI timer.
#![allow(unsafe_op_in_unsafe_fn)]
use crate::draw::{Hit, px, wide};
use std::{
    mem::size_of,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{Controls::*, WindowsAndMessaging::*},
    },
    core::w,
};

pub struct Tips {
    window: HWND,
    owner: HWND,
    // lpszText stays valid while the control owns any tool.
    strings: Vec<Vec<u16>>,
    children: Vec<HWND>,
}

impl Tips {
    pub unsafe fn new(owner: HWND, font: HFONT, dpi: u32) -> Option<Self> {
        let window = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            TOOLTIPS_CLASSW,
            null(),
            WS_POPUP | TTS_ALWAYSTIP | TTS_NOPREFIX | TTS_NOANIMATE | TTS_NOFADE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            owner,
            null_mut(),
            GetModuleHandleW(null()),
            null(),
        );
        if window.is_null() {
            return None;
        }
        SetWindowTheme(window, w!(""), w!(""));
        SendMessageW(window, WM_SETFONT, font as usize, 0);
        SendMessageW(window, TTM_SETTIPBKCOLOR, 0x453426, 0);
        SendMessageW(window, TTM_SETTIPTEXTCOLOR, 0xfff6ec, 0);
        SendMessageW(window, TTM_SETMAXTIPWIDTH, 0, px(350, dpi) as isize);
        let x = px(7, dpi);
        let y = px(5, dpi);
        let margin = RECT {
            left: x,
            right: x,
            top: y,
            bottom: y,
        };
        SendMessageW(window, TTM_SETMARGIN, 0, (&raw const margin) as isize);
        for (phase, ms) in [
            (TTDT_INITIAL, 420),
            (TTDT_RESHOW, 100),
            (TTDT_AUTOPOP, 16000),
        ] {
            SendMessageW(window, TTM_SETDELAYTIME, phase as usize, ms);
        }
        Some(Self {
            window,
            owner,
            strings: Vec::new(),
            children: Vec::new(),
        })
    }

    unsafe fn add(&mut self, id: usize, rect: RECT, flags: u32, text: &str) {
        let mut buffer = wide(text);
        let tool = TTTOOLINFOW {
            cbSize: size_of::<TTTOOLINFOW>() as u32,
            hwnd: self.owner,
            uId: id,
            rect,
            uFlags: TTF_SUBCLASS | TTF_TRANSPARENT | flags,
            lpszText: buffer.as_mut_ptr(),
            ..Default::default()
        };
        SendMessageW(self.window, TTM_ADDTOOLW, 0, (&raw const tool) as isize);
        self.strings.push(buffer);
    }

    unsafe fn bounds(&self, child: HWND) -> RECT {
        let mut rect = RECT::default();
        GetWindowRect(child, &mut rect);
        MapWindowPoints(null_mut(), self.owner, (&raw mut rect).cast(), 2);
        rect
    }

    pub unsafe fn field(&mut self, child: HWND, text: &str) {
        // Mouse messages target the parent over disabled fields and transparent
        // static labels. The same text is available on both event paths.
        self.add(child as usize, RECT::default(), TTF_IDISHWND, text);
        self.children.push(child);
        self.add(self.children.len(), self.bounds(child), 0, text);
    }

    /// Verify the native registration as well as the text table. The form
    /// stays hidden so this test does not move the user's mouse.
    #[cfg(test)]
    pub unsafe fn verify_field(&self, child: HWND, text: &str) {
        let i = self.children.iter().position(|&c| c == child).unwrap();
        let size = size_of::<TTTOOLINFOW>() as u32;
        let rect = self.bounds(child);
        for (id, flags) in [(child as usize, TTF_IDISHWND), (i + 1, 0)] {
            let mut buf = [0u16; 1024];
            let mut info = TTTOOLINFOW {
                cbSize: size,
                hwnd: self.owner,
                uId: id,
                uFlags: flags,
                lpszText: buf.as_mut_ptr(),
                ..Default::default()
            };
            let ptr = (&raw mut info) as isize;
            assert_ne!(SendMessageW(self.window, TTM_GETTOOLINFOW, 0, ptr), 0);
            assert_eq!(info.uFlags & TTF_IDISHWND, flags);
            if flags == 0 {
                let r = info.rect;
                assert_eq!(
                    (r.left, r.top, r.right, r.bottom),
                    (rect.left, rect.top, rect.right, rect.bottom)
                );
            }
            info.lpszText = buf.as_mut_ptr();
            SendMessageW(
                self.window,
                TTM_GETTEXTW,
                buf.len(),
                (&raw mut info) as isize,
            );
            let len = buf.iter().position(|&c| c == 0).unwrap();
            assert_eq!(String::from_utf16_lossy(&buf[..len]), text);
        }
    }
    pub unsafe fn pop(&self) {
        SendMessageW(self.window, TTM_POP, 0, 0);
    }

    pub unsafe fn scrolled(&self) {
        self.pop();
        for (i, &child) in self.children.iter().enumerate() {
            let tool = TTTOOLINFOW {
                cbSize: size_of::<TTTOOLINFOW>() as u32,
                hwnd: self.owner,
                uId: i + 1,
                rect: self.bounds(child),
                ..Default::default()
            };
            SendMessageW(self.window, TTM_NEWTOOLRECTW, 0, (&raw const tool) as isize);
        }
    }

    pub unsafe fn toolbar(owner: HWND, font: HFONT, dpi: u32, hits: &[Hit]) -> Option<Self> {
        let mut tips = Self::new(owner, font, dpi)?;
        for h in hits {
            if let Some(text) = toolbar_help(h.cmd) {
                tips.add(h.cmd as usize, h.pos.rect(dpi), 0, text);
            }
        }
        Some(tips)
    }
}

impl Drop for Tips {
    fn drop(&mut self) {
        unsafe {
            // Owned popups may already have been closed with their parent.
            if GetWindow(self.window, GW_OWNER) == self.owner {
                DestroyWindow(self.window);
            }
        }
    }
}

fn toolbar_help(command: i32) -> Option<&'static str> {
    Some(match command {
        1000 => "新建一个标签，给另一组任务单独设置名称和分屏方式。也可以按 Ctrl+T。",
        1001 => "修改当前标签的名称和布局，或删除标签。已收起的窗格会保留原配置。",
        1002 => "调整日志字号、每个窗格保留的日志量、显卡加速和托盘行为。",
        1003 => "启动当前标签布局内所有空闲任务，包括手动项。已设置的启动条件仍会生效。",
        1004 => "停止当前布局内的任务并取消等待。已收起的窗格和其他标签不受影响。",
        1009 => "收进系统托盘，任务继续运行。单击托盘图标恢复窗口。快捷键 Ctrl+M。",
        1010 => "仅显示第一个窗格。其他窗格收起后保留配置和运行中的任务，定时停止仍生效。",
        1011 => "左右各显示一个窗格。收起的窗格不参与自动和定时启动，定时停止仍生效。",
        1005 => "左侧一大屏，右侧上下两屏。第 4 格收起后保留运行中的任务，定时停止仍生效。",
        1006 => "用两行两列显示全部四个窗格。展开窗格不会自动启动任务。",
        2006 | 2106 | 2206 | 2306 => {
            "选择 Python 脚本、EXE 或批处理，设置参数、自动启动、等待条件、定时启动或定时停止。"
        }
        _ => return None,
    })
}

// Avoid rebuilding tooltip windows during output, clocks and hover repaints.
pub fn geometry_changed(old: &[Hit], new: &[Hit]) -> bool {
    let key = |h: &Hit| toolbar_help(h.cmd).map(|_| (h.cmd, h.pos.x, h.pos.y, h.pos.w, h.pos.h));
    !old.iter().filter_map(key).eq(new.iter().filter_map(key))
}
