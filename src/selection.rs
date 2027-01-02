//! The UI owns the queue. Only a settled tab switch snapshots the workspace.
//! A worker never borrows the UI, waits for its messages or locks the host.
use crate::Config;
use std::{
    path::Path,
    sync::mpsc::{self, Receiver, TryRecvError},
    thread,
};

pub(crate) enum SaveEvent {
    Debounced,
    Completed,
}

type WriteResult = (String, Result<(), String>);

#[derive(Default)]
pub(crate) struct TabSelection {
    // None if clean. During a burst this is the last ID known to be on disk.
    saved: Option<String>,
    debouncing: bool,
    worker: Option<Receiver<WriteResult>>,
}

impl TabSelection {
    pub(crate) fn begin(&mut self, previous: &str) {
        self.saved.get_or_insert_with(|| previous.to_owned());
        self.debouncing = true;
    }

    // Explicit saves and shutdown must finish using the shared temporary file
    // before replacing it. Normal window messages never wait for a worker.
    pub(crate) fn join(&mut self, active: &str) -> Result<(), String> {
        if let Some(worker) = self.worker.take() {
            self.record(active, worker.recv().map_err(|_| "标签保存线程意外结束")?)?;
        }
        Ok(())
    }

    fn record(&mut self, active: &str, (id, result): WriteResult) -> Result<(), String> {
        match result {
            Ok(()) => self.saved = Some(id),
            Err(e) if id == active => return Err(e),
            // A newer switch superseded this failure. Compare against the
            // previous complete file, which the failed write left intact.
            Err(_) => {}
        }
        Ok(())
    }

    fn dirty(&self, active: &str) -> bool {
        self.saved.as_deref().is_some_and(|id| id != active)
    }

    pub(crate) fn update(
        &mut self,
        event: SaveEvent,
        cfg: &Config,
        file: &Path,
        notify: impl FnOnce() + Send + 'static,
    ) -> Result<(), String> {
        match event {
            SaveEvent::Debounced => {
                if !std::mem::take(&mut self.debouncing) || self.worker.is_some() {
                    return Ok(());
                }
            }
            SaveEvent::Completed => {
                // A delayed notification after flush/reset must neither wait
                // for a newer writer nor disturb a newer debounce interval.
                let Some(worker) = &self.worker else {
                    return Ok(());
                };
                let result = worker.try_recv();
                if matches!(result, Err(TryRecvError::Empty)) {
                    return Ok(());
                }
                self.worker = None;
                self.record(&cfg.active, result.map_err(|_| "标签保存线程意外结束")?)?;
                if self.debouncing {
                    return Ok(());
                }
            }
        }
        if !self.dirty(&cfg.active) {
            self.saved = None;
            return Ok(());
        }
        let snapshot = cfg.clone();
        let path = file.to_owned();
        let (tx, rx) = mpsc::channel();
        let worker = thread::Builder::new().spawn(move || {
            let result = std::panic::catch_unwind(|| snapshot.save_validated(&path))
                .unwrap_or_else(|_| Err("标签保存线程意外结束".into()));
            // Publish before waking the UI. The thread may still be running
            // when the window processes the notification.
            if tx.send((snapshot.active, result)).is_ok() {
                notify();
            }
        });
        if worker.is_err() {
            return self.flush(cfg, file);
        }
        self.worker = Some(rx);
        Ok(())
    }

    pub(crate) fn flush(&mut self, cfg: &Config, file: &Path) -> Result<(), String> {
        // Retry the latest selection synchronously on shutdown, including
        // when the previous worker failed or the timer has not yet fired.
        self.debouncing = false;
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
    use SaveEvent::{Completed, Debounced};
    use std::{fs, path::PathBuf, time::Duration};

    // Deliver a real worker notification, without relying on sleeps or the
    // worker having exited by the time the window processes its message.
    fn write(queue: &mut TabSelection, cfg: &Config, file: &Path) -> Result<(), String> {
        let (tx, rx) = mpsc::channel();
        queue.update(Debounced, cfg, file, move || tx.send(()).unwrap())?;
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        queue.update(Completed, cfg, file, || {})
    }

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
        queue.update(Debounced, &cfg, &file, || {}).unwrap();
        assert!(!file.exists() && queue.worker.is_none());
    }

