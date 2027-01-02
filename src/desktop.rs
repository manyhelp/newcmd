//! Native window, single instance routing and worker dispatch. The UI thread owns every HWND.
#![allow(unsafe_op_in_unsafe_fn)]
use crate::{
    Controller, Shared, Workspace,
    config::{Config, Pane, Tab},
    dialogs,
    draw::*,
    host::{self, Chunk, Host},
    logview::LogView,
    selection::SaveEvent,
    tray,
};
use std::{
    cell::RefCell,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
    ptr::{null, null_mut},
    sync::{Arc, Mutex, mpsc},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use windows_sys::Win32::{
    Foundation::*,
    Graphics::{Dwm::*, Gdi::*},
    System::{LibraryLoader::GetModuleHandleW, Threading::CreateMutexW},
    UI::{
        Controls::{EM_GETSEL, EM_LIMITTEXT, EM_SETCUEBANNER, EM_SETSEL, WM_MOUSELEAVE},
        HiDpi::*,
        Input::KeyboardAndMouse::*,
        WindowsAndMessaging::*,
    },
};
#[path = "actions.rs"]
mod actions;
#[path = "instance.rs"]
mod instance;
#[path = "layout.rs"]
mod layout;
#[path = "tab_drag.rs"]
mod tab_drag;

const CLOCK: usize = 1;
const FLUSH: usize = 2;
const TIP: usize = 3;
const RECLAIM: usize = 4;

// A burst can leave freed Rich Edit, UTF-16 and rendering allocations on
// the process heap. Coalesce the release with the existing tray timer.
pub(crate) fn reclaim_after_burst(child: HWND) {
    unsafe {
        let owner = GetParent(child);
        if !owner.is_null() {
            SetTimer(owner, RECLAIM, 1800, None);
        }
    }
}
const STARTUP: usize = 5;
const PARK: usize = 7;
const CALENDAR: usize = 9;
const KEEP_HIDDEN: Duration = Duration::from_secs(3);
const DONE: u32 = WM_APP + 12;
const CMD: u32 = WM_APP + 13;
// Internal mouse/keyboard tab commands never overlap pane or Win32 control IDs.
const TAB_CMD: i32 = 0x10000;
const TAB_LIST: i32 = 1012;
const FILTER: u32 = WM_APP + 14;
const REFRESH: u32 = WM_APP + 15;
const RAISE: u32 = WM_APP + 16;
const QUIT: u32 = WM_APP + 18;
const READD: u32 = WM_APP + 19;
const STARTUP_EVENT: u32 = WM_APP + 20;
const SHOW_WARNING: u32 = WM_APP + 21;
const SELECTION_SAVED: u32 = WM_APP + 22;
const NATIVE: &str = "NewCmd.Native.v2";

struct Widgets {
    log: LogView,
    input: HWND,
    search: HWND,
    base: i32,
    shown: bool,
    input_active: bool,
    hidden_since: Option<Instant>,
}
impl Drop for Widgets {
    fn drop(&mut self) {
        unsafe {
            DestroyWindow(self.input);
            DestroyWindow(self.search);
        }
    }
}
unsafe fn read_text(w: HWND) -> String {
    let len = GetWindowTextLengthW(w);
    if len == 0 {
        return String::new();
    }
    let mut v = vec![0u16; len as usize + 1];
    let len = GetWindowTextW(w, v.as_mut_ptr(), v.len() as i32);
    String::from_utf16_lossy(&v[..len as usize])
}
unsafe fn move_to(window: HWND, r: Area, dpi: u32) {
    let rect = r.rect(dpi);
    // Switching between equal layouts reuses each slot in place. Avoid
    // sending resize/position notifications to an unchanged Rich Edit.
    let mut old = RECT::default();
    if IsWindowVisible(window) != 0 && GetWindowRect(window, &mut old) != 0 {
        MapWindowPoints(
            null_mut(),
            GetParent(window),
            (&mut old as *mut RECT).cast(),
            2,
        );
        if EqualRect(&old, &rect) != 0 {
            return;
        }
    }
    SetWindowPos(
        window,
        null_mut(),
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
        SWP_NOACTIVATE | SWP_NOZORDER | SWP_SHOWWINDOW,
    );
}
impl Widgets {
    unsafe fn new(hwnd: HWND, base: i32, font: HFONT, dpi: u32, size: u8) -> Self {
        let edit = |id: i32| {
            let w = CreateWindowExW(
                0,
                wide("EDIT").as_ptr(),
                null(),
                WS_CHILD | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                0,
                0,
                1,
                1,
                hwnd,
                id as isize as _,
                GetModuleHandleW(null()),
                null(),
            );
            SendMessageW(w, WM_SETFONT, font as _, 0);
            SendMessageW(w, EM_LIMITTEXT, 65535, 0);
            w
        };
        let mut log = LogView::new(hwnd, base);
        log.set_font(size, dpi);
        let mut widgets = Self {
            log,
            input: edit(base + 1),
            search: edit(base + 2),
            base,
            shown: false,
            input_active: true,
            hidden_since: None,
        };
        SendMessageW(
            widgets.search,
            EM_SETCUEBANNER,
            1,
            wide("输入关键词筛选").as_ptr() as _,
        );
        widgets.input_enabled(false);
        widgets
    }
    unsafe fn input_enabled(&mut self, on: bool) {
        if self.input_active != on {
            EnableWindow(self.input, on as i32);
            SendMessageW(
                self.input,
                EM_SETCUEBANNER,
                0,
                wide(if on {
                    "输入内容后按 Enter 发送"
                } else {
                    "启动后可输入"
                })
                .as_ptr() as _,
            );
            self.input_active = on;
        }
    }
    unsafe fn hide(&mut self) {
        if self.shown {
            self.log.suspend();
            for c in [self.log.hwnd(), self.input, self.search] {
                if GetFocus() == c {
                    SetFocus(GetParent(c));
                }
                ShowWindow(c, SW_HIDE);
                // A pinned selection can outlive its tab. Only the visible
                // session should own the slot's command IDs.
                SetWindowLongPtrW(c, GWLP_ID, 0);
            }
            self.shown = false;
        }
    }
}
#[derive(Default)]
struct Session {
    state: &'static str,
    pending: bool,
    restarting: bool,
    cursor: u64,
    // Discard the UI transcript on hide. Resume from the last explicit clear,
    // even if it predates the bounded backend ring.
    cleared: u64,
    blank: bool,
    draft: String,
    draft_sel: u32,
    query_sel: u32,
    query: String,
    message_text: Option<(String, &'static str)>,
    pid: Option<u32>,
    can_input: bool,
    started: u64,
    code: Option<i32>,
    search: bool,
    widgets: Option<Widgets>, // widgets are allocated on first display
}
// The single-line edit controls are limited to 65,535 UTF-16 units.
// Fetch both offsets explicitly (EM_GETSEL's packed result can be -1).
unsafe fn selection(edit: HWND) -> u32 {
    let mut start = 0u32;
    let mut end = 0u32;
    SendMessageW(
        edit,
        EM_GETSEL,
        (&mut start as *mut u32) as usize,
        (&mut end as *mut u32) as isize,
    );
    start | (end << 16)
}
unsafe fn restore_edit(edit: HWND, text: &str, sel: u32) {
    SetWindowTextW(edit, wide(text).as_ptr());
    SendMessageW(
        edit,
        EM_SETSEL,
        (sel & 0xffff) as usize,
        (sel >> 16) as isize,
    );
}

impl Session {
    fn forget_finished(&mut self, host: &Host, id: &str) {
        host.remove(id);
        // The next registration starts a fresh cursor sequence.
        self.cursor = 0;
        self.cleared = 0;
    }

    // Keep the backend job, its bounded log and explicit clear cursor alive.
    // Only the native view and its duplicate text are discarded.
    unsafe fn detach(&mut self) -> Option<Widgets> {
        let w = self.widgets.take()?;
        self.draft = read_text(w.input);
        self.draft_sel = if self.draft.is_empty() {
            0
        } else {
            selection(w.input)
        };
        self.query = if self.search {
            read_text(w.search)
        } else {
            String::new()
        };
        self.query_sel = if self.query.is_empty() {
            0
        } else {
            selection(w.search)
        };
        self.cursor = self.cleared;
        Some(w)
    }

    fn running(&self) -> bool {
        matches!(
            self.state,
            "running" | "checking" | "unhealthy" | "observing"
        )
    }
    fn active(&self) -> bool {
        self.pending || self.running() || matches!(self.state, "starting" | "stopping")
    }
    fn message(&mut self, msg: &str, stream: &'static str) {
        self.message_text = Some((msg.to_string(), stream));
        self.show_message();
    }
    fn show_message(&mut self) {
        if let Some(w) = &mut self.widgets
            && let Some((msg, stream)) = &self.message_text
        {
            w.log.update(
                vec![Chunk {
                    stream,
                    text: msg.to_string(),
                }],
                true,
            );
        }
    }
}
struct App {
    window: HWND,
    selection: actions::TabSelection,
    hidden_save_error: Option<String>,
    backend: Shared,
    // Recomputed on configuration replacement, set directly on tab clicks.
    active_index: usize,
    cfg: Config,
    panes: HashMap<String, Session>,
    startup: crate::sequence::Queue,
    calendar: crate::schedule::Calendar,
    // Save only the original commands of tasks changed during this run.
    live_edits: HashMap<String, Pane>,
    zoom: Option<usize>,
    dpi: u32,
    width: i32,
    height: i32,
    fonts: Option<Fonts>,
    hidden: bool,
    tray: tray::Tray,
    tips: Option<crate::hints::Tips>,
    hits: Vec<Hit>,
    hot: i32,
    press: i32,
    drag: Option<tab_drag::Drag>,
    tab_start: usize,
    notice: String,
    clock: bool,
    queued: bool,
    refresh_at: Instant,
    tx: mpsc::Sender<(String, Result<(), String>)>,
    rx: mpsc::Receiver<(String, Result<(), String>)>,
}
impl App {
    fn config_index(cfg: &Config) -> usize {
        cfg.tabs
            .iter()
            .position(|t| t.id == cfg.active)
            .expect("validated active tab")
    }
    fn tab(&self) -> &Tab {
        &self.cfg.tabs[self.index()]
    }
    fn index(&self) -> usize {
        debug_assert_eq!(self.cfg.tabs[self.active_index].id, self.cfg.active);
        self.active_index
    }
    fn visible_ids(&self) -> Vec<String> {
        let t = self.tab();
        t.panes[..t.layout]
            .iter()
            .filter(|p| !p.script.is_empty())
            .map(|p| p.id.clone())
            .collect()
    }
    fn busy(&self, id: &str) -> bool {
        self.panes.get(id).is_some_and(Session::active)
    }
    fn running_count(&self) -> usize {
        self.panes.values().filter(|s| s.active()).count()
    }
    unsafe fn background(&mut self) {
        if self.hidden {
            return;
        }
        // Never make the window unreachable if Explorer cannot install the icon.
        if !self.tray.add(self.running_count()) {
            self.restore_window();
            self.note("无法建立托盘图标，已保留主窗口");
            return;
        }
        self.cancel_drag();
        self.hidden = true;
        ShowWindow(self.window, SW_HIDE);
        KillTimer(self.window, CLOCK);
        KillTimer(self.window, TIP);
        self.clock = false;
        self.notice.clear();
        self.tips = None;
        self.hits = Vec::new();
        self.hot = 0;
        self.press = 0;
        KillTimer(self.window, PARK);
        for s in self.panes.values_mut() {
            drop(s.detach());
        }
        self.fonts = None;
        self.refresh_at = Instant::now();
        self.poll();
        // Give the desktop and the driver time to retire queued work. One
        // request per hide, no recurring maintenance when in the tray.
        SetTimer(self.window, RECLAIM, 1800, None);
    }
    unsafe fn restore_window(&mut self) {
        KillTimer(self.window, RECLAIM);
        self.hidden = false;
        self.tray.remove();
        if let Some(message) = self.hidden_save_error.take() {
            self.note(&message);
        }
        if self.fonts.is_none() {
            self.fonts = Some(Fonts::new(self.dpi));
        }
        let h = self.window;
        if IsIconic(h) != 0 {
            ShowWindow(h, SW_RESTORE);
        }
        // Lay out and populate the logs while the parent is still hidden.
        // Showing it once avoids intermediate redraws with empty panes.
        self.relayout();
        if IsWindowVisible(h) == 0 {
            ShowWindow(h, SW_SHOW);
        }
        SetForegroundWindow(h);
    }
    fn repaint(&self) {
        if self.hidden {
            return;
        }
        unsafe {
            InvalidateRect(self.window, null(), 0);
        }
    }
    fn repaint_hint(&self) {
        let hint = layout::footer_hint(self.width, self.height);
        if !self.hidden && hint.w > 0 {
            unsafe { InvalidateRect(self.window, &hint.rect(self.dpi), 0) };
        }
    }
    fn hover(&mut self, cmd: i32) {
        if self.hot == cmd || self.hidden {
            return;
        }
        let previous = std::mem::replace(&mut self.hot, cmd);
        for hit in &self.hits {
            // A double-click header has no hover fill. The search command
            // has two visible icons.
            if !hit.double && (hit.cmd == previous || hit.cmd == cmd) {
                let rect = hit.pos.inset(-1).rect(self.dpi);
                unsafe { InvalidateRect(self.window, &rect, 0) };
            }
        }
        if self.notice.is_empty() {
            self.repaint_hint();
        }
    }
    unsafe fn note(&mut self, s: &str) {
        if self.hidden {
            return;
        }
        self.notice = s.to_string();
        SetTimer(self.window, TIP, 3500, None);
        self.repaint();
    }
    unsafe fn alert(&self, s: &str) {
        // A save error can also leave a dialog open across a deadline.
        PENDING_WARNING.set(Some(s.to_owned()));
        PostMessageW(self.window, SHOW_WARNING, 0, 0);
    }

    unsafe fn finish_exit(&mut self, confirmed: bool) {
        if confirmed {
            self.tray.remove();
            self.backend.host.listen(0);
            self.backend.shutdown();
            self.panes.clear();
            DestroyWindow(self.window);
        } else {
            self.poll();
            self.repaint();
        }
    }
    unsafe fn poll(&mut self) {
        self.poll_changes(true);
    }
    unsafe fn poll_changes(&mut self, full: bool) {
        KillTimer(self.window, FLUSH);
        self.queued = false;
        let mut redraw = false;
        while let Ok((id, res)) = self.rx.try_recv() {
            if let Some(s) = self.panes.get_mut(&id) {
                s.pending = false;
                // Only a restart supersedes an existing live command. A new
                // scheduled launch can itself have been edited while waiting.
                if (res.is_ok() && s.restarting) || !self.backend.host.active(&id) {
                    self.live_edits.remove(&id);
                }
                if let Err(err) = res {
                    if self.backend.host.active(&id) {
                        if !self.hidden {
                            self.notice = err;
                            SetTimer(self.window, TIP, 5000, None);
                        }
                    } else {
                        s.state = "failed";
                        s.pid = None;
                        s.message(&format!("启动失败 · {err}\n"), "err");
                    }
                } else if !self.backend.host.active(&id) {
                    s.state = "stopped";
                    s.message("进程已停止\n", "system");
                }
                redraw = true;
            }
        }
        let muted = self.hidden || IsIconic(self.window) != 0;
        // IDs borrow the config only while sampling. Do not clone every tab's
        // parameters or cursor map for each foreground burst.
        let tab = self.tab();
        let mut shown = [""; 4];
        let mut cold = [""; 4];
        let mut ncold = 0;
        let mut n = 0;
        if !muted {
            for pane in tab.panes.iter().take(tab.layout) {
                if self
                    .panes
                    .get(&pane.id)
                    .and_then(|s| s.widgets.as_ref())
                    .is_some_and(|w| w.shown)
                {
                    if let Some(s) = self.panes.get(&pane.id)
                        && s.cursor == s.cleared
                        && !s.search
                        && !s.pending
                    {
                        cold[ncold] = pane.id.as_str();
                        ncold += 1;
                    }
                    shown[n] = pane.id.as_str();
                    n += 1;
                }
            }
        }
        let mut bytes = 0;
        let snaps = self.backend.host.changes(
            full || redraw,
            Some(&shown[..n]),
            |id| self.panes.get(id).map_or(0, |s| s.cursor),
            &cold[..ncold],
        );
        for snap in snaps {
            let Some(s) = self.panes.get_mut(&snap.id) else {
                continue;
            };
            if s.pending || snap.cursor < s.cursor {
                continue;
            }
            if s.state == "failed" && s.message_text.is_some() && snap.pid.is_none() {
                // The diagnostic above is the displayed representation of
                // this snapshot. Clearing it must retire the host copy too.
                s.cursor = snap.cursor;
                continue;
            }
            if s.state != snap.state || s.pid != snap.pid || s.code != snap.code {
                redraw = true;
            }
            if snap.cursor != s.cursor || snap.reset {
                s.message_text = None;
            }
            s.state = snap.state;
            if !s.active() {
                self.live_edits.remove(&snap.id);
            }
            s.pid = snap.pid;
            s.can_input = snap.can_input;
            s.code = snap.code;
            s.started = snap.started;
            if let Some(w) = s.widgets.as_mut() {
                w.input_enabled(s.can_input);
                if w.shown && !muted && (s.cursor != snap.cursor || snap.reset) {
                    s.cursor = snap.cursor;
                    bytes += snap.chunks.iter().map(|c| c.text.len()).sum::<usize>();
                    let follow = w.log.following();
                    let hits = w.log.hits();
                    w.log
                        .present(snap.chunks, snap.reset, snap.replay, snap.cursor);
                    redraw |= follow != w.log.following();
                    if !redraw && s.search && hits != w.log.hits() {
                        let i = ((w.base - 2000) / 100) as usize;
                        let b = self.geometry(i);
                        let counter = area(b.x + b.w - 100, b.y + self.head_height(b), 67, 29);
                        InvalidateRect(self.window, &counter.rect(self.dpi), 0);
                    }
                }
            }
        }
        if bytes != 0 {
            self.refresh_at = Instant::now()
                + Duration::from_millis(if bytes > 12000 {
                    230
                } else if bytes > 1500 {
                    130
                } else {
                    55
                });
        }
        if self.hidden {
            self.tray.count(self.running_count());
        }
        let active = !muted
            && self.tab().panes.iter().any(|p| {
                self.panes
                    .get(&p.id)
                    .is_some_and(|s| s.pid.is_some() && s.widgets.as_ref().is_some_and(|w| w.shown))
            });
        if self.clock != active {
            if active {
                SetTimer(self.window, CLOCK, 1000, None);
            } else {
                KillTimer(self.window, CLOCK);
            }
            self.clock = active;
        }
        // Re-evaluate pending dependencies after state changes, and visible
        // countdowns after a command / tab switch / restore. Ordinary log
        // traffic does not keep a startup poller running in the background.
        if (full || redraw)
            && !self.startup.is_empty()
            && PostMessageW(self.window, STARTUP_EVENT, 0, 0) == 0
        {
            self.advance_startup();
        }
        if redraw {
            self.repaint();
        }
    }
    unsafe fn schedule(&mut self) {
        if self.hidden {
            self.poll();
            return;
        }
        if self.queued {
            return;
        }
        let ms = self
            .refresh_at
            .saturating_duration_since(Instant::now())
            .as_millis() as u32;
        if ms == 0 || SetTimer(self.window, FLUSH, ms, None) == 0 {
            self.poll_changes(false);
        } else {
            self.queued = true;
        }
    }
    unsafe fn park_inactive(&mut self) {
        KillTimer(self.window, PARK);
        let now = Instant::now();
        let mut next = None;
        for s in self.panes.values_mut() {
            let Some(w) = &mut s.widgets else { continue };
            let Some(since) = w.hidden_since else {
                continue;
            };
            if let Some(wait) = KEEP_HIDDEN.checked_sub(now.duration_since(since)) {
                next = Some(next.unwrap_or(wait).min(wait));
            } else if w.log.can_park() {
                drop(s.detach());
            } else {
                // Leave a paused view or selection exactly where it was.
                // Reconsider it when the user next leaves this pane.
                w.hidden_since = None;
            }
        }
        if let Some(wait) = next {
            SetTimer(self.window, PARK, wait.as_millis() as u32 + 1, None);
        }
    }

    unsafe fn relayout(&mut self) {
        self.layout(false);
    }

    unsafe fn layout(&mut self, partial: bool) {
        if self.hidden || self.fonts.is_none() {
            self.poll();
            return;
        }
        let mut client = RECT::default();
        GetClientRect(self.window, &mut client);
        if IsIconic(self.window) != 0 || client.right == 0 || client.bottom == 0 {
            for s in self.panes.values_mut() {
                if let Some(w) = s.widgets.as_mut() {
                    w.log.suspend();
                }
            }
            self.poll();
            return;
        }
        let width = dip(client.right, self.dpi);
        let height = dip(client.bottom, self.dpi);
        let partial = partial && self.width == width && self.height == height;
        if self.width != width {
            self.hot = 0;
            self.press = 0;
            self.width = width;
        }
        self.reveal_tab();
        self.height = height;
        let tab = &self.cfg.tabs[self.index()];
        let panes = &tab.panes[..tab.layout];
        let now = Instant::now();
        let mut newly_hidden = false;
        // Reassign a slot in place if a new tab needs an equivalent HWND.
        // No pool survives a layout pass. Never steal a selected, paused
        // or already-visible document from its session.
        let mut reuse: [Option<Widgets>; 4] = Default::default();
        let mut needed = [false; 4];
        for (i, pane) in panes.iter().enumerate() {
            needed[i] = !pane.script.is_empty()
                && self.zoom.is_none_or(|z| z == i)
                && self.panes.get(&pane.id).is_none_or(|s| s.widgets.is_none());
        }
        for (id, s) in &mut self.panes {
            if let Some(w) = s.widgets.as_mut()
                && w.shown
                && !panes
                    .iter()
                    .enumerate()
                    .any(|(i, p)| p.id == *id && self.zoom.is_none_or(|z| z == i))
            {
                let slot = ((w.base - 2000) / 100) as usize;
                if needed[slot] && w.log.can_park() {
                    if [w.input, w.search, w.log.hwnd()].contains(&GetFocus()) {
                        SetFocus(self.window);
                    }
                    reuse[slot] = s.detach();
                    continue;
                }
                w.hide();
                w.hidden_since = Some(now);
                newly_hidden = true;
            }
        }
        for (i, p) in panes.iter().enumerate() {
            if p.script.is_empty() || self.zoom.is_some_and(|z| z != i) {
                continue;
            }
            let b = self.geometry(i);
            let head = self.head_height(b);
            let base = 2000 + i as i32 * 100;
            let state = self.panes.entry(p.id.clone()).or_default();
            if state.widgets.is_none() {
                state.widgets = Some(if let Some(mut w) = reuse[i].take() {
                    w.log.reset_view();
                    // Clear the native edit undo stacks too. Ctrl+Z must
                    // never reveal another program's input or filter.
                    for edit in [w.input, w.search] {
                        if GetWindowTextLengthW(edit) != 0 {
                            SetWindowTextW(edit, windows_sys::w!(""));
                        }
                        SendMessageW(
                            edit,
                            windows_sys::Win32::UI::Controls::EM_EMPTYUNDOBUFFER,
                            0,
                            0,
                        );
                    }
                    w.input_enabled(state.can_input && state.running());
                    w
                } else {
                    Widgets::new(
                        self.window,
                        base,
                        self.fonts.as_ref().unwrap().0[REG],
                        self.dpi,
                        self.cfg.font_size,
                    )
                });
                let log = &mut state.widgets.as_mut().unwrap().log;
                log.set_history_limit(self.cfg.history_kib * 1024);
                log.set_gpu(self.cfg.gpu_logs);
                if state.message_text.is_some() {
                    state.show_message();
                } else if state.state.is_empty() && !state.blank {
                    let target = if p.module {
                        format!("-m {}", p.script)
                    } else {
                        filename(&p.script)
                    };
                    let env = if p.conda { "Conda · " } else { "" };
                    let text = if p.kind.is_python() {
                        format!(
                            "❯ {} -u {}\r\n{}{}",
                            filename(&p.python),
                            target,
                            env,
                            p.python
                        )
                    } else {
                        format!("❯ {}  ·  {}\r\n{}", target, p.launcher_label(), p.script)
                    };
                    state.message(&text, "system");
                }
                let w = state.widgets.as_mut().unwrap();
                if !state.draft.is_empty() {
                    restore_edit(w.input, &std::mem::take(&mut state.draft), state.draft_sel);
                }
                if state.search && !state.query.is_empty() {
                    let query = std::mem::take(&mut state.query);
                    restore_edit(w.search, &query, state.query_sel);
                    w.log.set_filter(&query);
                }
            }
            let w = state.widgets.as_mut().unwrap();
            // A selection can keep the same hidden HWND alive after an
            // asynchronous filter change lost ownership of its slot ID.
            if !w.shown && state.search {
                w.log.set_filter(&read_text(w.search));
            }
            if !w.shown || w.base != base {
                for (k, h) in [w.log.hwnd(), w.input, w.search].into_iter().enumerate() {
                    SetWindowLongPtrW(h, GWLP_ID, base as isize + k as isize);
                }
                w.base = base;
            }
            let mut top = b.y + head;
            if state.search {
                move_to(w.search, area(b.x + 32, top + 5, b.w - 139, 21), self.dpi);
                top += 30;
            } else if IsWindowVisible(w.search) != 0 || IsWindowVisible(self.window) == 0 {
                ShowWindow(w.search, SW_HIDE);
            }
            let bottom = b.y + b.h - 29;
            move_to(
                w.log.hwnd(),
                area(b.x + 6, top + 4, b.w - 9, bottom - top - 7),
                self.dpi,
            );
            move_to(w.input, area(b.x + 24, bottom + 5, b.w - 86, 21), self.dpi);
            w.shown = true;
            w.hidden_since = None;
        }
        if newly_hidden {
            self.park_inactive();
        }
        self.poll();
        // A reassigned slot usually replaces its text in poll(). Clear an
        // empty destination before returning from this same dispatch.
        let tab = &self.cfg.tabs[self.index()];
        for pane in tab.panes.iter().take(tab.layout) {
            if let Some(w) = self.panes.get(&pane.id).and_then(|s| s.widgets.as_ref()) {
                w.log.finish_rebind();
            }
        }
        if partial {
            self.repaint_frames();
        } else {
            self.repaint();
        }
    }
    unsafe fn dpi_changed(&mut self, dpi: u32) {
        self.tips = None;
        self.dpi = dpi;
        if self.hidden {
            return;
        }
        let fonts = Fonts::new(dpi);
        for s in self.panes.values_mut() {
            if let Some(w) = &mut s.widgets {
                for h in [w.input, w.search] {
                    SendMessageW(h, WM_SETFONT, fonts.0[REG] as _, 1);
                }
                w.log.set_font(self.cfg.font_size, dpi);
            }
        }
        self.fonts = Some(fonts);
    }
}
fn filename(s: &str) -> String {
    Path::new(s)
        .file_name()
        .and_then(|v| v.to_str())
        .unwrap_or(s)
        .to_string()
}
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
thread_local! {
    static UI: RefCell<Option<App>> = const { RefCell::new(None) };
    static PENDING_WARNING: std::cell::Cell<Option<String>> = const { std::cell::Cell::new(None) };
    static CALENDAR_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static STARTUP_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static PARK_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SAVE_DEFERRED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

// A native menu or prompt runs its own message pump. Keep only owned
// menu data across that pump, never a RefMut<App>. This lets the main
// window handle timers, worker completions and output while it is open.
enum Modal {
    Tabs(HMENU, POINT),
    Tray(Option<(i32, i32)>),
    Exit,
}

unsafe fn run_modal(h: HWND, modal: Modal) {
    match modal {
        Modal::Tabs(menu, point) => {
            let selected = TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTALIGN | TPM_WORKAREA,
                point.x,
                point.y,
                0,
                h,
                null(),
            );
            DestroyMenu(menu);
            UI.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut().filter(|_| IsWindow(h) != 0) {
                    app.finish_tab_menu(selected);
                }
            });
        }
        Modal::Tray(anchor) => match tray::Tray::menu(h, anchor) {
            Some(tray::Action::Quit) => {
                PostMessageW(h, QUIT, 0, 0);
            }
            Some(tray::Action::Restore) => {
                PostMessageW(h, RAISE, 0, 0);
            }
            _ => {}
        },
        Modal::Exit => {
            let confirmed = MessageBoxW(
                h,
                wide("将停止所有标签中由 NewCmd 启动的任务及其子进程。\n确定退出？").as_ptr(),
                wide("退出 NewCmd").as_ptr(),
                MB_YESNO | MB_DEFBUTTON2 | MB_ICONWARNING | MB_SETFOREGROUND,
            ) == IDYES;
            UI.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut().filter(|_| IsWindow(h) != 0) {
                    app.finish_exit(confirmed);
                }
            });
        }
    }
}

