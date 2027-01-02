//! Opt-in monitoring. Job packets and process waits only post coalesced wakeups.
//! A single deadline queue dispatches slow probes to at most four shared workers.
//! The legacy path allocates none of these objects or threads.
use super::{Run, SharedRun};
use crate::config::{MonitorMode, Pane, clean_target, monitor_address};
use crate::{compact_job::Child, job_watch, monitor_exe, readiness};
use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, TcpStream};
use std::os::windows::io::OwnedHandle;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::thread;
use std::time::{Duration, Instant};

const RETRY: Duration = Duration::from_secs(2);
const RECONCILE: Duration = Duration::from_secs(30);
const MAX_WORKERS: usize = 4;

enum Event {
    Begin(u64, Weak<Mutex<Run>>),
    Changed(u64),
    Result(u64, Answer),
    Skipped,
    Cancel(u64),
}

struct Signal {
    id: u64,
    events: Arc<mpsc::Sender<Event>>,
    queued: AtomicBool,
}

impl Signal {
    fn wake(&self) {
        if !self.queued.swap(true, Ordering::AcqRel) {
            let _ = self.events.send(Event::Changed(self.id));
        }
    }
}

enum Query {
    Exe(Arc<monitor_exe::Search>, Vec<u32>, bool),
    Tcp(SocketAddr),
    Http(Arc<str>),
}

enum Answer {
    Found(Option<monitor_exe::Target>),
    Health(bool),
}

struct Probe {
    query: Query,
    owner: Weak<Signal>,
    events: Arc<mpsc::Sender<Event>>,
}

impl Probe {
    fn perform(self) {
        let Some(owner) = self.owner.upgrade() else {
            let _ = self.events.send(Event::Skipped);
            return;
        };
        let reply = match self.query {
            Query::Tcp(addr) => {
                Answer::Health(TcpStream::connect_timeout(&addr, Duration::from_secs(1)).is_ok())
            }
            Query::Http(url) => Answer::Health(readiness::healthy(&url)),
            Query::Exe(search, members, external) => {
                Answer::Found(search.find(&members, external, move || {
                    if let Some(signal) = self.owner.upgrade() {
                        signal.wake();
                    }
                }))
            }
        };
        let _ = owner.events.send(Event::Result(owner.id, reply));
    }
}

enum Next {
    Sleep(Option<Instant>),
    Check(Probe),
    End,
}

struct Slot {
    run: Weak<Mutex<Run>>,
    next: Option<Instant>,
    busy: bool,
    changed: bool,
}

// No thread per monitored pane. Drop the sender when the remaining tasks
// only need native notifications or a distant timer. Sleepers then exit.
struct Pool {
    queue: mpsc::Sender<Probe>,
    work: Arc<Mutex<mpsc::Receiver<Probe>>>,
    workers: usize,
}

impl Pool {
    fn new() -> Self {
        let (queue, work) = mpsc::channel();
        Self {
            queue,
            work: Arc::new(Mutex::new(work)),
            workers: 0,
        }
    }

    fn submit(&mut self, probe: Probe, busy: usize) -> bool {
        if busy >= self.workers && self.workers < MAX_WORKERS {
            let work = self.work.clone();
            if thread::Builder::new()
                .name("probe".into())
                .spawn(move || {
                    loop {
                        let item = work.lock().unwrap().recv();
                        let Ok(item) = item else { break };
                        item.perform();
                    }
                })
                .is_ok()
            {
                self.workers += 1;
            }
        }
        self.workers != 0 && self.queue.send(probe).is_ok()
    }
}

fn channel() -> io::Result<Arc<mpsc::Sender<Event>>> {
    static SHARED: Mutex<Weak<mpsc::Sender<Event>>> = Mutex::new(Weak::new());
    let mut shared = SHARED.lock().unwrap();
    if let Some(events) = shared.upgrade() {
        return Ok(events);
    }
    let (tx, rx) = mpsc::channel();
    let tx = Arc::new(tx);
    thread::Builder::new()
        .name("monitor".into())
        .spawn(move || dispatch(rx))?;
    *shared = Arc::downgrade(&tx);
    Ok(tx)
}

