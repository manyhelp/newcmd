use super::*;

fn running_label(pid: u32, started: u64) -> String {
    let duration = now_ms().saturating_sub(started) / 1000;
    format!(
        "PID {pid} · {:02}:{:02}:{:02}",
        duration / 3600,
        duration / 60 % 60,
        duration % 60
    )
}
fn meta_pos(b: Area, width: i32) -> Area {
    let narrow = b.w < 575;
    let edge = b.x + b.w - if narrow { 5 } else { 137 };
    area(
        edge - 79 - width,
        b.y + if narrow { 30 } else { 4 },
        width,
        26,
    )
}
const TIMER_WIDTH: i32 = 148;
const TAB_LEFT: i32 = 6;
const TAB_MIN: i32 = 76;
const NAV: i32 = 24;
const WIDE_TOOLS: i32 = 497;
const COMPACT_TOOLS: i32 = 409;
const FOOTER_STATS: i32 = 343;

// The status area stays visible while a path, notice or mouse hint changes.
pub(super) fn footer_hint(width: i32, height: i32) -> Area {
    area(32, height - 23, (width - FOOTER_STATS - 40).max(0), 23)
}

// The tray, layout selector, group controls and settings share a fixed right
// edge. Use the same plan for painting, hit testing, scrolling and resizing.
struct Header {
    wide: bool,
    tray_x: i32,
    pitch: i32,
    slots: usize,
    arrows: bool,
}

impl Header {
    fn new(width: i32, count: usize) -> Self {
        let count = count.max(1);
        let list = if count > 1 { NAV } else { 0 };
        let roomy = width - WIDE_TOOLS - TAB_LEFT - 106 - list;
        let wide = width >= 1100 && count <= (roomy.max(0) / 100) as usize;
        let tray_x = width - if wide { WIDE_TOOLS } else { COMPACT_TOOLS };
        let available = if wide {
            roomy
        } else {
            tray_x - TAB_LEFT - 64 - list
        };
        // Only pay for scroll arrows if the complete row cannot fit.
        let arrows = count > (available / TAB_MIN).max(1) as usize;
        let space = available - if arrows { 2 * NAV } else { 0 };
        let slots = count.min((space / TAB_MIN).max(1) as usize);
        let pitch = (space / slots as i32).clamp(1, 144);
        Self {
            wide,
            tray_x,
            pitch,
            slots,
            arrows,
        }
    }
    fn first(&self, previous: usize, active: usize, total: usize) -> usize {
        previous
            .min(active)
            .min(total.saturating_sub(self.slots))
            .max((active + 1).saturating_sub(self.slots))
    }
}
// Resolve both the visual insertion bar and the saved position from the
// same pitch as the painted tabs. Hover near either edge to reach hidden tabs.
pub(super) fn drag_target(
    width: i32,
    count: usize,
    first: usize,
    x: i32,
    y: i32,
) -> (Option<usize>, i32) {
    let plan = Header::new(width, count);
    let right = TAB_LEFT + plan.slots as i32 * plan.pitch;
    let end = right + if plan.arrows { NAV * 2 } else { 0 };
    if !(0..44).contains(&y) || !(0..=end).contains(&x) {
        return (None, 0);
    }
    let position =
        ((x - TAB_LEFT + plan.pitch / 2) / plan.pitch).clamp(0, plan.slots as i32) as usize;
    let mut boundary = first + position;
    let mut scroll = 0;
    if plan.arrows {
        let left_arrow = (right..right + NAV).contains(&x);
        if x <= TAB_LEFT + 12 || left_arrow {
            boundary = first;
            if first > 0 {
                scroll = -1;
            }
        } else if x >= right - 12 {
            boundary = first + plan.slots;
            if boundary < count {
                scroll = 1;
            }
        }
    }
    (Some(boundary.min(count)), scroll)
}
impl App {
    pub(super) fn clocks(&self) {
        let tab = self.tab();
        for (i, pane) in tab.panes.iter().take(tab.layout).enumerate() {
            if self.zoom.is_some_and(|z| z != i) {
                continue;
            }
            if let Some(s) = self.panes.get(&pane.id)
                && let Some(pid) = s.pid
            {
                let label = running_label(pid, s.started);
                unsafe {
                    draw_clock(
                        self.window,
                        self.dpi,
                        self.fonts.as_ref().unwrap().0[MONO],
                        meta_pos(self.geometry(i), TIMER_WIDTH),
                        &label,
                    );
                }
            }
        }
    }

