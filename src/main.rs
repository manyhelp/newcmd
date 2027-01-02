#![windows_subsystem = "windows"]

mod compact_job;
mod config;
mod desktop;
mod dialogs;
mod draw;
mod encoding;
mod gpu;
mod guard;
mod hints;
mod host;
mod job_watch;
mod launch;
mod logview;
mod monitor_exe;
mod python;
mod readiness;
mod schedule;
mod selection;
mod sequence;
mod stream;
mod tray;

use config::{Config, Pane};
use host::Host;
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

struct Workspace {
    config: Config,
    // The flag is set if Stop was requested while environment checks were pending.
    launching: HashMap<String, bool>,
    closing: bool,
}

struct Controller {
    file: PathBuf,
    workspace: Mutex<Workspace>,
    host: Host,
}

type Shared = Arc<Controller>;

impl Controller {
    fn active(&self, workspace: &Workspace, id: &str) -> bool {
        workspace.launching.contains_key(id) || self.host.active(id)
    }

    fn save(
        &self,
        config: Config,
        live_edits: &mut HashMap<String, Pane>,
    ) -> Result<Vec<String>, String> {
        config.validate()?;
        // Validated pane IDs are unique. Build this temporary index before
        // locking the workspace so saving a reorder scales linearly.
        let by_id: HashMap<_, _> = config.panes().map(|p| (p.id.as_str(), p)).collect();
        let mut ws = self.workspace.lock().unwrap();
        let mut remove = Vec::new();
        let mut changed = Vec::new();
        for old in ws.config.panes() {
            let new = by_id.get(old.id.as_str()).copied();
            if new.is_none_or(|p| !p.same_task(old)) {
                if self.active(&ws, &old.id) {
                    let Some(next) = new.filter(|p| !p.script.is_empty()) else {
                        return Err(format!("请先停止「{}」再删除标签或清除配置", old.name));
                    };
                    changed.push((old, next));
                    continue;
                }
                remove.push(old.id.clone());
            }
        }
        config.save_validated(&self.file)?;
        for (old, new) in changed {
            let original = live_edits
                .entry(old.id.clone())
                .or_insert_with(|| old.clone());
            if new.same_task(original) {
                live_edits.remove(&old.id);
            }
        }
        for id in &remove {
            self.host.remove(id);
            live_edits.remove(id);
        }
        ws.config = config;
        Ok(remove)
    }

    fn reserve(
        &self,
        id: &str,
        restart: bool,
        live_edits: &HashMap<String, Pane>,
        awaiting_result: impl Fn(&str) -> bool,
    ) -> Result<Pane, String> {
        let mut ws = self.workspace.lock().unwrap();
        if ws.closing || ws.launching.contains_key(id) || (!restart && self.host.active(id)) {
            return Err("该窗格正在运行或启动中".into());
        }
        let pane = ws
            .config
            .visible()
            .find(|p| p.id == id)
            .cloned()
            .ok_or("找不到窗格")?;
        if pane.script.is_empty() {
            return Err("请先配置要启动的任务".into());
        }
        // Hidden sessions still own their processes. If a task was edited while
        // running, compare against its actual command until the next launch.
        for other in ws.config.panes() {
            if other.id == id || !self.active(&ws, &other.id) {
                continue;
            }
            let actual = live_edits.get(&other.id);
            if let Some(reason) = guard::conflict(&pane, actual.unwrap_or(other)) {
                return Err(reason);
            }
            // A worker may have finished relaunching before the UI receives DONE.
            if actual.is_some()
                && awaiting_result(&other.id)
                && let Some(reason) = guard::conflict(&pane, other)
            {
                return Err(reason);
            }
        }
        ws.launching.insert(id.to_owned(), false);
        Ok(pane)
    }

    fn run(&self, pane: &Pane, restart: bool, upstream: Option<u32>) -> Result<(), String> {
        if restart {
            self.host.stop(&pane.id)?;
            let deadline = Instant::now() + Duration::from_secs(6);
            while self.host.active(&pane.id) {
                if Instant::now() >= deadline {
                    return Err("上次进程尚未退出，请稍后重试".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        let command = launch::prepare(pane)?;
        guard::check(pane)?;
        // Stop and shutdown take the same workspace lock. Publish the
        // stoppable run before releasing it, but never spawn under the lock.
        let run = {
            let ws = self.workspace.lock().unwrap();
            if ws.closing || ws.launching[&pane.id] {
                return Ok(());
            }
            // Environment activation may take seconds. Never use a ready signal
            // from a previous process if the upstream task stopped or restarted.
            if upstream.is_some() && self.host.running_pid(&pane.depends_on) != upstream {
                return Err("上游任务已经停止或更换进程，请确认后重新启动".into());
            }
            self.host.register(pane.id.clone())?
        };
        run.start_task(command, Some(pane))
    }

    fn stop(&self, id: &str) -> Result<(), String> {
        if let Some(cancel) = self.workspace.lock().unwrap().launching.get_mut(id) {
            *cancel = true;
        }
        self.host.stop(id)
    }

    // Reserve under the UI thread, then do potentially slow Conda work on a worker.
    fn launch_reserved(
        &self,
        pane: &Pane,
        restart: bool,
        upstream: Option<u32>,
    ) -> Result<(), String> {
        let id = &pane.id;
        let result = self.run(pane, restart, upstream);
        let mut ws = self.workspace.lock().unwrap();
        if ws.launching.remove(id) == Some(true) || ws.closing {
            return self.host.stop(id);
        }
        result
    }

    fn shutdown(&self) {
        self.workspace.lock().unwrap().closing = true;
        self.host.shutdown();
    }
}

fn main() {
    if let Err(error) = desktop::run() {
        use windows_sys::Win32::UI::WindowsAndMessaging::{MB_ICONERROR, MessageBoxW};
        let text = draw::wide(&error);
        unsafe {
            MessageBoxW(
                std::ptr::null_mut(),
                text.as_ptr(),
                draw::wide("NewCmd").as_ptr(),
                MB_ICONERROR,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_protects_starting_tasks_and_unswitched_live_edits() {
        let mut config = Config::default();
        let panes = &mut config.tabs[0].panes;
        panes[0].script = "worker.py".into();
        panes[0].check_ports = vec![4071];
        panes[1].script = "other.py".into();
        panes[1].check_ports = vec![4071];
        let first = panes[0].id.clone();
        let second = panes[1].id.clone();
        let ctrl = Controller {
            file: PathBuf::new(),
            workspace: Mutex::new(Workspace {
                config,
                launching: HashMap::new(),
                closing: false,
            }),
            host: Host::default(),
        };
        let mut edits = HashMap::new();
        let original = ctrl.reserve(&first, false, &edits, |_| false).unwrap();
        assert!(
            ctrl.reserve(&second, false, &edits, |_| false)
                .unwrap_err()
                .contains("4071")
        );
        edits.insert(first, original);
        {
            let mut ws = ctrl.workspace.lock().unwrap();
            ws.config.tabs[0].panes[0].check_ports = vec![4072];
        }
        assert!(
            ctrl.reserve(&second, false, &edits, |_| false)
                .unwrap_err()
                .contains("4071")
        );
        ctrl.workspace.lock().unwrap().config.tabs[0].panes[1].check_ports = vec![4072];
        assert!(
            ctrl.reserve(&second, false, &edits, |_| true)
                .unwrap_err()
                .contains("4072")
        );
        assert!(ctrl.reserve(&second, false, &edits, |_| false).is_ok());
    }
}