// Win32 can reenter via child notifications or modal dialogs. Never borrow App
// twice. Queue command notifications, then reconcile state after a modal returns.
unsafe extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    if m >= 0xc000
        && UI.with(|cell| {
            cell.try_borrow()
                .is_ok_and(|u| u.as_ref().is_some_and(|a| a.tray.taskbar_created() == m))
        })
    {
        PostMessageW(h, READD, 0, 0);
        return 0;
    }
    match m {
        WM_SYSCOMMAND if (w & 0xfff0) == SC_MINIMIZE as usize => {
            let hide = UI.with(|cell| {
                cell.try_borrow().is_ok_and(|u| {
                    u.as_ref()
                        .is_some_and(|a| a.cfg.minimize_to_tray && !a.hidden)
                })
            });
            if hide {
                PostMessageW(h, CMD, 1009, 0);
                return 0;
            }
            return DefWindowProcW(h, m, w, l);
        }
        SHOW_WARNING => {
            if let Some(text) = PENDING_WARNING.take() {
                MessageBoxW(
                    h,
                    wide(&text).as_ptr(),
                    wide("NewCmd").as_ptr(),
                    MB_ICONWARNING,
                );
            }
            return 0;
        }
        WM_ERASEBKGND => return 1,
        WM_GETMINMAXINFO => {
            let d = GetDpiForWindow(h).max(96);
            let info = &mut *(l as *mut MINMAXINFO);
            info.ptMinTrackSize = POINT {
                x: px(880, d),
                y: px(580, d),
            };
            return 0;
        }
        WM_CTLCOLORSTATIC | WM_CTLCOLOREDIT => {
            let dc = w as HDC;
            SetTextColor(dc, rgb(TEXT));
            SetBkColor(dc, rgb(BOARD));
            SetDCBrushColor(dc, rgb(BOARD));
            return GetStockObject(DC_BRUSH) as isize;
        }
        WM_COMMAND => {
            let id = w & 0xffff;
            if w >> 16 == EN_CHANGE as usize && id >= 2000 && id % 100 == 2 {
                PostMessageW(h, FILTER, id, l);
            } else if l == 0 && w >> 16 == 0 {
                PostMessageW(h, CMD, id, 0);
            }
            return 0;
        }
        WM_QUERYENDSESSION => {
            // Flush a pending selection during normal logoff as well as
            // explicit exit. Do not display a modal dialog at shutdown.
            UI.with(|cell| {
                if let Ok(mut ui) = cell.try_borrow_mut()
                    && let Some(app) = ui.as_mut()
                {
                    KillTimer(h, actions::SAVE_ACTIVE);
                    if app.selection.flush(&app.cfg, &app.backend.file).is_ok() {
                        app.hidden_save_error = None;
                    }
                }
            });
            return 1;
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            return 0;
        }
        WM_DPICHANGED => {
            let r = *(l as *const RECT);
            UI.with(|cell| {
                if let Ok(mut ui) = cell.try_borrow_mut()
                    && let Some(a) = ui.as_mut()
                {
                    a.cancel_drag();
                    a.dpi_changed(w as u32 & 65535);
                }
            });
            SetWindowPos(
                h,
                null_mut(),
                r.left,
                r.top,
                r.right - r.left,
                r.bottom - r.top,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            return 0;
        }
        WM_LBUTTONDOWN
        | WM_LBUTTONUP
        | WM_LBUTTONDBLCLK
        | WM_MOUSEMOVE
        | WM_MOUSELEAVE
        | WM_CAPTURECHANGED
        | WM_CANCELMODE
        | WM_MOUSEWHEEL
        | WM_SIZE
        | WM_PAINT
        | WM_CLOSE
        | WM_TIMER
        | WM_TIMECHANGE
        | WM_POWERBROADCAST
        | CMD
        | FILTER
        | DONE
        | SELECTION_SAVED
        | STARTUP_EVENT
        | REFRESH
        | host::OUTPUT
        | RAISE
        | READD
        | tray::EVENT
        | QUIT => {}
        _ => return DefWindowProcW(h, m, w, l),
    }
    // The dialog manager runs a nested message pump. Keep the owner disabled
    // for user commands, but let it process clock, job and readiness events.
    if matches!(m, CMD | RAISE | WM_CLOSE | QUIT | tray::EVENT)
        && windows_sys::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled(h) == 0
    {
        return 0;
    }
    if m == CMD && matches!(w, 1000..=1002 | 2006 | 2106 | 2206 | 2306) {
        actions::edit(h, w as i32);
        return 0;
    }
    if m == WM_POWERBROADCAST
        && !matches!(
            w as u32,
            PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND | PBT_APMRESUMECRITICAL
        )
    {
        return DefWindowProcW(h, m, w, l);
    }
    let mut modal = None;
    let handled = UI.with(|cell| {
        let Ok(mut ui) = cell.try_borrow_mut() else {
            match m {
                WM_PAINT => {
                    ValidateRect(h, null());
                }
                host::OUTPUT | DONE | REFRESH => {
                    SetTimer(h, FLUSH, 80, None);
                }
                SELECTION_SAVED => SAVE_DEFERRED.set(true),
                WM_TIMECHANGE | WM_POWERBROADCAST | WM_TIMER if m != WM_TIMER || w == CALENDAR => {
                    KillTimer(h, CALENDAR);
                    CALENDAR_DEFERRED.set(true);
                }
                STARTUP_EVENT | WM_TIMER if m == STARTUP_EVENT || w == STARTUP => {
                    // Coalesce any number of signals during a modal dialog.
                    // No retry timer runs while the outer handler owns App.
                    KillTimer(h, STARTUP);
                    STARTUP_DEFERRED.set(true);
                }
                WM_TIMER if w == PARK => {
                    // The fired one-shot is gone. Detaching parked panes must
                    // not wait for the next layout event behind a modal dialog.
                    KillTimer(h, PARK);
                    PARK_DEFERRED.set(true);
                }
                _ => {}
            }
            return true;
        };
        let Some(app) = ui.as_mut() else { return false };
        match m {
            WM_PAINT => {
                if let Some(fonts) = app.fonts.as_ref().filter(|_| !app.hidden) {
                    if let Some(hits) = Canvas::paint(h, app.dpi, fonts, app.hot, |c| app.draw(c)) {
                        if app.tips.is_none() || crate::hints::geometry_changed(&app.hits, &hits) {
                            app.tips = crate::hints::Tips::toolbar(h, fonts.0[REG], app.dpi, &hits);
                        }
                        app.hits = hits;
                    }
                } else {
                    ValidateRect(h, null());
                }
            }
            READD => {
                if app.hidden && !app.tray.add(app.running_count()) {
                    app.restore_window();
                    app.note("无法恢复托盘图标，已显示主窗口");
                }
            }
            tray::EVENT if app.hidden => match app.tray.event(w, l) {
                Some(tray::Action::Menu(anchor)) => modal = Some(Modal::Tray(anchor)),
                Some(tray::Action::Restore) => app.restore_window(),
                Some(tray::Action::Quit) => {
                    PostMessageW(h, QUIT, 0, 0);
                }
                None => {}
            },
            WM_SIZE => {
                app.cancel_drag();
                app.relayout();
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                app.cancel_drag();
                app.press = 0;
                if m == WM_CANCELMODE {
                    return false;
                }
            }
            REFRESH => app.relayout(),
            DONE => app.poll(),
            SELECTION_SAVED => app.save_selection(SaveEvent::Completed),
            STARTUP_EVENT => app.advance_startup(),
            WM_TIMECHANGE | WM_POWERBROADCAST => app.check_calendar(false),
            host::OUTPUT => app.schedule(),
            WM_TIMER => match w {
                FLUSH => app.poll_changes(false),
                STARTUP => app.advance_startup(),
                CALENDAR => app.check_calendar(false),
                tab_drag::SCROLL_TIMER => app.drag_scroll(),
                PARK => app.park_inactive(),
                actions::SAVE_ACTIVE => app.save_selection(SaveEvent::Debounced),
                RECLAIM => {
                    KillTimer(h, RECLAIM);
                    if app.hidden
                        || !app
                            .panes
                            .values()
                            .any(|s| s.widgets.as_ref().is_some_and(|w| w.log.preview_active()))
                    {
                        // HEAP_OPTIMIZE_RESOURCES_INFORMATION (winnt.h).
                        // Return free heap blocks, never force live pages out of
                        // RAM or change a worker's memory or scheduling policy.
                        use windows_sys::Win32::System::Memory::{
                            GetProcessHeap, HeapOptimizeResources, HeapSetInformation,
                        };
                        let info = [1u32, 0];
                        HeapSetInformation(
                            GetProcessHeap(),
                            HeapOptimizeResources,
                            info.as_ptr().cast(),
                            std::mem::size_of_val(&info),
                        );
                    }
                }
                CLOCK => {
                    if !app.clock {
                        KillTimer(h, CLOCK);
                    } else {
                        app.clocks()
                    }
                }
                TIP => {
                    app.notice.clear();
                    KillTimer(h, TIP);
                    app.repaint_hint();
                }
                _ => {}
            },
            RAISE => {
                app.cancel_drag();
                if w & 2 != 0 {
                    app.background();
                } else {
                    app.restore_window();
                }
                if w & 1 != 0 {
                    PostMessageW(h, CMD, 1003, 0);
                }
            }
            WM_CLOSE if !app.hidden && app.cfg.close_to_tray => app.background(),
            WM_CLOSE | QUIT => {
                app.cancel_drag();
                // A short-lived command may have exited since the last batched
                // UI refresh. Check the final state before asking to stop jobs.
                app.poll();
                app.flush_selection();
                if app.panes.values().any(Session::active) {
                    modal = Some(Modal::Exit);
                } else {
                    app.finish_exit(true);
                }
            }
            CMD if w == TAB_LIST as usize && !app.hidden => {
                app.cancel_drag();
                if let Some((menu, point)) = app.tab_menu() {
                    modal = Some(Modal::Tabs(menu, point));
                }
            }
            CMD => {
                app.cancel_drag();
                if !app.hidden || w == 1003 {
                    app.command(w as i32);
                }
            }
            FILTER => {
                // A pending edit may have moved since EN_CHANGE was posted.
                let id = GetDlgCtrlID(l as HWND);
                if (2000..2400).contains(&id)
                    && id % 100 == 2
                    && let Some(s) = app.current_mut(id)
                    && s.search
                    && let Some(v) = s.widgets.as_mut()
                    && v.search == l as HWND
                {
                    v.log.set_filter(&read_text(v.search));
                    app.repaint();
                }
            }
            WM_MOUSELEAVE if app.drag.is_none() => {
                app.hover(0);
                app.press = 0;
            }
            WM_MOUSEWHEEL if app.drag.is_none() => {
                let mut pt = POINT {
                    x: l as i16 as i32,
                    y: (l >> 16) as i16 as i32,
                };
                ScreenToClient(h, &mut pt);
                if pt.y < px(45, app.dpi) {
                    app.shift_tabs(if (w >> 16) as i16 > 0 { -1 } else { 1 });
                }
            }
            WM_LBUTTONDOWN | WM_LBUTTONDBLCLK | WM_LBUTTONUP | WM_MOUSEMOVE => {
                let (x, y) = (
                    dip(l as i16 as i32, app.dpi),
                    dip((l >> 16) as i16 as i32, app.dpi),
                );
                let hit = app.hits.iter().rev().find(|v| v.pos.has(x, y));
                let cmd = hit.map_or(0, |v| v.cmd);
                let double = hit.is_some_and(|v| v.double);
                if m == WM_MOUSEMOVE && app.drag.is_some() {
                    // Capture changes can generate a hover with no button held.
                    // Only held-button movement may change the insertion point.
                    if w & 1 != 0 {
                        // MK_LBUTTON
                        app.drag_to(x, y);
                    }
                } else if m == WM_LBUTTONUP && app.drag.is_some() {
                    app.release_drag(x, y, cmd);
                } else if m == WM_MOUSEMOVE {
                    if cmd != 0 {
                        let cursor = if tab_drag::title_slot(cmd).is_some() && app.can_swap() {
                            IDC_SIZEALL
                        } else {
                            IDC_HAND
                        };
                        SetCursor(LoadCursorW(null_mut(), cursor));
                    }
                    app.hover(cmd);
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as _,
                        dwFlags: TME_LEAVE,
                        hwndTrack: h,
                        dwHoverTime: 0,
                    };
                    TrackMouseEvent(&mut track);
                } else if m == WM_LBUTTONDOWN {
                    app.cancel_drag();
                    app.press = if double { 0 } else { cmd };
                    app.press_drag(cmd, x, y);
                } else if m == WM_LBUTTONDBLCLK {
                    app.cancel_drag();
                    app.press = 0;
                    if double {
                        let action = if let Some(i) = tab_drag::title_slot(cmd) {
                            // Keep the zoom button independent of the draggable title.
                            let op = if app.tab().panes[i].script.is_empty() {
                                6
                            } else {
                                7
                            };
                            2000 + i as i32 * 100 + op
                        } else {
                            cmd
                        };
                        PostMessageW(h, CMD, action as _, 0);
                    } else if cmd >= TAB_CMD {
                        PostMessageW(h, CMD, 1001, 0);
                    }
                } else {
                    if app.press == cmd && cmd != 0 && !double {
                        PostMessageW(h, CMD, cmd as _, 0);
                    }
                    app.press = 0;
                }
            }
            _ => {}
        }
        if CALENDAR_DEFERRED.replace(false) && IsWindow(h) != 0 {
            app.check_calendar(false);
        }
        if STARTUP_DEFERRED.replace(false) && !app.startup.is_empty() && IsWindow(h) != 0 {
            app.advance_startup();
        }
        if PARK_DEFERRED.replace(false) && IsWindow(h) != 0 {
            app.park_inactive();
        }
        if SAVE_DEFERRED.replace(false) && IsWindow(h) != 0 {
            app.save_selection(SaveEvent::Completed);
        }
        true
    });
    if let Some(dialog) = modal {
        run_modal(h, dialog);
    }
    if handled {
        (m == WM_POWERBROADCAST) as isize
    } else {
        DefWindowProcW(h, m, w, l)
    }
}
pub fn run() -> Result<(), String> {
    let file = Config::file()?;
    let start_group = std::env::args_os().any(|a| a == "--start");
    let background = std::env::args_os().any(|a| a == "--tray");
    unsafe {
        let class = wide(NATIVE);
        let Some(instance) = instance::Instance::claim(&file, &class, start_group, background)?
        else {
            return Ok(());
        };
        let cfg = Config::load(&file)?;
        let backend = Arc::new(Controller {
            file,
            workspace: Mutex::new(Workspace {
                config: cfg.clone(),
                launching: HashMap::new(),
                closing: false,
            }),
            host: Host::default(),
        });
        let inst = GetModuleHandleW(null());
        let ico = LoadIconW(inst, 1usize as _);
        let wc = WNDCLASSW {
            style: CS_DBLCLKS,
            lpfnWndProc: Some(proc),
            hInstance: inst,
            hIcon: ico,
            hCursor: LoadCursorW(null_mut(), IDC_ARROW),
            lpszClassName: class.as_ptr(),
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let dpi = GetDpiForSystem().max(96);
        let mut screen = RECT::default();
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut screen as *mut _ as _, 0);
        let style = WS_OVERLAPPEDWINDOW | WS_CLIPCHILDREN;
        let mut size = area(0, 0, 1250, 800).rect(dpi);
        AdjustWindowRectExForDpi(&mut size, style, 0, 0, dpi);
        let width = (size.right - size.left).min(screen.right - screen.left);
        let height = (size.bottom - size.top).min(screen.bottom - screen.top);
        let h = CreateWindowExW(
            0,
            class.as_ptr(),
            wide("NewCmd").as_ptr(),
            style,
            (screen.left + screen.right - width) / 2,
            (screen.top + screen.bottom - height) / 2,
            width,
            height,
            null_mut(),
            null_mut(),
            inst,
            null(),
        );
        if h.is_null() {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let dark = 1i32;
        DwmSetWindowAttribute(
            h,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const _ as _,
            4,
        );
        let (tx, rx) = mpsc::channel();
        backend.host.set_history_limit(cfg.history_kib * 1024);
        backend.host.listen(h as isize);
        let dpi = GetDpiForWindow(h).max(96);
        let handle = h as isize;
        let app = App {
            window: h,
            selection: Default::default(),
            hidden_save_error: None,
            active_index: App::config_index(&cfg),
            cfg,
            backend,
            panes: HashMap::new(),
            calendar: Default::default(),
            startup: crate::sequence::Queue::with_waker(move || {
                PostMessageW(handle as HWND, STARTUP_EVENT, 0, 0);
            }),
            live_edits: HashMap::new(),
            zoom: None,
            dpi,
            width: 0,
            height: 0,
            fonts: if background {
                None
            } else {
                Some(Fonts::new(dpi))
            },
            hidden: false,
            tray: tray::Tray::new(h),
            tips: None,
            hits: vec![],
            hot: 0,
            press: 0,
            drag: None,
            tab_start: 0,
            notice: String::new(),
            clock: false,
            queued: false,
            refresh_at: Instant::now(),
            tx,
            rx,
        };
        UI.with(|cell| *cell.borrow_mut() = Some(app));
        UI.with(|cell| {
            if let Some(app) = cell.borrow_mut().as_mut() {
                app.check_calendar(true);
            }
        });
        instance.ready(h);
        if background {
            SendMessageW(h, CMD, 1009, 0);
        } else {
            ShowWindow(h, SW_SHOWNORMAL);
            SendMessageW(h, REFRESH, 0, 0);
            UpdateWindow(h);
        }
        // Only cold starts evaluate auto_start. Reopening an instance must never
        // resurrect a stopped job. An explicit --start keeps its current-tab scope.
        if start_group {
            PostMessageW(h, CMD, 1003, 0);
        } else {
            UI.with(|cell| {
                if let Some(app) = cell.borrow_mut().as_mut() {
                    app.start_automatic();
                }
            });
        }
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            if msg.message == WM_KEYDOWN
                && UI.with(|c| c.borrow_mut().as_mut().is_some_and(|app| app.key(&msg)))
            {
                continue;
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        UI.with(|cell| cell.borrow_mut().take());
    }
    Ok(())
}
