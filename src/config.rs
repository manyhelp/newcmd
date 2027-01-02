pub use crate::schedule::Schedule;
use serde::{Deserialize, Serialize};
use std::os::windows::ffi::OsStrExt;
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
};
use windows_sys::Win32::Storage::FileSystem::{
    MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
};

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserSite {
    #[default]
    Inherit,
    Enable,
    Disable,
}

// Old workspaces carry only the Python module flag. Omit the default kind
// on write, and never infer a native launch from an old script's suffix.
#[derive(Debug, Default, Copy, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    #[default]
    Python,
    Exe,
    #[serde(alias = "bat", alias = "cmd")]
    Batch,
}
impl TaskKind {
    pub fn is_python(&self) -> bool {
        *self == Self::Python
    }
}

// Explorer may surround a copied path with quotes or directional marks.
// Keep every interior character, including spaces. Never trim arguments.
pub fn clean_target(value: &str) -> &str {
    value.trim_matches(|ch:char| ch.is_whitespace() || matches!(ch, '"' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}'))
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorMode {
    #[default]
    Main,
    Tree,
    Exe,
    Tcp,
    Http,
}

impl MonitorMode {
    fn is_main(&self) -> bool {
        *self == Self::Main
    }
}

fn default_interval(value: &u32) -> bool {
    *value == 5
}
fn default_timeout(value: &u32) -> bool {
    *value == 60
}

pub fn monitor_address(value: &str) -> Option<std::net::SocketAddr> {
    let value = value.trim();
    let address = if let Some((name, port)) = value.rsplit_once(':')
        && name.eq_ignore_ascii_case("localhost")
    {
        std::net::SocketAddr::from(([127, 0, 0, 1], port.parse().ok()?))
    } else {
        value.parse().ok()?
    };
    (address.port() != 0 && !address.ip().is_unspecified()).then_some(address)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Pane {
    #[serde(skip_serializing_if = "TaskKind::is_python")]
    pub kind: TaskKind,
    pub id: String,
    pub name: String,
    // Opt in per task. Existing workspaces and new panes default to manual.
    pub auto_start: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub schedule: Option<Schedule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_schedule: Option<Schedule>,
    #[serde(skip_serializing_if = "MonitorMode::is_main")]
    pub monitor_mode: MonitorMode,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub monitor_target: String,
    #[serde(skip_serializing_if = "default_interval")]
    pub monitor_interval_secs: u32,
    #[serde(skip_serializing_if = "default_timeout")]
    pub monitor_timeout_secs: u32,
    pub depends_on: String,
    pub ready_url: String,
    pub ready_json_array: bool,
    pub wait_timeout_secs: u32,
    pub start_delay_secs: u32,
    pub python: String,
    pub script: String,
    pub cwd: String,
    pub args: Vec<String>,
    pub conda: bool,
    pub user_site: UserSite,
    pub prefer_env: bool,
    pub check_external: bool,
    pub check_ports: Vec<u16>,
    // Read-only alias for the early Python user-site preference. It never
    // selects tasks, enables duplicate checks or assigns ports.
    #[serde(rename = "compat", skip_serializing)]
    pub import_user_site: Option<bool>,
    // Preserve existing entries on unrelated saves. File tasks never
    // need this flag, including when an old workspace stored it as false.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub module: bool,
    pub python_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub conda_root: String,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            kind: TaskKind::Python,
            id: String::new(),
            name: String::new(),
            auto_start: false,
            schedule: None,
            stop_schedule: None,
            monitor_mode: MonitorMode::Main,
            monitor_target: String::new(),
            monitor_interval_secs: 5,
            monitor_timeout_secs: 60,
            depends_on: String::new(),
            ready_url: String::new(),
            ready_json_array: false,
            wait_timeout_secs: 120,
            start_delay_secs: 0,
            python: String::new(),
            script: String::new(),
            cwd: String::new(),
            args: Vec::new(),
            conda: false,
            user_site: UserSite::default(),
            prefer_env: false,
            check_external: false,
            check_ports: Vec::new(),
            import_user_site: None,
            module: false,
            python_args: Vec::new(),
            env: BTreeMap::new(),
            conda_root: String::new(),
        }
    }
}

impl Pane {
    pub fn gated(&self) -> bool {
        !self.depends_on.is_empty() || !self.ready_url.is_empty() || self.start_delay_secs > 0
    }

    // Changing launch preferences must not discard logs or mark a live command stale.
    pub fn same_task(&self, other: &Self) -> bool {
        if self == other {
            return true;
        }
        let mut adjusted = self.clone();
        adjusted.auto_start = other.auto_start;
        adjusted.schedule.clone_from(&other.schedule);
        adjusted.stop_schedule.clone_from(&other.stop_schedule);
        adjusted.depends_on.clone_from(&other.depends_on);
        adjusted.ready_url.clone_from(&other.ready_url);
        adjusted.ready_json_array = other.ready_json_array;
        adjusted.wait_timeout_secs = other.wait_timeout_secs;
        adjusted.start_delay_secs = other.start_delay_secs;
        adjusted == *other
    }

    pub fn validate_monitor(&self) -> Result<(), String> {
        use MonitorMode::*;
        match self.monitor_mode {
            Main | Tree => return Ok(()),
            Exe => {
                let target = clean_target(&self.monitor_target);
                let path = Path::new(target);
                let bare = !target.contains(['/', '\\', ':']);
                if (!bare && !path.is_absolute())
                    || target.contains(['*', '?', '"', '<', '>', '|'])
                    || target.chars().any(char::is_control)
                    || target.ends_with(['/', '\\'])
                    || !path
                        .extension()
                        .is_some_and(|v| v.eq_ignore_ascii_case("exe"))
                    || path
                        .components()
                        .any(|v| matches!(v, std::path::Component::ParentDir))
                {
                    return Err("监控目标请填写程序名（如 worker.exe）或 EXE 绝对路径。".into());
                }
            }
            Tcp => {
                monitor_address(&self.monitor_target)
                    .ok_or("TCP 监控地址应为 IP:端口，如 127.0.0.1:8080 或 [::1]:8080。")?;
            }
            Http => crate::readiness::validate_url(self.monitor_target.trim())
                .map_err(|error| error.replace("就绪地址", "HTTP 监控地址"))?,
        }
        if matches!(self.monitor_mode, Tcp | Http)
            && !(1..=3600).contains(&self.monitor_interval_secs)
        {
            return Err("监控间隔范围为 1～3600 秒。".into());
        }
        if !(1..=86400).contains(&self.monitor_timeout_secs) {
            return Err("监控启动超时范围为 1～86400 秒。".into());
        }
        Ok(())
    }

    pub fn validate_options(&self) -> Result<(), String> {
        self.validate_monitor()?;
        self.validate_schedules()?;
        if self.start_delay_secs > 86_400 || !(1..=86_400).contains(&self.wait_timeout_secs) {
            return Err("延迟范围为 0～86400 秒，等待超时范围为 1～86400 秒".into());
        }
        if !self.ready_url.is_empty() {
            crate::readiness::validate_url(&self.ready_url)?;
        } else if self.ready_json_array {
            return Err("勾选 JSON 数组检查时需要填写就绪地址".into());
        }
        if !self.kind.is_python() {
            crate::launch::validate_native(self)?;
        }
        let mut ports = HashSet::new();
        for &port in &self.check_ports {
            if port == 0 {
                return Err("TCP 端口范围为 1 到 65535。".into());
            }
            if !ports.insert(port) {
                return Err(format!("TCP 端口 {port} 重复。"));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tab {
    pub id: String,
    pub name: String,
    pub layout: usize,
    pub panes: Vec<Pane>,
}

impl Tab {
    pub fn empty(id: String, name: String, layout: usize) -> Self {
        let panes = (0..4)
            .map(|i| Pane {
                id: format!("{id}-{i}"),
                python: "python".into(),
                ..Pane::default()
            })
            .collect();
        Self {
            id,
            name,
            layout,
            panes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub active: String,
    pub tabs: Vec<Tab>,
    pub font_size: u8,
    #[serde(default = "default_history")]
    pub history_kib: usize,
    #[serde(default = "gpu_default")]
    pub gpu_logs: bool,
    #[serde(default)]
    pub minimize_to_tray: bool,
    #[serde(default)]
    pub close_to_tray: bool,
}

fn gpu_default() -> bool {
    true
}

pub const HISTORY_KIB: [usize; 3] = [32, 64, 128];

fn default_history() -> usize {
    128
}

impl Default for Config {
    fn default() -> Self {
        // Even --start must have no targets until the user configures a task.
        let tab = Tab::empty("workspace".into(), "工作区".into(), 3);
        Self {
            active: tab.id.clone(),
            tabs: vec![tab],
            font_size: 14,
            history_kib: default_history(),
            gpu_logs: gpu_default(),
            minimize_to_tray: false,
            close_to_tray: false,
        }
    }
}

// A short read by another program may briefly deny delete sharing on Windows.
// Retry only the atomic rename. Never truncate the last complete config.
fn replace_with_retry(mut replace: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION};
    for delay in [3, 8, 16] {
        match replace() {
            Err(e)
                if matches!(
                    e.raw_os_error().map(|code| code as u32),
                    Some(ERROR_ACCESS_DENIED | ERROR_SHARING_VIOLATION)
                ) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(delay))
            }
            result => return result,
        }
    }
    replace()
}

impl Config {
    pub fn directory() -> Result<PathBuf, String> {
        let exe = std::env::current_exe().map_err(|e| format!("无法确定 NewCmd 程序位置 · {e}"))?;
        exe.parent()
            .map(Path::to_owned)
            .ok_or_else(|| "找不到 NewCmd 程序目录".into())
    }

    pub fn file() -> Result<PathBuf, String> {
        Ok(Self::directory()?.join("workspaces.json"))
    }

    // Only the instance that holds the session and directory locks initializes this file.
    pub fn load(path: &Path) -> Result<Self, String> {
        match Self::read(path) {
            Ok(Some(cfg)) => Ok(cfg),
            Ok(None) => {
                let cfg = Self::default();
                cfg.save(path).map_err(|e| {
                    format!(
                        "无法创建 {}。请将 NewCmd 放在可写目录中。{e}",
                        path.display()
                    )
                })?;
                Ok(cfg)
            }
            Err(e) => Err(e),
        }
    }

    fn read(path: &Path) -> Result<Option<Self>, String> {
        let bytes = match fs::read(path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("无法读取 {} · {e}", path.display())),
        };
        // Notepad and Windows PowerShell may prepend the UTF-8 BOM.
        let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
        let mut cfg: Self = serde_json::from_slice(bytes)
            .map_err(|e| format!("请检查 {} · {e}", path.display()))?;
        for pane in cfg.tabs.iter_mut().flat_map(|tab| &mut tab.panes) {
            let allow_user_site = pane.import_user_site.take() == Some(true);
            if !pane.kind.is_python() {
                pane.script = clean_target(&pane.script).to_string();
                pane.cwd = clean_target(&pane.cwd).to_string();
            } else if allow_user_site
                && !pane.script.is_empty()
                && pane.user_site == UserSite::Inherit
            {
                pane.user_site = UserSite::Enable;
            }
        }
        cfg.validate()?;
        Ok(Some(cfg))
    }

    pub fn automatic(&self) -> impl Iterator<Item = &Pane> {
        self.visible()
            .filter(|p| p.auto_start && !p.script.is_empty())
    }

    pub fn validate(&self) -> Result<(), String> {
        if !HISTORY_KIB.contains(&self.history_kib) {
            return Err("每窗格日志缓冲应为 32、64 或 128 KiB".into());
        }
        if !(11..=22).contains(&self.font_size) || !self.tabs.iter().any(|t| t.id == self.active) {
            return Err("标签或字号无效".into());
        }
        let mut ids = HashSet::new();
        for tab in &self.tabs {
            if tab.name.trim().is_empty()
                || tab.id.is_empty()
                || !ids.insert(&tab.id)
                || !(1..=4).contains(&tab.layout)
                || tab.panes.len() != 4
            {
                return Err("标签必须有名称和唯一标识，支持一至四屏".into());
            }
            for p in &tab.panes {
                p.validate_options()
                    .map_err(|e| format!("窗格「{}」· {e}", p.name))?;
                if p.id.is_empty() || !ids.insert(&p.id) {
                    return Err("窗格标识重复或为空".into());
                }
                if p.env
                    .keys()
                    .any(|k| k.is_empty() || k.contains(['=', '\0']))
                    || p.env.values().any(|v| v.contains('\0'))
                {
                    return Err("环境变量名或值无效".into());
                }
                if !p.script.is_empty() {
                    if p.name.trim().is_empty() {
                        return Err("请填写窗格名称".into());
                    }
                    if p.kind.is_python() && p.python.trim().is_empty() {
                        return Err("请填写 Python 解释器".into());
                    }
                }
            }
        }
        self.validate_dependencies()
    }

    // One upstream edge per task. Follow each chain once without recursion.
    fn validate_dependencies(&self) -> Result<(), String> {
        let jobs: BTreeMap<_, _> = self
            .panes()
            .filter(|p| !p.script.is_empty())
            .map(|p| (p.id.as_str(), p))
            .collect();
        let mut complete = HashSet::new();
        for pane in jobs.values() {
            if pane.depends_on.is_empty() || complete.contains(pane.id.as_str()) {
                continue;
            }
            let mut chain = HashSet::new();
            let mut p = *pane;
            while !p.depends_on.is_empty() && !complete.contains(p.id.as_str()) {
                if !chain.insert(p.id.as_str()) {
                    return Err(format!(
                        "「{}」的启动条件存在循环依赖，请重新选择上游任务",
                        p.name
                    ));
                }
                p = jobs.get(p.depends_on.as_str()).ok_or_else(|| {
                    format!(
                        "「{}」依赖的任务不存在或已清空，请先修改它的启动条件",
                        p.name
                    )
                })?;
            }
            complete.extend(chain);
        }
        Ok(())
    }

    pub fn panes(&self) -> impl Iterator<Item = &Pane> {
        self.tabs.iter().flat_map(|tab| &tab.panes)
    }

    pub fn visible(&self) -> impl Iterator<Item = &Pane> {
        self.tabs
            .iter()
            .flat_map(|tab| tab.panes.iter().take(tab.layout))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        self.validate()?;
        self.save_validated(path)
    }

    // Only for an already validated edit, or a selection among known tab IDs.
    pub(crate) fn save_validated(&self, path: &Path) -> Result<(), String> {
        let dir = path.parent().ok_or("配置路径无效")?;
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let temp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        let mut file = fs::File::create(&temp).map_err(|e| e.to_string())?;
        file.write_all(&data)
            .and_then(|_| file.sync_all())
            .map_err(|e| e.to_string())?;
        drop(file);
        let wide = |p: &Path| p.as_os_str().encode_wide().chain([0]).collect::<Vec<_>>();
        // Same-directory replacement keeps the last complete settings on an interrupted save.
        let from = wide(&temp);
        let to = wide(path);
        replace_with_retry(|| {
            let ok = unsafe {
                MoveFileExW(
                    from.as_ptr(),
                    to.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok == 0 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        })
        .map_err(|e| format!("保存配置失败 · {e}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn legacy_panes_skip_new_fields_and_live_changes_wait_for_restart() {
        let base: Pane = serde_json::from_str(r#"{"id":"task"}"#).unwrap();
        assert_eq!(base.monitor_mode, MonitorMode::Main);
        assert_eq!(
            (base.monitor_interval_secs, base.monitor_timeout_secs),
            (5, 60)
        );
        assert!(!serde_json::to_string(&base).unwrap().contains("monitor_"));
        let mut pane = base.clone();
        for name in ["main", "tree", "exe", "tcp", "http"] {
            pane.monitor_mode = serde_json::from_value(name.into()).unwrap();
            assert_eq!(serde_json::to_value(pane.monitor_mode).unwrap(), name);
            assert_eq!(base.same_task(&pane), name == "main");
            let roundtrip: Pane =
                serde_json::from_value(serde_json::to_value(&pane).unwrap()).unwrap();
            assert_eq!(roundtrip, pane);
        }
    }
    #[test]
    fn validate_monitor_targets_without_opening_anything() {
        use MonitorMode::*;
        let mut p = Pane::default();
        for (mode, ok, bad) in [
            (
                Exe,
                ["任务.EXE", r"D:\App Dir\a.exe", r"\\srv\share\app.exe"],
                [r".\bad.exe", "*.exe", "a.bat"],
            ),
            (
                Tcp,
                ["[::1]:42", "localhost:65535", "192.0.2.5:1"],
                ["::1:42", "0.0.0.0:8", "127.0.0.1:0"],
            ),
            (
                Http,
                [
                    "https://example.org",
                    "http://[::1]/health",
                    "http://127.0.0.1:8/",
                ],
                ["http://user@a", "file:///test", "http://x/#a"],
            ),
        ] {
            p.monitor_mode = mode;
            for target in ok {
                p.monitor_target = target.into();
                p.validate_monitor().unwrap();
            }
            for target in bad {
                p.monitor_target = target.into();
                assert!(p.validate_monitor().is_err());
            }
        }
        p.monitor_target = "https://example.org".into();
        for (interval, timeout, valid) in [
            (1, 1, true),
            (3600, 86400, true),
            (3601, 1, false),
            (1, 0, false),
            (0, 1, false),
            (1, 86401, false),
        ] {
            p.monitor_interval_secs = interval;
            p.monitor_timeout_secs = timeout;
            assert_eq!(p.validate_monitor().is_ok(), valid);
        }
    }
    #[test]
    fn config_replace_retries_only_transient_errors_and_stops() {
        let attempts = |codes: &[i32]| {
            let mut n = 0;
            let result = replace_with_retry(|| {
                n += 1;
                match codes.get(n - 1) {
                    Some(code) => Err(std::io::Error::from_raw_os_error(*code)),
                    None => Ok(()),
                }
            });
            (n, result.is_ok())
        };
        assert_eq!(attempts(&[]), (1, true));
        assert_eq!(attempts(&[5, 32]), (3, true));
        assert_eq!(attempts(&[2]), (1, false));
        assert_eq!(attempts(&[32; 5]), (4, false));
    }

    #[test]
    fn file_tasks_omit_the_old_flag_without_losing_existing_entries() {
        for flag in [false, true] {
            let p: Pane = serde_json::from_value(serde_json::json!({"module": flag})).unwrap();
            let data = serde_json::to_value(&p).unwrap();
            assert_eq!(data.get("module").is_some(), flag);
            assert_eq!(serde_json::from_value::<Pane>(data).unwrap(), p);
        }
    }

    #[test]
    fn version_one_panes_keep_defaults() {
        let pane: Pane = serde_json::from_str(
            r#"{"id":"old","script":"demo.py","python":"python","args":["a b"],"conda":true}"#,
        )
        .unwrap();
        assert!(!pane.auto_start);
        assert!(!pane.module && pane.env.is_empty() && pane.python_args.is_empty());
        assert!(pane.conda && pane.conda_root.is_empty());
        assert_eq!(pane.args, ["a b"]);
    }

    #[test]
    fn import_user_site_only_for_nonempty_python_tasks() {
        let data = r#"{"active":"demo","font_size":14,"tabs":[
            {"id":"demo","name":"demo","layout":4,"panes":[
              {"id":"a","name":"a","python":"python","script":"demo.py","compat":true,"check_external":false},
              {"id":"b","name":"b","python":"python","script":"sample.worker","module":true,"compat":true,
               "user_site":"disable","check_ports":[18080,18081],"check_external":true},
              {"id":"c","name":"c","python":"python","script":"demo.exe","kind":"exe","compat":true},
              {"id":"d","name":"d","python":"python","script":"","compat":true}
            ]}]}"#;
        let path = std::env::temp_dir().join(format!("newcmd-import-{}.json", std::process::id()));
        fs::write(&path, data).unwrap();
        let mut cfg = Config::load(&path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), data);
        let p = &mut cfg.tabs[0].panes;
        assert!(p.iter().all(|v| v.import_user_site.is_none()));
        assert_eq!(p[0].user_site, UserSite::Enable);
        assert_eq!(p[1].user_site, UserSite::Disable);
        assert_eq!(p[2].user_site, UserSite::Inherit);
        assert_eq!(p[3].user_site, UserSite::Inherit);
        for i in [0, 2, 3] {
            assert!(!p[i].check_external && p[i].check_ports.is_empty());
        }
        assert_eq!(p[1].check_ports, [18080, 18081]);
        assert!(p[1].check_external);
        p[0].user_site = UserSite::Inherit;
        p[1].check_ports.clear();
        p[1].check_external = false;
        cfg.save(&path).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("\"compat\""));
        assert_eq!(
            Config::load(&path).unwrap().tabs[0].panes,
            cfg.tabs[0].panes
        );
        fs::remove_file(&path).unwrap();
    }

    #[test]
    fn guards_are_explicit_for_paths_and_module_names() {
        let data = r#"{"active":"demo","font_size":14,"tabs":[
            {"id":"demo","name":"demo","layout":4,"panes":[
              {"id":"a","name":"a","python":"python","script":"D:\\Demo\\server.py","check_ports":[18080]},
              {"id":"b","name":"b","python":"python","script":"demo.server","module":true,"compat":false},
              {"id":"c","name":"c","python":"python","script":"server.py","cwd":"D:\\Demo","compat":true},
              {"id":"d","name":"d","python":"python","script":"server.py","check_external":true,"compat":false}
            ]}]}"#;
        let path = std::env::temp_dir().join(format!("newcmd-guards-{}.json", std::process::id()));
        fs::write(&path, data).unwrap();
        let cfg = Config::load(&path).unwrap();
        let p = &cfg.tabs[0].panes;
        assert!(p[..3].iter().all(|v| !v.check_external));
        assert!(p[3].check_external);
        assert_eq!(p[0].check_ports, [18080]);
        assert!(p[1..].iter().all(|v| v.check_ports.is_empty()));
        assert_eq!(p[1].user_site, UserSite::Inherit);
        assert_eq!(p[2].user_site, UserSite::Enable);
        assert!(p.iter().all(|v| !v.prefer_env));
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn missing_config_has_no_launch_targets_and_invalid_json_stays_intact() {
        let dir = std::env::temp_dir().join(format!("newcmd-empty-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("workspaces.json");
        let cfg = Config::load(&path).unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.tabs.len(), 1);
        assert_eq!(cfg.tabs[0].layout, 3);
        for pane in &cfg.tabs[0].panes {
            assert!(pane.script.is_empty() && pane.cwd.is_empty() && pane.name.is_empty());
            assert_eq!(pane.python, "python");
            assert!(!pane.conda && !pane.prefer_env && !pane.check_external);
            assert!(pane.check_ports.is_empty());
            assert_eq!(pane.user_site, UserSite::Inherit);
        }
        assert!(path.is_file());
        let mut bom = b"\xef\xbb\xbf".to_vec();
        bom.extend(fs::read(&path).unwrap());
        fs::write(&path, &bom).unwrap();
        Config::load(&path).unwrap();
        assert_eq!(fs::read(&path).unwrap(), bom);
        fs::write(&path, "{").unwrap();
        assert!(Config::load(&path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn startup_is_opt_in_across_layouts_and_does_not_change_task_identity() {
        let mut cfg = Config::default();
        cfg.tabs.push(Tab::empty("b".into(), "后台".into(), 1));
        for tab in &mut cfg.tabs {
            for (index, pane) in tab.panes.iter_mut().enumerate() {
                pane.name = format!("任务{index}");
                pane.script = format!("{}.py", pane.id);
            }
        }
        assert_eq!(cfg.automatic().count(), 0);
        let before = cfg.tabs[0].panes[0].clone();
        cfg.tabs[0].panes[0].auto_start = true;
        assert!(before.same_task(&cfg.tabs[0].panes[0]));
        assert_ne!(before, cfg.tabs[0].panes[0]);
        cfg.tabs[0].panes[2].auto_start = true;
        cfg.tabs[0].panes[2].script.clear();
        cfg.tabs[0].panes[3].auto_start = true;
        cfg.tabs[1].panes[0].auto_start = true;
        cfg.tabs[1].panes[1].auto_start = true;
        cfg.validate().unwrap();
        let saved: Config = serde_json::from_slice(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert_eq!(
            saved.automatic().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            ["workspace-0", "b-0"]
        );
        cfg.tabs[0].panes[0].script = "other.py".to_string();
        assert!(!before.same_task(&cfg.tabs[0].panes[0]));
    }

    #[test]
    fn ordered_start_validation_and_legacy_defaults() {
        let old: Pane = serde_json::from_str(r#"{"id":"a","auto_start":true}"#).unwrap();
        assert!(!old.gated());
        assert_eq!(old.wait_timeout_secs, 120);
        let mut cfg = Config::default();
        for (i, p) in cfg.tabs[0].panes.iter_mut().enumerate() {
            p.id = format!("job-{i}");
            p.name = p.id.clone();
            p.script = format!("{i}.py");
            if i > 0 {
                p.depends_on = format!("job-{}", i - 1);
            }
        }
        cfg.validate().unwrap();
        cfg.tabs[0].panes[0].depends_on = "job-2".into();
        assert!(cfg.validate().unwrap_err().contains("循环"));
        cfg.tabs[0].panes[0].depends_on = "job-0".into();
        assert!(cfg.validate().is_err());
        cfg.tabs[0].panes[0].depends_on.clear();
        cfg.tabs[0].panes[0].script.clear();
        assert!(cfg.validate().unwrap_err().contains("清空"));
        cfg.tabs[0].panes[1].depends_on = "absent".into();
        assert!(cfg.validate().is_err());
        let mut p = old.clone();
        p.start_delay_secs = 86_401;
        assert!(p.validate_options().is_err());
        p.start_delay_secs = 86_400;
        p.wait_timeout_secs = 0;
        assert!(p.validate_options().is_err());
        p.wait_timeout_secs = 1;
        p.ready_json_array = true;
        assert!(p.validate_options().is_err());
        p.ready_url = "http://127.0.0.1:8080/ready".into();
        p.validate_options().unwrap();
        assert!(old.same_task(&p) && p.gated());
    }

    #[test]
    fn retired_priority_list_does_not_change_import_policy() {
        // Unknown fields in older workspaces are ignored on load and omitted
        // when saving. In particular, do not promote the entire environment.
        for prefer_env in [false, true] {
            let mut old = serde_json::to_value(Config::default()).unwrap();
            let pane = &mut old["tabs"][0]["panes"][0];
            pane["priority_modules"] = serde_json::json!(["missing_module"]);
            pane["prefer_env"] = serde_json::json!(prefer_env);
            pane["user_site"] = serde_json::json!("enable");
            let config: Config = serde_json::from_value(old).unwrap();
            config.validate().unwrap();
            let p = &config.tabs[0].panes[0];
            assert_eq!(p.prefer_env, prefer_env);
            assert_eq!(p.user_site, UserSite::Enable);
            assert!(
                !serde_json::to_string(&config)
                    .unwrap()
                    .contains("priority_modules")
            );
        }
    }

    #[test]
    fn validate_tcp_options() {
        let mut pane = Pane {
            check_ports: vec![1, 65535],
            ..Pane::default()
        };
        assert!(pane.validate_options().is_ok());
        for bad in [vec![0], vec![29000, 29000]] {
            pane.check_ports = bad;
            assert!(pane.validate_options().is_err());
        }
    }
    #[test]
    fn layout_and_id_validation() {
        let mut config = Config::default();
        assert_eq!(config.visible().count(), 3);
        for n in 0..=5 {
            config.tabs[0].layout = n;
            assert_eq!(config.validate().is_ok(), (1..=4).contains(&n));
            assert_eq!(config.panes().count(), 4);
        }
        config.tabs[0].layout = 4;
        assert_eq!(config.visible().count(), 4);
        config.validate().unwrap();
        config.tabs[0].panes[3].id = config.tabs[0].panes[0].id.clone();
        assert!(config.validate().is_err());
    }

    #[test]
    fn history_limit_defaults_and_validation() {
        let mut json = serde_json::to_value(Config::default()).unwrap();
        json.as_object_mut().unwrap().remove("history_kib");
        let mut cfg: Config = serde_json::from_value(json).unwrap();
        assert_eq!(cfg.history_kib, 128);
        for size in [0, 32, 64, 128, 129, usize::MAX] {
            cfg.history_kib = size;
            assert_eq!(cfg.validate().is_ok(), matches!(size, 32 | 64 | 128));
        }
    }

    #[test]
    fn legacy_window_behavior_is_preserved() {
        let mut json = serde_json::to_value(Config::default()).unwrap();
        let obj = json.as_object_mut().unwrap();
        obj.remove("minimize_to_tray");
        obj.remove("close_to_tray");
        let cfg: Config = serde_json::from_value(json).unwrap();
        assert!(!cfg.minimize_to_tray && !cfg.close_to_tray);
    }
    #[test]
    fn old_config_accepts_automatic_gpu() {
        let mut json = serde_json::to_value(Config::default()).unwrap();
        json.as_object_mut().unwrap().remove("gpu_logs");
        let cfg: Config = serde_json::from_value(json).unwrap();
        cfg.validate().unwrap();
        assert!(cfg.gpu_logs);
    }

    #[test]
    fn persistence_survives_invalid_edit() {
        let file = std::env::temp_dir().join(format!("newcmd-{}-中文.json", std::process::id()));
        let mut cfg = Config::default();
        cfg.save(&file).unwrap();
        assert!(cfg.gpu_logs);
        cfg.gpu_logs = false;
        cfg.minimize_to_tray = true;
        cfg.close_to_tray = true;
        cfg.tabs[0].name = "四屏测试".into();
        cfg.tabs[0].layout = 4;
        cfg.save(&file).unwrap();
        cfg.tabs.clear();
        assert!(cfg.save(&file).is_err());
        let loaded = Config::load(&file).unwrap();
        assert!(!loaded.gpu_logs);
        assert!(loaded.minimize_to_tray && loaded.close_to_tray);
        assert_eq!(loaded.tabs[0].name, "四屏测试");
        assert_eq!(loaded.visible().count(), 4);
        fs::remove_file(file).unwrap();
    }
}
