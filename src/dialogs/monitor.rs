//! A task owns its monitoring choice. Opening this dialog never probes a target.
use super::*;
use crate::config::MonitorMode::{self, *};

const MODES: [(MonitorMode, &str); 5] = [
    (Main, "主进程（默认）"),
    (Tree, "进程树"),
    (Exe, "指定 EXE"),
    (Tcp, "TCP 端口"),
    (Http, "HTTP 接口（含 HTTPS）"),
];

pub(super) fn caption(mode: MonitorMode) -> &'static str {
    match mode {
        Main => "进程监控…",
        Tree => "监控 · 进程树…",
        Exe => "监控 · EXE…",
        Tcp => "监控 · TCP…",
        Http => "监控 · HTTP…",
    }
}

impl Form<'_> {
    pub(super) unsafe fn monitor_fields(&self, p: &Pane, w: i32) {
        let index = MODES
            .iter()
            .position(|v| v.0 == p.monitor_mode)
            .unwrap_or_default();
        self.mode.set(index);
        self.label(MONITOR_MODE, "监控方式", 16, 16, 88);
        self.combo(MONITOR_MODE, 112, 15, w - 128, &MODES.map(|v| v.1), index);
        self.label(MONITOR_TARGET, "监控目标", 16, 51, 88);
        let target = match p.monitor_mode {
            Main | Tree => "",
            _ => &p.monitor_target,
        };
        self.edit(MONITOR_TARGET, target, "", [112, 51, w - 201, 25]);
        self.button(PICK_MONITOR, "浏览…", [w - 81, 50, 65, 27]);
        self.label(MONITOR_INTERVAL, "检查间隔", 16, 86, 88);
        self.edit(
            MONITOR_INTERVAL,
            &p.monitor_interval_secs.to_string(),
            "",
            [112, 86, 86, 25],
        );
        self.label(MONITOR_INTERVAL, "秒", 206, 86, 40);
        self.label(MONITOR_TIMEOUT, "等待超时", 280, 86, 86);
        self.edit(
            MONITOR_TIMEOUT,
            &p.monitor_timeout_secs.to_string(),
            "",
            [369, 86, 95, 25],
        );
        self.label(MONITOR_TIMEOUT, "秒", 472, 86, 40);
        self.label(MONITOR, "", 16, 118, w - 32);
        self.label(
            MONITOR_MODE,
            "停止只结束本任务管理的进程。外部程序仅监测，需自行关闭。",
            16,
            143,
            w - 32,
        );
        self.label(
            IDOK,
            "点「确定」返回后请保存任务配置。下次启动任务时生效。",
            16,
            168,
            w - 32,
        );
        self.update_monitor();
    }

    pub(super) unsafe fn update_monitor(&self) {
        let index = self.selected(MONITOR_MODE);
        let Some(&(mode, _)) = MODES.get(index) else {
            return;
        };
        if index != self.mode.get() {
            self.swap_target(MONITOR_TARGET, index);
        }
        let (hint, detail) = match mode {
            Main => (
                "",
                "主进程退出时，结束本任务管理的子进程。适合直接运行的脚本。",
            ),
            Tree => ("", "启动器退出后继续等待，直到本任务管理的全部进程退出。"),
            Exe => (
                r"worker.exe 或 D:\Tools\worker.exe",
                "文件名只匹配本任务。完整路径还可监测启动后新开的外部进程。",
            ),
            Tcp => (
                "127.0.0.1:8080 或 localhost:8080",
                "定期尝试连接指定端口。连接成功表示端口可用，无法确认进程身份。",
            ),
            Http => (
                "http://127.0.0.1:8080/health",
                "定期发送 GET 请求，返回 2xx 表示可用。请使用只读健康检查接口。",
            ),
        };
        let needs_target = !matches!(mode, Main | Tree);
        EnableWindow(self.item(MONITOR_TARGET), needs_target.into());
        EnableWindow(self.item(PICK_MONITOR), (mode == Exe).into());
        EnableWindow(self.item(MONITOR_TIMEOUT), needs_target.into());
        EnableWindow(
            self.item(MONITOR_INTERVAL),
            matches!(mode, Tcp | Http).into(),
        );
        self.send(
            MONITOR_TARGET,
            EM_SETCUEBANNER,
            1,
            wide(hint).as_ptr() as isize,
        );
        self.set(LABEL_FOR + MONITOR, detail);
    }

    pub(super) unsafe fn read_monitor(&self, original: &Pane) -> Result<(), String> {
        let index = self.send(MONITOR_MODE, CB_GETCURSEL, 0, 0) as usize;
        let &(mode, _) = MODES.get(index).ok_or("请选择监控方式。")?;
        let defaults = Pane::default();
        let mut draft = original.clone();
        draft.monitor_mode = mode;
        draft.monitor_target = match mode {
            Main | Tree => String::new(),
            Exe => clean(&self.read(MONITOR_TARGET)),
            Tcp | Http => self.read(MONITOR_TARGET).trim().to_owned(),
        };
        draft.monitor_interval_secs = if matches!(mode, Tcp | Http) {
            seconds(&self.read(MONITOR_INTERVAL), "检查间隔", 1, 3600)?
        } else {
            defaults.monitor_interval_secs
        };
        draft.monitor_timeout_secs = if matches!(mode, Main | Tree) {
            defaults.monitor_timeout_secs
        } else {
            seconds(&self.read(MONITOR_TIMEOUT), "等待超时", 1, 86400)?
        };
        draft.validate_monitor()?;
        self.output.replace(Some(draft));
        Ok(())
    }
}