    pub(super) fn geometry(&self, i: usize) -> Area {
        let gap = if self.height < 675 { 4 } else { 5 };
        let top = 44 + gap;
        let w = self.width - 2 * gap;
        let h = self.height - 23 - top;
        let layout = self.tab().layout;
        if self.zoom.is_some() || layout == 1 {
            return area(gap, top, w, h);
        }
        let half = (w - gap) / 2;
        let row = (h - gap) / 2;
        if layout == 2 {
            return if i == 0 {
                area(gap, top, half, h)
            } else {
                area(gap + half + gap, top, w - half - gap, h)
            };
        }
        let three = layout == 3;
        if three && i == 0 {
            return area(gap, top, half, h);
        }
        let right = three || i % 2 == 1;
        area(
            if right { gap + half + gap } else { gap },
            if i >= 2 { top + row + gap } else { top },
            if right { w - half - gap } else { half },
            if i >= 2 { h - row - gap } else { row },
        )
    }
    pub(super) fn head_height(&self, r: Area) -> i32 {
        if r.w < 575 { 57 } else { 35 }
    }
    pub(super) fn tab_capacity(&self) -> usize {
        Header::new(self.width, self.cfg.tabs.len()).slots
    }
    pub(super) fn reveal_tab(&mut self) {
        let n = self.cfg.tabs.len();
        self.tab_start = Header::new(self.width, n).first(self.tab_start, self.index(), n);
    }
    // Only skip the fixed chrome when every button and border retains its
    // appearance. A state transition detected later in poll() still requests
    // a full repaint. An unopened pane has the ordinary idle controls.
    pub(super) fn same_controls(&self, next: &Tab) -> bool {
        let old = self.tab();
        if self.zoom.is_some()
            || self.drag.is_some()
            || (self.hot != 0 && self.hot < TAB_CMD)
            || old.layout != next.layout
        {
            return false;
        }
        let background = |t: &Tab| t.panes[t.layout..].iter().any(|p| self.busy(&p.id));
        let running = |p: &Pane| {
            if p.script.is_empty() || self.live_edits.contains_key(&p.id) {
                return None;
            }
            let Some(s) = self.panes.get(&p.id) else {
                return Some(false);
            };
            if s.search || s.pending {
                return None;
            }
            let enabled = match s.state {
                "running" if s.pid.is_some() => true,
                "" | "stopped" | "exited" => false,
                _ => return None,
            };
            s.widgets
                .as_ref()
                .is_none_or(|w| w.input_active == enabled && w.log.following())
                .then_some(enabled)
        };
        background(old) == background(next)
            && old.panes[..old.layout]
                .iter()
                .zip(&next.panes)
                .all(|(a, b)| running(a).is_some_and(|on| running(b) == Some(on)))
    }

    // The same actions remain enabled. The native controls invalidate
    // their own text; only the tab strip, metadata and hint can differ.
    pub(super) unsafe fn repaint_frames(&self) {
        let header = Header::new(self.width, self.cfg.tabs.len());
        let right =
            TAB_LEFT + header.slots as i32 * header.pitch + if header.arrows { 2 * NAV } else { 0 };
        InvalidateRect(self.window, &area(0, 0, right, 44).rect(self.dpi), 0);
        for i in 0..self.tab().layout {
            let b = self.geometry(i);
            // The title, script, clock and status end just before the
            // three log actions, including in the two-line layout.
            let end = meta_pos(b, 0).x;
            InvalidateRect(
                self.window,
                &area(b.x, b.y, end - b.x, self.head_height(b)).rect(self.dpi),
                0,
            );
        }
        self.repaint_hint();
    }