    #[test]
    fn closing_during_an_older_write_commits_the_latest_id() {
        let (mut cfg, file, mut queue) = sample("exit");
        select(&mut queue, &mut cfg, 1);
        queue.update(Debounced, &cfg, &file, || {}).unwrap();
        assert!(queue.worker.is_some());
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
        let (go, wait) = mpsc::channel();
        queue.worker = Some(wait);
        select(&mut queue, &mut cfg, 0);
        queue.update(Debounced, &cfg, &file, || {}).unwrap();
        // A stale wake from an earlier, explicitly flushed write is harmless.
        queue.update(Completed, &cfg, &file, || {}).unwrap();
        assert!(!file.exists());
        go.send((id, Ok(()))).unwrap();
        // The latest selection is due. This notification alone must start it.
        queue.update(Completed, &cfg, &file, || {}).unwrap();
        assert!(queue.worker.is_some());
        queue.join(&cfg.active).unwrap();
        assert!(file.is_file());
        assert_eq!(Config::load(&file).unwrap().active, cfg.active);
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn completion_cannot_cut_short_a_newer_debounce() {
        let (mut cfg, file, mut queue) = sample("debounce");
        select(&mut queue, &mut cfg, 1);
        let (tx, rx) = mpsc::channel();
        queue
            .update(Debounced, &cfg, &file, move || tx.send(()).unwrap())
            .unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        select(&mut queue, &mut cfg, 0);
        queue.update(Completed, &cfg, &file, || {}).unwrap();
        assert!(queue.worker.is_none() && queue.debouncing);
        assert_ne!(Config::load(&file).unwrap().active, cfg.active);
        write(&mut queue, &cfg, &file).unwrap();
        assert_eq!(Config::load(&file).unwrap().active, cfg.active);
        assert!(queue.worker.is_none() && queue.saved.is_none());
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn obsolete_failure_does_not_override_a_return_to_the_saved_tab() {
        let (mut cfg, file, mut queue) = sample("obsolete");
        select(&mut queue, &mut cfg, 1);
        let (tx, rx) = mpsc::channel();
        tx.send((cfg.active.clone(), Err("obsolete".into())))
            .unwrap();
        queue.worker = Some(rx);
        select(&mut queue, &mut cfg, 0);
        queue.update(Debounced, &cfg, &file, || {}).unwrap();
        queue.update(Completed, &cfg, &file, || {}).unwrap();
        assert!(queue.worker.is_none() && queue.saved.is_none());
        assert!(!file.exists());
    }

    #[test]
    fn explicit_reorder_wins_and_no_stale_timer_can_overwrite_it() {
        let (mut cfg, file, mut queue) = sample("edit");
        select(&mut queue, &mut cfg, 1);
        queue.update(Debounced, &cfg, &file, || {}).unwrap();
        queue.join(&cfg.active).unwrap();
        cfg.tabs.swap(0, 1);
        cfg.history_kib = 32;
        cfg.save(&file).unwrap();
        queue = TabSelection::default();
        queue.update(Completed, &cfg, &file, || {}).unwrap();
        queue.update(Debounced, &cfg, &file, || {}).unwrap();
        assert!(queue.worker.is_none());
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
        assert!(write(&mut queue, &cfg, &file).is_err());
        queue.update(Completed, &cfg, &file, || {}).unwrap();
        assert!(queue.worker.is_none());
        assert_ne!(Config::load(&file).unwrap().active, cfg.active);
        fs::remove_dir(blocked).unwrap();
        queue.flush(&cfg, &file).unwrap();
        assert_eq!(Config::load(&file).unwrap().active, cfg.active);
        fs::remove_file(file).unwrap();
    }
}
