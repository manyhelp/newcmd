//! Native modal forms. The Windows dialog manager supplies tab traversal,
//! default buttons, escape handling and a nested message pump.
#![allow(unsafe_op_in_unsafe_fn)]

use crate::{
    config::{Config, HISTORY_KIB, Pane, Schedule, Tab, TaskKind, UserSite, clean_target},
    draw,
    python::{self, Interpreter},
};
use std::{
    cell::{Cell, RefCell},
    collections::{BTreeMap, HashSet},
    mem::size_of,
    path::Path,
    ptr::{null, null_mut},
    sync::mpsc,
};
use windows_sys::{
    Win32::{
        Foundation::*,
        Graphics::{Dwm::DwmSetWindowAttribute, Gdi::*},
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Controls::{Dialogs::*, *},
            HiDpi::*,
            Input::KeyboardAndMouse::{EnableWindow, SetFocus},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

mod checkbox;
mod help;
mod monitor;

const LABEL_FOR: i32 = 5000;
// STATIC styles live in the legacy Shell namespace in windows-sys.
const SS_CENTERIMAGE: u32 = 0x0200;
const SS_LEFTNOWORDWRAP: u32 = 0x000c;
const DELETE_ACTION: i32 = 3;
const NAME: i32 = 101;
const OPTIONS: i32 = 102;
const TARGET: i32 = 103;
const CWD: i32 = 104;
const PYTHON: i32 = 105;
const ENVS: i32 = 106;
const CONDA: i32 = 107;
const USER_SITE: i32 = 108;
const ARGS: i32 = 109;
const PY_ARGS: i32 = 110;
const VARIABLES: i32 = 111;
const ROOT: i32 = 112;
const MODE: i32 = 113;
const PICK_TARGET: i32 = 114;
const PICK_PYTHON: i32 = 115;
const TARGET_LABEL: i32 = 116;
const GPU_LOGS: i32 = 117;
const MIN_TRAY: i32 = 118;
const CLOSE_TRAY: i32 = 119;
const HISTORY: i32 = 120;
const PRIORITY: i32 = 121;
const PORTS: i32 = 123;
const CHECK_EXTERNAL: i32 = 124;
const AUTO_START: i32 = 125;
const START_CONDITIONS: i32 = 126;
const DEPENDS_ON: i32 = 127;
const START_DELAY: i32 = 128;
const READY_URL: i32 = 129;
const READY_JSON_ARRAY: i32 = 130;
const WAIT_TIMEOUT: i32 = 131;
const CLEAR_CONDITIONS: i32 = 132;
const SCHEDULE_MODE: i32 = 133;
const SCHEDULE_TIME: i32 = 134;
const MONDAY: i32 = 135;
const SUNDAY: i32 = MONDAY + 6;
const STOP_MODE: i32 = 142;
const STOP_TIME: i32 = 143;
const STOP_MONDAY: i32 = 144;
const STOP_SUNDAY: i32 = STOP_MONDAY + 6;
const MONITOR: i32 = 151;
const MONITOR_MODE: i32 = 152;
const MONITOR_TARGET: i32 = 153;
const MONITOR_INTERVAL: i32 = 154;
const MONITOR_TIMEOUT: i32 = 155;
const PICK_MONITOR: i32 = 156;
const WEEKDAYS: [&str; 7] = ["周一", "周二", "周三", "周四", "周五", "周六", "周日"];
const SCHEDULE_MODES: [&str; 3] = ["关闭", "每天", "每周"];
const TASK_WIDTH: i32 = 628;
const TASK_HEIGHT: i32 = 532;
const PYTHON_ROWS: i32 = 162;
const DEBOUNCE: usize = 220;
const DISCOVER: usize = 221;
const BG: u32 = 0x271e19;
const INPUT: u32 = 0x1a1410;
const TEXT: u32 = 0xf4ebe6;
const ACCENT: u32 = draw::rgb(draw::ACCENT);
const ACCENT_PRESSED: u32 = draw::rgb(draw::ACCENT_PRESSED);
const ON_ACCENT: u32 = draw::rgb(draw::ON_ACCENT);
const MUTED: u32 = 0xb6a397;
const BUTTON: u32 = 0x43362d;
const DANGER: u32 = 0x8e85ff;

pub enum TabEdit {
    Save(String, usize),
    Delete,
}

enum Body<'a> {
    Tab(Option<&'a Tab>),
    Font(&'a Config),
    Task(&'a Pane, &'a Config, bool),
    Startup(&'a Pane, &'a Config),
    Monitor(&'a Pane),
}

pub fn edit_tab(parent: HWND, existing: Option<&Tab>) -> Option<TabEdit> {
    let d = Form::new(parent, Body::Tab(existing));
    match d.open() {
        IDOK => Some(TabEdit::Save(d.name.into_inner(), d.number.get())),
        DELETE_ACTION => Some(TabEdit::Delete),
        _ => None,
    }
}

pub fn edit_pane(parent: HWND, pane: &Pane, cfg: &Config, running: bool) -> Option<Pane> {
    let d = Form::new(parent, Body::Task(pane, cfg, running));
    match d.open() {
        IDOK => d.output.into_inner(),
        DELETE_ACTION if !running => Some(Pane {
            id: pane.id.clone(),
            python: "python".into(),
            ..Pane::default()
        }),
        _ => None,
    }
}

pub fn display_options(parent: HWND, cfg: &Config) -> Option<Config> {
    let d = Form::new(parent, Body::Font(cfg));
    (d.open() == IDOK).then(|| Config {
        font_size: d.number.get() as u8,
        history_kib: d.history_kib.get(),
        gpu_logs: d.gpu.get(),
        minimize_to_tray: d.min_tray.get(),
        close_to_tray: d.close_tray.get(),
        ..cfg.clone()
    })
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
fn key(path: &str) -> String {
    path.replace('/', "\\").to_lowercase()
}
fn clean(s: &str) -> String {
    clean_target(s).to_owned()
}

// Keep the combo order, its draft paths and per-kind options in sync.
const TASK_TYPES: [(TaskKind, &str); 3] = [
    (TaskKind::Python, "Python 脚本"),
    (TaskKind::Exe, "程序 .exe"),
    (TaskKind::Batch, "批处理 .bat/.cmd"),
];
fn task_mode(kind: TaskKind) -> usize {
    TASK_TYPES
        .iter()
        .position(|(k, _)| *k == kind)
        .unwrap_or_default()
}
fn task_kind(mode: usize) -> TaskKind {
    TASK_TYPES[mode].0
}
fn args(s: &str) -> Vec<String> {
    if s.is_empty() {
        Vec::new()
    } else {
        s.replace("\r\n", "\n")
            .split('\n')
            .map(str::to_owned)
            .collect()
    }
}
fn entries(s: &str) -> impl Iterator<Item = &str> {
    s.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | '，' | ';' | '；'))
        .filter(|s| !s.is_empty())
}

fn ports(s: &str) -> Result<Vec<u16>, String> {
    entries(s)
        .map(|v| {
            v.parse::<u16>()
                .ok()
                .filter(|p| *p > 0 && v.bytes().all(|b| b.is_ascii_digit()))
                .ok_or_else(|| {
                    format!("TCP 端口「{v}」无效。请输入 1 到 65535 的整数，多个端口用逗号分隔。")
                })
        })
        .collect()
}

fn seconds(s: &str, label: &str, min: u32, max: u32) -> Result<u32, String> {
    let s = s.trim();
    s.parse::<u32>()
        .ok()
        .filter(|value| (min..=max).contains(value) && s.bytes().all(|b| b.is_ascii_digit()))
        .ok_or_else(|| format!("{label}请输入 {min} 到 {max} 之间的整数秒。"))
}

// Both rows share one editor implementation but keep independent drafts.
struct ScheduleRow {
    mode: i32,
    time: i32,
    monday: i32,
    title: &'static str,
    hint: &'static str,
}

impl ScheduleRow {
    fn days(&self) -> std::ops::Range<i32> {
        self.monday..self.monday + WEEKDAYS.len() as i32
    }
}

const START_ROW: ScheduleRow = ScheduleRow {
    mode: SCHEDULE_MODE,
    time: SCHEDULE_TIME,
    monday: MONDAY,
    title: "定时启动",
    hint: "09:00",
};
const STOP_ROW: ScheduleRow = ScheduleRow {
    mode: STOP_MODE,
    time: STOP_TIME,
    monday: STOP_MONDAY,
    title: "定时停止",
    hint: "18:00",
};

fn schedule_mode(schedule: &Schedule) -> usize {
    if schedule.weekdays.is_empty() { 1 } else { 2 }
}

fn startup_caption(pane: &Pane) -> String {
    match (&pane.schedule, &pane.stop_schedule) {
        (Some(start), Some(stop)) => format!("启 {} 停 {}", start.time, stop.time),
        (Some(schedule), None) => {
            let mode = SCHEDULE_MODES[schedule_mode(schedule)];
            format!("条件 · {mode} {}", schedule.time)
        }
        (None, Some(schedule)) => {
            let mode = SCHEDULE_MODES[schedule_mode(schedule)];
            format!("停止 · {mode} {}", schedule.time)
        }
        (None, None) => "启动条件与定时…".into(),
    }
}

// Both building the list and reading it back use this immutable snapshot.
// Names may be duplicated or renamed. Only a stable pane ID is persisted.
fn upstream_tasks<'a>(
    cfg: &'a Config,
    own: &'a str,
) -> impl Iterator<Item = (&'a Tab, usize, &'a Pane)> {
    cfg.tabs
        .iter()
        .flat_map(|tab| tab.panes.iter().enumerate().map(move |(i, p)| (tab, i, p)))
        .filter(move |(_, _, p)| p.id != own && !p.script.is_empty())
}

fn variables(s: &str) -> Result<BTreeMap<String, String>, String> {
    let mut vars = BTreeMap::new();
    let mut seen = HashSet::new();
    for line in s.lines().filter(|line| !line.trim().is_empty()) {
        let (name, value) = line.split_once('=').ok_or("每行环境变量应为 名称=值")?;
        let name = name.trim();
        if name.is_empty() {
            return Err("环境变量名称不能为空".into());
        }
        if !seen.insert(name.to_lowercase()) {
            return Err(format!("重复的环境变量 {name}"));
        }
        vars.insert(name.into(), value.into());
    }
    Ok(vars)
}

struct Theme {
    bg: HBRUSH,
    input: HBRUSH,
    font: HFONT,
}
impl Drop for Theme {
    fn drop(&mut self) {
        // The dialog has returned from its modal loop. No child uses these now.
        unsafe {
            DeleteObject(self.bg);
            DeleteObject(self.input);
            DeleteObject(self.font);
        }
    }
}

struct Form<'a> {
    parent: HWND,
    body: Body<'a>,
    hwnd: Cell<HWND>,
    tips: RefCell<Option<crate::hints::Tips>>,
    theme: Theme,
    dpi: u32,
    updating: Cell<bool>,
    manual: Cell<bool>,
    mode: Cell<usize>,
    targets: RefCell<BTreeMap<usize, String>>,
    external_checks: Cell<[bool; TASK_TYPES.len()]>,
    interpreters: RefCell<Vec<Interpreter>>,
    pending: RefCell<Option<mpsc::Receiver<Vec<Interpreter>>>>,
    name: RefCell<String>,
    number: Cell<usize>,
    history_kib: Cell<usize>,
    gpu: Cell<bool>,
    min_tray: Cell<bool>,
    close_tray: Cell<bool>,
    output: RefCell<Option<Pane>>,
}

#[repr(C, align(4))]
struct Template {
    header: DLGTEMPLATE,
    menu: u16,
    class: u16,
    title: u16,
}

impl<'a> Form<'a> {
    fn new(parent: HWND, body: Body<'a>) -> Self {
        let dpi = unsafe { GetDpiForWindow(parent) }.max(96);
        let theme = unsafe {
            Theme {
                bg: CreateSolidBrush(BG),
                input: CreateSolidBrush(INPUT),
                font: CreateFontW(
                    -(((14 * dpi + 48) / 96) as i32),
                    0,
                    0,
                    0,
                    FW_NORMAL as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    CLEARTYPE_QUALITY.into(),
                    0,
                    w!("Microsoft YaHei UI"),
                ),
            }
        };
        Self {
            parent,
            body,
            hwnd: Cell::new(null_mut()),
            tips: RefCell::new(None),
            theme,
            dpi,
            updating: Cell::new(true),
            manual: Cell::new(false),
            mode: Cell::new(0),
            targets: RefCell::default(),
            external_checks: Cell::new([false, true, true]),
            interpreters: RefCell::default(),
            pending: RefCell::default(),
            name: RefCell::default(),
            number: Cell::new(0),
            history_kib: Cell::new(128),
            gpu: Cell::new(false),
            min_tray: Cell::new(false),
            close_tray: Cell::new(false),
            output: RefCell::default(),
        }
    }
    fn open(&self) -> i32 {
        let template = Template {
            header: DLGTEMPLATE {
                style: WS_POPUP | WS_CAPTION | WS_SYSMENU | DS_MODALFRAME as u32 | WS_CLIPCHILDREN,
                cx: 200,
                cy: 80,
                ..Default::default()
            },
            menu: 0,
            class: 0,
            title: 0,
        };
        // SAFETY: synchronous dialog lifetime is nested within this borrowed form.
        unsafe {
            let result = DialogBoxIndirectParamW(
                GetModuleHandleW(null()),
                &template.header,
                self.parent,
                Some(proc),
                self as *const _ as isize,
            );
            if result < 0 {
                let e = std::io::Error::last_os_error();
                MessageBoxW(
                    self.parent,
                    wide(&format!("无法打开设置窗口\n{e}")).as_ptr(),
                    w!("NewCmd"),
                    MB_ICONERROR,
                );
            }
            result as i32
        }
    }
    fn px(&self, x: i32) -> i32 {
        (x * self.dpi as i32 + 48) / 96
    }
    fn h(&self) -> HWND {
        self.hwnd.get()
    }
    unsafe fn item(&self, id: i32) -> HWND {
        GetDlgItem(self.h(), id)
    }
    unsafe fn send(&self, id: i32, msg: u32, wp: usize, lp: isize) -> isize {
        SendDlgItemMessageW(self.h(), id, msg, wp, lp)
    }
    unsafe fn set(&self, id: i32, v: &str) {
        SetDlgItemTextW(self.h(), id, wide(v).as_ptr());
    }
    unsafe fn read(&self, id: i32) -> String {
        let hwnd = self.item(id);
        let mut out = vec![0u16; GetWindowTextLengthW(hwnd).max(0) as usize + 1];
        let n = GetWindowTextW(hwnd, out.as_mut_ptr(), out.len() as i32);
        String::from_utf16_lossy(&out[..n as usize])
    }
    unsafe fn checked(&self, id: i32) -> bool {
        self.send(id, BM_GETCHECK, 0, 0) == 1
    }
    unsafe fn check(&self, id: i32, on: bool) {
        self.send(id, BM_SETCHECK, on as usize, 0);
    }
    unsafe fn selected(&self, id: i32) -> usize {
        self.send(id, CB_GETCURSEL, 0, 0).max(0) as usize
    }
    unsafe fn select(&self, id: i32, n: usize) {
        self.send(id, CB_SETCURSEL, n, 0);
    }
    unsafe fn add(&self, id: i32, name: &str) {
        self.send(id, CB_ADDSTRING, 0, wide(name).as_ptr() as isize);
    }
    unsafe fn child(
        &self,
        id: i32,
        class: *const u16,
        label: &str,
        style: u32,
        r: [i32; 4],
    ) -> HWND {
        let [x, y, w, h] = r.map(|a| self.px(a));
        let elem = CreateWindowExW(
            0,
            class,
            wide(label).as_ptr(),
            WS_CHILD | WS_VISIBLE | style,
            x,
            y,
            w,
            h,
            self.h(),
            id as isize as _,
            GetModuleHandleW(null()),
            null(),
        );
        SendMessageW(elem, WM_SETFONT, self.theme.font as usize, 0);
        elem
    }
    unsafe fn install_help(&self) {
        let Some(mut tips) = crate::hints::Tips::new(self.h(), self.theme.font, self.dpi) else {
            return;
        };
        let mut child = GetWindow(self.h(), GW_CHILD);
        while !child.is_null() {
            let raw = GetDlgCtrlID(child);
            let id = if raw >= LABEL_FOR {
                raw - LABEL_FOR
            } else {
                raw
            };
            // Hidden Python fields may overlap the compact form. Exclude
            // their hit rectangles, too, even for disabled input controls.
            if GetWindowLongW(child, GWL_STYLE) as u32 & WS_VISIBLE != 0
                && let Some(text) = help::for_control(&self.body, id, self.mode.get())
            {
                tips.field(child, text);
            }
            child = GetWindow(child, GW_HWNDNEXT);
        }
        self.tips.replace(Some(tips));
    }
    unsafe fn label(&self, id: i32, text: &str, x: i32, y: i32, w: i32) {
        self.child(
            LABEL_FOR + id,
            w!("STATIC"),
            text,
            SS_CENTERIMAGE | SS_LEFTNOWORDWRAP,
            [x, y, w, 24],
        );
    }
    unsafe fn edit(&self, id: i32, value: &str, hint: &str, rect: [i32; 4]) {
        let multi = rect[3] > 32;
        let style = if multi {
            WS_VSCROLL | (ES_MULTILINE | ES_AUTOVSCROLL | ES_WANTRETURN) as u32
        } else {
            ES_AUTOHSCROLL as u32
        };
        let ctrl = self.child(id, w!("EDIT"), value, WS_TABSTOP | WS_BORDER | style, rect);
        SetWindowTheme(ctrl, w!("DarkMode_Explorer"), null());
        let margin = self.px(5) as isize;
        self.send(id, EM_SETMARGINS, 3, margin | (margin << 16));
        self.send(
            id,
            EM_SETLIMITTEXT,
            if id == NAME { 48 } else { 1_048_576 },
            0,
        );
        if !hint.is_empty() {
            self.send(id, EM_SETCUEBANNER, 1, wide(hint).as_ptr() as isize);
        }
    }
    unsafe fn combo(&self, id: i32, x: i32, y: i32, width: i32, list: &[&str], index: usize) {
        let combo = self.child(
            id,
            w!("COMBOBOX"),
            "",
            WS_TABSTOP | (CBS_DROPDOWNLIST | CBS_OWNERDRAWFIXED | CBS_HASSTRINGS) as u32,
            [x, y, width, 240],
        );
        SetWindowTheme(combo, w!("DarkMode_CFD"), null());
        self.send(id, CB_SETITEMHEIGHT, usize::MAX, self.px(21) as isize);
        self.send(id, CB_SETITEMHEIGHT, 0, self.px(25) as isize);
        for value in list {
            self.add(id, value);
        }
        self.select(id, index);
    }
    unsafe fn button(&self, id: i32, label: &str, rect: [i32; 4]) {
        self.child(
            id,
            w!("BUTTON"),
            label,
            WS_TABSTOP | (BS_OWNERDRAW | BS_NOTIFY) as u32,
            rect,
        );
    }
    unsafe fn checkbox(&self, id: i32, label: &str, x: i32, y: i32, on: bool) {
        self.checkbox_in(id, label, [x, y, 195], on);
    }
    unsafe fn checkbox_in(&self, id: i32, label: &str, [x, y, width]: [i32; 3], on: bool) {
        let h = self.child(
            id,
            w!("BUTTON"),
            label,
            WS_TABSTOP | (BS_AUTOCHECKBOX | BS_NOTIFY) as u32,
            [x, y, width, 24],
        );
        checkbox::install(h);
        self.check(id, on);
    }
    unsafe fn init(&self) {
        let (caption, w, h, remove) = match self.body {
            Body::Font(..) => ("显示、日志与托盘设置", 446, 312, None),
            Body::Startup(..) => ("启动条件", 548, 448, None),
            Body::Monitor(..) => ("进程监控", 548, 243, None),
            Body::Task(p, _, running) => (
                if p.script.is_empty() {
                    "添加任务"
                } else if running {
                    "启动配置 · 新命令下次启动生效"
                } else {
                    "启动配置"
                },
                TASK_WIDTH,
                TASK_HEIGHT,
                (!running && !p.script.is_empty()).then_some("清除配置"),
            ),
            Body::Tab(tab) => (
                if tab.is_none() {
                    "新建标签"
                } else {
                    "编辑标签"
                },
                410,
                136,
                tab.map(|_| "删除标签"),
            ),
        };
        let compact = matches!(self.body, Body::Task(p, ..) if p.kind != TaskKind::Python);
        self.size(w, if compact { h - PYTHON_ROWS } else { h });
        let hwnd = self.h();
        SetWindowTextW(hwnd, wide(caption).as_ptr());
        DwmSetWindowAttribute(hwnd, 20, (&1i32 as *const i32).cast(), 4);
        match self.body {
            Body::Startup(p, cfg) => self.startup_fields(p, cfg, w, h),
            Body::Monitor(p) => self.monitor_fields(p, w),
            Body::Font(cfg) => {
                let (size, gpu) = (cfg.font_size, cfg.gpu_logs);
                self.label(OPTIONS, "日志字号", 16, 16, 82);
                self.combo(OPTIONS, 105, 15, w - 121, &[], 0);
                for i in 11..=22 {
                    self.add(OPTIONS, &format!("{i} px"))
                }
                self.select(OPTIONS, size.clamp(11, 22) as usize - 11);
                self.checkbox(GPU_LOGS, "高频日志使用 GPU", 16, 48, gpu);
                self.label(GPU_LOGS, "Direct2D 硬件加速", 221, 48, 190);
                self.label(
                    GPU_LOGS,
                    "省内存建议关闭。仅持续刷屏时启用，硬件不可用时自动回退。",
                    16,
                    75,
                    w - 32,
                );
                self.checkbox(MIN_TRAY, "最小化到托盘", 16, 108, cfg.minimize_to_tray);
                self.checkbox(
                    CLOSE_TRAY,
                    "关闭按钮收起到托盘",
                    221,
                    108,
                    cfg.close_to_tray,
                );
                self.label(
                    MIN_TRAY,
                    "Ctrl+M 收起到托盘。任务继续运行，右键托盘图标可退出。",
                    16,
                    136,
                    w - 32,
                );
                self.label(
                    0,
                    "Ctrl+T 新建标签    Ctrl+Tab 切换标签    Esc 恢复布局",
                    16,
                    164,
                    w - 32,
                );
                self.label(HISTORY, "日志缓冲", 16, 197, 82);
                self.combo(
                    HISTORY,
                    105,
                    196,
                    w - 121,
                    &[
                        "32 KiB / 窗格    节省内存",
                        "64 KiB / 窗格    均衡",
                        "128 KiB / 窗格    更多历史（默认）",
                    ],
                    HISTORY_KIB
                        .iter()
                        .position(|&v| v == cfg.history_kib)
                        .unwrap_or(2),
                );
                self.label(
                    HISTORY,
                    "超过上限自动移除最早的日志。调小后立即生效。",
                    16,
                    229,
                    w - 32,
                );
            }
            Body::Tab(tab) => {
                self.label(NAME, "标签名称", 16, 16, 80);
                self.edit(
                    NAME,
                    tab.map_or("新标签", |t| &t.name),
                    "",
                    [100, 16, w - 116, 25],
                );
                self.label(OPTIONS, "窗格布局", 16, 51, 80);
                self.combo(
                    OPTIONS,
                    100,
                    50,
                    w - 116,
                    &[
                        "一屏    整个窗口",
                        "二屏    左右并排",
                        "三屏    左一右二",
                        "四屏    两行两列",
                    ],
                    tab.map_or(2, |t| t.layout - 1),
                );
            }
            Body::Task(p, _, running) => {
                self.task_fields(p);
                if running {
                    self.label(IDOK, "当前任务继续运行", 16, h - 42, 120);
                } else if p.script.is_empty() {
                    self.label(AUTO_START, "启动方式", 16, h - 42, 94);
                }
                self.checkbox_in(
                    AUTO_START,
                    "随 NewCmd 自动启动",
                    [140, h - 42, 167],
                    p.auto_start && !p.script.is_empty(),
                );
                self.button(
                    START_CONDITIONS,
                    &startup_caption(p),
                    [311, h - 44, 121, 29],
                );
            }
        }
        if let Some(label) = remove {
            self.button(DELETE_ACTION, label, [16, h - 44, 96, 29]);
        }
        self.button(IDCANCEL, "取消", [w - 186, h - 44, 80, 29]);
        self.button(
            IDOK,
            match self.body {
                Body::Tab(None) => "创建",
                Body::Startup(..) | Body::Monitor(..) => "确定",
                _ => "保存",
            },
            [w - 96, h - 44, 80, 29],
        );
        if compact {
            self.reflow_task(true);
        }
        self.install_help();
        SendMessageW(hwnd, DM_SETDEFID, IDOK as usize, 0);
        self.updating.set(false);
        let focus = match self.body {
            Body::Font(..) => OPTIONS,
            Body::Startup(..) => DEPENDS_ON,
            Body::Monitor(..) => MONITOR_MODE,
            _ => NAME,
        };
        SetFocus(self.item(focus));
        if focus == NAME {
            self.send(NAME, EM_SETSEL, 0, -1);
        }
    }
    unsafe fn startup_fields(&self, p: &Pane, cfg: &Config, w: i32, h: i32) {
        self.label(DEPENDS_ON, "等待任务", 16, 16, 88);
        self.combo(DEPENDS_ON, 112, 15, w - 128, &["无依赖"], 0);
        for (index, (tab, slot, task)) in upstream_tasks(cfg, &p.id).enumerate() {
            let suffix = if slot >= tab.layout {
                "（已收起）"
            } else {
                ""
            };
            self.add(
                DEPENDS_ON,
                &format!("{}  /  {}. {}{}", tab.name, slot + 1, task.name, suffix),
            );
            if task.id == p.depends_on {
                self.select(DEPENDS_ON, index + 1);
            }
        }
        self.label(READY_URL, "就绪地址", 16, 51, 88);
        self.edit(
            READY_URL,
            &p.ready_url,
            "可选，填写 http:// 或 https:// 地址",
            [112, 51, w - 128, 25],
        );
        self.checkbox(
            READY_JSON_ARRAY,
            "要求返回 JSON 数组",
            112,
            82,
            p.ready_json_array,
        );
        self.update_json_option();
        self.label(
            READY_JSON_ARRAY,
            "填写地址时需返回 HTTP 200",
            312,
            82,
            w - 328,
        );
        self.label(START_DELAY, "延迟启动", 16, 117, 88);
        self.edit(
            START_DELAY,
            &p.start_delay_secs.to_string(),
            "",
            [112, 117, 86, 25],
        );
        self.label(START_DELAY, "秒", 206, 117, 40);
        self.label(WAIT_TIMEOUT, "等待超时", 280, 117, 86);
        self.edit(
            WAIT_TIMEOUT,
            &p.wait_timeout_secs.to_string(),
            "",
            [369, 117, 95, 25],
        );
        self.label(WAIT_TIMEOUT, "秒", 472, 117, 40);
        self.label(
            START_DELAY,
            "所选任务运行且接口就绪后开始延迟。没有等待条件时直接计时。",
            16,
            153,
            w - 32,
        );
        self.label(
            WAIT_TIMEOUT,
            "手动、自启和定时启动都遵守以上条件。等待超时会取消本次启动。",
            16,
            178,
            w - 32,
        );
        self.schedule_fields(&START_ROW, 212, p.schedule.as_ref());
        self.schedule_fields(&STOP_ROW, 278, p.stop_schedule.as_ref());
        self.label(
            STOP_MODE,
            "到点停止本窗格的任务或取消等待，手动启动和收起的任务也适用。",
            16,
            344,
            w - 32,
        );
        self.label(
            IDOK,
            "托盘运行时定时仍生效，错过不补。点「确定」返回后请保存任务配置。",
            16,
            369,
            w - 32,
        );
        self.button(CLEAR_CONDITIONS, "清空条件与定时", [16, h - 44, 120, 29]);
    }

    unsafe fn schedule_fields(&self, row: &ScheduleRow, y: i32, schedule: Option<&Schedule>) {
        self.label(row.mode, row.title, 16, y, 88);
        self.combo(row.mode, 112, y - 1, 132, &SCHEDULE_MODES, 0);
        self.label(row.time, "本机时间", 280, y, 86);
        self.edit(row.time, "", row.hint, [369, y, 95, 25]);
        self.label(row.time, "HH:MM", 472, y, 60);
        self.label(row.monday, "星期（多选）", 16, y + 33, 88);
        for (id, label) in row.days().zip(WEEKDAYS) {
            self.checkbox_in(id, label, [112 + 60 * (id - row.monday), y + 33, 58], false);
        }
        self.set_schedule(row, schedule);
    }

    unsafe fn set_schedule(&self, row: &ScheduleRow, schedule: Option<&Schedule>) {
        self.select(row.mode, schedule.map_or(0, schedule_mode));
        self.set(row.time, schedule.map_or("", |s| s.time.as_str()));
        for id in row.days() {
            let day = (id - row.monday + 1) as u8;
            self.check(id, schedule.is_some_and(|s| s.weekdays.contains(&day)));
        }
        self.update_schedule_fields(row);
    }

    unsafe fn update_schedule_fields(&self, row: &ScheduleRow) {
        // Keep edits when switching modes, but save only the enabled fields.
        let mode = self.selected(row.mode);
        EnableWindow(self.item(row.time), (mode != 0).into());
        for id in row.days() {
            EnableWindow(self.item(id), (mode == 2).into());
        }
    }

    unsafe fn read_schedule(&self, row: &ScheduleRow) -> Result<Option<Schedule>, String> {
        let weekdays = match self.send(row.mode, CB_GETCURSEL, 0, 0) {
            0 => return Ok(None),
            1 => Vec::new(),
            2 => {
                let days: Vec<_> = row
                    .days()
                    .filter(|&id| self.checked(id))
                    .map(|id| (id - row.monday + 1) as u8)
                    .collect();
                // An empty list means daily, never an incomplete weekly selection.
                if days.is_empty() {
                    return Err(format!("每周{}请至少选择一天。", row.title));
                }
                days
            }
            _ => return Err(format!("请选择{}方式。", row.title)),
        };
        Ok(Some(Schedule {
            time: self.read(row.time).trim().to_owned(),
            weekdays,
        }))
    }

    unsafe fn update_json_option(&self) {
        EnableWindow(
            self.item(READY_JSON_ARRAY),
            (!self.read(READY_URL).trim().is_empty()).into(),
        );
    }

    unsafe fn edit_options(&self, id: i32) {
        let Body::Task(original, cfg, _) = self.body else {
            return;
        };
        // This modal edits a draft. Closing either form with Cancel discards its changes.
        let draft = self.output.borrow().as_ref().unwrap_or(original).clone();
        let body = match id {
            MONITOR => Body::Monitor(&draft),
            _ => Body::Startup(&draft, cfg),
        };
        let dialog = Form::new(self.h(), body);
        if dialog.open() == IDOK
            && let Some(accepted) = dialog.output.take()
        {
            if id == MONITOR {
                self.set(MONITOR, monitor::caption(accepted.monitor_mode));
            } else {
                self.set(START_CONDITIONS, &startup_caption(&accepted));
            }
            self.output.replace(Some(accepted));
        }
    }

    unsafe fn task_fields(&self, p: &Pane) {
        let mode = task_mode(p.kind);
        self.mode.set(mode);
        self.manual
            .set(!p.script.is_empty() && p.kind == TaskKind::Python);
        let mut checks = self.external_checks.get();
        checks[mode] = p.check_external;
        self.external_checks.set(checks);
        self.label(NAME, "窗格名称", 16, 14, 94);
        self.edit(NAME, &p.name, "默认使用文件名", [114, 14, 320, 25]);
        self.combo(
            MODE,
            442,
            13,
            170,
            &TASK_TYPES.map(|(_, label)| label),
            mode,
        );
        self.child(
            TARGET_LABEL,
            w!("STATIC"),
            "",
            SS_CENTERIMAGE,
            [16, 47, 94, 24],
        );
        // A previously saved import name is not a path. Editing it requires
        // choosing a real file. Cancel leaves the original task untouched.
        let target = if p.module { "" } else { &p.script };
        self.edit(TARGET, target, "", [114, 47, 426, 25]);
        self.button(PICK_TARGET, "浏览…", [547, 46, 65, 27]);
        self.label(CWD, "工作目录", 16, 80, 94);
        self.edit(
            CWD,
            if p.script.is_empty() { "" } else { &p.cwd },
            "",
            [114, 80, 498, 25],
        );
        self.label(ENVS, "可用环境", 16, 113, 94);
        self.combo(ENVS, 114, 112, 498, &["正在查找 Python 环境…"], 0);
        self.label(PYTHON, "Python 路径", 16, 146, 94);
        self.edit(
            PYTHON,
            if p.script.is_empty() || p.python.is_empty() {
                "python"
            } else {
                &p.python
            },
            "python、py、环境目录或 python.exe",
            [114, 146, 426, 25],
        );
        self.button(PICK_PYTHON, "浏览…", [547, 145, 65, 27]);
        self.checkbox(
            CONDA,
            "激活 Conda 环境",
            114,
            178,
            p.conda && !p.script.is_empty(),
        );
        self.label(USER_SITE, "用户包目录", 320, 178, 92);
        self.combo(
            USER_SITE,
            418,
            177,
            194,
            &["跟随解释器", "允许用户包", "禁用用户包"],
            match p.user_site {
                UserSite::Inherit => 0,
                UserSite::Enable => 1,
                UserSite::Disable => 2,
            },
        );
        self.label(ROOT, "Conda 根目录", 16, 209, 98);
        self.edit(
            ROOT,
            &p.conda_root,
            "留空自动识别 Conda 安装目录",
            [114, 209, 498, 25],
        );
        self.label(PRIORITY, "依赖优先级", 16, 242, 94);
        self.combo(
            PRIORITY,
            114,
            241,
            498,
            &["Python 默认", "整个环境优先"],
            usize::from(p.prefer_env),
        );
        self.label(PORTS, "检查端口", 16, 275, 94);
        self.edit(
            PORTS,
            &p.check_ports
                .iter()
                .map(u16::to_string)
                .collect::<Vec<_>>()
                .join(", "),
            "逗号分隔，留空不检查",
            [114, 275, 184, 25],
        );
        self.checkbox_in(
            CHECK_EXTERNAL,
            "拦截同名 Python 任务",
            [311, 275, 171],
            p.check_external,
        );
        self.button(
            MONITOR,
            monitor::caption(p.monitor_mode),
            [488, 274, 124, 27],
        );
        self.label(ARGS, "程序参数   ·   每行一个", 16, 306, 286);
        self.label(PY_ARGS, "解释器参数   ·   每行一个", 318, 306, 292);
        self.edit(ARGS, &p.args.join("\r\n"), "", [16, 332, 294, 57]);
        self.edit(
            PY_ARGS,
            &p.python_args.join("\r\n"),
            "",
            [318, 332, 294, 57],
        );
        self.label(
            VARIABLES,
            "环境变量   ·   每行一个 名称=值，随配置明文保存",
            16,
            395,
            596,
        );
        let env = p
            .env
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\r\n");
        self.edit(VARIABLES, &env, "", [16, 421, 596, 55]);
        self.mode_fields(mode);
        self.update_root();
        self.discover();
    }
    // Keep the existing child windows, preserving unsaved Python edits when
    // switching back. Only the shared rows below the interpreter move.
    unsafe fn reflow_task(&self, compact: bool) {
        for id in [
            ENVS,
            PYTHON,
            PICK_PYTHON,
            CONDA,
            USER_SITE,
            ROOT,
            PRIORITY,
            PY_ARGS,
            LABEL_FOR + ENVS,
            LABEL_FOR + PYTHON,
            LABEL_FOR + USER_SITE,
            LABEL_FOR + ROOT,
            LABEL_FOR + PRIORITY,
            LABEL_FOR + PY_ARGS,
        ] {
            ShowWindow(self.item(id), if compact { SW_HIDE } else { SW_SHOWNA });
        }
        // Round once, then apply the sign. Otherwise repeated mode changes
        // can shift shared controls one physical pixel at a time.
        let distance = self.px(PYTHON_ROWS);
        let dy = if compact { -distance } else { distance };
        for id in [
            LABEL_FOR + PORTS,
            PORTS,
            CHECK_EXTERNAL,
            MONITOR,
            LABEL_FOR + ARGS,
            ARGS,
            LABEL_FOR + VARIABLES,
            VARIABLES,
            LABEL_FOR + AUTO_START,
            LABEL_FOR + IDOK,
            DELETE_ACTION,
            AUTO_START,
            START_CONDITIONS,
            IDCANCEL,
            IDOK,
        ] {
            let child = self.item(id);
            if child.is_null() {
                continue;
            }
            let mut r = RECT::default();
            GetWindowRect(child, &mut r);
            MapWindowPoints(null_mut(), self.h(), (&raw mut r).cast(), 2);
            let width = if id == ARGS || id == LABEL_FOR + ARGS {
                self.px(if compact { 596 } else { 294 })
            } else {
                r.right - r.left
            };
            SetWindowPos(
                child,
                null_mut(),
                r.left,
                r.top + dy,
                width,
                r.bottom - r.top,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
        InvalidateRect(self.h(), null(), 1);
    }
    // The task and monitor forms keep separate, unsaved paths per choice.
    unsafe fn swap_target(&self, id: i32, mode: usize) {
        let previous = self.read(id);
        let next = {
            let mut targets = self.targets.borrow_mut();
            targets.insert(self.mode.replace(mode), previous);
            targets.remove(&mode).unwrap_or_default()
        };
        self.set(id, &next);
    }
    unsafe fn switch_mode(&self) {
        let mode = self.selected(MODE);
        let old = self.mode.get();
        if mode >= TASK_TYPES.len() || old == mode {
            return;
        }
        self.updating.set(true);
        self.tips.take();
        self.swap_target(TARGET, mode);
        let mut checks = self.external_checks.get();
        checks[old] = self.checked(CHECK_EXTERNAL);
        self.external_checks.set(checks);
        self.check(CHECK_EXTERNAL, checks[mode]);
        self.mode_fields(mode);
        let compact = !task_kind(mode).is_python();
        let was_compact = !task_kind(old).is_python();
        if compact != was_compact {
            self.scroll(-1, -self.px(TASK_HEIGHT));
            self.size(
                TASK_WIDTH,
                if compact {
                    TASK_HEIGHT - PYTHON_ROWS
                } else {
                    TASK_HEIGHT
                },
            );
            self.reflow_task(compact);
        }
        self.install_help();
        self.updating.set(false);
        self.discover();
        SetFocus(self.item(TARGET));
    }
    unsafe fn size(&self, w: i32, h: i32) {
        let hwnd = self.h();
        let resizing = !self.item(MODE).is_null();
        if resizing {
            // Remove any previous scroll range before measuring the new form.
            let info = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                ..Default::default()
            };
            SetScrollInfo(hwnd, SB_VERT, &info, 0);
        }
        let mut mon = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(
            MonitorFromWindow(self.parent, MONITOR_DEFAULTTONEAREST),
            &mut mon,
        );
        let work = mon.rcWork;
        let mut parent = work;
        if !self.parent.is_null() {
            GetWindowRect(self.parent, &mut parent);
        }
        let mut rect = RECT {
            left: 0,
            top: 0,
            right: self.px(w),
            bottom: self.px(h),
        };
        AdjustWindowRectExForDpi(
            &mut rect,
            GetWindowLongW(hwnd, GWL_STYLE) as u32,
            0,
            GetWindowLongW(hwnd, GWL_EXSTYLE) as u32,
            self.dpi,
        );
        let wanted = rect.bottom - rect.top;
        let height = wanted.min(work.bottom - work.top);
        let width = rect.right - rect.left
            + if wanted > height {
                GetSystemMetricsForDpi(SM_CXVSCROLL, self.dpi)
            } else {
                0
            };
        let (x, y) = if resizing {
            let mut current = RECT::default();
            GetWindowRect(hwnd, &mut current);
            (current.left, current.top)
        } else {
            (
                (parent.left + parent.right - width) / 2,
                (parent.top + parent.bottom - height) / 2,
            )
        };
        let x = x.min(work.right - width).max(work.left);
        let y = y.min(work.bottom - height).max(work.top);
        SetWindowPos(
            hwnd,
            null_mut(),
            x,
            y,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        );
        GetClientRect(hwnd, &mut rect);
        if rect.bottom < self.px(h) {
            let info = SCROLLINFO {
                cbSize: size_of::<SCROLLINFO>() as u32,
                fMask: SIF_RANGE | SIF_PAGE | SIF_POS,
                nPage: rect.bottom as u32,
                nMax: self.px(h) - 1,
                ..Default::default()
            };
            SetScrollInfo(hwnd, SB_VERT, &info, 1);
        }
    }
    unsafe fn scroll(&self, code: i32, delta: i32) {
        let mut si = SCROLLINFO {
            cbSize: size_of::<SCROLLINFO>() as u32,
            fMask: SIF_ALL,
            ..Default::default()
        };
        if GetScrollInfo(self.h(), SB_VERT, &mut si) == 0 || si.nPage == 0 {
            return;
        }
        let old = si.nPos;
        si.nPos = match code {
            SB_THUMBTRACK | SB_THUMBPOSITION => si.nTrackPos,
            SB_LINEUP => old - self.px(30),
            SB_LINEDOWN => old + self.px(30),
            SB_PAGEUP => old - si.nPage as i32,
            SB_PAGEDOWN => old + si.nPage as i32,
            _ => old + delta,
        };
        si.fMask = SIF_POS;
        let pos = SetScrollInfo(self.h(), SB_VERT, &si, 1);
        if pos != old {
            ScrollWindowEx(
                self.h(),
                0,
                old - pos,
                null(),
                null(),
                null_mut(),
                null_mut(),
                SW_ERASE | SW_INVALIDATE | SW_SCROLLCHILDREN,
            );
            if let Some(tips) = self.tips.borrow().as_ref() {
                tips.scrolled();
            }
        }
    }
    unsafe fn reveal(&self, control: HWND) {
        let mut r = RECT::default();
        let mut owner = RECT::default();
        GetWindowRect(control, &mut r);
        GetClientRect(self.h(), &mut owner);
        let mut origin = POINT::default();
        ClientToScreen(self.h(), &mut origin);
        let dy = if r.top < origin.y {
            r.top - origin.y - 4
        } else {
            (r.bottom - origin.y - owner.bottom + 4).max(0)
        };
        if dy != 0 {
            self.scroll(-1, dy)
        }
    }
    unsafe fn mode_fields(&self, mode: usize) {
        let (label, target, cwd, check) = match task_kind(mode) {
            TaskKind::Exe => (
                "程序路径",
                "选择 .exe 文件或粘贴程序路径",
                "留空使用程序所在目录",
                "拦截同名程序",
            ),
            TaskKind::Batch => (
                "批处理路径",
                "选择 .bat 或 .cmd 文件",
                "留空使用批处理所在目录",
                "拦截同名批处理",
            ),
            TaskKind::Python => (
                "Python 脚本",
                if matches!(self.body, Body::Task(p, ..) if p.module) {
                    "请选择 .py 或 .pyw 文件，取消可保留原任务"
                } else {
                    "选择 .py 或 .pyw 文件，支持相对工作目录的路径"
                },
                "留空使用脚本所在目录",
                "拦截同名 Python 任务",
            ),
        };
        self.set(TARGET_LABEL, label);
        self.set(CHECK_EXTERNAL, check);
        InvalidateRect(self.item(CHECK_EXTERNAL), null(), 1);
        for (id, hint) in [(TARGET, target), (CWD, cwd)] {
            self.send(id, EM_SETCUEBANNER, 1, wide(hint).as_ptr() as isize);
        }
    }
    unsafe fn update_root(&self) {
        EnableWindow(self.item(ROOT), self.checked(CONDA).into());
    }
    unsafe fn directory(&self) -> String {
        let cwd = clean(&self.read(CWD));
        if !cwd.is_empty() {
            return cwd;
        }
        Path::new(&clean(&self.read(TARGET)))
            .parent()
            .map_or_else(String::new, |p| p.to_string_lossy().into_owned())
    }
    unsafe fn discover(&self) {
        KillTimer(self.h(), DEBOUNCE);
        if task_kind(self.mode.get()) != TaskKind::Python {
            KillTimer(self.h(), DISCOVER);
            self.pending.take();
            return;
        }
        let dir = self.directory();
        let (tx, rx) = mpsc::channel();
        self.pending.replace(Some(rx));
        // A slow network PATH entry must not block the modal event loop.
        // Superseded requests drop their receiver, and cannot access HWNDs.
        let _ = std::thread::Builder::new()
            .name("python-environments".into())
            .spawn(move || {
                let _ = tx.send(python::discover(&dir));
            });
        SetTimer(self.h(), DISCOVER, 100, None);
    }
    unsafe fn poll_scan(&self) {
        let Some(rx) = self.pending.take() else {
            return;
        };
        let mut found = match rx.try_recv() {
            Ok(found) => found,
            Err(mpsc::TryRecvError::Empty) => {
                self.pending.replace(Some(rx));
                return;
            }
            Err(_) => vec![],
        };
        KillTimer(self.h(), DISCOVER);
        let Body::Task(_, cfg, _) = self.body else {
            return;
        };
        let mut known: HashSet<_> = found.iter().map(|env| key(&env.path)).collect();
        for p in cfg.tabs.iter().flat_map(|tab| &tab.panes) {
            if p.kind == TaskKind::Python
                && !p.script.is_empty()
                && !p.python.is_empty()
                && known.insert(key(&p.python))
            {
                found.push(Interpreter {
                    path: p.python.clone(),
                    name: Path::new(&p.python)
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    kind: if p.conda { "conda" } else { "saved" }.into(),
                    conda_root: p.conda_root.clone(),
                });
            }
        }
        self.updating.set(true);
        self.send(ENVS, CB_RESETCONTENT, 0, 0);
        self.add(ENVS, "手动输入或浏览解释器");
        let dir = self.directory();
        let prefix = format!("{}\\", key(&dir).trim_end_matches('\\'));
        let mut auto = None;
        for (n, item) in found.iter().enumerate() {
            let label = match item.kind.as_str() {
                "venv" => "虚拟环境",
                "conda" => "Conda",
                "launcher" => "启动器",
                "saved" => "已配置",
                _ => "系统",
            };
            self.add(
                ENVS,
                &format!("{label}  ·  {}      {}", item.name, item.path),
            );
            if auto.is_none()
                && !dir.is_empty()
                && item.kind == "venv"
                && key(&item.path).starts_with(&prefix)
            {
                auto = Some(n);
            }
        }
        self.interpreters.replace(found);
        if !self.manual.get() {
            if let Some(n) = auto {
                self.choose(n);
            } else {
                self.set(PYTHON, "python");
                self.check(CONDA, false);
                self.set(ROOT, "");
                self.update_root();
            }
        }
        self.select(ENVS, self.interpreter_index());
        self.updating.set(false);
    }
    unsafe fn interpreter_index(&self) -> usize {
        let path = key(&clean(&self.read(PYTHON)));
        self.interpreters
            .borrow()
            .iter()
            .position(|i| key(&i.path) == path)
            .map_or(0, |n| n + 1)
    }
    unsafe fn choose(&self, n: usize) {
        let entries = self.interpreters.borrow();
        if let Some(item) = entries.get(n) {
            self.set(PYTHON, &item.path);
            self.check(CONDA, item.kind == "conda");
            self.set(ROOT, &item.conda_root);
            self.update_root();
        }
    }
    unsafe fn manual_pick(&self) {
        self.manual.set(true);
        let index = self.interpreter_index();
        self.select(ENVS, index);
        let entries = self.interpreters.borrow();
        let item = index.checked_sub(1).and_then(|i| entries.get(i));
        self.check(CONDA, item.is_some_and(|item| item.kind == "conda"));
        self.set(ROOT, item.map_or("", |item| item.conda_root.as_str()));
        self.update_root();
    }
    unsafe fn browse(&self, target: i32) {
        let mut path = vec![0u16; 32768];
        let filter = match target {
            PYTHON => w!("Python (*.exe)\0*.exe\0\0"),
            MONITOR_TARGET => w!("可执行程序 (*.exe)\0*.exe\0\0"),
            _ if task_kind(self.mode.get()) == TaskKind::Exe => w!("可执行程序 (*.exe)\0*.exe\0\0"),
            _ if task_kind(self.mode.get()) == TaskKind::Batch => {
                w!("批处理 (*.bat; *.cmd)\0*.bat;*.cmd\0\0")
            }
            _ => w!("Python (*.py; *.pyw)\0*.py;*.pyw\0\0"),
        };
        let mut data = OPENFILENAMEW {
            lStructSize: size_of::<OPENFILENAMEW>() as u32,
            hwndOwner: self.h(),
            lpstrFilter: filter,
            lpstrFile: path.as_mut_ptr(),
            nMaxFile: path.len() as u32,
            Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST | OFN_NOCHANGEDIR | OFN_EXPLORER,
            ..Default::default()
        };
        if GetOpenFileNameW(&mut data) != 0 {
            let len = path.iter().position(|&u| u == 0).unwrap_or(path.len());
            self.set(target, &String::from_utf16_lossy(&path[..len]));
            if target == TARGET {
                self.discover();
            }
        } else {
            let e = CommDlgExtendedError();
            if e != 0 {
                self.error(&format!("无法打开文件选择器（{e}）"));
            }
        }
    }
    unsafe fn error(&self, msg: &str) {
        MessageBoxW(
            self.h(),
            wide(msg).as_ptr(),
            w!("NewCmd"),
            MB_OK | MB_ICONWARNING,
        );
    }
    unsafe fn values(&self) -> Result<(), String> {
        match self.body {
            Body::Monitor(original) => self.read_monitor(original)?,
            Body::Startup(original, cfg) => {
                let mut draft = original.clone();
                let selected = self.send(DEPENDS_ON, CB_GETCURSEL, 0, 0);
                draft.depends_on = if selected == 0 {
                    String::new()
                } else {
                    let index =
                        usize::try_from(selected - 1).map_err(|_| "请选择等待任务或无依赖")?;
                    upstream_tasks(cfg, &original.id)
                        .nth(index)
                        .ok_or("找不到所选任务")?
                        .2
                        .id
                        .clone()
                };
                draft.start_delay_secs = seconds(&self.read(START_DELAY), "延迟启动", 0, 86400)?;
                draft.wait_timeout_secs = seconds(&self.read(WAIT_TIMEOUT), "等待超时", 1, 86400)?;
                draft.ready_url = self.read(READY_URL).trim().to_owned();
                draft.ready_json_array =
                    !draft.ready_url.is_empty() && self.checked(READY_JSON_ARRAY);
                draft.schedule = self.read_schedule(&START_ROW)?;
                draft.stop_schedule = self.read_schedule(&STOP_ROW)?;
                draft.validate_options()?;
                // Check for dependency cycles before the dialog closes, so an
                // invalid choice never discards other edits in the task form.
                if !original.script.is_empty() && !draft.depends_on.is_empty() {
                    let mut proposed = cfg.clone();
                    let task = proposed
                        .tabs
                        .iter_mut()
                        .flat_map(|tab| &mut tab.panes)
                        .find(|p| p.id == original.id)
                        .ok_or("找不到当前任务")?;
                    task.depends_on.clone_from(&draft.depends_on);
                    proposed.validate()?;
                }
                self.output.replace(Some(draft));
            }
            Body::Font(..) => {
                self.number.set(self.selected(OPTIONS) + 11);
                self.history_kib.set(HISTORY_KIB[self.selected(HISTORY)]);
                self.gpu.set(self.checked(GPU_LOGS));
                self.min_tray.set(self.checked(MIN_TRAY));
                self.close_tray.set(self.checked(CLOSE_TRAY));
            }
            Body::Tab(_) => {
                let name = self.read(NAME).trim().to_owned();
                if name.is_empty() {
                    return Err("请输入标签名称".into());
                }
                self.name.replace(name);
                self.number.set(self.selected(OPTIONS) + 1);
            }
            Body::Task(original, ..) => {
                let script = clean(&self.read(TARGET));
                let kind = task_kind(self.mode.get());
                let is_python = kind == TaskKind::Python;
                if script.is_empty() {
                    return Err("请填写目标文件路径".into());
                }
                let python = if is_python {
                    clean(&self.read(PYTHON))
                } else {
                    String::new()
                };
                if is_python
                    && !matches!(
                        Path::new(&script)
                            .extension()
                            .and_then(|v| v.to_str())
                            .map(str::to_ascii_lowercase)
                            .as_deref(),
                        Some("py" | "pyw")
                    )
                {
                    return Err("请选择 .py 或 .pyw 文件".into());
                }
                if is_python && python.is_empty() {
                    return Err("请选择 Python 解释器".into());
                }
                let mut name = self.read(NAME).trim().to_owned();
                if name.is_empty() {
                    name = Path::new(&script)
                        .file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned();
                }
                let conda = is_python && self.checked(CONDA);
                let pane = Pane {
                    id: original.id.clone(),
                    kind,
                    name,
                    script,
                    module: false,
                    python,
                    conda,
                    user_site: match (is_python, self.selected(USER_SITE)) {
                        (true, 1) => UserSite::Enable,
                        (true, 2) => UserSite::Disable,
                        _ => UserSite::Inherit,
                    },
                    prefer_env: is_python && self.selected(PRIORITY) == 1,
                    check_ports: ports(&self.read(PORTS))?,
                    check_external: self.checked(CHECK_EXTERNAL),
                    auto_start: self.checked(AUTO_START),
                    import_user_site: None,
                    cwd: clean(&self.read(CWD)),
                    args: args(&self.read(ARGS)),
                    python_args: if is_python {
                        args(&self.read(PY_ARGS))
                    } else {
                        Vec::new()
                    },
                    env: variables(&self.read(VARIABLES))?,
                    conda_root: if conda {
                        clean(&self.read(ROOT))
                    } else {
                        String::new()
                    },
                    // Preserve the last accepted task options even if the
                    // user reopened the nested form and then pressed Cancel.
                    ..self.output.borrow().as_ref().unwrap_or(original).clone()
                };
                pane.validate_options()?;
                self.output.replace(Some(pane));
            }
        }
        Ok(())
    }
    unsafe fn command(&self, id: i32, code: u32) -> isize {
        if self.updating.get() {
            return 0;
        }
        if matches!(code, EN_SETFOCUS | CBN_SETFOCUS | BN_SETFOCUS) {
            self.reveal(self.item(id));
        }
        match (id, code) {
            (IDCANCEL, BN_CLICKED | 1) => {
                EndDialog(self.h(), IDCANCEL as isize);
            }
            (IDOK, BN_CLICKED | 1) => {
                if let Err(msg) = self.values() {
                    self.error(&msg)
                } else {
                    EndDialog(self.h(), IDOK as isize);
                }
            }
            (DELETE_ACTION, BN_CLICKED) => {
                let text = match self.body {
                    Body::Tab(Some(t)) => {
                        format!(
                            "删除标签「{}」和全部窗格配置？\n磁盘上的文件会保留。",
                            t.name
                        )
                    }
                    Body::Task(p, _, false) => {
                        format!("清除「{}」的启动配置？\n磁盘上的文件会保留。", p.name)
                    }
                    _ => return 0,
                };
                if MessageBoxW(
                    self.h(),
                    wide(&text).as_ptr(),
                    w!("NewCmd"),
                    MB_ICONWARNING | MB_YESNO | MB_DEFBUTTON2,
                ) == IDYES
                {
                    EndDialog(self.h(), DELETE_ACTION as isize);
                }
            }
            (START_CONDITIONS | MONITOR, BN_CLICKED) => self.edit_options(id),
            (MONITOR_MODE, CBN_SELCHANGE) => self.update_monitor(),
            (PICK_MONITOR, BN_CLICKED) => self.browse(MONITOR_TARGET),
            (READY_URL, EN_CHANGE) => self.update_json_option(),
            (SCHEDULE_MODE, CBN_SELCHANGE) => self.update_schedule_fields(&START_ROW),
            (STOP_MODE, CBN_SELCHANGE) => self.update_schedule_fields(&STOP_ROW),
            (CLEAR_CONDITIONS, BN_CLICKED) => {
                self.select(DEPENDS_ON, 0);
                self.set(READY_URL, "");
                self.check(READY_JSON_ARRAY, false);
                self.update_json_option();
                self.set(START_DELAY, "0");
                self.set(WAIT_TIMEOUT, &Pane::default().wait_timeout_secs.to_string());
                self.set_schedule(&START_ROW, None);
                self.set_schedule(&STOP_ROW, None);
            }
            (PICK_TARGET, BN_CLICKED) => self.browse(TARGET),
            (PICK_PYTHON, BN_CLICKED) => self.browse(PYTHON),
            (CONDA, BN_CLICKED) => {
                self.manual.set(true);
                self.update_root();
            }
            (MODE, CBN_SELCHANGE) => self.switch_mode(),
            (ENVS, CBN_SELCHANGE) => {
                self.manual.set(true);
                let index = self.selected(ENVS);
                if index == 0 {
                    SetFocus(self.item(PYTHON));
                    self.send(PYTHON, EM_SETSEL, 0, -1);
                } else {
                    self.updating.set(true);
                    self.choose(index - 1);
                    self.updating.set(false);
                }
            }
            (PYTHON, EN_CHANGE) => self.manual_pick(),
            (TARGET | CWD, EN_CHANGE) => {
                if id == TARGET
                    && let Body::Task(orig, ..) = self.body
                {
                    let target = clean(&self.read(TARGET));
                    if target != orig.script
                        && !orig.cwd.is_empty()
                        && clean(&self.read(CWD)) == orig.cwd
                        && Path::new(&orig.script).parent() == Some(Path::new(&orig.cwd))
                    {
                        self.set(CWD, "");
                    }
                }
                if task_kind(self.mode.get()) == TaskKind::Python {
                    KillTimer(self.h(), DISCOVER);
                    self.pending.take();
                    SetTimer(self.h(), DEBOUNCE, 160, None);
                }
            }
            _ => return 0,
        }
        1
    }
    unsafe fn draw(&self, item: &DRAWITEMSTRUCT) {
        let dc = item.hDC;
        let id = item.CtlID as i32;
        let combo = item.CtlType == ODT_COMBOBOX;
        let active = item.itemState & ODS_SELECTED != 0;
        let disabled = item.itemState & ODS_DISABLED != 0;
        let (bg, fg) = if combo {
            if active && item.itemState & ODS_COMBOBOXEDIT == 0 {
                (BUTTON, ACCENT)
            } else {
                (INPUT, TEXT)
            }
        } else if disabled {
            (BUTTON, MUTED)
        } else if id == IDOK {
            (if active { ACCENT_PRESSED } else { ACCENT }, ON_ACCENT)
        } else {
            (
                if active { 0x524036 } else { BUTTON },
                if id == DELETE_ACTION { DANGER } else { TEXT },
            )
        };
        let mut rc = item.rcItem;
        let old = SaveDC(dc);
        SelectObject(dc, self.theme.font);
        SetDCBrushColor(dc, bg);
        FillRect(dc, &rc, GetStockObject(DC_BRUSH));
        SetBkMode(dc, TRANSPARENT as i32);
        SetTextColor(dc, fg);
        if combo {
            if item.itemID != u32::MAX {
                let n = self.send(id, CB_GETLBTEXTLEN, item.itemID as usize, 0);
                if n >= 0 {
                    let mut buffer = vec![0u16; n as usize + 1];
                    self.send(
                        id,
                        CB_GETLBTEXT,
                        item.itemID as usize,
                        buffer.as_mut_ptr() as isize,
                    );
                    rc.left += self.px(6);
                    rc.right -= self.px(6);
                    DrawTextW(
                        dc,
                        buffer.as_ptr(),
                        -1,
                        &mut rc,
                        DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX,
                    );
                }
            }
        } else {
            let title = wide(&self.read(id));
            DrawTextW(
                dc,
                title.as_ptr(),
                -1,
                &mut rc,
                DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
        }
        if item.itemState & ODS_FOCUS != 0 {
            DrawFocusRect(dc, &item.rcItem);
        }
        RestoreDC(dc, old);
    }
}

// All handles are owned by this UI thread. Only shared references reach callbacks;
// Cell and RefCell hold the state changed by synchronous control notifications.
unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> isize {
    if msg == WM_INITDIALOG {
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, lp);
        let form = &*(lp as *const Form<'_>);
        form.hwnd.set(hwnd);
        form.init();
        return 0;
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Form<'_>;
    if ptr.is_null() {
        return 0;
    }
    let d = &*ptr;
    match msg {
        WM_COMMAND => {
            if wp >> 16 == 0
                && let Some(tips) = d.tips.borrow().as_ref()
            {
                tips.pop();
            }
            d.command((wp & 65535) as i32, (wp >> 16) as u32)
        }
        WM_TIMER if wp == DISCOVER => {
            d.poll_scan();
            1
        }
        WM_TIMER if wp == DEBOUNCE => {
            d.discover();
            1
        }
        WM_MOUSEWHEEL => {
            d.scroll(-1, -d.px(65) * (wp >> 16) as i16 as i32 / 120);
            1
        }
        WM_VSCROLL if lp == 0 => {
            d.scroll((wp & 65535) as i32, 0);
            1
        }
        WM_CLOSE => {
            EndDialog(hwnd, IDCANCEL as isize);
            1
        }
        WM_DESTROY => {
            d.tips.take();
            0
        }
        WM_NCDESTROY => {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
            0
        }
        WM_MEASUREITEM if lp != 0 => {
            (*(lp as *mut MEASUREITEMSTRUCT)).itemHeight = d.px(24) as u32;
            1
        }
        WM_DRAWITEM if lp != 0 => {
            d.draw(&*(lp as *const DRAWITEMSTRUCT));
            1
        }
        WM_CTLCOLORDLG => d.theme.bg as isize,
        WM_CTLCOLORSTATIC | WM_CTLCOLORBTN | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX => {
            let input = matches!(msg, WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX)
                || matches!(
                    GetDlgCtrlID(lp as HWND),
                    ROOT | SCHEDULE_TIME
                        | STOP_TIME
                        | MONITOR_TARGET
                        | MONITOR_INTERVAL
                        | MONITOR_TIMEOUT
                );
            SetBkColor(wp as HDC, if input { INPUT } else { BG });
            SetTextColor(wp as HDC, TEXT);
            if input {
                d.theme.input as isize
            } else {
                d.theme.bg as isize
            }
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_task_modes_round_trip() {
        for (i, kind) in [TaskKind::Python, TaskKind::Exe, TaskKind::Batch]
            .into_iter()
            .enumerate()
        {
            assert_eq!(task_mode(kind), i);
            assert_eq!(task_kind(i), kind);
        }
        assert_eq!(TASK_TYPES.len(), 3);
    }

    #[test]
    fn startup_button_shows_the_saved_frequency_and_time() {
        let mut pane = Pane::default();
        assert_eq!(startup_caption(&pane), "启动条件与定时…");
        pane.schedule = Some(Schedule {
            time: "09:05".into(),
            weekdays: vec![],
        });
        assert_eq!(startup_caption(&pane), "条件 · 每天 09:05");
        pane.schedule.as_mut().unwrap().weekdays = vec![1, 3, 7];
        assert_eq!(startup_caption(&pane), "条件 · 每周 09:05");
        pane.stop_schedule = Some(Schedule {
            time: "16:45".into(),
            weekdays: vec![2, 4, 7],
        });
        assert_eq!(startup_caption(&pane), "启 09:05 停 16:45");
        pane.schedule = None;
        assert_eq!(startup_caption(&pane), "停止 · 每周 16:45");
        pane.stop_schedule.as_mut().unwrap().weekdays.clear();
        assert_eq!(startup_caption(&pane), "停止 · 每天 16:45");
    }

    #[test]
    fn startup_seconds_and_upstream_choices() {
        for value in ["", "-1", "+2", "2.4", "86401", "1 2", "999999999999999"] {
            assert!(seconds(value, "延迟", 0, 86400).is_err(), "{value}");
        }
        assert_eq!(seconds("0", "延迟", 0, 86400), Ok(0));
        assert!(seconds("0", "超时", 1, 86400).is_err());
        assert_eq!(seconds(" 86400 ", "超时", 1, 86400), Ok(86400));
        assert!(seconds("3601", "间隔", 1, 3600).is_err());
        assert_eq!(seconds("3600", "间隔", 1, 3600), Ok(3600));
        let mut cfg = Config::default();
        cfg.tabs.push(Tab::empty("b".into(), "测试".into(), 1));
        for tab in &mut cfg.tabs {
            tab.panes[0].script = "a.py".into();
            tab.panes[3].script = "b.py".into();
        }
        let tasks: Vec<_> = upstream_tasks(&cfg, &cfg.tabs[0].panes[0].id)
            .map(|(tab, slot, _)| (tab.name.as_str(), slot))
            .collect();
        assert_eq!(tasks, [("工作区", 3), ("测试", 0), ("测试", 3)]);
    }

    #[test]
    fn parse_port_list() {
        assert_eq!(ports("80；443;8000").unwrap(), [80, 443, 8000]);
        assert!(ports("  ").unwrap().is_empty());
        assert_eq!(ports("8080, 9999， 65535").unwrap(), [8080, 9999, 65535]);
        for value in ["0", "-1", "+80", "80.0", "65536", "80,abc"] {
            assert!(ports(value).is_err());
        }
    }
    #[test]
    fn pane_fields_are_literal() {
        assert_eq!(args("甲 乙\r\n-X\r\n"), ["甲 乙", "-X", ""]);
        assert!(args("").is_empty());
        assert_eq!(
            variables("x=A=B 中文 \r\n\r\nY=1").unwrap()["x"],
            "A=B 中文 "
        );
        assert!(variables("A=1\na=2").is_err());
        assert!(variables("=missing").is_err());
        assert!(variables("missing").is_err());
        assert_eq!(clean(r#"   "C:\a b\main.py" "#), r"C:\a b\main.py");
        assert_eq!(
            clean("\u{202a}\"D:\\My Tools\\probe.exe\"\u{202c}"),
            r"D:\My Tools\probe.exe"
        );
    }
}
