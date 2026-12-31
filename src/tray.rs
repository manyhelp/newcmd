//! Notification area lifetime. Only the main window's UI thread owns the icon.
use std::ptr::{null, null_mut};
use windows_sys::{
    Win32::{
        Foundation::{HWND, POINT},
        System::LibraryLoader::GetModuleHandleW,
        UI::{Shell::*, WindowsAndMessaging::*},
    },
    core::w,
};

pub const EVENT: u32 = WM_APP + 17;
const ICON_ID: u32 = 1;
const NIN_KEYSELECT: u32 = NIN_SELECT | NINF_KEY;

#[derive(Debug, PartialEq, Eq)]
pub enum Action {
    Restore,
    Quit,
    Menu(Option<(i32, i32)>),
}

pub struct Tray {
    hwnd: HWND,
    taskbar: u32,
    running: Option<usize>,
    version4: bool,
}

fn tooltip(n: usize) -> [u16; 128] {
    let mut tip = [0; 128];
    let text = format!("NewCmd · {n} 个任务运行中\n单击显示窗口，右键打开菜单");
    for (dest, c) in tip[..127].iter_mut().zip(text.encode_utf16()) {
        *dest = c;
    }
    tip
}

impl Tray {
    pub fn new(hwnd: HWND) -> Self {
        Self {
            hwnd,
            taskbar: unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) },
            running: None,
            version4: false,
        }
    }

    pub fn taskbar_created(&self) -> u32 {
        self.taskbar
    }

    fn data(hwnd: HWND) -> NOTIFYICONDATAW {
        NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: ICON_ID,
            ..Default::default()
        }
    }

    pub fn add(&mut self, running: usize) -> bool {
        // Explorer forgets both the icon and protocol version on restart.
        // Retrying ADD is intentional, even if our count is unchanged.
        let mut data = Self::data(self.hwnd);
        data.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.uCallbackMessage = EVENT;
        data.szTip = tooltip(running);
        unsafe {
            // LoadIconW returns a shared icon that must not be destroyed.
            data.hIcon = LoadIconW(GetModuleHandleW(null()), 1usize as _);
            if data.hIcon.is_null() {
                data.hIcon = LoadIconW(null_mut(), IDI_APPLICATION);
            }
            if data.hIcon.is_null()
                || (Shell_NotifyIconW(NIM_ADD, &data) == 0
                    && Shell_NotifyIconW(NIM_MODIFY, &data) == 0)
            {
                self.remove();
                return false;
            }
            data.Anonymous.uVersion = NOTIFYICON_VERSION_4;
            self.version4 = Shell_NotifyIconW(NIM_SETVERSION, &data) != 0;
        }
        self.running = Some(running);
        true
    }

    pub fn remove(&mut self) {
        if self.running.take().is_some() {
            unsafe {
                Shell_NotifyIconW(NIM_DELETE, &Self::data(self.hwnd));
            }
        }
    }

    pub fn count(&mut self, running: usize) {
        if self.running.is_none() || self.running == Some(running) {
            return;
        }
        let mut data = Self::data(self.hwnd);
        data.uFlags = NIF_TIP | NIF_SHOWTIP;
        data.szTip = tooltip(running);
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &data) } != 0 {
            self.running = Some(running);
        }
    }

    pub fn event(&self, w: usize, l: isize) -> Option<Action> {
        self.running?;
        let (id, msg) = if self.version4 {
            ((l as u32) >> 16, l as u32 & 0xffff)
        } else {
            (w as u32, l as u32)
        };
        if id != ICON_ID {
            return None;
        }
        match msg {
            WM_LBUTTONUP | NIN_SELECT | NIN_KEYSELECT => Some(Action::Restore),
            WM_CONTEXTMENU if self.version4 => Some(Action::Menu(Some((
                w as i16 as i32,
                (w >> 16) as i16 as i32,
            )))),
            WM_RBUTTONUP if !self.version4 => Some(Action::Menu(None)),
            _ => None,
        }
    }

    pub fn menu(hwnd: HWND, anchor: Option<(i32, i32)>) -> Option<Action> {
        unsafe {
            let (x, y) = anchor.unwrap_or_default();
            let mut pos = POINT { x, y };
            if (anchor.is_none() || (pos.x == -1 && pos.y == -1)) && GetCursorPos(&mut pos) == 0 {
                return Some(Action::Restore);
            }
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return Some(Action::Restore);
            }
            if AppendMenuW(menu, MF_STRING, 1, w!("显示 NewCmd")) == 0
                || AppendMenuW(menu, MF_SEPARATOR, 0, null()) == 0
                || AppendMenuW(menu, MF_STRING, 2, w!("退出 NewCmd…")) == 0
            {
                DestroyMenu(menu);
                return Some(Action::Restore);
            }
            SetMenuDefaultItem(menu, 1, 0);
            SetForegroundWindow(hwnd);
            let selected = TrackPopupMenu(
                menu,
                TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY | TPM_WORKAREA,
                pos.x,
                pos.y,
                0,
                hwnd,
                null(),
            );
            DestroyMenu(menu);
            // Ensure clicking outside the menu dismisses it on subsequent calls.
            PostMessageW(hwnd, WM_NULL, 0, 0);
            match selected {
                1 => Some(Action::Restore),
                2 => Some(Action::Quit),
                _ => {
                    Shell_NotifyIconW(NIM_SETFOCUS, &Self::data(hwnd));
                    None
                }
            }
        }
    }
}

impl Drop for Tray {
    fn drop(&mut self) {
        self.remove();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_events_require_a_live_matching_icon() {
        let mut tray = Tray {
            hwnd: null_mut(),
            taskbar: 0,
            running: None,
            version4: true,
        };
        let event = |msg: u32| ((ICON_ID << 16) | msg) as isize;
        assert_eq!(tray.event(0, event(NIN_SELECT)), None);
        tray.running = Some(3);
        let actions =
            [NIN_SELECT, NIN_KEYSELECT, WM_LBUTTONUP].map(|msg| tray.event(0, event(msg)));
        let other = tray.event(0, NIN_SELECT as isize);
        let ignored = tray.event(0, event(WM_MOUSEMOVE));
        tray.version4 = false;
        let legacy = tray.event(ICON_ID as usize, WM_LBUTTONUP as isize);
        tray.running = None;
        assert!(actions.into_iter().all(|v| v == Some(Action::Restore)));
        assert_eq!(legacy, Some(Action::Restore));
        assert!(other.is_none() && ignored.is_none());
        assert_eq!(tooltip(usize::MAX)[127], 0);
    }
}