// No strong reference to any run while waiting. An old probe can never
// report to a replacement task, even if pane ID and PID were both reused.
fn dispatch(rx: mpsc::Receiver<Event>) {
    use mpsc::RecvTimeoutError::*;
    let mut tasks = HashMap::<u64, Slot>::new();
    let mut pool = None;
    let mut pending = 0usize;
    loop {
        let deadline = tasks
            .iter()
            .filter_map(|(&id, s)| Some((s.next?, id)))
            .min();
        let now = Instant::now();
        if pending == 0 && deadline.is_none_or(|(due, _)| due > now + Duration::from_secs(15)) {
            pool.take();
        }
        let event = match deadline {
            Some((due, _)) if due <= now => Err(Timeout),
            Some((due, _)) => rx.recv_timeout(due - now),
            None => rx.recv().map_err(|_| Disconnected),
        };
        let (id, answer) = match event {
            Err(Disconnected) => break,
            Err(Timeout) => (deadline.unwrap().1, None),
            Ok(Event::Begin(id, run)) => {
                tasks.insert(
                    id,
                    Slot {
                        run,
                        next: None,
                        busy: false,
                        changed: false,
                    },
                );
                (id, None)
            }
            Ok(Event::Changed(id)) => (id, None),
            Ok(Event::Result(id, result)) => {
                pending -= 1;
                (id, Some(result))
            }
            Ok(Event::Skipped) => {
                pending -= 1;
                continue;
            }
            Ok(Event::Cancel(id)) => {
                tasks.remove(&id);
                continue;
            }
        };
        let Some(slot) = tasks.get_mut(&id) else {
            continue;
        };
        if slot.busy && answer.is_none() {
            slot.changed = true;
            continue;
        }
        slot.busy = false;
        let next = slot.run.upgrade().map_or(Next::End, |run| {
            let mut state = run.lock().unwrap();
            let Some(mut watch) = state.monitor.take() else {
                return Next::End;
            };
            watch.signal.queued.store(false, Ordering::Release);
            let mut next = watch.step(&mut state, answer);
            // A child may have appeared between taking the member snapshot
            // and completing a search. Re-read the job without waiting a period.
            if std::mem::take(&mut slot.changed)
                && matches!(next, Next::Sleep(_))
                && matches!(watch.mode, Mode::Exe { target: None, .. })
            {
                next = Next::Sleep(Some(Instant::now()));
            }
            if matches!(next, Next::End) {
                // step has confirmed both launcher exit and an empty Job.
                state.job.take();
                state.pid = None;
                state.finish_if_drained();
            } else {
                state.monitor = Some(watch);
            }
            next
        });
        match next {
            Next::End => {
                tasks.remove(&id);
            }
            Next::Sleep(due) => slot.next = due,
            Next::Check(probe) => {
                if !pool.get_or_insert_with(Pool::new).submit(probe, pending) {
                    slot.next = Some(Instant::now() + RETRY);
                } else {
                    pending += 1;
                    slot.busy = true;
                    slot.next = None;
                }
            }
        }
    }
}

enum Mode {
    Tree,
    Exe {
        search: Arc<monitor_exe::Search>,
        full_path: bool,
        scan_at: Instant,
        target: Option<monitor_exe::Target>,
    },
    Tcp(SocketAddr),
    Http(Arc<str>),
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Starting,
    Ready,
    Unhealthy,
}

pub(super) struct Watch {
    signal: Arc<Signal>,
    subscription: Option<job_watch::Subscription>,
    root: u32,
    mode: Mode,
    phase: Phase,
    deadline: Instant,
    interval: Duration,
    probe_at: Instant,
    failures: u8,
    last_target: Option<io::Result<std::process::ExitStatus>>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.signal.events.send(Event::Cancel(self.signal.id));
    }
}

