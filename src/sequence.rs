//! UI-owned startup queue. A single timer tracks the next real deadline.
//! HTTP work is isolated from the UI and shared by identical pending checks.
use crate::{Pane, readiness};
use std::{
    collections::HashMap,
    sync::{
        Arc,
        mpsc::{self, Receiver, TryRecvError},
    },
    time::{Duration, Instant},
};

type Wake = Arc<dyn Fn() + Send + Sync>;

#[derive(Hash, Eq, PartialEq, Clone)]
struct Key {
    url: String,
    array: bool,
    pid: Option<u32>,
}

enum Check {
    Fetching(Receiver<Result<(), String>>),
    Retry(Instant, String),
    Ready,
}

impl Check {
    fn launch(key: &Key, wake: Option<&Wake>) -> Self {
        let (tx, rx) = mpsc::channel();
        let key = key.clone();
        let wake = wake.cloned();
        if let Err(err) = std::thread::Builder::new()
            .name("readiness".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(|| readiness::probe(&key.url, key.array))
                    .unwrap_or_else(|_| Err("就绪检查中断".into()));
                // Publish before waking. Cancelling the last subscriber drops
                // the receiver, so stale HTTP replies cannot release a new job.
                if tx.send(result).is_ok()
                    && let Some(wake) = wake
                {
                    wake();
                }
            })
        {
            return Self::Retry(
                Instant::now() + Duration::from_secs(1),
                format!("无法创建检查线程 · {err}"),
            );
        }
        Self::Fetching(rx)
    }

    fn poll(&mut self, now: Instant) {
        if let Self::Fetching(rx) = self {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err("就绪检查中断".into()),
            };
            *self = match result {
                Ok(()) => Self::Ready,
                Err(err) => Self::Retry(now + Duration::from_millis(500), err),
            };
        }
    }
}

pub struct Job {
    pub pane: Pane,
    pub restart: bool,
    pub upstream: Option<u32>,
    upstream_name: String,
    deadline: Instant,
    due: Option<Instant>,
    message: String,
}

pub enum Event {
    Status(String, String),
    Complete(Box<Job>, Result<(), String>),
}

#[derive(Default)]
pub struct Queue {
    jobs: Vec<Job>,
    checks: HashMap<Key, Check>,
    wake: Option<Wake>,
}

impl Queue {
    pub fn with_waker(wake: impl Fn() + Send + Sync + 'static) -> Self {
        Self {
            wake: Some(Arc::new(wake)),
            ..Self::default()
        }
    }

    pub fn push(&mut self, pane: Pane, restart: bool, name: String) {
        let now = Instant::now();
        let due = (pane.depends_on.is_empty() && pane.ready_url.is_empty())
            .then(|| now + Duration::from_secs(pane.start_delay_secs.into()));
        self.jobs.push(Job {
            deadline: now + Duration::from_secs(pane.wait_timeout_secs.into()),
            pane,
            restart,
            due,
            upstream: None,
            upstream_name: name,
            message: String::new(),
        });
    }

    pub fn is_empty(&self) -> bool {
        self.jobs.is_empty()
    }

    // In-flight probes and process transitions signal us directly. The timer
    // covers only retries, timeouts, due launches and visible countdown text.
    pub fn next_wake(&self, now: Instant, visible: impl Fn(&str) -> bool) -> Option<Instant> {
        let timers = self.jobs.iter().map(|job| {
            let Some(due) = job.due else {
                return job.deadline;
            };
            let left = due.saturating_duration_since(now);
            if left <= Duration::from_secs(1) || !visible(&job.pane.id) {
                return due;
            }
            // Count down on whole seconds relative to the actual due time,
            // even if a previous callback was late or unrelated work woke us.
            due - Duration::from_secs(countdown(left) - 1)
        });
        let retries = self.checks.values().filter_map(|state| match state {
            Check::Retry(at, _) => Some(*at),
            _ => None,
        });
        timers.chain(retries).min()
    }

    pub fn timer_failed(&mut self) -> impl Iterator<Item = Event> + '_ {
        self.checks.clear();
        self.jobs
            .drain(..)
            .map(|job| Event::Complete(Box::new(job), Err("无法创建启动计时器".into())))
    }

    pub fn cancel(&mut self, id: &str) -> bool {
        let Some(i) = self.jobs.iter().position(|job| job.pane.id == id) else {
            return false;
        };
        // Keep the configured order for jobs completing in one later tick.
        // The queue is small, so a shifting remove costs nothing measurable.
        self.jobs.remove(i);
        // Drop receivers even if a worker is still finishing. A later request
        // must never consume data from a cancelled launch.
        self.checks
            .retain(|k, _| self.jobs.iter().any(|j| j.uses(k)));
        true
    }

    pub fn tick(&mut self, now: Instant, pid: impl Fn(&str) -> Option<u32>) -> Vec<Event> {
        let mut events = Vec::new();
        for state in self.checks.values_mut() {
            state.poll(now);
        }
        let checks = &mut self.checks;
        self.jobs.retain_mut(|job| {
            let result = job.advance(now, &pid, checks, self.wake.as_ref(), &mut events);
            if let Some(result) = result {
                let completed = Job {
                    pane: std::mem::take(&mut job.pane),
                    upstream_name: String::new(),
                    message: String::new(),
                    ..*job
                };
                events.push(Event::Complete(Box::new(completed), result));
                false
            } else {
                true
            }
        });
        // Success is valid for only this tick. It cannot authorize a future launch.
        self.checks
            .retain(|k, v| !matches!(v, Check::Ready) && self.jobs.iter().any(|j| j.uses(k)));
        events
    }
}

