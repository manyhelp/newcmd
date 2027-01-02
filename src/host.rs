//! One isolated Windows job and a bounded, incremental transcript per pane.
use crate::launch::Launch;
#[path = "monitor.rs"]
mod monitor;
use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::io::{self, Read, Write};
use std::mem::size_of_val;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
#[cfg(test)]
use std::process::Command;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};
use windows_sys::Win32::System::Threading::{
    CloseThreadpoolWait, CreateThreadpoolWait, PTP_CALLBACK_INSTANCE, PTP_WAIT, SetThreadpoolWait,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{PostMessageW, WM_APP};

pub const OUTPUT: u32 = WM_APP + 11;

// Only the first writer in a batch wakes the window. No polling when idle.
#[derive(Default)]
struct Notify {
    target: AtomicIsize,
    pending: AtomicBool,
    state_changed: AtomicBool,
}
impl Notify {
    fn notify_one(&self) {
        self.state_changed.store(true, Ordering::Release);
        self.output();
    }

    fn output(&self) {
        let window = self.target.load(Ordering::Acquire);
        if window != 0 && !self.pending.swap(true, Ordering::AcqRel) {
            // No data pointers cross threads. The view will read a locked snapshot.
            unsafe {
                if PostMessageW(window as _, OUTPUT, 0, 0) == 0 {
                    self.pending.store(false, Ordering::Release);
                }
            }
        }
    }
}
use windows_sys::Win32::System::JobObjects::{
    CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JobObjectExtendedLimitInformation, SetInformationJobObject,
};
pub(crate) const HISTORY_BYTES: usize = 128 * 1024;
pub(crate) const HISTORY_BLOCKS: usize = 2048;
const READ_SIZE: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct HistoryLimit(pub(crate) usize);

impl HistoryLimit {
    pub(crate) fn new(bytes: usize) -> Self {
        Self(bytes.clamp(32 * 1024, HISTORY_BYTES))
    }
}

impl Default for HistoryLimit {
    fn default() -> Self {
        Self(HISTORY_BYTES)
    }
}

pub struct Chunk {
    pub stream: &'static str,
    pub text: String,
}

// Keep the exact run (an ID can be reused) and both ends of the UI's
// acknowledged range. A live writer may append between a snapshot and the
// user's request for history. Never replay those still-unread writes twice.
pub struct Replay {
    run: SharedRun,
    cursor: u64,
    through: u64,
}

impl Replay {
    pub fn advance(&mut self, through: u64) {
        debug_assert!(through >= self.through);
        self.through = through;
    }

    pub fn read(self) -> Vec<Chunk> {
        let run = self.run.lock().unwrap();
        let oldest = run.log.cursor - run.log.blocks.len() as u64;
        if self.through <= oldest {
            // The next snapshot will reset the view. Keep its displayed
            // preview until then, without consuming any newer output.
            return Vec::new();
        }
        run.log.chunks(
            self.cursor.saturating_sub(oldest) as usize,
            (self.through - oldest) as usize,
        )
    }
}

pub struct Snapshot {
    pub id: String,
    pub can_input: bool,
    pub state: &'static str,
    pub pid: Option<u32>,
    pub code: Option<i32>,
    pub started: u64,
    pub cursor: u64,
    pub reset: bool,
    pub replay: Option<Replay>,
    pub chunks: Vec<Chunk>,
}

// Each pipe read still advances the 64-bit cursor. The retained byte ring is
// much smaller than 2^30 bytes, so distances within it are unambiguous even
// when the low 30 bits of a byte offset wrap. The other two bits tag the pipe.
#[derive(Clone, Copy)]
struct Span(u32);

impl Span {
    const OFFSET_MASK: u32 = u32::MAX >> 2;
    const STREAMS: [&'static str; 3] = ["out", "err", "system"];

    fn new(stream: &'static str, end: u32) -> Self {
        let tag = match stream {
            "out" => 0,
            "err" => 1,
            "system" => 2,
            _ => unreachable!("unknown transcript stream"),
        };
        Self((end << 2) | tag)
    }

    fn stream(self) -> &'static str {
        Self::STREAMS[(self.0 & 3) as usize]
    }

    fn same_stream(self, other: Self) -> bool {
        (self.0 ^ other.0) & 3 == 0
    }

    fn bytes_after(self, end: u32) -> usize {
        (end.wrapping_sub(self.0 >> 2) & Self::OFFSET_MASK) as usize
    }
}

const _: () = assert!(HISTORY_BYTES <= Span::OFFSET_MASK as usize);

#[derive(Default)]
struct Transcript {
    limit: HistoryLimit,
    cursor: u64,
    end: u32,
    data: VecDeque<u8>,
    blocks: VecDeque<Span>,
}

impl Transcript {
    fn evict_front(&mut self) {
        let old = self.blocks.pop_front().unwrap();
        let drop_bytes = self.data.len() - old.bytes_after(self.end);
        self.data.drain(..drop_bytes);
    }

    fn clear_through(&mut self, cursor: u64) {
        let oldest = self.cursor - self.blocks.len() as u64;
        if cursor <= oldest || cursor > self.cursor {
            return;
        }
        if cursor == self.cursor {
            // Drop both allocations without resetting the run's sequence.
            self.blocks = VecDeque::new();
            self.data = VecDeque::new();
            return;
        }
        // The reader may have received more data since the last UI update.
        // Cut once at the acknowledged block, keeping any unread suffix.
        let count = (cursor - oldest) as usize;
        let retained = self.blocks[count - 1].bytes_after(self.end);
        self.blocks.drain(..count);
        self.data.drain(..self.data.len() - retained);
        self.data.shrink_to(retained.next_power_of_two());
        self.blocks.shrink_to(self.blocks.len().next_power_of_two());
    }

    fn set_limit(&mut self, limit: HistoryLimit) {
        let previous = std::mem::replace(&mut self.limit, limit);
        if limit.0 >= previous.0 {
            return;
        }
        while self.data.len() > limit.0 && self.blocks.len() > 1 {
            self.evict_front();
        }
        // A single oversized write keeps its cursor and its last whole characters.
        if self.data.len() > limit.0 {
            let mut cut = self.data.len() - limit.0;
            while self.data[cut] & 0xc0 == 0x80 {
                cut += 1;
            }
            self.data.drain(..cut);
        }
        self.data.shrink_to(limit.0);
        self.blocks.shrink_to(self.blocks.len().next_power_of_two());
    }

    // A switch from bulk reads to short writes can leave the byte ring
    // mostly empty once the span limit starts evicting old reads. The reverse
    // leaves the span ring oversized. Keep at least 2x headroom after trimming
    // at 1/4 occupancy, so a steady stream won't keep resizing either ring.
    fn trim_spare<T>(ring: &mut VecDeque<T>, floor: usize) {
        if ring.capacity() > floor && ring.len() <= ring.capacity() / 4 {
            ring.shrink_to((ring.len() * 2).next_power_of_two().max(floor));
        }
    }

    fn compact_finished(&mut self) {
        // With both pipes drained the transcript can only be read or cleared.
        // Skip tiny savings, especially for frequent short-lived processes.
        if self.data.capacity() - self.data.len() >= 4096 {
            self.data.shrink_to_fit();
        }
        if self.blocks.capacity() - self.blocks.len() >= 256 {
            self.blocks.shrink_to_fit();
        }
    }

    fn append(&mut self, stream: &'static str, text: &str) {
        if text.is_empty() {
            return;
        }
        let limit = self.limit.0;
        let text = if text.len() > limit {
            &text[text.ceil_char_boundary(text.len() - limit)..]
        } else {
            text
        };
        self.cursor += 1;
        // Evict before extending so neither ring doubles at the high-water mark.
        while self.blocks.len() >= HISTORY_BLOCKS || self.data.len() + text.len() > limit {
            self.evict_front();
        }
        // A first read of e.g. 6 KiB would otherwise double to 192 KiB.
        // Grow only as output arrives and never reserve beyond the selected limit.
        let needed = self.data.len() + text.len();
        if needed > self.data.capacity() {
            self.data
                .reserve_exact(needed.next_power_of_two().max(8).min(limit) - self.data.len());
        }
        self.data.extend(text.as_bytes());
        self.end = self.end.wrapping_add(text.len() as u32);
        self.blocks.push_back(Span::new(stream, self.end));
        // A single large write evicted by the next byte is not evidence of
        // sustained small reads. Only trim bytes at the span count limit.
        if self.blocks.len() == HISTORY_BLOCKS {
            Self::trim_spare(&mut self.data, READ_SIZE);
        } else {
            Self::trim_spare(&mut self.blocks, 64);
        }
    }

    // The split between the two physical slices can fall inside a UTF-8
    // character. Reassemble the exact span before validating the string.
    fn extract(&self, start: usize, end: usize) -> String {
        let (head, tail) = self.data.as_slices();
        let mut bytes = Vec::with_capacity(end - start);
        if start < head.len() {
            bytes.extend_from_slice(&head[start..end.min(head.len())]);
        }
        if end > head.len() {
            bytes.extend_from_slice(&tail[start.saturating_sub(head.len())..end - head.len()]);
        }
        String::from_utf8(bytes).expect("transcript always contains whole UTF-8 writes")
    }

    // A reader sees only a few screenfuls while following the tail. Keep the
    // full history on the Rust side and replay it on scroll, filter or copy.
    fn tail_start(&self, cursor: u64) -> u64 {
        const PREVIEW_BYTES: usize = 8 * 1024;
        if self.data.len() <= PREVIEW_BYTES || cursor >= self.cursor {
            return cursor;
        }
        let mut offset = self.cursor;
        for i in (0..self.blocks.len()).rev() {
            offset -= 1;
            if offset <= cursor {
                return cursor;
            }
            if i == 0 || self.blocks[i - 1].bytes_after(self.end) >= PREVIEW_BYTES {
                return offset;
            }
        }
        cursor
    }

    fn delta(&self, cursor: u64) -> (bool, Vec<Chunk>) {
        let oldest = self.cursor - self.blocks.len() as u64;
        let reset = cursor < oldest || cursor > self.cursor;
        let offset = if reset { 0 } else { (cursor - oldest) as usize };
        (reset, self.chunks(offset, self.blocks.len()))
    }

    fn chunks(&self, offset: usize, through: usize) -> Vec<Chunk> {
        if offset >= through {
            return Vec::new();
        }
        // Consecutive writes on one stream coalesce into one chunk.
        let mut chunks = Vec::with_capacity(1);
        let mut start = if offset == 0 {
            0
        } else {
            self.data.len() - self.blocks[offset - 1].bytes_after(self.end)
        };
        let mut spans = self.blocks.range(offset..through).peekable();
        while let Some(block) = spans.next() {
            if spans.peek().is_some_and(|next| next.same_stream(*block)) {
                continue;
            }
            let end = self.data.len() - block.bytes_after(self.end);
            chunks.push(Chunk {
                stream: block.stream(),
                text: self.extract(start, end),
            });
            start = end;
        }
        chunks
    }
}

// No writer thread or message queue for scripts that never accept user input.
enum Input {
    Idle(std::fs::File),
    Ready(SyncSender<String>),
}

struct Run {
    state: &'static str,
    pid: Option<u32>,
    code: Option<i32>,
    started: u64,
    log: Transcript,
    changed: Arc<Notify>,
    visible: bool,
    job: Option<OwnedHandle>,
    monitor: Option<Box<monitor::Watch>>,
    input: Option<Input>,
    readers: u8,
    exit: Option<io::Result<ExitStatus>>,
}

impl Run {
    fn new(previous_cursor: u64, changed: Arc<Notify>) -> Self {
        Self {
            changed,
            visible: true,
            state: "running",
            pid: None,
            code: None,
            started: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            // Reserve one cursor value to force a reset on restart, even before the first output.
            log: Transcript {
                cursor: previous_cursor + 1,
                ..Transcript::default()
            },
            job: None,
            monitor: None,
            input: None,
            readers: 2,
            exit: None,
        }
    }

    fn record(&mut self, stream: &'static str, text: &str) {
        if text.is_empty() {
            return;
        }
        self.log.append(stream, text);
        // Skip the contended atomic exchange on every subsequent write in a
        // burst. The consumer clears pending *before* taking this run's lock,
        // so an already scheduled snapshot either includes this write or a
        // later writer sees the clear. Lifecycle events always use notify_one.
        if self.visible && !self.changed.pending.load(Ordering::Relaxed) {
            self.changed.output();
        }
    }

    fn active(&self) -> bool {
        matches!(self.state, "running" | "stopping")
    }

    // The process and the two pipes can signal in any order. Publish the
    // terminal state only once all output (including a partial line) is in.
    fn finish_if_drained(&mut self) {
        if self.readers != 0 || self.monitor.is_some() {
            return;
        }
        let Some(status) = self.exit.take() else {
            return;
        };
        self.log.compact_finished();
        self.pid = None;
        self.code = status.as_ref().ok().and_then(|s| s.code());
        self.state = if self.state == "stopping" {
            "stopped"
        } else if status.is_ok_and(|s| s.success()) {
            "exited"
        } else {
            "failed"
        };
        self.changed.notify_one();
    }

    fn stop(&mut self) {
        if self.state == "running" {
            self.state = "stopping";
            self.input.take();
            self.monitor.take();
            // Non-inheritable and never cloned. Closing the last handle stops only this job.
            self.job.take();
            self.finish_if_drained();
            self.changed.notify_one();
        }
    }
}

type SharedRun = Arc<Mutex<Run>>;

#[derive(Default)]
struct Registry {
    closing: bool,
    history_limit: HistoryLimit,
    runs: HashMap<String, SharedRun>,
}

#[derive(Default)]
pub struct Host {
    registry: Mutex<Registry>,
    changed: Arc<Notify>,
}

/// A registered run can be stopped even before process creation. No lock
/// is held while the worker creates pipes or spawns the suspended child.
pub(crate) struct RegisteredRun(SharedRun);

impl RegisteredRun {
    #[cfg(test)]
    pub fn start(self, command: impl Into<Launch>) -> Result<(), String> {
        self.start_task(command.into(), None)
    }

    pub fn start_task(
        self,
        command: Launch,
        pane: Option<&crate::config::Pane>,
    ) -> Result<(), String> {
        let run = self.0;
        launch(command, run.clone(), pane).map_err(|err| {
            let mut run = run.lock().unwrap();
            let message = format!("启动失败：{err}");
            run.state = if run.state == "stopping" {
                "stopped"
            } else {
                "failed"
            };
            run.pid = None;
            run.record("system", &format!("{message}\n"));
            run.changed.notify_one();
            message
        })
    }
}

impl Host {
    pub fn set_history_limit(&self, bytes: usize) {
        let mut registry = self.registry.lock().unwrap();
        let limit = HistoryLimit::new(bytes);
        if registry.history_limit != limit {
            registry.history_limit = limit;
            for run in registry.runs.values() {
                run.lock().unwrap().log.set_limit(limit);
            }
        }
    }

    #[cfg(test)]
    pub fn start(&self, id: String, command: impl Into<Launch>) -> Result<(), String> {
        self.register(id)?.start(command)
    }

    pub fn register(&self, id: String) -> Result<RegisteredRun, String> {
        // Reserve the ID, then release the registry before any process or pipe operations.
        let run = {
            let mut registry = self.registry.lock().unwrap();
            if registry.closing {
                return Err("程序正在退出".into());
            }
            let mut previous_cursor = 0;
            if let Some(previous) = registry.runs.get(&id) {
                let previous = previous.lock().unwrap();
                if previous.active() {
                    return Err("该窗格已有进程运行或正在停止".into());
                }
                previous_cursor = previous.log.cursor;
            }
            let mut new_run = Run::new(previous_cursor, self.changed.clone());
            new_run.log.limit = registry.history_limit;
            let run = Arc::new(Mutex::new(new_run));
            registry.runs.insert(id, run.clone());
            run
        };
        Ok(RegisteredRun(run))
    }

    fn lookup(&self, id: &str) -> Option<SharedRun> {
        self.registry.lock().unwrap().runs.get(id).cloned()
    }

    pub fn clear_through(&self, id: &str, cursor: u64) {
        if let Some(run) = self.lookup(id) {
            run.lock().unwrap().log.clear_through(cursor);
        }
    }

    pub fn stop(&self, id: &str) -> Result<(), String> {
        if let Some(run) = self.lookup(id) {
            run.lock().unwrap().stop();
        }
        Ok(())
    }

    pub fn input(&self, id: &str, mut text: String) -> Result<(), String> {
        if text.len() > 64 * 1024 {
            return Err("每次最多输入 64 KiB".into());
        }
        text.push('\n');
        let run = self.lookup(id).ok_or("该窗格尚未启动")?;
        let mut state = run.lock().unwrap();
        if matches!(state.input, Some(Input::Idle(_))) {
            let Some(Input::Idle(mut stdin)) = state.input.take() else {
                unreachable!()
            };
            let (sender, receiver) = mpsc::sync_channel::<String>(16);
            let writer_run = run.clone();
            thread::Builder::new()
                .spawn(move || {
                    for line in receiver {
                        if let Err(err) =
                            stdin.write_all(line.as_bytes()).and_then(|_| stdin.flush())
                        {
                            let mut state = writer_run.lock().unwrap();
                            if state.state == "running" {
                                state.record("system", &format!("输入已关闭：{err}\n"));
                            }
                            break;
                        }
                    }
                })
                .map_err(|e| format!("无法建立输入通道：{e}"))?;
            state.input = Some(Input::Ready(sender));
        }
        let Some(Input::Ready(sender)) = &state.input else {
            return Err("进程当前无法接收输入".into());
        };
        sender.try_send(text).map_err(|err| match err {
            mpsc::TrySendError::Full(_) => "输入队列已满，请稍后再试".into(),
            mpsc::TrySendError::Disconnected(_) => "进程输入已关闭".into(),
        })
    }

    pub fn listen(&self, window: isize) {
        self.changed.target.store(window, Ordering::Release);
    }

    #[cfg(test)]
    pub(crate) fn record_for_test(&self, id: &str, stream: &'static str, text: &str) {
        let mut registry = self.registry.lock().unwrap();
        let run = registry
            .runs
            .entry(id.into())
            .or_insert_with(|| Arc::new(Mutex::new(Run::new(0, self.changed.clone()))));
        run.lock().unwrap().record(stream, text);
    }

    #[cfg(test)]
    fn snapshots(
        &self,
        cursors: &HashMap<String, u64>,
        visible: Option<&[&str]>,
        compact: &[&str],
    ) -> Vec<Snapshot> {
        self.changes(
            true,
            visible,
            |id| cursors.get(id).copied().unwrap_or(0),
            compact,
        )
    }

    // Output notifications use at most the four active view IDs. A lifecycle
    // event (even on a hidden tab) upgrades the batch to a full status scan.
    // Reset pending first: a producer racing the scan will wake us again.
    pub fn changes(
        &self,
        full: bool,
        visible: Option<&[&str]>,
        cursor_for: impl Fn(&str) -> u64,
        compact: &[&str],
    ) -> Vec<Snapshot> {
        self.changed.pending.store(false, Ordering::Release);
        let changed = self.changed.state_changed.swap(false, Ordering::AcqRel);
        let runs: Vec<_> = {
            let registry = self.registry.lock().unwrap();
            if let Some(ids) = visible.filter(|_| !changed && !full) {
                ids.iter()
                    .filter_map(|id| {
                        registry
                            .runs
                            .get(*id)
                            .map(|run| ((*id).to_owned(), run.clone()))
                    })
                    .collect()
            } else {
                registry
                    .runs
                    .iter()
                    .map(|(id, run)| (id.clone(), run.clone()))
                    .collect()
            }
        };
        runs.into_iter()
            .map(|(id, shared)| {
                let mut run = shared.lock().unwrap();
                run.visible = visible.is_none_or(|ids| ids.contains(&id.as_str()));
                let cursor = cursor_for(&id);
                let start = if run.visible && compact.contains(&id.as_str()) {
                    run.log.tail_start(cursor)
                } else {
                    cursor
                };
                let (reset, chunks) = if run.visible {
                    run.log.delta(start)
                } else {
                    (false, Vec::new())
                };
                Snapshot {
                    id,
                    can_input: run.state == "running" && run.input.is_some(),
                    state: run.monitor.as_ref().map_or(run.state, |m| m.state()),
                    pid: run.pid,
                    code: run.code,
                    started: run.started,
                    cursor: run.log.cursor,
                    reset: reset || start != cursor,
                    replay: (start != cursor).then(|| Replay {
                        run: shared.clone(),
                        cursor,
                        through: run.log.cursor,
                    }),
                    chunks,
                }
            })
            .collect()
    }

    pub fn running_pid(&self, id: &str) -> Option<u32> {
        let run = self.lookup(id)?;
        let run = run.lock().unwrap();
        if run.state != "running" {
            None
        } else if let Some(monitor) = &run.monitor {
            monitor.ready_id()
        } else if run.exit.is_none() {
            run.pid
        } else {
            None
        }
    }

    pub fn active(&self, id: &str) -> bool {
        self.lookup(id)
            .is_some_and(|run| run.lock().unwrap().active())
    }

    pub fn remove(&self, id: &str) {
        let mut registry = self.registry.lock().unwrap();
        if registry
            .runs
            .get(id)
            .is_some_and(|run| !run.lock().unwrap().active())
        {
            registry.runs.remove(id);
        }
    }

    pub fn shutdown(&self) {
        let mut registry = self.registry.lock().unwrap();
        registry.closing = true;
        for run in registry.runs.values() {
            run.lock().unwrap().stop();
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn create_job() -> io::Result<OwnedHandle> {
    let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    // SAFETY: Windows returns a new, unnamed and non-inheritable kernel handle.
    let raw = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
    if raw.is_null() {
        return Err(io::Error::last_os_error());
    }
    let job = unsafe { OwnedHandle::from_raw_handle(raw) };
    // SAFETY: the info class, pointer and byte size all match the initialized struct.
    let success = unsafe {
        SetInformationJobObject(
            job.as_raw_handle(),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&limits).cast(),
            size_of_val(&limits) as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(job)
}

fn launch(command: Launch, run: SharedRun, pane: Option<&crate::config::Pane>) -> io::Result<()> {
    let job = create_job()?;
    let native = !command.kind.is_python();
    let mut child = crate::compact_job::spawn(command, &job)?;
    // From now on, any failure drops the local job handle and closes all child pipes.
    spawn_reader(child.stdout.take().unwrap(), "out", run.clone(), native)?;
    spawn_reader(child.stderr.take().unwrap(), "err", run.clone(), native)?;
    let stdin = child.stdin.take().unwrap();
    let mut state = run.lock().unwrap();
    if state.state == "stopping" {
        return Err(io::Error::other("启动已取消"));
    }
    let pid = child.id();
    let watch = monitor::Watch::new(pane, &child, &job, &run)?;
    // The run lock prevents even an immediate exit racing publication.
    resume_monitored(child, run.clone())?;
    state.job = Some(job);
    state.input = Some(Input::Idle(stdin));
    state.pid = Some(pid);
    state.monitor = watch;
    state.changed.notify_one();
    Ok(())
}

// A one-shot Windows process wait replaces a blocked thread for every task.
// It always runs to completion: stop and shutdown close the Job, which also
// signals the process. No caller cancels or closes the wait from another thread.
struct ExitWait {
    child: crate::compact_job::Child,
    run: SharedRun,
}

fn resume_monitored(child: crate::compact_job::Child, run: SharedRun) -> io::Result<()> {
    let ctx = Box::into_raw(Box::new(ExitWait { child, run }));
    // SAFETY: The wait is initially unarmed. We own ctx exclusively until
    // SetThreadpoolWait. On either setup error, destroy the suspended child.
    unsafe {
        let wait = CreateThreadpoolWait(Some(on_exit), ctx.cast(), std::ptr::null());
        if wait == 0 {
            let error = io::Error::last_os_error();
            drop(Box::from_raw(ctx));
            return Err(error);
        }
        if let Err(error) = (*ctx).child.resume() {
            CloseThreadpoolWait(wait);
            drop(Box::from_raw(ctx));
            return Err(error);
        }
        let process = (*ctx).child.as_raw_handle();
        SetThreadpoolWait(wait, process, std::ptr::null());
    }
    Ok(())
}

unsafe extern "system" fn on_exit(
    _: PTP_CALLBACK_INSTANCE,
    context: *mut std::ffi::c_void,
    wait: PTP_WAIT,
    _: u32,
) {
    // SAFETY: armed exactly once with no timeout. The wait is no longer
    // pending; its memory is released by Windows when this callback returns.
    let mut ctx = unsafe {
        CloseThreadpoolWait(wait);
        Box::from_raw(context.cast::<ExitWait>())
    };
    let status = ctx.child.wait();
    let mut state = ctx.run.lock().unwrap_or_else(|e| e.into_inner());
    state.input.take();
    state.exit = Some(status);
    if let Some(watch) = &state.monitor {
        let pid = watch.followed_pid();
        watch.wake();
        state.pid = pid;
        state.changed.notify_one();
    } else {
        // Legacy mode: release the job even if descendants still own pipes.
        state.job.take();
    }
    state.finish_if_drained();
}

fn spawn_reader(
    mut pipe: impl Read + Send + 'static,
    stream: &'static str,
    run: SharedRun,
    native: bool,
) -> io::Result<()> {
    thread::Builder::new().spawn(move || {
        let mut decoder = crate::encoding::Decoder::new(native);
        let mut buffer = [0; READ_SIZE];
        let mut filled = 0;
        loop {
            let read = match pipe.read(&mut buffer[filled..]) {
                Ok(n) => n,
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => {
                    let mut state = run.lock().unwrap();
                    if filled != 0 {
                        state.record(stream, &decoder.read(&buffer[..filled], true).0);
                    }
                    state.record("system", &format!("读取输出失败：{err}\n"));
                    break;
                }
            };
            filled += read;
            // Emit partial lines (including input prompts) immediately, except a UTF-8
            // character split between two reads. Invalid bytes are replaced, never fatal.
            let (text, consumed) = decoder.read(&buffer[..filled], read == 0);
            if !text.is_empty() {
                run.lock().unwrap().record(stream, &text);
            }
            if read == 0 {
                break;
            }
            if consumed < filled {
                buffer.copy_within(consumed..filled, 0);
            }
            filled -= consumed;
        }
        let mut state = run.lock().unwrap();
        state.readers -= 1;
        state.finish_if_drained();
    })?;
    Ok(())
}

pub(crate) fn decode(bytes: &[u8], eof: bool) -> (Cow<'_, str>, usize) {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return (Cow::Borrowed(text), bytes.len());
    }
    let mut text = String::with_capacity(bytes.len());
    let mut rest = bytes;
    loop {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                text.push_str(valid);
                return (Cow::Owned(text), bytes.len());
            }
            Err(err) => {
                let (valid, invalid) = rest.split_at(err.valid_up_to());
                text.push_str(std::str::from_utf8(valid).unwrap());
                match err.error_len() {
                    Some(len) => rest = &invalid[len..],
                    None if !eof => return (Cow::Owned(text), bytes.len() - invalid.len()),
                    None => rest = &[],
                }
                text.push('\u{FFFD}');
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    fn python(script: &str) -> Command {
        let mut command = Command::new(
            std::env::var_os("NEWCMD_TEST_PYTHON").unwrap_or_else(|| "python.exe".into()),
        );
        command.args(["-I", "-S", "-u", "-X", "utf8", "-c", script]);
        command
    }

    fn until(mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready() {
            assert!(Instant::now() < deadline, "process state did not settle");
            thread::sleep(Duration::from_millis(15));
        }
    }

    fn snapshot(host: &Host) -> Snapshot {
        host.snapshots(&HashMap::new(), None, &[]).pop().unwrap()
    }

    #[test]
    fn monitored_child_keeps_output_and_its_own_exit_code() {
        use crate::config::{MonitorMode, Pane};
        let host = Host::default();
        let pane = Pane {
            monitor_mode: MonitorMode::Exe,
            monitor_target: "python.exe".into(),
            ..Pane::default()
        };
        let command = python(
            r#"import sys,subprocess
subprocess.Popen([sys.executable, '-I', '-S', '-c', "import time;time.sleep(3);print('last child line');exit_code=7;raise SystemExit(exit_code)"])"#,
        );
        host.register("child".into())
            .unwrap()
            .start_task(command.into(), Some(&pane))
            .unwrap();
        until(|| host.running_pid("child").is_some() && !snapshot(&host).can_input);
        assert!(host.active("child"));
        until(|| !host.active("child"));
        let result = snapshot(&host);
        assert_eq!(result.state, "failed");
        assert_eq!(result.code, Some(7));
        assert!(
            result
                .chunks
                .iter()
                .any(|c| c.text.contains("last child line"))
        );
    }

    #[test]
    fn visible_output_skips_hidden_locks_but_status_wakes_every_tab() {
        let host = Host::default();
        for id in ["shown", "hidden"] {
            let run = Run::new(0, host.changed.clone());
            host.registry
                .lock()
                .unwrap()
                .runs
                .insert(id.into(), Arc::new(Mutex::new(run)));
        }
        let snapshot = |full| host.changes(full, Some(&["shown"]), |_| 0, &[]);
        assert_eq!(snapshot(true).len(), 2);
        let hidden = host.lookup("hidden").unwrap();
        hidden.lock().unwrap().record("out", "quiet");
        host.lookup("shown")
            .unwrap()
            .lock()
            .unwrap()
            .record("out", "visible");
        let one = snapshot(false);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].id, "shown");
        hidden.lock().unwrap().stop();
        let all = snapshot(false);
        assert_eq!(all.len(), 2);
        let hidden = all.iter().find(|s| s.id == "hidden").unwrap();
        assert_eq!(hidden.state, "stopping");
        assert!(hidden.chunks.is_empty());
        assert_eq!(snapshot(false).len(), 1);
    }

    #[test]
    fn hidden_sessions_keep_history_without_transferring_it() {
        let host = Host::default();
        host.start("hidden".into(), python("print('retained')"))
            .unwrap();
        until(|| !host.active("hidden"));
        let hidden = host
            .snapshots(&HashMap::new(), Some(&[]), &[])
            .pop()
            .unwrap();
        assert!(hidden.chunks.is_empty());
        assert_eq!(hidden.state, "exited");
        let shown = host
            .snapshots(&HashMap::new(), Some(&["hidden"]), &[])
            .pop()
            .unwrap();
        assert!(shown.reset);
        assert_eq!(shown.chunks[0].text.trim(), "retained");
    }

    #[test]
    fn replay_is_bound_to_the_original_run_and_never_skips_live_writes() {
        let host = Host::default();
        let mut run = Run::new(0, host.changed.clone());
        run.record("out", "discard\n");
        let clear = run.log.cursor;
        run.record("err", "retained\n");
        for _ in 0..5 {
            run.record("out", &"abc\n".repeat(2048));
        }
        let shared = Arc::new(Mutex::new(run));
        host.registry
            .lock()
            .unwrap()
            .runs
            .insert("a".into(), shared.clone());
        let read = || {
            host.changes(true, Some(&["a"]), |_| clear, &["a"])
                .pop()
                .unwrap()
        };
        let live = read();
        assert_eq!(live.state, "running");
        assert_eq!(live.chunks[0].text.len(), READ_SIZE);
        let live_history = live.replay.unwrap();
        shared.lock().unwrap().record("out", "later\n");
        let full = live_history.read();
        assert_eq!(full[0].text, "retained\n");
        assert_eq!(full[1].text.len(), 5 * READ_SIZE);
        let delta = host.changes(false, Some(&["a"]), |_| live.cursor, &[]);
        assert_eq!(delta[0].chunks[0].text, "later\n");
        {
            let mut run = shared.lock().unwrap();
            run.state = "exited";
            run.readers = 0;
        }
        let snap = read();
        assert!(snap.reset);
        assert_eq!(snap.chunks.len(), 1);
        assert_eq!(snap.chunks[0].text.len(), READ_SIZE + 6);
        host.remove("a");
        host.record_for_test("a", "out", "replacement");
        let full = snap.replay.unwrap().read();
        assert_eq!(full[0].text, "retained\n");
        assert_eq!(full[1].text.len(), 5 * READ_SIZE + 6);
        assert!(full[1].text.ends_with("later\n"));
    }

    #[test]
    fn live_replay_is_clipped_to_retained_acknowledged_blocks() {
        let host = Host::default();
        for _ in 0..4 {
            host.record_for_test("a", "out", &"a".repeat(READ_SIZE));
        }
        host.set_history_limit(32 * 1024);
        let preview = || {
            host.changes(true, Some(&["a"]), |_| 0, &["a"])
                .pop()
                .unwrap()
        };
        let partial = preview();
        let expired = preview();
        host.record_for_test("a", "out", &"b".repeat(READ_SIZE));
        let full = partial.replay.unwrap().read();
        assert_eq!(full[0].text, "a".repeat(3 * READ_SIZE));
        for _ in 0..4 {
            host.record_for_test("a", "out", &"c".repeat(READ_SIZE));
        }
        assert!(expired.replay.unwrap().read().is_empty());
        let next = host.changes(false, Some(&["a"]), |_| expired.cursor, &[]);
        assert!(next[0].reset);
        assert_eq!(next[0].chunks[0].text, "c".repeat(4 * READ_SIZE));
    }

    #[test]
    fn compact_tail_is_reversible_and_respects_the_clear_cursor() {
        let mut log = Transcript::default();
        log.append("out", "before clear");
        let clear = log.cursor;
        log.append("err", "retained message");
        for _ in 0..8 {
            log.append("out", &"中".repeat(1024));
        }
        let preview = log.tail_start(clear);
        assert!(preview > clear);
        assert!(log.delta(preview).1.iter().all(|c| c.stream == "out"));
        assert_eq!(log.delta(clear).1[0].text, "retained message");
        assert_eq!(log.tail_start(log.cursor - 1), log.cursor - 1);
    }

    #[test]
    fn utf8_handles_split_characters_and_invalid_bytes() {
        let sample = "日志😊\r更新";
        for split in 0..sample.len() {
            let (prefix, consumed) = decode(&sample.as_bytes()[..split], false);
            let mut prefix = prefix.into_owned();
            prefix.push_str(&decode(&sample.as_bytes()[consumed..], true).0);
            assert_eq!(prefix, sample);
        }
        assert_eq!(decode(b"a\xff\xe6", false), ("a�".into(), 2));
        assert_eq!(decode(b"\xe6", true), ("�".into(), 1));
        assert!(matches!(
            decode(sample.as_bytes(), false).0,
            Cow::Borrowed(_)
        ));
    }

    #[test]
    fn live_history_limit_applies_to_old_and_new_runs() {
        let host = Host::default();
        let run = Arc::new(Mutex::new(Run::new(0, host.changed.clone())));
        host.registry
            .lock()
            .unwrap()
            .runs
            .insert("old".into(), run.clone());
        let full = format!("{}末尾", "🙂".repeat(48000));
        run.lock().unwrap().record("out", &full);
        assert_eq!(run.lock().unwrap().log.data.capacity(), HISTORY_BYTES);
        let small = 32 * 1024;
        host.set_history_limit(small);
        {
            let mut r = run.lock().unwrap();
            assert!(r.log.data.capacity() <= small);
            let tail = &r.log.delta(0).1[0].text;
            assert!(tail.len() <= small && tail.len() >= small - 3 && full.ends_with(tail));
            let cursor = r.log.cursor;
            r.record("err", &full);
            let (reset, chunks) = r.log.delta(cursor);
            assert!(!reset);
            assert_eq!(chunks[0].stream, "err");
            assert_eq!(&chunks[0].text, tail);
            assert!(r.log.data.capacity() <= small);
        }
        host.start("later".into(), python("print('x' * 90000)"))
            .unwrap();
        until(|| !host.active("later"));
        let later = host.lookup("later").unwrap();
        let r = later.lock().unwrap();
        assert_eq!(r.log.limit.0, small);
        assert!(!r.log.data.is_empty() && r.log.data.capacity() <= small);
    }

    #[test]
    fn packed_offsets_survive_both_wraps_and_eviction() {
        assert_eq!(std::mem::size_of::<Span>(), 4);
        for end in [Span::OFFSET_MASK - 6, u32::MAX - 6] {
            let mut log = Transcript {
                end,
                cursor: u32::MAX as u64,
                limit: HistoryLimit::new(32 * 1024),
                ..Transcript::default()
            };
            let initial = log.cursor;
            log.append("system", "启动");
            log.append("out", "你好");
            log.append("out", "🌱");
            log.append("err", "提示");
            let (reset, chunks) = log.delta(initial);
            assert!(!reset);
            assert_eq!(chunks.len(), 3);
            assert_eq!(
                (chunks[0].stream, chunks[0].text.as_str()),
                ("system", "启动")
            );
            assert_eq!(
                (chunks[1].stream, chunks[1].text.as_str()),
                ("out", "你好🌱")
            );
            assert_eq!((chunks[2].stream, chunks[2].text.as_str()), ("err", "提示"));
            assert_eq!(log.delta(initial + 2).1[0].text, "🌱");
            log.append("out", &"a".repeat(8192));
            assert_eq!(log.tail_start(initial), initial + 4);
            log.append("out", &"b".repeat(24576 - 16));
            assert_eq!(log.data.len(), 32 * 1024);
            assert!(log.delta(initial).0);
            assert_eq!(log.delta(initial + 1).1[0].text, "你好🌱");
            log.clear_through(initial + 2);
            assert_eq!(log.data.len(), 32 * 1024 - 6);
            assert_eq!(log.delta(initial + 2).1[0].text, "🌱");
        }
    }

    #[test]
    fn clear_reclaims_capacity_without_losing_unseen_output() {
        let host = Host::default();
        let run = Arc::new(Mutex::new(Run::new(0, host.changed.clone())));
        host.registry
            .lock()
            .unwrap()
            .runs
            .insert("demo".into(), run.clone());
        {
            let mut r = run.lock().unwrap();
            let payload = "x".repeat(HISTORY_BYTES / HISTORY_BLOCKS);
            for _ in 0..HISTORY_BLOCKS {
                r.record("out", &payload);
            }
        }
        let visible = snapshot(&host).cursor;
        {
            let mut r = run.lock().unwrap();
            r.record("err", "迟到的输出");
            r.record("out", "下一行");
        }
        host.clear_through("demo", visible);
        host.clear_through("demo", visible);
        host.clear_through("demo", u64::MAX);
        let next = {
            let r = run.lock().unwrap();
            assert_eq!(r.log.cursor, visible + 2);
            assert_eq!(r.log.blocks.len(), 2);
            assert!(r.log.data.capacity() <= READ_SIZE);
            assert!(r.log.blocks.capacity() <= 4);
            let (reset, chunks) = r.log.delta(visible);
            assert!(!reset);
            assert_eq!(chunks.len(), 2);
            assert_eq!(chunks[0].text, "迟到的输出");
            assert_eq!(chunks[1].text, "下一行");
            assert!(r.log.delta(visible - 1).0);
            r.log.cursor
        };
        host.clear_through("demo", next);
        {
            let mut r = run.lock().unwrap();
            assert_eq!(r.log.data.capacity(), 0);
            assert_eq!(r.log.blocks.capacity(), 0);
            assert_eq!(r.log.cursor, next);
            assert!(r.log.delta(visible).0);
            assert!(!r.log.delta(next).0);
            r.record("system", "重新输出");
            assert_eq!(r.log.delta(next).1[0].text, "重新输出");
        }
        let mut restarted = Run::new(next + 1, host.changed.clone());
        restarted.record("out", "new run");
        *run.lock().unwrap() = restarted;
        host.clear_through("demo", next + 1);
        assert_eq!(snapshot(&host).chunks[0].text, "new run");
    }

    #[test]
    fn transcript_limits_both_large_chunks_and_many_tiny_writes() {
        let mut log = Transcript::default();
        for _ in 0..64 {
            log.append("out", &"x".repeat(READ_SIZE));
        }
        assert_eq!(log.data.len(), HISTORY_BYTES);
        assert!(log.delta(1).0);
        let cursor = log.cursor;
        log.append("err", "fault");
        let (reset, delta) = log.delta(cursor);
        assert!(!reset);
        assert_eq!(delta[0].text, "fault");
        assert!(log.delta(log.cursor).1.is_empty());
        for _ in 0..HISTORY_BLOCKS * 2 {
            log.append("out", ".");
        }
        assert_eq!(log.blocks.len(), HISTORY_BLOCKS);
        assert!(log.delta(cursor).0);
    }

    #[test]
    fn transcript_adapts_both_rings_without_changing_history() {
        let bulk = "x".repeat(READ_SIZE);
        for limit in [32, 64, 128].map(|kib| kib * 1024) {
            let mut log = Transcript {
                limit: HistoryLimit::new(limit),
                ..Transcript::default()
            };
            for _ in 0..limit / READ_SIZE {
                log.append("out", &bulk);
            }
            assert_eq!(log.data.capacity(), limit);
            let cursor = log.cursor;
            for _ in 0..HISTORY_BLOCKS / 2 {
                log.append("out", ".");
                log.append("err", "中");
            }
            assert_eq!(log.blocks.capacity(), HISTORY_BLOCKS);
            assert_eq!(log.data.capacity(), READ_SIZE);
            assert!(log.delta(cursor - 1).0);
            let (reset, history) = log.delta(cursor);
            assert!(!reset);
            assert_eq!(history.len(), HISTORY_BLOCKS);
            for pair in history.as_chunks::<2>().0 {
                assert_eq!((pair[0].stream, pair[0].text.as_str()), ("out", "."));
                assert_eq!((pair[1].stream, pair[1].text.as_str()), ("err", "中"));
            }
            let cursor = log.cursor;
            for _ in 0..limit / READ_SIZE {
                log.append("out", &bulk);
            }
            assert_eq!(log.blocks.capacity(), 64);
            assert_eq!(log.data.capacity(), limit);
            assert_eq!(log.delta(cursor).1[0].text, bulk.repeat(limit / READ_SIZE));
        }
    }

    #[test]
    fn transient_evictions_do_not_resize_and_drained_logs_release_slack() {
        use std::os::windows::process::ExitStatusExt;
        let mut run = Run::new(0, Arc::default());
        let full = "x".repeat(HISTORY_BYTES);
        for _ in 0..8 {
            run.record("out", &full);
            run.record("err", "!");
            assert_eq!(run.log.data.capacity(), HISTORY_BYTES);
        }
        let cursor = run.log.cursor;
        run.record("out", "最后的输出");
        run.exit = Some(Ok(ExitStatus::from_raw(0)));
        run.finish_if_drained();
        assert_eq!(run.log.data.capacity(), HISTORY_BYTES);
        run.readers = 0;
        run.finish_if_drained();
        assert_eq!(run.log.data.capacity(), run.log.data.len());
        assert_eq!(run.log.delta(cursor).1[0].text, "最后的输出");
        assert_eq!(run.log.delta(cursor - 1).1[0].text, "!");
    }

    #[test]
    fn transcript_ring_wraps_inside_unicode_and_preserves_stream_boundaries() {
        let mut log = Transcript::default();
        let old = "x".repeat(READ_SIZE);
        for _ in 0..HISTORY_BYTES / READ_SIZE - 1 {
            log.append("out", &old);
        }
        log.append("out", &"y".repeat(READ_SIZE - 1));
        let clear = log.cursor;
        log.append("out", "中");
        log.append("out", "😀");
        log.append("err", "故障\n");
        log.append("err", "\r");
        log.append("out", "> ");
        assert!(!log.data.as_slices().1.is_empty());
        let (reset, chunks) = log.delta(clear);
        assert!(!reset);
        assert_eq!(chunks.len(), 3);
        assert_eq!((chunks[0].stream, chunks[0].text.as_str()), ("out", "中😀"));
        assert_eq!(
            (chunks[1].stream, chunks[1].text.as_str()),
            ("err", "故障\n\r")
        );
        assert_eq!((chunks[2].stream, chunks[2].text.as_str()), ("out", "> "));
        assert_eq!(log.delta(clear + 1).1[0].text, "😀");
        assert!(log.delta(clear + 6).0);
        assert!(log.delta(0).0);
    }

    #[test]
    fn uneven_pipe_reads_keep_the_ring_bounded() {
        let mut log = Transcript::default();
        let block = "行".repeat(2048);
        for _ in 0..100 {
            log.append("out", &block);
        }
        assert!(log.data.capacity() <= HISTORY_BYTES);
        assert_eq!(
            log.delta(0).1[0].text,
            block.repeat(HISTORY_BYTES / block.len())
        );
    }

    #[test]
    fn process_and_both_readers_must_finish_before_restarting() {
        use std::os::windows::process::ExitStatusExt;
        for order in [[0, 1, 2], [1, 0, 2], [1, 2, 0]] {
            let mut run = Run::new(0, Arc::default());
            run.pid = Some(1);
            for event in order {
                assert!(run.active() && run.pid.is_some());
                if event == 0 {
                    run.exit = Some(Ok(ExitStatus::from_raw(5)));
                } else {
                    run.record("out", "尾");
                    run.readers -= 1;
                }
                run.finish_if_drained();
            }
            assert_eq!(run.log.delta(0).1[0].text, "尾尾");
            assert_eq!((run.pid, run.code, run.state), (None, Some(5), "failed"));
        }
    }

    #[test]
    fn fast_exit_drains_both_streams_before_restart() {
        let host = Host::default();
        for _ in 0..6 {
            host.start("fast".into(), python(
                "import sys; sys.stdout.write('x'*70000+'OUT_END'); sys.stderr.write('y'*8000+'ERR_END')",
            )).unwrap();
            until(|| !host.active("fast"));
            let snap = snapshot(&host);
            assert_eq!(snap.state, "exited");
            for (stream, marker) in [("out", "OUT_END"), ("err", "ERR_END")] {
                assert!(
                    snap.chunks
                        .iter()
                        .any(|c| c.stream == stream && c.text.ends_with(marker))
                );
            }
        }
    }

    #[test]
    fn native_batch_stdin_exit_and_guard() {
        use crate::config::{Pane, TaskKind};
        let host = Host::default();
        let id = std::process::id();
        let dir = std::env::temp_dir().join(format!("NewCmd {id} 中文 & spaces!"));
        std::fs::create_dir(&dir).unwrap();
        for ext in ["bat", "CMD"] {
            let file = dir.join(format!("test {id} & demo!.{ext}"));
            std::fs::write(&file,b"@echo off\r\necho marker=%1\r\necho %DEMO_VALUE% 1>&2\r\nset /p msg=Input:\r\necho answer=%msg%\r\nexit /b 7\r\n").unwrap();
            let task = Pane {
                kind: TaskKind::Batch,
                script: file.to_string_lossy().into_owned(),
                check_external: true,
                args: vec!["one & two! (x)".into()],
                env: [("DEMO_VALUE".into(), "from-environment".into())].into(),
                ..Pane::default()
            };
            crate::guard::check(&task).unwrap();
            host.start("batch".into(), crate::launch::prepare(&task).unwrap())
                .unwrap();
            until(|| {
                snapshot(&host)
                    .chunks
                    .iter()
                    .any(|c| c.text.contains("Input:"))
            });
            let conflict = crate::guard::check(&task).unwrap_err();
            assert!(conflict.contains("PID"), "{conflict}");
            host.input("batch", "working".into()).unwrap();
            until(|| !host.active("batch"));
            let result = snapshot(&host);
            assert_eq!(result.code, Some(7));
            let stream = |s: &str| {
                result
                    .chunks
                    .iter()
                    .filter(|c| c.stream == s)
                    .map(|c| c.text.as_str())
                    .collect::<String>()
            };
            let out = stream("out");
            assert!(
                out.contains("marker=\"one & two! (x)\"") && out.contains("answer=working"),
                "{out:?}"
            );
            assert!(stream("err").contains("from-environment"));
            host.remove("batch");
            std::fs::remove_file(file).unwrap();
        }
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn partial_prompt_stdin_failure_and_restart() {
        let host = Host::default();
        host.start(
            "a".into(),
            python("import sys; print(input('提示>')); print('错误',file=sys.stderr); sys.exit(7)"),
        )
        .unwrap();
        until(|| {
            snapshot(&host)
                .chunks
                .iter()
                .any(|chunk| chunk.text.contains("提示>"))
        });
        assert!(host.start("a".into(), python("pass")).is_err());
        host.remove("a");
        host.input("a", "中文回答".into()).unwrap();
        until(|| !host.active("a"));
        let failed = snapshot(&host);
        assert_eq!(failed.state, "failed");
        assert_eq!(failed.code, Some(7));
        assert!(
            failed
                .chunks
                .iter()
                .any(|c| c.stream == "out" && c.text.contains("中文回答"))
        );
        assert!(
            failed
                .chunks
                .iter()
                .any(|c| c.stream == "err" && c.text.contains("错误"))
        );
        host.start("a".into(), python("print('ok')")).unwrap();
        until(|| !host.active("a"));
        let ok = host
            .snapshots(&HashMap::from([("a".into(), failed.cursor)]), None, &[])
            .pop()
            .unwrap();
        assert!(ok.reset && ok.cursor > failed.cursor);
        assert_eq!(ok.state, "exited");
        assert_eq!(ok.chunks[0].text.trim(), "ok");
        host.remove("a");
        assert!(host.snapshots(&HashMap::new(), None, &[]).is_empty());
    }

    #[test]
    fn stop_between_registration_and_launch_never_runs_user_code() {
        let host = Host::default();
        let run = host.register("cancel".into()).unwrap();
        assert!(host.active("cancel"));
        host.stop("cancel").unwrap();
        let err = run
            .start(python("print('unexpected execution')"))
            .unwrap_err();
        assert!(err.contains("启动已取消"), "{err}");
        assert!(!host.active("cancel"));
        assert_eq!(
            host.lookup("cancel").unwrap().lock().unwrap().state,
            "stopped"
        );
    }

    #[test]
    fn stopping_a_pane_terminates_its_descendants_and_preserves_other_panes() {
        let host = Host::default();
        host.start("tree".into(), python(
            "import subprocess,sys,time; p=subprocess.Popen([sys.executable,'-I','-S','-c','import time; time.sleep(60)']); print(p.pid); time.sleep(60)",
        )).unwrap();
        host.start("other".into(), python("import time; time.sleep(60)"))
            .unwrap();
        let mut pid = 0;
        until(|| {
            for pane in host.snapshots(&HashMap::new(), None, &[]) {
                if pane.id == "tree" {
                    for chunk in pane.chunks {
                        if let Ok(value) = chunk.text.trim().parse::<u32>() {
                            pid = value;
                            return true;
                        }
                    }
                }
            }
            false
        });
        let raw = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
        assert!(!raw.is_null());
        let descendant = unsafe { OwnedHandle::from_raw_handle(raw) };
        host.stop("tree").unwrap();
        until(|| !host.active("tree"));
        assert_eq!(
            unsafe { WaitForSingleObject(descendant.as_raw_handle(), 3000) },
            0
        );
        assert!(host.active("other"));
        host.shutdown();
        until(|| !host.active("other"));
        assert!(host.start("other".into(), python("pass")).is_err());
    }
}