impl Watch {
    pub(super) fn new(
        pane: Option<&Pane>,
        child: &Child,
        job: &OwnedHandle,
        run: &SharedRun,
    ) -> io::Result<Option<Box<Self>>> {
        let Some(pane) = pane.filter(|p| p.monitor_mode != MonitorMode::Main) else {
            return Ok(None);
        };
        pane.validate_monitor().map_err(io::Error::other)?;
        let now = Instant::now();
        let mode = match pane.monitor_mode {
            MonitorMode::Main => unreachable!(),
            MonitorMode::Tree => Mode::Tree,
            MonitorMode::Exe => {
                let file = clean_target(&pane.monitor_target);
                Mode::Exe {
                    search: Arc::new(monitor_exe::Search::new(file, child)?),
                    full_path: std::path::Path::new(file).is_absolute(),
                    scan_at: now,
                    target: None,
                }
            }
            MonitorMode::Http => Mode::Http(Arc::from(pane.monitor_target.trim())),
            MonitorMode::Tcp => Mode::Tcp(monitor_address(&pane.monitor_target).unwrap()),
        };
        static SERIAL: AtomicU64 = AtomicU64::new(1);
        let id = SERIAL.fetch_add(1, Ordering::Relaxed);
        let signal = Arc::new(Signal {
            id,
            events: channel()?,
            queued: AtomicBool::new(false),
        });
        let wake = Arc::downgrade(&signal);
        let subscription = job_watch::subscribe(job, move || {
            if let Some(signal) = wake.upgrade() {
                signal.wake();
            }
        })?;
        let phase = if matches!(mode, Mode::Tree) {
            Phase::Ready
        } else {
            Phase::Starting
        };
        let watch = Box::new(Self {
            signal,
            subscription: Some(subscription),
            mode,
            phase,
            root: child.id(),
            failures: 0,
            last_target: None,
            deadline: now + Duration::from_secs(pane.monitor_timeout_secs.into()),
            interval: Duration::from_secs(pane.monitor_interval_secs.into()),
            probe_at: now,
        });
        watch
            .signal
            .events
            .send(Event::Begin(id, Arc::downgrade(run)))
            .map_err(|_| io::Error::other("监控队列不可用"))?;
        Ok(Some(watch))
    }

