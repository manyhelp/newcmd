use super::*;
pub(super) use crate::selection::TabSelection;
use dialogs::TabEdit;

pub(super) const SAVE_ACTIVE: usize = 8;
const SAVE_DELAY_MS: u32 = 200;

fn new_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    format!(
        "n{:x}-{:x}-{:x}",
        now_ms(),
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}
impl App {
    pub(super) fn current_mut(&mut self, id: i32) -> Option<&mut Session> {
        let i = usize::try_from(id.checked_sub(2000)? / 100).ok()?;
        let pane = self.tab().panes.get(i)?.id.clone();
        self.panes.get_mut(&pane)
    }
    pub(super) unsafe fn save(&mut self, cfg: Config) -> bool {
        // Only one writer may use the atomic replacement file. An explicit
        // edit includes the current selection and supersedes any older write.
        // Never wait for disk IO while holding a workspace or process lock.
        let _ = self.selection.join(&self.cfg.active);
        // A script may exit while the modal editor is open. Retire exactly the
        // same sessions as the host, even if the UI hasn't polled the exit yet.
        let removed = match self.backend.save(cfg.clone(), &mut self.live_edits) {
            Ok(removed) => removed,
            Err(e) => {
                self.alert(&e);
                return false;
            }
        };
        KillTimer(self.window, SAVE_ACTIVE);
        self.selection = TabSelection::default();
        self.hidden_save_error = None;
        for id in removed {
            self.panes.remove(&id);
        }
        let active = Self::config_index(&cfg);
        let changed_layout =
            self.cfg.active != cfg.active || self.tab().layout != cfg.tabs[active].layout;
        if self.cfg.history_kib != cfg.history_kib {
            let limit = cfg.history_kib * 1024;
            self.backend.host.set_history_limit(limit);
            for s in self.panes.values_mut() {
                if let Some(w) = s.widgets.as_mut() {
                    w.log.set_history_limit(limit);
                }
            }
        }
        let resize = self.cfg.font_size != cfg.font_size || self.cfg.gpu_logs != cfg.gpu_logs;
        self.active_index = active;
        self.cfg = cfg;
        self.check_calendar(true);
        if resize {
            for s in self.panes.values_mut() {
                if let Some(w) = &mut s.widgets {
                    w.log.set_gpu(self.cfg.gpu_logs);
                    w.log.set_font(self.cfg.font_size, self.dpi);
                }
            }
        }
        if changed_layout {
            self.zoom = None;
            self.hot = 0;
        }
        self.relayout();
        true
    }
    pub(super) fn shift_tabs(&mut self, d: i32) {
        let first = (self.tab_start as i32 + d).clamp(
            0,
            self.cfg.tabs.len().saturating_sub(self.tab_capacity()) as i32,
        ) as usize;
        if first != self.tab_start {
            self.tab_start = first;
            self.hot = 0;
            self.press = 0;
            self.repaint_tabs();
        }
    }
    unsafe fn activate_tab(&mut self, index: usize) {
        let Some(t) = self.cfg.tabs.get(index) else {
            return;
        };
        if t.id == self.cfg.active {
            self.reveal_tab();
            self.repaint_tabs();
        } else {
            let partial = self.same_controls(t);
            self.selection.begin(&self.cfg.active);
            self.active_index = index;
            self.cfg.active.clone_from(&t.id);
            self.backend
                .workspace
                .lock()
                .unwrap()
                .config
                .active
                .clone_from(&t.id);
            self.zoom = None;
            self.hot = 0;
            self.layout(partial);
            if SetTimer(self.window, SAVE_ACTIVE, SAVE_DELAY_MS, None) == 0 {
                self.flush_selection();
            }
        }
    }
    pub(super) unsafe fn save_selection(&mut self, event: SaveEvent) {
        if matches!(event, SaveEvent::Debounced) {
            KillTimer(self.window, SAVE_ACTIVE);
        }
        let window = self.window as isize;
        let notify = move || {
            // Never synchronously send to a UI thread that may be flushing.
            // A full posted-message queue still allows an async notification.
            if PostMessageW(window as HWND, SELECTION_SAVED, 0, 0) == 0 {
                SendNotifyMessageW(window as HWND, SELECTION_SAVED, 0, 0);
            }
        };
        if let Err(error) = self
            .selection
            .update(event, &self.cfg, &self.backend.file, notify)
        {
            let message = format!("当前标签未保存 · {error}");
            if self.hidden {
                self.hidden_save_error = Some(message);
            } else {
                self.note(&message);
            }
        }
    }
    pub(super) unsafe fn flush_selection(&mut self) {
        KillTimer(self.window, SAVE_ACTIVE);
        self.hidden_save_error = None;
        if let Err(error) = self.selection.flush(&self.cfg, &self.backend.file) {
            self.alert(&format!("当前标签未保存 · {error}"));
        }
    }
    pub(super) unsafe fn tab_menu(&mut self) -> Option<(HMENU, POINT)> {
        self.flush_selection();
        let anchor = self
            .hits
            .iter()
            .find(|h| h.cmd == TAB_LIST)
            .map(|h| h.pos.rect(self.dpi))?;
        let mut point = POINT {
            x: anchor.right,
            y: anchor.bottom,
        };
        if ClientToScreen(self.window, &mut point) == 0 {
            return None;
        }
        let menu = CreatePopupMenu();
        if menu.is_null() {
            self.note("无法打开标签列表");
            return None;
        }
        for (i, tab) in self.cfg.tabs.iter().enumerate() {
            let title = tab
                .name
                .replace('&', "&&")
                .replace(['\r', '\n', '\t', '\0'], " ");
            let label = wide(&format!("{}    {}", i + 1, title));
            let flags = if tab.id == self.cfg.active {
                MF_CHECKED
            } else {
                MF_UNCHECKED
            };
            if AppendMenuW(menu, MF_STRING | flags, i + 1, label.as_ptr()) == 0 {
                DestroyMenu(menu);
                self.note("无法创建标签列表");
                return None;
            }
        }
        Some((menu, point))
    }