fn countdown(left: Duration) -> u64 {
    left.as_secs() + u64::from(left.subsec_nanos() != 0)
}

impl Job {
    fn uses(&self, key: &Key) -> bool {
        self.due.is_none()
            && self.upstream == key.pid
            && self.pane.ready_json_array == key.array
            && self.pane.ready_url == key.url
    }

    fn status(&mut self, msg: String, events: &mut Vec<Event>) {
        if msg != self.message {
            self.message.clone_from(&msg);
            events.push(Event::Status(self.pane.id.clone(), msg));
        }
    }

    fn advance(
        &mut self,
        now: Instant,
        pid: &impl Fn(&str) -> Option<u32>,
        checks: &mut HashMap<Key, Check>,
        wake: Option<&Wake>,
        events: &mut Vec<Event>,
    ) -> Option<Result<(), String>> {
        if self.due.is_none() && now >= self.deadline {
            return Some(Err(format!(
                "等待超时（{} 秒）· {}。已取消本次启动",
                self.pane.wait_timeout_secs, self.message
            )));
        }
        if !self.pane.depends_on.is_empty() {
            let current = pid(&self.pane.depends_on);
            if self.upstream.is_some() && self.upstream != current {
                return Some(Err(format!(
                    "上游「{}」已停止或更换进程，取消本次启动",
                    self.upstream_name
                )));
            }
            if current.is_none() {
                self.status(format!("等待上游「{}」运行", self.upstream_name), events);
                return None;
            }
            self.upstream = current;
        }
        if self.due.is_none() {
            if !self.pane.ready_url.is_empty() {
                let key = Key {
                    url: self.pane.ready_url.clone(),
                    array: self.pane.ready_json_array,
                    pid: self.upstream,
                };
                let check = checks
                    .entry(key.clone())
                    .or_insert_with(|| Check::launch(&key, wake));
                match check {
                    Check::Ready => (),
                    Check::Fetching(_) => {
                        if self.message.is_empty() || self.message.starts_with("等待上游") {
                            self.status("正在检查就绪接口".into(), events);
                        }
                        return None;
                    }
                    Check::Retry(when, err) => {
                        self.status(format!("等待接口就绪 · {err}"), events);
                        if now >= *when {
                            *check = Check::launch(&key, wake);
                        }
                        return None;
                    }
                }
            }
            self.due = Some(now + Duration::from_secs(self.pane.start_delay_secs.into()));
        }
        let remaining = self.due.unwrap().saturating_duration_since(now);
        if remaining.is_zero() {
            Some(Ok(()))
        } else {
            self.status(
                format!("延迟启动 · 还剩 {} 秒", countdown(remaining)),
                events,
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Pane {
        Pane {
            id: "dependent".into(),
            depends_on: "upstream".into(),
            wait_timeout_secs: 3,
            start_delay_secs: 5,
            ..Pane::default()
        }
    }
    #[test]
    fn delay_begins_after_upstream_and_has_its_own_budget() {
        let mut q = Queue::default();
        q.push(sample(), false, "示例".into());
        let t = Instant::now();
        q.tick(t, |_| None);
        q.tick(t + Duration::from_secs(2), |_| Some(11));
        q.tick(t + Duration::from_secs(6), |_| Some(11));
        assert!(!q.is_empty());
        let events = q.tick(t + Duration::from_secs(7), |_| Some(11));
        assert!(
            matches!(events.last(),Some(Event::Complete(job,Ok(()))) if job.upstream==Some(11))
        );
        assert!(q.is_empty());
    }
    #[test]
    fn failed_changed_or_cancelled_upstream_never_releases_a_task() {
        for next in [None, Some(22)] {
            let mut q = Queue::default();
            q.push(sample(), false, "测试".into());
            q.tick(Instant::now(), |_| Some(11));
            let events = q.tick(Instant::now() + Duration::from_secs(6), |_| next);
            assert!(matches!(events.last(), Some(Event::Complete(_, Err(_)))));
        }
        let mut q = Queue::default();
        q.push(sample(), false, "测试".into());
        let events = q.tick(Instant::now() + Duration::from_secs(4), |_| None);
        assert!(matches!(events.last(),Some(Event::Complete(_,Err(e))) if e.contains("超时")));
        q.push(sample(), false, "测试".into());
        assert!(q.cancel("dependent"));
        assert!(q.tick(Instant::now(), |_| Some(11)).is_empty());
    }

    #[test]
    fn hidden_delays_sleep_until_due_and_visible_delays_keep_their_phase() {
        let mut q = Queue::default();
        q.push(sample(), false, "示例".into());
        let start = Instant::now();
        let sec = Duration::from_secs(1);
        q.tick(start, |_| Some(42));
        let due = start + 5 * sec;
        assert_eq!(q.next_wake(start, |_| false), Some(due));
        assert_eq!(q.next_wake(start, |_| true), Some(start + sec));
        let late = start + Duration::from_millis(1750);
        assert_eq!(q.next_wake(late, |_| true), Some(start + 2 * sec));
        assert!(matches!(
            q.tick(late, |_| Some(42)).first(),
            Some(Event::Status(_, s)) if s.contains("4 秒")
        ));
        let early = due - Duration::from_nanos(1);
        assert_eq!(q.next_wake(early, |_| true), Some(due));
        assert!(matches!(
            q.tick(early, |_| Some(42)).first(),
            Some(Event::Status(_, s)) if s.contains("1 秒")
        ));
        assert!(matches!(
            q.tick(due, |_| Some(42)).first(),
            Some(Event::Complete(_, Ok(())))
        ));
        assert_eq!(q.next_wake(due, |_| true), None);
    }

    #[test]
    fn early_timeout_cancellation_and_new_jobs_change_the_next_deadline() {
        let mut q = Queue::default();
        let delayed = Pane {
            id: "later".into(),
            start_delay_secs: 86400,
            ..Pane::default()
        };
        q.push(delayed, false, String::new());
        let due = q.jobs[0].due;
        q.push(sample(), false, "示例".into());
        let timeout = q.jobs[1].deadline;
        let t = Instant::now();
        q.tick(t, |_| None);
        assert_eq!(q.next_wake(t, |_| false), Some(timeout));
        assert!(q.cancel("dependent"));
        assert_eq!(q.next_wake(t, |_| false), due);
        q.push(sample(), false, "示例".into());
        let t = Instant::now();
        q.tick(t, |_| Some(17));
        assert_eq!(
            q.next_wake(t, |id| id == "dependent"),
            Some(t + Duration::from_secs(1))
        );
        assert_eq!(q.next_wake(t, |_| false), Some(t + Duration::from_secs(5)));
        assert!(q.cancel("later"));
        assert!(q.cancel("dependent"));
        assert_eq!(q.next_wake(t, |_| false), None);
    }

    #[test]
    fn http_result_wakes_once_then_uses_retry_or_earlier_timeout() {
        let (tx, rx) = mpsc::channel();
        let mut q = Queue::with_waker(move || {
            let _ = tx.send(());
        });
        // Invalid endpoints fail locally, without DNS or network access.
        for id in ["a", "b"] {
            q.push(
                Pane {
                    id: id.into(),
                    ready_url: "no-scheme".into(),
                    ..Pane::default()
                },
                false,
                String::new(),
            );
        }
        let t = Instant::now();
        q.tick(t, |_| None);
        assert_eq!(q.checks.len(), 1);
        assert_eq!(q.next_wake(t, |_| true), Some(q.jobs[0].deadline));
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
        q.tick(t, |_| None);
        let retry = t + Duration::from_millis(500);
        assert_eq!(q.next_wake(t, |_| true), Some(retry));
        let earlier = t + Duration::from_millis(125);
        q.jobs[0].deadline = earlier;
        assert_eq!(q.next_wake(t, |_| false), Some(earlier));
        assert!(matches!(
            q.tick(earlier, |_| None).first(),
            Some(Event::Complete(_, Err(err))) if err.contains("超时")
        ));
        assert_eq!(q.next_wake(earlier, |_| true), Some(retry));
        assert!(q.cancel("b"));
        assert!(q.checks.is_empty());
        assert_eq!(q.next_wake(earlier, |_| true), None);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn cancelling_one_waiter_keeps_the_configured_launch_order() {
        let mut q = Queue::default();
        for id in ["first", "second", "third"] {
            q.push(
                Pane {
                    id: id.into(),
                    ..Pane::default()
                },
                false,
                String::new(),
            );
        }
        assert!(q.cancel("first"));
        assert!(!q.cancel("absent"));
        let events = q.tick(Instant::now(), |_| None);
        let launched: Vec<_> = events
            .into_iter()
            .filter_map(|event| match event {
                Event::Complete(job, Ok(())) => Some(job.pane.id),
                _ => None,
            })
            .collect();
        assert_eq!(launched, ["second", "third"]);
    }

    #[test]
    fn timer_failure_releases_all_pending_requests() {
        let mut q = Queue::default();
        q.push(sample(), false, "示例".into());
        q.push(Pane::default(), true, String::new());
        let events: Vec<_> = q.timer_failed().collect();
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .all(|e| matches!(e, Event::Complete(_, Err(_))))
        );
        assert!(q.is_empty());
        assert_eq!(q.next_wake(Instant::now(), |_| true), None);
    }
}