    pub(super) fn wake(&self) {
        self.signal.wake()
    }
    pub(super) fn state(&self) -> &'static str {
        match self.phase {
            Phase::Starting => "checking",
            Phase::Ready => "observing",
            Phase::Unhealthy => "unhealthy",
        }
    }
    pub(super) fn followed_pid(&self) -> Option<u32> {
        match &self.mode {
            Mode::Exe {
                target: Some(t), ..
            } => Some(t.pid()),
            _ => None,
        }
    }
    // Used as the stable identity of a ready dependency, not as a handle for
    // stopping a process. A tree may legitimately change representative PIDs.
    pub(super) fn ready_id(&self) -> Option<u32> {
        (self.phase == Phase::Ready).then(|| self.followed_pid().unwrap_or(self.root))
    }
    fn transition(&mut self, state: &mut Run, phase: Phase, message: &str) {
        if phase != self.phase {
            self.phase = phase;
            state.record("system", message);
            state.changed.notify_one();
        }
    }
    fn failed(&self, state: &mut Run) -> Next {
        state.exit = Some(Err(io::Error::other("监控目标不可用")));
        Next::End
    }
    fn check(&self, query: Query) -> Next {
        Next::Check(Probe {
            query,
            owner: Arc::downgrade(&self.signal),
            events: self.signal.events.clone(),
        })
    }

    fn step(&mut self, state: &mut Run, answer: Option<Answer>) -> Next {
        let now = Instant::now();
        let root_exited = state.exit.is_some();
        // A failed query is never proof that a job can be closed. Recheck
        // occasionally because Windows does not guarantee delivery of every packet.
        let owned = !root_exited
            || state
                .job
                .as_ref()
                .is_some_and(|job| job_watch::active(job).unwrap_or(true));
        if !owned {
            self.subscription.take();
            state.job.take();
        }
        let reconcile = (root_exited && owned).then_some(now + RECONCILE);
        if matches!(self.mode, Mode::Tree) {
            if !owned {
                return Next::End;
            }
            if root_exited {
                let pid = state
                    .job
                    .as_ref()
                    .and_then(|job| job_watch::members(job).ok())
                    .and_then(|members| members.into_iter().find(|p| *p != self.root));
                if pid != state.pid {
                    state.pid = pid;
                    state.changed.notify_one();
                }
            }
            return Next::Sleep(reconcile);
        }

        if let Mode::Exe { target, .. } = &mut self.mode {
            let searched = answer.is_some();
            if let Some(Answer::Found(Some(found))) = answer {
                let member = state.job.as_ref().is_some_and(|j| found.in_job(j));
                if (member || found.external()) && !found.exited() {
                    let message = if member {
                        "已跟踪任务内的目标程序。\n"
                    } else {
                        "已跟踪外部程序，仅观察。停止任务不会关闭外部程序。\n"
                    };
                    state.pid = Some(found.pid());
                    self.last_target = None;
                    *target = Some(found);
                    self.transition(state, Phase::Ready, message);
                    return Next::Sleep(reconcile);
                }
            }
            if let Some(process) = target {
                if !process.exited() {
                    return Next::Sleep(reconcile);
                }
                self.last_target = Some(process.status());
                *target = None;
                if owned {
                    state.pid = (!root_exited).then_some(self.root);
                    self.transition(
                        state,
                        Phase::Unhealthy,
                        "目标程序已退出，仍保留本任务中运行的进程。\n",
                    );
                }
            }
            if !owned && let Some(exit) = self.last_target.take() {
                state.exit = Some(exit);
                return Next::End;
            }
            if self.phase == Phase::Starting && now >= self.deadline && searched {
                self.transition(
                    state,
                    Phase::Unhealthy,
                    "等待目标程序超时，请检查程序名、路径和访问权限。\n",
                );
            }
            if self.phase == Phase::Unhealthy && !owned {
                return self.failed(state);
            }
            if !searched {
                let members = state
                    .job
                    .as_ref()
                    .and_then(|job| job_watch::members(job).ok())
                    .unwrap_or_default();
                let Mode::Exe {
                    search,
                    full_path,
                    scan_at,
                    ..
                } = &mut self.mode
                else {
                    unreachable!()
                };
                let scan = *full_path
                    && (now >= *scan_at || now >= self.deadline)
                    && self.phase == Phase::Starting;
                if scan {
                    *scan_at = now + RETRY;
                }
                let query = Query::Exe(search.clone(), members, scan);
                return self.check(query);
            }
            let due = if self.phase == Phase::Starting {
                (now + RETRY).min(self.deadline)
            } else {
                now + RECONCILE
            };
            return Next::Sleep(Some(due));
        }

        if let Some(Answer::Health(ok)) = answer {
            self.probe_at = now + self.interval;
            if ok {
                self.failures = 0;
                self.transition(state, Phase::Ready, "监控端点可用。\n");
            } else if self.phase == Phase::Ready {
                self.failures += 1;
                if self.failures >= 3 {
                    self.transition(state, Phase::Unhealthy, "监控端点连续 3 次检查失败。\n");
                }
            }
            if self.phase == Phase::Starting && now >= self.deadline {
                self.transition(state, Phase::Unhealthy, "等待监控端点就绪超时。\n");
            }
        }
        if self.phase == Phase::Unhealthy && !owned {
            return self.failed(state);
        }
        if now >= self.probe_at || (self.phase == Phase::Starting && now >= self.deadline) {
            let query = match &self.mode {
                Mode::Tcp(addr) => Query::Tcp(*addr),
                Mode::Http(url) => Query::Http(url.clone()),
                _ => unreachable!(),
            };
            return self.check(query);
        }
        let mut due = self.probe_at;
        if self.phase == Phase::Starting {
            due = due.min(self.deadline)
        }
        Next::Sleep(Some(reconcile.map_or(due, |t| t.min(due))))
    }
}