    pub(super) unsafe fn finish_tab_menu(&mut self, result: i32) {
        self.hover(0);
        self.press = 0;
        if result > 0 {
            self.activate_tab(result as usize - 1);
        }
    }
    pub(super) unsafe fn check_calendar(&mut self, reload: bool) {
        use crate::schedule::LocalMinute;
        if !reload && !self.calendar.armed() {
            return;
        }
        let now = LocalMinute::now();
        if reload {
            self.calendar.configure(&self.cfg, now);
        }
        let (due, wait) = self.calendar.tick(&self.cfg, now);
        if let Some(ms) = wait {
            if SetTimer(self.window, CALENDAR, ms, None) == 0 {
                self.note("无法启用定时计划，请重新保存配置");
            }
        } else {
            KillTimer(self.window, CALENDAR);
        }
        if due.starts.is_empty() && due.stops.is_empty() {
            return;
        }
        // Reconcile an exit that occurred just before the minute boundary.
        // Never request a restart or enqueue a second copy of a pending job.
        self.poll();
        // Stop before starting other panes at this minute. A stop is an
        // edge, never a toggle: an idle pane must stay idle.
        for id in due.stops {
            self.stop(&id);
        }
        for id in due.starts {
            if !self.busy(&id) {
                self.start_by_id(&id, false);
            }
        }
        self.poll();
        self.repaint();
    }

    pub(super) unsafe fn start_automatic(&mut self) {
        let targets: Vec<_> = self.cfg.automatic().map(|p| p.id.clone()).collect();
        if targets.is_empty() {
            return;
        }
        for id in targets {
            self.start_by_id(&id, false);
        }
        self.poll();
        self.repaint();
    }

    unsafe fn start_by_id(&mut self, id: &str, restart: bool) {
        let reserved = self.backend.reserve(id, restart, &self.live_edits, |id| {
            self.panes
                .get(id)
                .is_some_and(|s| s.pending && s.restarting)
        });
        let s = self.panes.entry(id.to_owned()).or_default();
        let pane = match reserved {
            Ok(pane) => pane,
            Err(err) => {
                if !s.active() {
                    s.state = "failed";
                    s.code = None;
                    s.message(&err, "err");
                }
                self.note(&err);
                return;
            }
        };
        // A timer may reserve A while its editor is still open. A later
        // save of B must keep A as the actual command until that job exits.
        if !restart {
            self.live_edits.remove(id);
            // A fresh reservation has no live job. A delayed/cancelled
            // launch must never restore the previous run's terminal state.
            s.forget_finished(&self.backend.host, id);
        }
        s.pending = true;
        s.restarting = restart;
        s.blank = false;
        s.query.clear();
        s.state = "starting";
        s.code = None;
        s.pid = None;
        s.can_input = false;
        if let Some(w) = s.widgets.as_mut() {
            w.input_enabled(false);
            w.log.set_filter("");
            w.log.follow();
            SetWindowTextW(w.search, wide("").as_ptr());
        }
        if pane.gated() {
            let upstream = self
                .cfg
                .panes()
                .find(|p| p.id == pane.depends_on)
                .map(|p| p.name.clone())
                .unwrap_or_default();
            s.state = "waiting";
            s.message("正在等待启动条件…", "system");
            // poll() after a command or automatic batch schedules one pass
            // for all newly queued jobs, independent of configuration order.
            self.startup.push(pane, restart, upstream);
        } else {
            self.dispatch(pane, restart, None);
        }
    }