    pub(super) fn repaint_tabs(&self) {
        if !self.hidden {
            unsafe {
                InvalidateRect(self.window, &area(0, 0, self.width, 44).rect(self.dpi), 0);
            }
            self.repaint_hint();
        }
    }
    fn header(&self, c: &mut Canvas, active: usize, total: usize) {
        c.fill(area(0, 0, self.width, 43), 0x161b22);
        c.fill(area(0, 43, self.width, 1), LINE);
        let mut x = TAB_LEFT;
        let plan = Header::new(self.width, self.cfg.tabs.len());
        let cap = plan.slots;
        let first = self.tab_start.min(self.cfg.tabs.len().saturating_sub(cap));
        let tab_width = plan.pitch;
        for (i, tab) in self.cfg.tabs.iter().enumerate().skip(first).take(cap) {
            let cmd = TAB_CMD + i as i32;
            let sel = tab.id == self.cfg.active;
            let pos = area(x, 7, tab_width - 3, 30);
            let bg = if sel {
                SEL
            } else if c.hot == cmd {
                0x242c37
            } else {
                0x161b22
            };
            c.pill(pos, bg, 5);
            if sel {
                c.fill(area(x + 7, 35, pos.w - 14, 2), ACCENT);
            } else if i + 1 < first + cap && self.cfg.tabs[i + 1].id != self.cfg.active {
                c.fill(area(x + tab_width - 2, 15, 1, 14), LINE);
            }
            let failed = tab
                .panes
                .iter()
                .any(|p| self.panes.get(&p.id).is_some_and(|s| s.state == "failed"));
            let marked = failed || tab.panes.iter().any(|p| self.busy(&p.id));
            let inset = if tab_width >= 100 {
                c.layout_icon(x + 8, 16, tab.layout, if sel { ACCENT } else { SOFT }, bg);
                29
            } else {
                7
            };
            let right = if marked { 16 } else { 6 };
            c.label(
                area(x + inset, 6, pos.w - inset - right, 31),
                &tab.name,
                REG,
                if sel { TEXT } else { SOFT },
                inset == 7,
            );
            if marked {
                c.pill(
                    area(x + pos.w - 12, 19, 6, 6),
                    if failed { RED } else { ACCENT },
                    3,
                )
            }
            c.hit(
                pos,
                cmd,
                &format!(
                    "{}    ·    {} 屏    ·    拖动排序，双击编辑",
                    tab.name, tab.layout
                ),
                false,
            );
            x += tab_width;
        }
        if let Some(boundary) = self.drag.filter(|d| !d.pane).and_then(|d| d.target)
            && (first..=first + cap).contains(&boundary)
        {
            let line = TAB_LEFT + (boundary - first) as i32 * tab_width - 3;
            c.fill(area(line, 5, 3, 34), ACCENT);
        }
        if plan.arrows {
            c.tool(
                area(x, 8, NAV, 28),
                1007,
                "\u{e76b}",
                "向左滚动标签",
                SOFT,
                first > 0,
            );
            x += NAV;
            c.tool(
                area(x, 8, NAV, 28),
                1008,
                "\u{e76c}",
                "向右滚动标签",
                SOFT,
                first + cap < self.cfg.tabs.len(),
            );
            x += NAV
        }
        if self.cfg.tabs.len() > 1 {
            c.tool(
                area(x, 8, NAV, 28),
                TAB_LIST,
                "\u{e70d}",
                "全部标签    ·    选择标签跳转",
                SOFT,
                true,
            );
            x += NAV;
        }
        c.tool(
            area(x, 8, 28, 28),
            1000,
            "\u{e710}",
            "新建标签   Ctrl+T",
            SOFT,
            true,
        );
        if plan.wide {
            c.button(area(x + 32, 8, 66, 28), 1001, "标签设置", false, true);
        } else {
            c.tool(
                area(x + 28, 8, 28, 28),
                1001,
                "\u{e70f}",
                "标签设置    ·    编辑当前标签",
                SOFT,
                true,
            );
        }
        let t = self.tab();
        let x = self.width - 344;
        let start = x - if plan.wide { 96 } else { 8 };
        let tray = area(plan.tray_x, 7, 50, 30);
        c.button(tray, 1009, "托盘", false, true);
        if let Some(hit) = c.hits.last_mut() {
            hit.hint = "收起到托盘   Ctrl+M    ·    任务继续运行".into();
        }
        let width = x + 130 - start;
        let step = (width - 2) / 4;
        c.pill(area(start, 7, width, 30), BOARD, 5);
        for (k, (cmd, name)) in [
            (1010, "一屏"),
            (1011, "二屏"),
            (1005, "三屏"),
            (1006, "四屏"),
        ]
        .into_iter()
        .enumerate()
        {
            let selected = t.layout == k + 1;
            let u = start + 1 + k as i32 * step;
            let p = area(u, 9, step, 26);
            let bg = if selected {
                SEL
            } else if c.hot == cmd {
                0x1e2530
            } else {
                BOARD
            };
            c.pill(p, bg, 4);
            let indent = if plan.wide {
                c.layout_icon(u + 4, 16, k + 1, if selected { ACCENT } else { SOFT }, bg);
                20
            } else {
                0
            };
            c.label(
                area(u + indent, 8, step - indent, 27),
                name,
                REG,
                if selected { TEXT } else { SOFT },
                true,
            );
            c.hit(
                p,
                cmd,
                &format!("切换到{name}    收起的窗格继续运行"),
                false,
            );
        }
        let background = t.panes[t.layout..].iter().any(|p| self.busy(&p.id));
        c.button(
            area(x + 139, 7, 79, 30),
            1004,
            if background {
                "停止可见"
            } else {
                "全部停止"
            },
            false,
            active > 0,
        );
        c.button(
            area(x + 224, 7, 79, 30),
            1003,
            if background {
                "启动可见"
            } else {
                "全部启动"
            },
            true,
            active < total,
        );
        c.tool(
            area(x + 309, 7, 28, 30),
            1002,
            "\u{e713}",
            "显示、日志缓冲与托盘设置",
            SOFT,
            true,
        );
    }
    fn draw_pane(&self, c: &mut Canvas, i: usize, p: &Pane) {
        let b = self.geometry(i);
        let x = b.x;
        let y = b.y;
        let r = x + b.w;
        let id = 2000 + i as i32 * 100;
        let s = self.panes.get(&p.id);
        let state = s.map_or("", |v| v.state);
        let active = self.busy(&p.id);
        let original = self.live_edits.get(&p.id).filter(|_| active);
        let schedule = p.schedule.as_ref();
        let stop_schedule = p.stop_schedule.as_ref();
        let p = original.unwrap_or(p);
        let (label, color) = match state {
            "running" => ("运行中", ACCENT),
            "waiting" => ("等待中", 0xffca76),
            "starting" => ("启动中", 0xffca76),
            "stopping" => ("停止中", 0xffca76),
            "failed" => ("异常", RED),
            "exited" => ("已结束", SOFT),
            "stopped" => ("已停止", SOFT),
            _ => ("待启动", SOFT),
        };
        let narrow = b.w < 575;
        let head = if p.script.is_empty() {
            33
        } else {
            self.head_height(b)
        };
        let drag = self.drag.filter(|d| d.pane && d.moving);
        let destination = drag.is_some_and(|d| d.target == Some(i));
        let source = drag.is_some_and(|d| d.source == i);
        let border = if destination {
            ACCENT
        } else if source {
            SOFT
        } else if state == "failed" {
            0x884551
        } else {
            LINE
        };
        c.fill(b, border);
        let edge = if destination { 2 } else { 1 };
        c.fill(b.inset(edge), BOARD);
        c.fill(
            area(x + edge, y + edge, b.w - edge * 2, head - edge - 1),
            if destination { SEL } else { BAR },
        );
        c.fill(area(x + 1, y + head - 1, b.w - 2, 1), LINE);
        if p.script.is_empty() {
            if self.can_swap() {
                c.hit(
                    area(x + 2, y + 1, b.w - 4, 31),
                    id + tab_drag::TITLE,
                    "拖动标题交换窗格位置，双击添加任务",
                    true,
                );
            }
            c.label(
                area(x + 12, y, 150, 32),
                &format!("空窗格  {}", i + 1),
                REG,
                SOFT,
                false,
            );
            c.button(
                area(x + (b.w - 160) / 2, y + b.h / 2 - 6, 160, 33),
                id + 6,
                "＋  添加任务",
                false,
                true,
            );
            return;
        }
        let hh = if narrow { 30 } else { 34 };
        let tools_x = r - 129;
        let cy = y + hh / 2;
        c.hit(
            area(x + 2, y + 1, b.w - 133, hh - 1),
            id + tab_drag::TITLE,
            &format!(
                "{}{}{}   ·   {}   ·   {}",
                schedule
                    .map(|s| format!("定时启动 {}   ·   ", s.description()))
                    .unwrap_or_default(),
                stop_schedule
                    .map(|s| format!("定时停止 {}   ·   ", s.description()))
                    .unwrap_or_default(),
                if self.can_swap() {
                    "拖动标题交换窗格位置，双击放大"
                } else if self.zoom.is_some() {
                    "双击标题还原布局"
                } else {
                    "任务详情"
                },
                p.script,
                p.launcher_label()
            ),
            true,
        );
        if schedule.is_some() || stop_schedule.is_some() {
            c.label(area(x + 7, y, 18, hh), "\u{e823}", ICON, ACCENT, true);
        } else {
            c.label(area(x + 7, y, 18, hh), ">_", MONO, SOFT, true);
        }
        let title_w = (c.text_width(&p.name, BOLD) + 3).min(if narrow {
            b.w - 233
        } else {
            (b.w / 5).min(202)
        });
        c.label(area(x + 31, y, title_w, hh), &p.name, BOLD, TEXT, false);
        let end = x + 36 + title_w;
        c.pill(area(end, cy - 3, 6, 6), color, 3);
        c.label(area(end + 10, y, 43, hh), label, SMALL, color, false);
        let tool_y = cy - 13;
        let enlarged = self.zoom == Some(i);
        c.tool(
            area(tools_x, tool_y, 27, 27),
            id + if active { 12 } else { 13 },
            if active { "\u{e71a}" } else { "\u{e768}" },
            if active { "停止" } else { "启动" },
            if active { RED } else { ACCENT },
            state != "stopping",
        );
        c.tool(
            area(tools_x + 27, tool_y, 27, 27),
            id + 5,
            "\u{e72c}",
            "重启",
            SOFT,
            state == "running",
        );
        let edit = area(tools_x + 54, tool_y + 1, 42, 24);
        c.pill(edit, if c.hot == id + 6 { 0x333f50 } else { SEL }, 4);
        c.label(
            edit,
            if original.is_some() {
                "待生效"
            } else {
                "配置"
            },
            SMALL,
            if original.is_some() { 0xffca76 } else { TEXT },
            true,
        );
        c.hit(
            edit,
            id + 6,
            if active {
                "定时停止对当前任务生效，修改后的命令下次启动时使用"
            } else {
                "配置任务、启动条件和定时启停"
            },
            false,
        );
        c.tool(
            area(tools_x + 96, tool_y, 27, 27),
            id + 7,
            if enlarged { "\u{e73f}" } else { "\u{e740}" },
            if enlarged {
                "恢复布局   Esc"
            } else {
                "放大窗格"
            },
            SOFT,
            self.tab().layout > 1,
        );
        let (left, right, ly) = if narrow {
            c.fill(area(x + 8, y + 29, b.w - 16, 1), LINE);
            (x + 9, r - 5, y + 30)
        } else {
            c.fill(area(tools_x - 4, y + 9, 1, 17), LINE);
            (end + 54, tools_x - 8, y + 4)
        };
        let mut lright = right - 79;
        if let Some(s) = s {
            let meta = if let Some(pid) = s.pid {
                running_label(pid, s.started)
            } else if let Some(code) = s.code.filter(|_| s.state != "stopped") {
                format!("退出码 {code}")
            } else {
                String::new()
            };
            if !meta.is_empty() {
                let width = if s.pid.is_some() { TIMER_WIDTH } else { 115 };
                lright -= width;
                c.label(meta_pos(b, width), &meta, MONO, SOFT, true);
            }
        }
        let name = if p.module {
            format!("-m {}", p.script)
        } else {
            filename(&p.script)
        };
        c.label(
            area(left, ly, lright - left - 3, 26),
            &name,
            MONO,
            0xb3c2d6,
            false,
        );
        let search = s.is_some_and(|v| v.search);
        c.tool(
            area(right - 78, ly, 26, 26),
            id + 8,
            "\u{e721}",
            "筛选日志   Ctrl+F",
            if search { ACCENT } else { SOFT },
            true,
        );
        c.tool(
            area(right - 52, ly, 26, 26),
            id + 9,
            "\u{e8c8}",
            "复制日志",
            SOFT,
            true,
        );
        c.tool(
            area(right - 26, ly, 26, 26),
            id + 10,
            "\u{e74d}",
            "清空显示",
            SOFT,
            true,
        );
        if let Some(w) = s.and_then(|s| s.widgets.as_ref()) {
            if search {
                c.label(
                    area(x + 4, y + head, 24, 29),
                    "\u{e721}",
                    ICON,
                    ACCENT,
                    true,
                );
                c.label(
                    area(r - 100, y + head, 67, 29),
                    &format!("{} 行", w.log.hits()),
                    SMALL,
                    SOFT,
                    true,
                );
                c.tool(
                    area(r - 31, y + head, 26, 28),
                    id + 8,
                    "\u{e711}",
                    "关闭筛选",
                    SOFT,
                    true,
                );
                c.fill(area(x + 1, y + head + 29, b.w - 2, 1), LINE);
            }
            let bottom = y + b.h - 29;
            c.fill(area(x + 1, bottom, b.w - 2, 1), LINE);
            c.label(
                area(x + 4, bottom, 16, 28),
                "\u{e76c}",
                ICON,
                if active { ACCENT } else { DIM },
                true,
            );
            c.tool(
                area(r - 31, bottom + 1, 27, 26),
                id + 3,
                "\u{e751}",
                "发送一行输入   Enter",
                SOFT,
                w.input_active,
            );
            if !w.log.following() {
                c.tool(
                    area(r - 60, bottom + 1, 26, 26),
                    id + 11,
                    "\u{e74b}",
                    "回到底部",
                    ACCENT,
                    true,
                );
            }
        }
    }
    pub(super) fn draw(&self, c: &mut Canvas) {
        let tab = self.tab();
        let visible = &tab.panes[..tab.layout];
        let active = visible.iter().filter(|p| self.busy(&p.id)).count();
        let total = visible.iter().filter(|p| !p.script.is_empty()).count();
        self.header(c, active, total);
        for (i, p) in tab.panes.iter().take(tab.layout).enumerate() {
            if self.zoom.is_none_or(|z| z == i) {
                self.draw_pane(c, i, p);
            }
        }
        let mut paths = Vec::new();
        for p in tab
            .panes
            .iter()
            .take(tab.layout)
            .filter(|p| !p.script.is_empty())
        {
            let path = if p.cwd.is_empty() {
                Path::new(&p.script)
                    .parent()
                    .map_or("", |v| v.to_str().unwrap_or(""))
            } else {
                &p.cwd
            };
            if !path.is_empty() && !paths.contains(&path) {
                paths.push(path)
            }
        }
        let hover = c
            .hits
            .iter()
            .find(|hit| hit.cmd == self.hot && self.hot != 0);
        let hidden = tab.panes[tab.layout..]
            .iter()
            .filter(|p| self.busy(&p.id))
            .count();
        let (hint, col) = if let Some(drag) = self.drag.filter(|d| d.pane && d.moving) {
            let text = if let Some(target) = drag.target {
                format!(
                    "松开交换窗格 {} 和 {} 并保存    ·    Esc 取消",
                    drag.source + 1,
                    target + 1
                )
            } else {
                format!(
                    "将窗格 {} 拖到同一标签中的其他窗格    ·    Esc 取消",
                    drag.source + 1
                )
            };
            (text, ACCENT)
        } else if self.drag.is_some_and(|d| d.moving) {
            (
                "拖到蓝线处松开可保存顺序    ·    拖到两端可滚动    ·    Esc 取消".into(),
                ACCENT,
            )
        } else if !self.notice.is_empty() {
            (self.notice.clone(), ACCENT)
        } else if let Some(hit) = hover {
            (hit.hint.clone(), 0xbed7e5)
        } else if hidden > 0 {
            (
                format!("本标签另有 {hidden} 个任务在后台运行，切换到四屏可查看"),
                ACCENT,
            )
        } else if !paths.is_empty() {
            (paths.join("   ·   "), SOFT)
        } else {
            ("添加任务，选择 Python 脚本、EXE 或批处理".into(), SOFT)
        };
        let y = self.height - 23;
        c.label(area(8, y, 18, 23), "\u{e8da}", ICON, SOFT, true);
        c.label(
            footer_hint(self.width, self.height),
            &hint,
            SMALL,
            col,
            false,
        );
        c.label(
            area(self.width - FOOTER_STATS, y, FOOTER_STATS - 251, 23),
            &format!("{active} / {total} 已启动"),
            SMALL,
            SOFT,
            true,
        );
        c.fill(area(self.width - 251, y + 6, 1, 11), LINE);
        let count = self.running_count();
        c.label(
            area(self.width - 249, y, 184, 23),
            &format!("{} 个标签    {} 个活动进程", self.cfg.tabs.len(), count),
            SMALL,
            SOFT,
            true,
        );
        c.fill(area(self.width - 63, y + 6, 1, 11), LINE);
        c.label(area(self.width - 61, y, 56, 23), "UTF-8", MONO, SOFT, true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drag_targets_follow_tab_pitch_and_scroll_only_at_edges() {
        assert_eq!(drag_target(1250, 3, 0, 36, 20), (Some(0), 0));
        assert_eq!(drag_target(1250, 3, 0, 404, 20), (Some(3), 0));
        assert_eq!(drag_target(1250, 3, 0, 405, 45), (None, 0));
        assert_eq!(drag_target(1250, 3, 0, 500, 21), (None, 0));
        assert_eq!(drag_target(880, 14, 3, 12, 20), (Some(3), -1));
        assert_eq!(drag_target(880, 14, 3, 330, 20), (Some(7), 1));
        assert_eq!(drag_target(880, 14, 10, 330, 20), (Some(14), 0));
        assert_eq!(drag_target(880, 14, 10, -2, 20), (None, 0));
    }

    #[test]
    fn toolbar_packs_tabs_before_showing_arrows() {
        for width in 850..=2200 {
            for n in 1..=45 {
                let p = Header::new(width, n);
                assert!(p.slots <= n && p.slots > 0);
                assert!((TAB_MIN..=144).contains(&p.pitch));
                assert_eq!(p.arrows, p.slots < n);
                let list = if n > 1 { NAV } else { 0 };
                let arrows = if p.arrows { NAV * 2 } else { 0 };
                let controls = if p.wide { 98 } else { 56 };
                let edge = TAB_LEFT + p.pitch * p.slots as i32 + arrows + list + controls;
                assert!(edge + 8 <= p.tray_x);
                if p.arrows {
                    assert!(!p.wide);
                    assert!(TAB_LEFT + TAB_MIN * n as i32 + list + controls + 8 > p.tray_x);
                }
                for i in [0, n / 2, n - 1] {
                    for old in [0, n / 2, n - 1] {
                        let first = p.first(old, i, n);
                        assert!(first <= i && first + p.slots > i && first + p.slots <= n);
                    }
                }
            }
        }
        assert_eq!(Header::new(1250, 20).slots, 9);
        assert_eq!(Header::new(880, 20).slots, 4);
    }

    #[test]
    fn footer_stats_keep_their_space_when_hints_change() {
        for width in [850, 880, 1100, 1250, 1920] {
            let hint = footer_hint(width, 720);
            assert!(hint.w > 0);
            assert_eq!(hint.x + hint.w + 8, width - FOOTER_STATS);
            assert_eq!(hint.y + hint.h, 720);
            let plan = Header::new(width, 1);
            let layout_left = width - 344 - if plan.wide { 96 } else { 8 };
            assert_eq!(layout_left - (plan.tray_x + 50), 7);
        }
    }

    #[test]
    fn active_tab_visible_after_resize_and_renumbering() {
        let mut first = 0;
        for (width, n, active) in [
            (1250, 14, 13),
            (880, 14, 13),
            (1250, 14, 1),
            (1100, 22, 20),
            (912, 21, 20),
            (1200, 2, 0),
            (1250, 1000, 999),
        ] {
            let p = Header::new(width, n);
            first = p.first(first, active, n);
            assert!((first..first + p.slots).contains(&active));
            assert!(first + p.slots <= n);
        }
    }
}
