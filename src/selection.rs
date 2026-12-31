//! The UI owns the queue. Only a settled tab switch snapshots the workspace.
//! A worker never borrows the UI, waits for its messages or locks the host.
use crate::Config;
use std::{path::Path, thread};

#[derive(Default)]
pub(crate) struct TabSelection {
    // None if clean. During a burst this is the last ID known to be on disk.
    saved: Option<String>,
    worker: Option<thread::JoinHandle<(String, Result<(), String>)>>,
}

impl TabSelection {
    pub(crate) fn begin(&mut self, previous: &str) {
        self.saved.get_or_insert_with(|| previous.to_owned());
    }

    pub(crate) fn join(&mut self, active: &str) -> Result<(), String> {
        if let Some(worker) = self.worker.take() {
            let (id, result) = worker.join().map_err(|_| "标签保存线程意外结束")?;
            match result {
                Ok(()) => self.saved = Some(id),
                Err(e) if id == active => return Err(e),
                // A newer switch superseded a failed write. The previous
                // complete file is intact, so still compare against its ID.
                Err(_) => {}
            }
        }
        Ok(())
    }

    fn dirty(&self, active: &str) -> bool {
        self.saved.as_deref().is_some_and(|id| id != active)
    }

    // No worker or wakeups once the last selection is committed. During fast
    // switching the timer resets; the next tick always sees the latest ID.
    pub(crate) fn tick(&mut self, cfg: &Config, file: &Path) -> Result<bool, String> {
        if self.worker.as_ref().is_some_and(|w| !w.is_finished()) {
            return Ok(true);
        }
        self.join(&cfg.active)?;
        if !self.dirty(&cfg.active) {
            self.saved = None;
            return Ok(false);
        }
        let snapshot = cfg.clone();
        let path = file.to_owned();
        let worker = thread::Builder::new().spawn(move || {
            let result = snapshot.save_validated(&path);
            (snapshot.active, result)
        });
        match worker {
            Ok(handle) => {
                self.worker = Some(handle);
                Ok(true)
            }
            // Even if a new thread cannot be created, keep saving functional.
            Err(_) => self.flush(cfg, file).map(|()| false),
        }
    }

    pub(crate) fn flush(&mut self, cfg: &Config, file: &Path) -> Result<(), String> {
        // Retry the latest selection synchronously on shutdown, including
        // when the previous worker failed or the timer has not yet fired.
        let _ = self.join(&cfg.active);
        if self.dirty(&cfg.active) {
            cfg.save_validated(file)?;
        }
        self.saved = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Tab;
    use std::{fs, path::PathBuf};

    fn sample(name: &str) -> (Config, PathBuf, TabSelection) {
        let file = std::env::temp_dir().join(format!(
            "newcmd-selection-{name}-{}.json",
            std::process::id()
        ));
        let mut cfg = Config::default();
        cfg.tabs
            .push(Tab::empty("other".into(), "第二页".into(), 2));
        cfg.validate().unwrap();
        (cfg, file, TabSelection::default())
    }

    fn select(queue: &mut TabSelection, cfg: &mut Config, index: usize) {
        queue.begin(&cfg.active);
        cfg.active.clone_from(&cfg.tabs[index].id);
    }

    #[test]
    fn burst_returning_to_start_never_creates_a_file() {
        let (mut cfg, file, mut queue) = sample("burst");
        for _ in 0..32 {
            select(&mut queue, &mut cfg, 1);
            select(&mut queue, &mut cfg, 0);
        }
        assert!(!queue.tick(&cfg, &file).unwrap());
        assert!(!file.exists() && queue.worker.is_none());
    }

    #[test]
    fn closing_during_an_older_write_commits_the_latest_id() {
        let (mut cfg, file, mut queue) = sample("exit");
        select(&mut queue, &mut cfg, 1);
        assert!(queue.tick(&cfg, &file).unwrap());
        select(&mut queue, &mut cfg, 0);
        queue.flush(&cfg, &file).unwrap();
        assert!(file.is_file());
        assert_eq!(Config::load(&file).unwrap().active, cfg.active);
        assert!(!file.with_extension("json.tmp").exists());
        select(&mut queue, &mut cfg, 1);
        queue.flush(&cfg, &file).unwrap();
        assert_eq!(Config::load(&file).unwrap().active, cfg.active);
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn an_inflight_writer_does_not_block_or_start_a_second_write() {
        let (mut cfg, file, mut queue) = sample("busy");
        select(&mut queue, &mut cfg, 1);
        let id = cfg.active.clone();
        let (go, wait) = std::sync::mpsc::channel();
        queue.worker = Some(thread::spawn(move || {
            wait.recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            (id, Ok(()))
        }));
        select(&mut queue, &mut cfg, 0);
        assert!(queue.tick(&cfg, &file).unwrap());
        assert!(!file.exists());
        go.send(()).unwrap();
        queue.join(&cfg.active).unwrap();
        assert!(queue.tick(&cfg, &file).unwrap());
        queue.join(&cfg.active).unwrap();
        assert!(!queue.tick(&cfg, &file).unwrap());
        assert!(file.is_file());
        assert_eq!(Config::load(&file).unwrap().active, cfg.active);
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn explicit_reorder_wins_and_no_stale_timer_can_overwrite_it() {
        let (mut cfg, file, mut queue) = sample("edit");
        select(&mut queue, &mut cfg, 1);
        assert!(queue.tick(&cfg, &file).unwrap());
        queue.join(&cfg.active).unwrap();
        cfg.tabs.swap(0, 1);
        cfg.history_kib = 32;
        cfg.save(&file).unwrap();
        queue = TabSelection::default();
        assert!(!queue.tick(&cfg, &file).unwrap());
        let saved = Config::load(&file).unwrap();
        assert_eq!(saved.tabs[0].id, saved.active);
        assert_eq!(saved.history_kib, 32);
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn interrupted_save_is_reported_and_retried_on_shutdown() {
        let (mut cfg, file, mut queue) = sample("retry");
        cfg.save(&file).unwrap();
        let blocked = file.with_extension("json.tmp");
        fs::create_dir(&blocked).unwrap();
        select(&mut queue, &mut cfg, 1);
        assert!(queue.tick(&cfg, &file).unwrap());
        assert!(queue.join(&cfg.active).is_err());
        assert_ne!(Config::load(&file).unwrap().active, cfg.active);
        fs::remove_dir(blocked).unwrap();
        queue.flush(&cfg, &file).unwrap();
        assert_eq!(Config::load(&file).unwrap().active, cfg.active);
        fs::remove_file(file).unwrap();
    }
}