    pub(super) unsafe fn advance_startup(&mut self) {
        use crate::sequence::Event;
        // Posted readiness events can overtake WM_TIMER. Honor a stop due
        // this minute before releasing any waiting command to a worker.
        if !self.startup.is_empty() && self.calendar.new_minute() {
            self.check_calendar(false);
        }
        let now = Instant::now();
        let mut events = self
            .startup
            .tick(now, |id| self.backend.host.running_pid(id));
        let visible = !self.hidden && IsIconic(self.window) == 0;
        let next = self.startup.next_wake(now, |id| {
            visible
                && self
                    .panes
                    .get(id)
                    .and_then(|s| s.widgets.as_ref())
                    .is_some_and(|w| w.shown)
        });
        if let Some(at) = next {
            // Round up. A stale message or an early Windows timer can never
            // authorize a launch, because tick rechecks its monotonic deadline.
            let left = at.saturating_duration_since(Instant::now());
            let ms = left
                .as_nanos()
                .div_ceil(1_000_000)
                .clamp(1, i32::MAX as u128) as u32;
            if SetTimer(self.window, STARTUP, ms, None) == 0 {
                KillTimer(self.window, STARTUP);
                events.extend(self.startup.timer_failed());
            }
        } else {
            KillTimer(self.window, STARTUP);
        }
        if events.is_empty() {
            return;
        }
        let mut failed = false;
        for event in events {
            match event {
                Event::Status(id, message) => {
                    if let Some(session) = self.panes.get_mut(&id) {
                        session.message(&message, "system");
                    }
                }
                Event::Complete(job, Ok(())) => self.dispatch(job.pane, job.restart, job.upstream),
                Event::Complete(job, Err(reason)) => {
                    failed = true;
                    self.backend
                        .workspace
                        .lock()
                        .unwrap()
                        .launching
                        .remove(&job.pane.id);
                    let _ = self.tx.send((job.pane.id, Err(reason)));
                }
            }
        }
        if failed {
            self.poll();
        }
        self.repaint();
    }

    unsafe fn dispatch(&mut self, pane: Pane, restart: bool, upstream: Option<u32>) {
        let id = pane.id.clone();
        let s = self.panes.get_mut(&id).unwrap();
        s.state = "starting";
        s.message("正在准备运行环境…", "system");
        let ctrl = self.backend.clone();
        let tx = self.tx.clone();
        let handle = self.window as isize;
        if let Err(error) = std::thread::Builder::new()
            .name("launch".into())
            .spawn(move || {
                let result = ctrl.launch_reserved(&pane, restart, upstream);
                let _ = tx.send((pane.id, result));
                // The application owns the channel. No heap pointer is sent to the window.
                PostMessageW(handle as HWND, DONE, 0, 0);
            })
        {
            self.backend.workspace.lock().unwrap().launching.remove(&id);
            s.pending = false;
            s.state = "failed";
            s.message(&format!("启动失败 · {error}"), "err");
        }
    }
    unsafe fn stop(&mut self, id: &str) {
        if let Some(s) = self.panes.get_mut(id)
            && s.active()
        {
            if self.startup.cancel(id) {
                self.backend.workspace.lock().unwrap().launching.remove(id);
                if self.startup.is_empty() {
                    KillTimer(self.window, STARTUP);
                }
                s.pending = false;
                if !self.backend.host.active(id) {
                    if s.restarting {
                        // The original process exited while restart waited.
                        s.forget_finished(&self.backend.host, id);
                    }
                    self.live_edits.remove(id);
                    s.state = "stopped";
                    s.message("已取消等待启动", "system");
                    return;
                }
            }
            s.state = "stopping";
            if let Some(w) = s.widgets.as_mut() {
                w.input_enabled(false);
            }
            if let Err(e) = self.backend.stop(id) {
                self.note(&e);
            }
        }
    }
    unsafe fn send(&mut self, id: &str) {
        let Some(w) = self.panes.get(id).and_then(|s| s.widgets.as_ref()) else {
            return;
        };
        if !w.input_active {
            return;
        }
        let text = read_text(w.input);
        if let Err(e) = self.backend.host.input(id, text) {
            self.note(&e)
        } else {
            SetWindowTextW(w.input, wide("").as_ptr());
            SetFocus(w.input);
        }
    }
    pub(super) unsafe fn command(&mut self, id: i32) {
        // Switching tabs already polls during layout and schedules the
        // appropriate damage. A second full repaint would erase that saving.
        match id {
            1007 => self.shift_tabs(-1),
            1008 => self.shift_tabs(1),
            TAB_CMD..=i32::MAX => self.activate_tab((id - TAB_CMD) as usize),
            1100..=1999 => self.activate_tab((id - 1100) as usize),
            _ => {
                self.task_command(id);
                self.repaint();
            }
        }
    }

    unsafe fn task_command(&mut self, id: i32) {
        match id {
            1003 | 1004 => {
                for key in self.visible_ids() {
                    if id == 1003 {
                        if !self.busy(&key) {
                            self.start_by_id(&key, false)
                        }
                    } else {
                        self.stop(&key)
                    }
                }
            }
            1010 | 1011 | 1005 | 1006 => {
                let layout = match id {
                    1010 => 1,
                    1011 => 2,
                    1005 => 3,
                    _ => 4,
                };
                if self.tab().layout == layout {
                    if self.zoom.take().is_some() {
                        self.relayout();
                    }
                    return;
                }
                let mut cfg = self.cfg.clone();
                cfg.tabs[self.index()].layout = layout;
                self.save(cfg);
            }
            1009 => {
                self.background();
                return;
            }
            2000..=2399 => {
                let i = ((id - 2000) / 100) as usize;
                if i >= self.tab().layout || self.tab().panes[i].script.is_empty() {
                    return;
                }
                let key = self.tab().panes[i].id.clone();
                match id % 100 {
                    3 => self.send(&key),
                    12 => self.stop(&key),
                    13 => {
                        if !self.busy(&key) {
                            self.start_by_id(&key, false)
                        }
                    }
                    4 => {
                        if self.busy(&key) {
                            self.stop(&key)
                        } else {
                            self.start_by_id(&key, false)
                        }
                    }
                    5 => {
                        if self.panes.get(&key).is_some_and(Session::running) {
                            self.start_by_id(&key, true)
                        }
                    }
                    7 => {
                        if self.tab().layout == 1 {
                            return;
                        }
                        self.zoom = if self.zoom == Some(i) { None } else { Some(i) };
                        self.hot = 0;
                        self.relayout();
                    }
                    8 => {
                        if let Some(s) = self.panes.get_mut(&key)
                            && let Some(w) = s.widgets.as_mut()
                        {
                            s.search = !s.search;
                            if !s.search {
                                w.log.set_filter("");
                                SetWindowTextW(w.search, wide("").as_ptr());
                            }
                            let focus = if s.search { w.search } else { w.log.hwnd() };
                            self.relayout();
                            SetFocus(focus);
                        }
                    }
                    9 => {
                        if let Some(w) = self.panes.get(&key).and_then(|s| s.widgets.as_ref()) {
                            let result = copy(self.window, &w.log.text());
                            self.note(result.err().as_deref().unwrap_or("日志已复制"));
                        }
                    }
                    10 | 11 => {
                        if let Some(s) = self.panes.get_mut(&key)
                            && let Some(w) = s.widgets.as_mut()
                        {
                            if id % 100 == 10 {
                                s.cleared = s.cursor;
                                self.backend.host.clear_through(&key, s.cursor);
                                s.message_text = None;
                                s.blank = true;
                                w.log.clear()
                            } else {
                                w.log.follow();
                            }
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        self.poll();
    }
    pub(super) unsafe fn key(&mut self, m: &MSG) -> bool {
        let code = m.wParam as u16;
        if code == VK_ESCAPE && self.drag.is_some() {
            self.cancel_drag();
            return true;
        }
        let ctrl = GetKeyState(VK_CONTROL as i32) < 0;
        let shift = GetKeyState(VK_SHIFT as i32) < 0;
        let child = GetDlgCtrlID(m.hwnd);
        let pane_id = (2000..2400).contains(&child).then_some(child - child % 100);
        if m.hwnd != self.window && IsWindowVisible(m.hwnd) == 0 {
            return false;
        }
        let n = self.cfg.tabs.len();
        let command = match (code, ctrl) {
            (0x54, true) => 1000,
            (0x4d, true) => 1009,
            (VK_TAB, true) => TAB_CMD + ((self.index() + if shift { n - 1 } else { 1 }) % n) as i32,
            (0x41, true) if pane_id.is_some() && child % 100 != 0 => {
                SendMessageW(m.hwnd, EM_SETSEL, 0, -1);
                return true;
            }
            (0x46, true) => pane_id.unwrap_or(2000 + self.zoom.unwrap_or(0) as i32 * 100) + 8,
            (VK_ESCAPE, _) if pane_id.is_some() && child % 100 == 2 => child + 6,
            (VK_ESCAPE, _) if self.zoom.is_some() => 2007 + 100 * self.zoom.unwrap() as i32,
            (VK_RETURN, _) if pane_id.is_some() && child % 100 == 1 => child + 2,
            (VK_TAB, false) => {
                let next = GetNextDlgTabItem(self.window, m.hwnd, shift as i32);
                if !next.is_null() {
                    SetFocus(next);
                }
                return true;
            }
            _ => return false,
        };
        PostMessageW(self.window, CMD, command as usize, 0);
        true
    }
}

// Never hold a mutable App borrow while the user edits settings. The nested
// Win32 loop must still deliver scheduled launches, including to other tabs.
// Only the accepted draft can change the live workspace.
pub(super) unsafe fn edit(window: HWND, cmd: i32) {
    let draft = UI.with(|cell| {
        let mut ui = cell.try_borrow_mut().ok()?;
        let app = ui.as_mut()?;
        app.cancel_drag();
        if app.hidden {
            return None;
        }
        app.flush_selection();
        let mut running = false;
        if cmd >= 2000 {
            let i = ((cmd - 2000) / 100) as usize;
            if i >= app.tab().layout {
                return None;
            }
            let id = &app.tab().panes[i].id;
            if app
                .panes
                .get(id)
                .is_some_and(|s| s.pending || s.state == "stopping")
            {
                app.note("正在启动或停止，请稍后再配置");
                return None;
            }
            running = app.busy(id);
        }
        Some((app.cfg.clone(), app.index(), running))
    });
    let Some((mut cfg, index, running)) = draft else {
        return;
    };
    let mut edited = None;
    let mut warning = None;
    let save = match cmd {
        1000 | 1001 => {
            let add = cmd == 1000;
            match dialogs::edit_tab(window, (!add).then_some(&cfg.tabs[index])) {
                Some(TabEdit::Save(name, layout)) => {
                    if add {
                        let tab = Tab::empty(new_id(), name, layout);
                        cfg.active = tab.id.clone();
                        cfg.tabs.push(tab);
                    } else {
                        cfg.tabs[index].name = name;
                        cfg.tabs[index].layout = layout;
                    }
                    true
                }
                Some(TabEdit::Delete) if cfg.tabs.len() == 1 => {
                    warning = Some("请至少保留一个标签");
                    false
                }
                Some(TabEdit::Delete) => {
                    cfg.tabs.remove(index);
                    cfg.active = cfg.tabs[index.min(cfg.tabs.len() - 1)].id.clone();
                    true
                }
                None => false,
            }
        }
        1002 => {
            if let Some(new) = dialogs::display_options(window, &cfg) {
                cfg = new;
                true
            } else {
                false
            }
        }
        _ => {
            let i = ((cmd - 2000) / 100) as usize;
            let pane = &cfg.tabs[index].panes[i];
            if let Some(new) = dialogs::edit_pane(window, pane, &cfg, running)
                && new != *pane
            {
                edited = Some(new.id.clone());
                cfg.tabs[index].panes[i] = new;
                true
            } else {
                false
            }
        }
    };
    UI.with(|cell| {
        let mut ui = cell.borrow_mut();
        let Some(app) = ui.as_mut() else { return };
        if let Some(message) = warning {
            app.note(message);
        } else if save
            && app.save(cfg)
            && edited
                .as_ref()
                .is_some_and(|id| app.live_edits.contains_key(id))
        {
            app.note("已保存。新命令下次启动时使用，定时停止对当前任务生效。");
        }
        app.poll();
        app.repaint();
    });
}
