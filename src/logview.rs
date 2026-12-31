//! A read-only native Rich Edit window with bounded, reversible tail rendering.
use crate::host::{Chunk, HISTORY_BLOCKS, HISTORY_BYTES as MAX_BYTES, HistoryLimit, Replay};
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::VecDeque,
    ptr::{null, null_mut},
    rc::Rc,
    sync::OnceLock,
};
use windows_sys::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::{
            DEFAULT_CHARSET, GetDC, GetDeviceCaps, InvalidateRect, LOGPIXELSY, ReleaseDC,
        },
        System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        UI::{
            Controls::{
                EM_GETLINE, EM_GETSEL, EM_REPLACESEL, EM_SETMARGINS, EM_SETSEL, SetWindowTheme,
            },
            Input::KeyboardAndMouse::GetKeyState,
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

// RichEdit.h uses these private messages. windows-sys 0.61 only includes
// the common edit-control messages.
// RichEdit can query a document through additional messages while
// a pooled pane is being assigned to another session.
const EM_GETSELTEXT: u32 = WM_USER + 62;
const EM_STREAMOUT: u32 = WM_USER + 74;
const EM_GETTEXTRANGE: u32 = WM_USER + 75;
const EM_GETTEXTEX: u32 = WM_USER + 94;
const EM_GETTEXTLENGTHEX: u32 = WM_USER + 95;
const EM_EXLIMITTEXT: u32 = WM_USER + 53;
// ABI layout of PARAFORMAT2 from Richedit.h.
#[derive(Default)]
#[repr(C)]
struct Paragraph {
    size: u32,
    mask: u32,
    rest_base: [u32; 5],
    tabs: [u32; 32],
    before: i32,
    after: i32,
    line_twips: i32,
    style: i16,
    rule: u8,
    outline: u8,
    other: [u16; 8],
}
const _: () = assert!(size_of::<Paragraph>() == 188);
const EM_SETPARAFORMAT: u32 = WM_USER + 71;
const EM_SETBKGNDCOLOR: u32 = WM_USER + 67;
const EM_SETCHARFORMAT: u32 = WM_USER + 68;
const EM_SETUNDOLIMIT: u32 = WM_USER + 82;
const EM_GETSCROLLPOS: u32 = WM_USER + 221;
const EM_SETSCROLLPOS: u32 = WM_USER + 222;
const SCF_SELECTION: usize = 1;
const SCF_ALL: usize = 4;
const CFM_COLOR: u32 = 0x40000000;
const CFM_FACE: u32 = 0x20000000;
const CFM_SIZE: u32 = 0x80000000;
const MAX_LINES: usize = 1800;
const TAIL_BYTES: usize = 10 * 1024;

#[repr(C)]
#[derive(Default)]
struct CharFormat {
    size: u32,
    mask: u32,
    effects: u32,
    height: i32,
    offset: i32,
    color: u32,
    charset: u8,
    family: u8,
    face: [u16; 32],
}
const _: () = assert!(size_of::<CharFormat>() == 92);

fn send(hwnd: HWND, msg: u32, w: usize, l: isize) -> isize {
    // All HWNDs belong to the current UI thread. Pointer arguments live
    // through this synchronous SendMessage call.
    unsafe { SendMessageW(hwnd, msg, w, l) }
}

fn color(stream: &str) -> u32 {
    match stream {
        "err" => 0x9f9dff,
        "system" => 0xc2ab9a,
        "prompt" => crate::draw::rgb(crate::draw::ACCENT),
        _ => 0xe8ddd5,
    }
}

#[derive(Default)]
struct Block {
    text: String,
    stream: &'static str,
    lines: usize,
}

#[derive(Default)]
struct History {
    limit: HistoryLimit,
    blocks: VecDeque<Block>,
    bytes: usize,
    lines: usize,
    // Absolute byte position after cleaning. Trimming history leaves it intact.
    end: u64,
    split_head: bool,
    // One parser per pipe, since stderr can interrupt an escape in stdout.
    parsers: [Cleaner; 2],
}

#[derive(Default)]
struct Cleaner {
    cr: bool,
    escape: u8,
}

impl Cleaner {
    fn clean(&mut self, s: String) -> String {
        // UTF-8 continuation bytes never collide with these ASCII controls.
        // A CRLF-only pipe can normalize in-place without re-encoding Unicode.
        if self.escape == 0 && !s.as_bytes().contains(&0x1b) && !s.as_bytes().contains(&0) {
            if !self.cr && !s.contains('\r') {
                return s;
            }
            let mut bytes = s.into_bytes();
            let mut end = 0;
            for pos in 0..bytes.len() {
                let b = bytes[pos];
                if b != b'\n' || !self.cr {
                    bytes[end] = if b == b'\r' { b'\n' } else { b };
                    end += 1;
                }
                self.cr = b == b'\r';
            }
            // SAFETY: we only drop ASCII LF and replace ASCII CR with LF.
            // Truncate the redundant suffix before any subsequent str access.
            bytes.truncate(end);
            return unsafe { String::from_utf8_unchecked(bytes) };
        }
        let mut result = String::with_capacity(s.len());
        for ch in s.chars() {
            match self.escape {
                1 if ch == '[' => {
                    self.escape = 2;
                    continue;
                }
                2 if (' '..='?').contains(&ch) => continue,
                2 if ('@'..='~').contains(&ch) => {
                    self.escape = 0;
                    continue;
                }
                _ => self.escape = 0,
            }
            if ch == '\x1b' {
                self.escape = 1;
                continue;
            }
            if ch != '\n' || !self.cr {
                result.push(match ch {
                    '\r' => '\n',
                    '\0' => '\u{fffd}',
                    _ => ch,
                });
            }
            self.cr = ch == '\r';
        }
        result
    }
}

// Return a UTF-8 boundary that keeps complete code points and at most
// the requested amount of history. Only the oldest surviving block splits.
fn tail_start(s: &str, bytes: usize, lines: usize) -> usize {
    let mut at = s.len().saturating_sub(bytes);
    while !s.is_char_boundary(at) {
        at += 1;
    }
    if let Some((i, _)) = s[at..].rmatch_indices('\n').nth(lines) {
        at += i + 1;
    }
    at
}

// LF never occurs inside another UTF-8 code point. Counting bytes lets the
// compiler process a whole vector at once even for mixed CJK/ASCII output.
fn newline_count(text: &str) -> usize {
    text.as_bytes().iter().filter(|&&b| b == b'\n').count()
}

impl History {
    fn clear(&mut self) {
        *self = Self {
            limit: self.limit,
            ..Default::default()
        };
    }

    // A large batch of ANSI escapes can clean down to just one visible byte.
    // Do not retain its original buffer for the lifetime of that block.
    fn compact(text: &mut String) {
        if text.capacity() >= text.len().saturating_mul(2) {
            text.shrink_to_fit();
        }
    }

    fn append(&mut self, chunk: Chunk) {
        self.append_batch([chunk]);
    }

    // A snapshot is already bounded by the host ring. Normalize its streams in
    // order but cut the old prefix only once, even for interleaved stdout/stderr.
    // No timeout or new queue: an interactive prompt is still delivered at once.
    fn append_batch(&mut self, chunks: impl IntoIterator<Item = Chunk>) {
        for chunk in chunks {
            let pipe = usize::from(chunk.stream == "err");
            let mut text = self.parsers[pipe].clean(chunk.text);
            if text.is_empty() {
                continue;
            }
            Self::compact(&mut text);
            if self.blocks.len() == HISTORY_BLOCKS {
                let first = self.blocks.pop_front().unwrap();
                self.bytes -= first.text.len();
                self.lines -= first.lines;
                self.split_head = !first.text.ends_with('\n');
            }
            let lines = newline_count(&text);
            self.end += text.len() as u64;
            self.bytes += text.len();
            self.lines += lines;
            self.blocks.push_back(Block {
                stream: chunk.stream,
                text,
                lines,
            });
        }
        self.trim();
    }

    fn trim(&mut self) {
        let limit = self.limit.0;
        while self.bytes > limit || self.lines > MAX_LINES {
            let mut first = self.blocks.pop_front().unwrap();
            self.bytes -= first.text.len();
            self.lines -= first.lines;
            if self.bytes < limit && self.lines < MAX_LINES {
                let keep_lines = MAX_LINES - self.lines;
                // When only the byte limit was hit, there is no need to walk
                // every line backwards. Count just the shorter side of the cut.
                let at = if first.lines <= keep_lines {
                    first
                        .text
                        .ceil_char_boundary(first.text.len().saturating_sub(limit - self.bytes))
                } else {
                    tail_start(&first.text, limit - self.bytes, keep_lines)
                };
                if at < first.text.len() {
                    if at != 0 {
                        self.split_head = first.text.as_bytes()[at - 1] != b'\n';
                    }
                    first.lines = if at < first.text.len() / 2 {
                        first.lines - newline_count(&first.text[..at])
                    } else {
                        newline_count(&first.text[at..])
                    };
                    first.text.drain(..at);
                    Self::compact(&mut first.text);
                    self.bytes += first.text.len();
                    self.lines += first.lines;
                    self.blocks.push_front(first);
                    break;
                }
            }
            self.split_head = !first.text.ends_with('\n');
        }
    }

    fn plain(&self) -> String {
        self.suffix(self.bytes).into_owned()
    }

    // A normal batch fits in the newest block. Join only a line spanning
    // multiple writes or streams, or the initial search across older blocks.
    fn suffix(&self, bytes: usize) -> Cow<'_, str> {
        if bytes == 0 {
            return Cow::Borrowed("");
        }
        let mut n = bytes;
        let mut first = self.blocks.len();
        while n > self.blocks[first - 1].text.len() {
            first -= 1;
            n -= self.blocks[first].text.len();
        }
        let block = &self.blocks[first - 1].text;
        let part = &block[block.len() - n..];
        if n == bytes {
            return Cow::Borrowed(part);
        }
        let mut text = String::with_capacity(bytes);
        text.push_str(part);
        for block in self.blocks.range(first..) {
            text.push_str(&block.text);
        }
        Cow::Owned(text)
    }

    fn segments(&self, compact: bool, rows: usize) -> (usize, usize) {
        let (mut bytes, mut lines) = (0, 0);
        if compact {
            for (i, b) in self.blocks.iter().enumerate().rev() {
                if bytes + b.text.len() > TAIL_BYTES || lines + b.lines > rows {
                    return (i, tail_start(&b.text, TAIL_BYTES - bytes, rows - lines));
                }
                bytes += b.text.len();
                lines += b.lines;
            }
        }
        (0, 0)
    }
}

// Only matched lines need an index. Byte offsets always refer to the original
// cleaned UTF-8, never to the possibly longer Unicode lowercase representation.
#[derive(Default)]
struct Search {
    needle: String,
    text: String,
    hits: VecDeque<(u64, usize)>,
    start: u64,
    tail: u64,
    end: u64,
}

impl Search {
    fn update(&mut self, history: &History) -> bool {
        if self.needle.is_empty() || self.end == history.end {
            return false;
        }
        let start = history.end - history.bytes as u64;
        let from = self.tail.max(start);
        let mut changed = false;

        // A partial match at the end can change with the next write (including
        // context-sensitive lowercasing, e.g. Greek final sigma).
        if let Some(&(pos, len)) = self.hits.back()
            && pos == self.tail
        {
            self.hits.pop_back();
            self.text
                .truncate((self.text.len() - len).saturating_sub(1));
            changed = true;
        }
        if start > self.start {
            let mut cut = 0;
            while let Some(&(pos, len)) = self.hits.front()
                && pos < start
            {
                self.hits.pop_front();
                cut += len + 1;
            }
            if cut != 0 {
                self.text.drain(..cut.min(self.text.len()));
                changed = true;
            }
            // The byte limit may split the oldest line, changing its match.
            // If the entire old window expired, the tail scan covers this too.
            if history.split_head && start < from {
                let mut head = String::new();
                for block in &history.blocks {
                    if let Some((line, _)) = block.text.split_once('\n') {
                        head.push_str(line);
                        break;
                    }
                    head.push_str(&block.text);
                }
                if head.to_lowercase().contains(&self.needle) {
                    self.hits.push_front((start, head.len()));
                    if !self.text.is_empty() {
                        head.push('\n');
                    }
                    self.text.insert_str(0, &head);
                    changed = true;
                }
            }
        }
        let source = history.suffix((history.end - from) as usize);
        let folded = source.to_lowercase();
        let mut pos = from;
        for (line, normalized) in source.lines().zip(folded.lines()) {
            if normalized.contains(&self.needle) {
                if !self.hits.is_empty() {
                    self.text.push('\n');
                }
                self.text.push_str(line);
                self.hits.push_back((pos, line.len()));
                changed = true;
            }
            pos += line.len() as u64 + 1;
        }
        self.start = start;
        self.end = history.end;
        self.tail = from + source.rfind('\n').map_or(0, |i| i + 1) as u64;
        changed
    }
}

// A backend preview names an exact run and acknowledged cursor range. A
// local snapshot is only needed for large batches without a replay handle.
enum Deferred {
    Backend { replay: Replay, stderr: bool },
    Local(Vec<Chunk>),
}

impl Deferred {
    fn read(self) -> Vec<Chunk> {
        match self {
            Self::Backend { replay, .. } => replay.read(),
            Self::Local(chunks) => chunks,
        }
    }
}

// Locate the last few lines without parsing an entire transcript. The first
// newline resets both CR and ANSI state on that pipe. If another pipe appears
// in the suffix, require an equally safe boundary on that pipe. A truncated
// backend preview cannot prove the previous state of the other pipe.
fn cold_tail(chunks: &[Chunk], rows: usize, truncated: bool) -> Option<(usize, usize)> {
    let mut needed = rows + 2;
    let mut seen = 0;
    for (i, chunk) in chunks.iter().enumerate().rev() {
        let bytes = chunk.text.as_bytes();
        let take = bytes.len().min(TAIL_BYTES - seen);
        for pos in (bytes.len() - take..bytes.len()).rev() {
            if bytes[pos] != b'\n' {
                continue;
            }
            needed -= 1;
            if needed != 0 {
                continue;
            }
            let other = |c: &Chunk| (c.stream == "err") != (chunk.stream == "err");
            if chunks[i + 1..].iter().any(other)
                && (truncated
                    || chunks[..i]
                        .iter()
                        .rev()
                        .find(|c| other(c))
                        .is_some_and(|c| !c.text.ends_with('\n')))
            {
                return None;
            }
            return Some((i, pos + 1));
        }
        seen += take;
        if seen >= TAIL_BYTES {
            break;
        }
    }
    None
}

#[derive(Default)]
struct State {
    history: History,
    // For a cold, unfiltered view the first paint only needs the last rows.
    // Keep the original bounded chunk until history is actually requested.
    deferred: Option<Deferred>,
    filter: String,
    search: Search,
    paused: bool,
    trimmed: bool,
    pending: bool,
    dragging: bool,
    rebind: bool,
    font_px: i32,
    rich: bool,
    stream: crate::stream::Stream,
}

fn bottom(hwnd: HWND) -> bool {
    let mut s = SCROLLINFO {
        cbSize: size_of::<SCROLLINFO>() as u32,
        fMask: SIF_ALL,
        ..Default::default()
    };
    unsafe { GetScrollInfo(hwnd, SB_VERT, &mut s) == 0 || s.nMax <= s.nPos + s.nPage as i32 + 2 }
}

fn selected(hwnd: HWND) -> bool {
    let (mut first, mut last) = (0u32, 0u32);
    send(
        hwnd,
        EM_GETSEL,
        (&mut first as *mut u32) as usize,
        (&mut last as *mut u32) as isize,
    );
    first != last
}

fn insert(hwnd: HWND, text: &str, stream: &str, rich: bool) {
    if text.is_empty() {
        return;
    }
    if rich {
        let fmt = CharFormat {
            size: size_of::<CharFormat>() as u32,
            mask: CFM_COLOR,
            color: color(stream),
            ..Default::default()
        };
        send(
            hwnd,
            EM_SETCHARFORMAT,
            SCF_SELECTION,
            (&fmt as *const CharFormat) as isize,
        );
    }
    let mut wide = Vec::with_capacity(text.len() + 1);
    for u in text.encode_utf16() {
        if u == 10 {
            wide.push(13);
            if rich {
                continue;
            }
        }
        wide.push(u);
    }
    wide.push(0);
    send(hwnd, EM_REPLACESEL, 0, wide.as_ptr() as isize);
}

impl State {
    fn materialize(&mut self) {
        if let Some(deferred) = self.deferred.take() {
            let chunks = deferred.read();
            if chunks.is_empty() {
                return;
            }
            self.history.clear();
            self.history.append_batch(chunks);
        }
    }

    #[cfg(test)]
    fn ingest(&mut self, chunks: Vec<Chunk>, reset: bool, rows: usize) -> usize {
        self.receive(chunks, reset, rows, None, 0)
    }

    fn receive(
        &mut self,
        mut chunks: Vec<Chunk>,
        reset: bool,
        rows: usize,
        replay: Option<Replay>,
        through: u64,
    ) -> usize {
        if reset {
            self.deferred = None;
            self.history.clear();
        } else if let Some(Deferred::Backend { replay, stderr }) = &mut self.deferred
            && through != 0
            && chunks.iter().all(|c| (c.stream == "err") == *stderr)
        {
            // The preview began at a newline on this pipe. Its incremental
            // parser is already current. The other pipe may have an unfinished
            // ANSI sequence or CR in the omitted prefix, so restore before use.
            replay.advance(through);
        } else {
            self.materialize();
        }
        let mut bytes = chunks.iter().map(|c| c.text.len()).sum::<usize>();
        if self.rich
            && self.filter.is_empty()
            && self.history.end == 0
            && self.history.parsers.iter().all(|p| !p.cr && p.escape == 0)
            && rows < MAX_LINES
            && (replay.is_some() || bytes > TAIL_BYTES * 2)
            && let Some((first, skip)) = cold_tail(&chunks, rows, replay.is_some())
        {
            for (n, c) in chunks[first..].iter().enumerate() {
                self.history.append(Chunk {
                    stream: c.stream,
                    text: c.text[if n == 0 { skip } else { 0 }..].to_owned(),
                });
            }
            self.deferred = Some(match replay {
                Some(replay) => Deferred::Backend {
                    replay,
                    stderr: chunks[first].stream == "err",
                },
                None => Deferred::Local(chunks),
            });
            return bytes;
        }
        if let Some(full) = replay.map(Replay::read).filter(|full| !full.is_empty()) {
            // Long lines or a partial control sequence can require more than
            // the preview. Fall back before exposing any truncated content.
            chunks = full;
            bytes = chunks.iter().map(|c| c.text.len()).sum();
        }
        self.history.append_batch(chunks);
        if self.history.end >= self.history.limit.0 as u64 || self.history.lines >= MAX_LINES {
            // Enough fresh output has arrived to fill the entire view.
            self.deferred = None;
        }
        bytes
    }

    fn set_history_limit(&mut self, limit: HistoryLimit) -> bool {
        self.materialize();
        let old = std::mem::replace(&mut self.history.limit, limit);
        if limit.0 >= old.0 {
            return false;
        }
        self.history.trim();
        for block in &mut self.history.blocks {
            block.text.shrink_to_fit();
        }
        let capacity = self.history.blocks.len().next_power_of_two();
        self.history.blocks.shrink_to(capacity);
        // Trimming doesn't change the write cursor. Rebuild the search index
        // explicitly so that removed hits and their allocations disappear too.
        self.refresh_filter();
        self.paused = false;
        self.dragging = false;
        self.history.end != 0 || self.pending
    }

    fn refresh_filter(&mut self) {
        self.search = Search {
            needle: self.filter.to_lowercase(),
            ..Default::default()
        };
        self.search.update(&self.history);
    }

    fn update_filter(&mut self) -> bool {
        self.search.update(&self.history)
    }

    fn range(&self, hwnd: HWND, compact: bool) -> (RECT, usize, i32) {
        let mut rect = RECT::default();
        unsafe {
            GetClientRect(hwnd, &mut rect);
        }
        let line = ((self.font_px * 7 + 2) / 5).max(1);
        let rows = if compact {
            ((rect.bottom + line - 1) / line + 4).max(8) as usize
        } else {
            MAX_LINES
        };
        (rect, rows, line)
    }

    fn preview(&mut self, hwnd: HWND, bytes: usize) -> bool {
        if !self.rich || !self.filter.is_empty() || !self.stream.heavy(bytes) {
            return false;
        }
        let (rect, rows, line) = self.range(hwnd, true);
        let (first, skip) = self.history.segments(true, rows);
        if first == 0 && skip == 0 {
            return false;
        }
        let parts = self
            .history
            .blocks
            .iter()
            .skip(first)
            .enumerate()
            .map(|(i, b)| (b.stream, &b.text[if i == 0 { skip } else { 0 }..]));
        // Retain full Rich Edit shaping, tab expansion and stderr colours for
        // mixed streams, complex scripts, combining text and surrogate pairs.
        if !parts.clone().all(|(stream, s)| {
            stream=="out" && s.chars().all(|ch| matches!(ch,
                '\n' | ' '..='~' | '\u{3000}'..='\u{303f}' | '\u{3400}'..='\u{9fff}' | '\u{ff01}'..='\u{ff60}'
            ))
        }) { return false; }
        self.stream
            .queue(hwnd, rect, self.font_px, line, parts.map(|(_, s)| s))
    }

    fn restore(&mut self, hwnd: HWND) {
        if self.stream.active() {
            self.paint(hwnd, true);
        }
    }

    fn paint(&mut self, hwnd: HWND, compact: bool) {
        if self.stream.active() {
            self.stream.stop(hwnd);
        }
        let visible = unsafe { IsWindowVisible(hwnd) != 0 };
        if visible {
            send(hwnd, WM_SETREDRAW, 0, 0);
        }
        let (_, rows, _) = self.range(hwnd, compact);
        if !compact || (self.deferred.is_some() && self.history.lines <= rows) {
            self.materialize();
        }
        let (first, skip) = self.history.segments(compact, rows);
        let filtered_start = if compact && !self.filter.is_empty() {
            tail_start(&self.search.text, TAIL_BYTES, rows)
        } else {
            0
        };
        self.trimmed = if self.filter.is_empty() {
            self.deferred.is_some() || first > 0 || skip > 0
        } else {
            filtered_start > 0
        };
        // The common stdout-only case has no style runs. Set it in one call.
        // Never pass a potential RTF prefix to the auto-detecting WM_SETTEXT.
        let fast_path = self.rich
            && self.filter.is_empty()
            && first < self.history.blocks.len()
            && self
                .history
                .blocks
                .iter()
                .skip(first)
                .all(|b| b.stream == "out")
            && !self.history.blocks[first].text[skip..].is_empty()
            && !self.history.blocks[first].text[skip..].starts_with('{');
        if fast_path {
            let mut wide = Vec::with_capacity(self.history.bytes.min(TAIL_BYTES) + 1);
            for (index, block) in self.history.blocks.iter().enumerate().skip(first) {
                wide.extend(
                    block.text[if index == first { skip } else { 0 }..]
                        .encode_utf16()
                        .map(|ch| if ch == 10 { 13 } else { ch }),
                );
            }
            wide.push(0);
            send(hwnd, WM_SETTEXT, 0, wide.as_ptr() as isize);
        } else {
            send(hwnd, WM_SETTEXT, 0, w!("") as isize);
            if !self.filter.is_empty() {
                if !self.search.hits.is_empty() {
                    insert(hwnd, &self.search.text[filtered_start..], "out", self.rich);
                } else {
                    insert(hwnd, "没有匹配的日志", "system", self.rich);
                }
            } else {
                // Adjacent writes from the same pipe share one native insert.
                let mut text = String::new();
                let mut stream = "";
                for (index, block) in self.history.blocks.iter().enumerate().skip(first) {
                    if stream != block.stream {
                        insert(hwnd, &text, stream, self.rich);
                        text.clear();
                        stream = block.stream;
                    }
                    text.push_str(&block.text[if index == first { skip } else { 0 }..]);
                }
                insert(hwnd, &text, stream, self.rich);
            }
        }
        self.pending = false;
        self.rebind = false;
        // Scroll while redraw is suppressed. Painting the top of a new
        // document immediately before the bottom doubles the native work.
        send(hwnd, WM_VSCROLL, SB_BOTTOM as usize, 0);
        if visible {
            send(hwnd, WM_SETREDRAW, 1, 0);
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
        }
    }

    // Restore the missing prefix when the user scrolls up. Use the distance
    // from the end so the line under the mouse remains in the same place.
    fn expand(&mut self, hwnd: HWND) {
        if !self.trimmed || !self.rich {
            return;
        }
        let mut before = POINT::default();
        send(
            hwnd,
            EM_GETSCROLLPOS,
            0,
            (&mut before as *mut POINT) as isize,
        );
        send(hwnd, WM_VSCROLL, SB_BOTTOM as usize, 0);
        let mut after = POINT::default();
        send(
            hwnd,
            EM_GETSCROLLPOS,
            0,
            (&mut after as *mut POINT) as isize,
        );
        let distance = after.y - before.y;
        self.paint(hwnd, false);
        send(
            hwnd,
            EM_GETSCROLLPOS,
            0,
            (&mut after as *mut POINT) as isize,
        );
        after.y = (after.y - distance).max(0);
        send(hwnd, EM_SETSCROLLPOS, 0, (&after as *const POINT) as isize);
    }

    fn check_scroll(&mut self, hwnd: HWND) {
        if self.dragging || selected(hwnd) {
            return;
        }
        self.paused = !bottom(hwnd);
        if self.paused {
            self.expand(hwnd);
        } else if self.pending {
            self.paint(hwnd, self.rich);
        }
    }
}

unsafe extern "system" fn control_proc(
    hwnd: HWND,
    msg: u32,
    w: usize,
    l: isize,
    _id: usize,
    data: usize,
) -> isize {
    // Use the same set for the fast exit and the rebind guard. Otherwise
    // a Rich Edit query can reach the outgoing document via DefSubclassProc.
    let reads_document = matches!(
        msg,
        WM_GETTEXT
            | WM_GETTEXTLENGTH
            | WM_GETOBJECT
            | WM_COPY
            | EM_GETLINE
            | EM_GETSELTEXT
            | EM_STREAMOUT
            | EM_GETTEXTRANGE
            | EM_GETTEXTEX
            | EM_GETTEXTLENGTHEX
            | WM_PRINTCLIENT
            | WM_PRINT
    );
    if !reads_document
        && !matches!(
            msg,
            WM_SIZE
                | WM_PAINT
                | WM_ERASEBKGND
                | WM_TIMER
                | WM_SETFOCUS
                | WM_RBUTTONDOWN
                | WM_NCLBUTTONDOWN
                | WM_CONTEXTMENU
                | WM_VSCROLL
                | WM_MOUSEWHEEL
                | WM_LBUTTONDOWN
                | WM_LBUTTONUP
                | WM_KEYUP
                | WM_KEYDOWN
                | WM_CAPTURECHANGED
                | WM_CHAR
        )
    {
        return unsafe { DefSubclassProc(hwnd, msg, w, l) };
    }
    // Pin the state until DefSubclassProc returns; nested messages can close
    // the window. try_borrow_mut skips notifications from our own repaint.
    let ptr = data as *const RefCell<State>;
    let state = unsafe {
        Rc::increment_strong_count(ptr);
        Rc::from_raw(ptr)
    };
    if let Ok(mut s) = state.try_borrow_mut() {
        if s.rebind {
            if reads_document {
                return 0;
            }
            if msg == WM_PAINT {
                unsafe {
                    windows_sys::Win32::Graphics::Gdi::ValidateRect(hwnd, null());
                }
                return 0;
            }
        }
        if s.stream.active() {
            match msg {
                WM_ERASEBKGND => return 1,
                WM_PAINT => {
                    if !s.stream.paint(hwnd) {
                        s.restore(hwnd);
                    }
                    return 0;
                }
                WM_TIMER if w == crate::stream::IDLE => {
                    s.restore(hwnd);
                    crate::desktop::reclaim_after_burst(hwnd);
                    return 0;
                }
                WM_TIMER => {}
                _ => s.restore(hwnd),
            }
        }
        match msg {
            WM_LBUTTONDOWN => s.dragging = true,
            WM_CAPTURECHANGED | WM_LBUTTONUP => s.dragging = false,
            WM_CHAR if w == 1 => s.expand(hwnd),
            WM_KEYDOWN if matches!(w, 0x41 | 0x24) && unsafe { GetKeyState(0x11) } < 0 => {
                s.expand(hwnd)
            }
            WM_VSCROLL if w & 0xffff == SB_TOP as usize => s.expand(hwnd),
            _ => {}
        }
    }
    let result = unsafe { DefSubclassProc(hwnd, msg, w, l) };
    if let Ok(mut s) = state.try_borrow_mut() {
        let previous = s.paused || s.pending;
        match msg {
            WM_SIZE if !s.paused && !s.dragging && !selected(hwnd) => {
                if s.trimmed && !s.pending && ((l >> 16) & 0xffff) > 0 {
                    s.paint(hwnd, true);
                } else {
                    send(hwnd, WM_VSCROLL, SB_BOTTOM as usize, 0);
                }
            }
            WM_MOUSEWHEEL | WM_VSCROLL | WM_KEYUP | WM_LBUTTONUP => s.check_scroll(hwnd),
            _ => {}
        }
        if previous != (s.paused || s.pending) {
            let owner = unsafe { GetParent(hwnd) };
            if !owner.is_null() {
                unsafe {
                    InvalidateRect(owner, null(), 0);
                }
            }
        }
    }
    result
}

pub struct LogView {
    hwnd: HWND,
    state: Rc<RefCell<State>>,
}

impl LogView {
    pub fn new(parent: HWND, control_id: i32) -> Self {
        static LOADED: OnceLock<bool> = OnceLock::new();
        let rich = *LOADED.get_or_init(|| unsafe {
            !LoadLibraryExW(w!("Msftedit.dll"), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32).is_null()
        });
        let style = WS_CHILD
            | WS_TABSTOP
            | WS_VSCROLL
            | (ES_MULTILINE | ES_AUTOVSCROLL | ES_NOHIDESEL | ES_READONLY) as u32;
        let hwnd = unsafe {
            CreateWindowExW(
                0,
                if rich { w!("RICHEDIT50W") } else { w!("EDIT") },
                w!(""),
                style,
                0,
                0,
                1,
                1,
                parent,
                control_id as usize as HMENU,
                null_mut(),
                null(),
            )
        };
        let state = Rc::new(RefCell::new(State {
            rich,
            ..Default::default()
        }));
        if !hwnd.is_null() {
            unsafe {
                SetWindowTheme(hwnd, w!("DarkMode_Explorer"), null());
                SetWindowSubclass(hwnd, Some(control_proc), 1, Rc::as_ptr(&state) as usize);
            }
            if rich {
                send(hwnd, EM_SETBKGNDCOLOR, 0, 0x140f0c);
                send(hwnd, EM_SETUNDOLIMIT, 0, 0);
                send(hwnd, EM_EXLIMITTEXT, 0, (MAX_BYTES * 2) as isize);
            }
        }
        // Widgets sets the configured size and DPI before showing this HWND.
        Self { hwnd, state }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn set_history_limit(&mut self, bytes: usize) {
        let mut s = self.state.borrow_mut();
        let limit = HistoryLimit::new(bytes);
        if s.history.limit == limit {
            return;
        }
        let rich = s.rich;
        if rich {
            send(self.hwnd, EM_EXLIMITTEXT, 0, (limit.0 * 2) as isize);
        }
        if s.set_history_limit(limit) {
            // Retire any GPU preview and replace paused/expanded native text.
            s.paint(self.hwnd, rich);
        }
    }

    pub fn preview_active(&self) -> bool {
        self.state.try_borrow().map_or(true, |s| s.stream.active())
    }

    pub fn can_park(&self) -> bool {
        self.state
            .try_borrow()
            .is_ok_and(|s| !s.paused && !s.dragging && !s.pending && !selected(self.hwnd))
    }

    pub fn reset_view(&mut self) {
        let mut s = self.state.borrow_mut();
        s.stream.stop(self.hwnd);
        // Keep native typography, DPI and the configured history budget.
        // All text, per-pipe parse state and selection belong to the old tab.
        let limit = s.history.limit;
        *s = State {
            rich: s.rich,
            font_px: s.font_px,
            ..Default::default()
        };
        s.history.limit = limit;
        // The next paint supplies a complete replacement. Suppress exposure
        // of the outgoing document until it is overwritten or cleared.
        s.rebind = true;
    }

    pub fn finish_rebind(&self) {
        let mut s = self.state.borrow_mut();
        if s.rebind {
            s.rebind = false;
            send(self.hwnd, WM_SETTEXT, 0, w!("") as isize);
        }
    }

    pub fn suspend(&mut self) {
        let mut s = self.state.borrow_mut();
        s.restore(self.hwnd);
        s.stream.stop(self.hwnd);
    }
    pub fn set_gpu(&mut self, enabled: bool) {
        self.suspend();
        self.state.borrow_mut().stream.enable(enabled);
    }
    pub fn set_font(&mut self, logical_px: u8, dpi: u32) {
        self.suspend();
        let hwnd = self.hwnd;
        let mut s = self.state.borrow_mut();
        s.font_px = (logical_px as i32 * dpi as i32 / 96).max(1);
        let dc = unsafe { GetDC(hwnd) };
        let screen_dpi = unsafe { GetDeviceCaps(dc, LOGPIXELSY as i32) }.max(1);
        unsafe {
            ReleaseDC(hwnd, dc);
        }
        let mut fmt = CharFormat {
            size: size_of::<CharFormat>() as u32,
            mask: CFM_FACE | CFM_SIZE,
            charset: DEFAULT_CHARSET,
            height: (logical_px as i32 * 15 * dpi as i32) / screen_dpi,
            ..Default::default()
        };
        for (out, c) in fmt.face.iter_mut().zip("Consolas".encode_utf16()) {
            *out = c;
        }
        if s.rich {
            send(
                hwnd,
                EM_SETCHARFORMAT,
                SCF_ALL,
                (&fmt as *const CharFormat) as isize,
            );
            // Fix the baseline so Cyrillic/CJK fallback does not inflate each row.
            let para = Paragraph {
                size: size_of::<Paragraph>() as u32,
                mask: 0x1c0,
                rule: 4,
                line_twips: fmt.height * 7 / 5,
                ..Default::default()
            };
            let (mut start, mut end) = (0u32, 0u32);
            send(
                hwnd,
                EM_GETSEL,
                (&mut start as *mut u32) as usize,
                (&mut end as *mut u32) as isize,
            );
            send(hwnd, EM_SETSEL, 0, -1);
            send(
                hwnd,
                EM_SETPARAFORMAT,
                0,
                (&para as *const Paragraph) as isize,
            );
            send(hwnd, EM_SETSEL, start as usize, end as isize);
            fmt.mask |= CFM_COLOR;
            fmt.color = color("out");
            send(
                hwnd,
                EM_SETCHARFORMAT,
                0,
                (&fmt as *const CharFormat) as isize,
            );
        }
        let inset = (6 * dpi / 96) as isize;
        send(hwnd, EM_SETMARGINS, 3, inset | (inset << 16));
        if !s.paused {
            send(hwnd, WM_VSCROLL, SB_BOTTOM as usize, 0);
        }
    }

    pub fn update(&mut self, chunks: Vec<Chunk>, reset: bool) {
        self.present(chunks, reset, None, 0);
    }

    pub fn present(
        &mut self,
        chunks: Vec<Chunk>,
        reset: bool,
        replay: Option<Replay>,
        through: u64,
    ) {
        if chunks.is_empty() && !reset {
            return;
        }
        let mut s = self.state.borrow_mut();
        if reset {
            s.paused = false;
            s.stream.stop(self.hwnd);
        }
        let rows = if replay.is_some()
            || ((reset || s.history.end == 0)
                && (chunks.len() > 1
                    || chunks
                        .first()
                        .is_some_and(|c| c.text.len() > TAIL_BYTES * 2)))
        {
            s.range(self.hwnd, true).1
        } else {
            MAX_LINES
        };
        let bytes = s.receive(chunks, reset, rows, replay, through);
        if !s.filter.is_empty() {
            if reset {
                s.refresh_filter();
            } else if !s.update_filter() {
                return;
            }
        }
        if !reset && (s.paused || s.dragging || selected(self.hwnd)) {
            s.pending = true;
            return;
        }
        if !reset && s.preview(self.hwnd, bytes) {
            return;
        }
        let rich = s.rich;
        s.paint(self.hwnd, rich);
    }

    pub fn set_filter(&mut self, query: &str) {
        let mut s = self.state.borrow_mut();
        if s.filter == query {
            return;
        }
        s.materialize();
        s.filter = query.to_owned();
        s.refresh_filter();
        s.paused = false;
        let rich = s.rich;
        s.paint(self.hwnd, rich);
    }

    pub fn follow(&mut self) {
        let mut s = self.state.borrow_mut();
        s.paused = false;
        send(self.hwnd, EM_SETSEL, usize::MAX, -1);
        if s.pending {
            let rich = s.rich;
            s.paint(self.hwnd, rich);
        } else {
            send(self.hwnd, WM_VSCROLL, SB_BOTTOM as usize, 0);
        }
    }
    pub fn following(&self) -> bool {
        self.state
            .try_borrow()
            .is_ok_and(|s| !s.paused && !s.pending)
    }
    pub fn clear(&mut self) {
        let reclaim = {
            let s = self.state.borrow();
            s.deferred.is_some() || s.history.bytes >= TAIL_BYTES || s.history.blocks.len() > 128
        };
        self.update(Vec::new(), true);
        if reclaim {
            crate::desktop::reclaim_after_burst(self.hwnd);
        }
    }
    pub fn text(&self) -> String {
        let mut s = self.state.borrow_mut();
        s.materialize();
        if s.filter.is_empty() {
            s.history.plain()
        } else {
            s.search.text.clone()
        }
    }
    pub fn hits(&self) -> usize {
        self.state.borrow().search.hits.len()
    }
}

impl Drop for LogView {
    fn drop(&mut self) {
        unsafe {
            if IsWindow(self.hwnd) != 0 {
                self.state.borrow_mut().stream.stop(self.hwnd);
                RemoveWindowSubclass(self.hwnd, Some(control_proc), 1);
                DestroyWindow(self.hwnd);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rebinding_does_not_expose_the_previous_native_line() {
        // A message-only parent keeps the control off the desktop.
        let mut log = LogView::new(HWND_MESSAGE, 2000);
        let hwnd = log.hwnd();
        assert!(!hwnd.is_null());
        let line_len = || {
            let mut buf = [0u16; 32];
            buf[0] = buf.len() as u16;
            send(hwnd, EM_GETLINE, 0, buf.as_mut_ptr() as isize)
        };
        send(hwnd, WM_SETTEXT, 0, w!("previous") as isize);
        assert!(line_len() > 0);
        log.reset_view();
        assert_eq!(line_len(), 0);
        assert_eq!(send(hwnd, WM_GETTEXTLENGTH, 0, 0), 0);
        log.finish_rebind();
        send(hwnd, WM_SETTEXT, 0, w!("current") as isize);
        assert!(line_len() > 0);
    }

    fn compare_with_full_scan(s: &State) {
        let source: String = s.history.blocks.iter().map(|b| b.text.as_str()).collect();
        assert_eq!(s.history.plain(), source);
        let needle = s.filter.to_lowercase();
        let hits: Vec<_> = source
            .lines()
            .zip(source.to_lowercase().lines())
            .filter_map(|(line, lower)| lower.contains(&needle).then_some(line))
            .collect();
        assert_eq!(s.search.hits.len(), hits.len());
        assert_eq!(s.search.text, hits.join("\n"));
    }

    fn read_into(s: &mut State, host: &crate::host::Host, cursor: u64) -> u64 {
        let cold: &[&str] = if cursor == 0 { &["a"] } else { &[] };
        let snap = host
            .changes(true, Some(&["a"]), |_| cursor, cold)
            .pop()
            .unwrap();
        s.receive(snap.chunks, snap.reset, 12, snap.replay, snap.cursor);
        snap.cursor
    }

    #[test]
    fn live_tail_materializes_only_through_the_last_acknowledged_write() {
        let host = crate::host::Host::default();
        host.record_for_test("a", "out", "first match\n");
        let line = format!("{}\n", "a".repeat(63));
        for _ in 0..4 {
            host.record_for_test("a", "out", &line.repeat(128));
        }
        let mut s = State {
            rich: true,
            ..Default::default()
        };
        let cursor = read_into(&mut s, &host, 0);
        assert!(s.history.bytes < 8192);
        host.record_for_test("a", "out", "last match\r");
        let cursor = read_into(&mut s, &host, cursor);
        assert!(s.deferred.is_some());
        assert!(s.history.plain().ends_with("last match\n"));
        host.record_for_test("a", "out", "\nqueued match\n");
        s.materialize();
        let expected = format!("first match\n{}last match\n", line.repeat(512));
        assert_eq!(s.history.plain(), expected);
        s.filter = "match".into();
        s.refresh_filter();
        assert_eq!(s.search.hits.len(), 2);
        read_into(&mut s, &host, cursor);
        s.update_filter();
        assert_eq!(s.history.plain(), format!("{expected}queued match\n"));
        assert_eq!(s.search.hits.len(), 3);
        compare_with_full_scan(&s);
    }

    #[test]
    fn live_tail_restores_the_other_pipe_before_parsing_its_next_fragment() {
        let host = crate::host::Host::default();
        host.record_for_test("a", "err", "prefix\x1b[");
        for _ in 0..3 {
            host.record_for_test("a", "out", &"example\n".repeat(1024));
        }
        let mut s = State {
            rich: true,
            ..Default::default()
        };
        let cursor = read_into(&mut s, &host, 0);
        assert!(s.deferred.is_some());
        host.record_for_test("a", "err", "31merror\x1b[0m");
        let cursor = read_into(&mut s, &host, cursor);
        assert!(s.deferred.is_none());
        assert!(s.history.plain().ends_with("\nerror"));
        host.clear_through("a", cursor);
        s.ingest(Vec::new(), true, 12);
        host.record_for_test("a", "out", "after clear");
        read_into(&mut s, &host, cursor);
        assert_eq!(s.history.plain(), "after clear");
    }

    #[test]
    fn deferred_tail_matches_full_history_after_append_resize_or_reset() {
        let payload = format!(
            "{}\x1b[35m末尾\x1b[0m\0\r",
            "中文😀\x1b[32mabcdefghijk\x1b[0m\r\n".repeat(2100)
        );
        let chunk = || Chunk {
            stream: "out",
            text: payload.clone(),
        };
        let last_rows = |s: &State| {
            let (i, skip) = s.history.segments(true, 16);
            s.history.blocks[i].text[skip..].to_owned()
        };
        let mut full = State::default();
        full.history.append(chunk());
        let mut s = State {
            rich: true,
            ..Default::default()
        };
        s.ingest(vec![chunk()], true, 16);
        assert!(s.deferred.is_some());
        assert_eq!(last_rows(&s), last_rows(&full));
        s.materialize();
        assert_eq!(s.history.plain(), full.history.plain());
        s.ingest(vec![chunk()], true, 16);
        let more = || Chunk {
            stream: "out",
            text: "\nnext".into(),
        };
        s.ingest(vec![more()], false, 16);
        full.history.append(more());
        assert!(s.deferred.is_none());
        assert_eq!(s.history.plain(), full.history.plain());
        s.ingest(vec![chunk()], true, 16);
        s.set_history_limit(HistoryLimit::new(32 * 1024));
        assert!(s.deferred.is_none());
        assert!(s.history.bytes <= 32 * 1024);
        s.ingest(vec![chunk()], true, 16);
        s.ingest(vec![], true, 16);
        s.materialize();
        assert_eq!(s.history.plain(), "");
    }

    #[test]
    fn deferred_replay_respects_filters_mixed_pipes_and_fragmented_escapes() {
        let large = || Chunk {
            stream: "out",
            text: "31m中\r\n".repeat(4200),
        };
        let mut s = State {
            rich: true,
            filter: "中".into(),
            ..Default::default()
        };
        s.ingest(vec![large()], true, 8);
        assert!(s.deferred.is_none());
        s.filter.clear();
        s.ingest(
            vec![
                large(),
                Chunk {
                    stream: "err",
                    text: "error".into(),
                },
            ],
            true,
            8,
        );
        assert!(s.deferred.is_some());
        assert!(s.history.plain().ends_with("error"));
        assert_eq!(s.history.blocks.back().unwrap().stream, "err");
        s.materialize();
        assert!(s.history.plain().ends_with("error"));
        s.ingest(
            vec![Chunk {
                stream: "out",
                text: "\x1b[".into(),
            }],
            true,
            8,
        );
        s.ingest(vec![large()], false, 8);
        assert!(s.deferred.is_none());
    }

    #[test]
    fn cold_interleaved_tail_keeps_styles_and_full_copy() {
        let big = || Chunk {
            stream: "out",
            text: "\x1b[31m示例\x1b[0m\r\n".repeat(2300),
        };
        let chunks = || {
            vec![
                Chunk {
                    stream: "err",
                    text: "start\n".into(),
                },
                big(),
                Chunk {
                    stream: "err",
                    text: "warning\n".into(),
                },
                Chunk {
                    stream: "out",
                    text: "end\n".into(),
                },
            ]
        };
        let mut s = State {
            rich: true,
            ..Default::default()
        };
        let mut full = History::default();
        for c in chunks() {
            full.append(c);
        }
        s.ingest(chunks(), true, 16);
        assert!(s.deferred.is_some());
        assert!(full.plain().ends_with(&s.history.plain()));
        assert!(s.history.bytes < TAIL_BYTES);
        s.materialize();
        assert_eq!(s.history.plain(), full.plain());
        let mixed = vec![
            Chunk {
                stream: "err",
                text: "\x1b[".into(),
            },
            big(),
            Chunk {
                stream: "err",
                text: "31mwarning".into(),
            },
        ];
        s.ingest(mixed, true, 12);
        assert!(s.deferred.is_none());
        assert!(s.history.plain().ends_with("\nwarning"));
    }

    #[test]
    fn incremental_matches_survive_incomplete_lines_and_unicode_folding() {
        let mut s = State::default();
        for filter in ["价格", "LOWER", "ΟΣ", "i\u{307}"] {
            s.filter = filter.into();
            s.refresh_filter();
            compare_with_full_scan(&s);
            for (stream, text) in [
                ("out", "İ 价"),
                ("out", "格 \x1b[31"),
                ("out", "mLo"),
                ("err", "WeR\r"),
                ("err", "\nΟΣ"),
                ("out", "Α\nHello\n价格\n"),
                ("err", "\n\0LOWER\nΟΣ\nİ\n"),
            ] {
                s.history.append(Chunk {
                    stream,
                    text: text.into(),
                });
                s.update_filter();
                compare_with_full_scan(&s);
                assert!(!s.update_filter());
            }
        }
        s.history = History::default();
        s.refresh_filter();
        compare_with_full_scan(&s);
    }

    #[test]
    fn incremental_filter_tracks_byte_line_and_block_eviction() {
        let mut s = State {
            filter: "hit".into(),
            ..Default::default()
        };
        s.refresh_filter();
        // Keep only part of a matching head, then expire the rest of it.
        for text in [
            "中文Hit\nx\n".into(),
            "x".repeat(MAX_BYTES - 8),
            "xx".into(),
            "\nHIT\n".repeat(MAX_LINES),
            "hit\nmiss\n".repeat(75),
            "命中hit\n".repeat(MAX_BYTES / 5),
        ] {
            s.history.append(Chunk {
                stream: "out",
                text,
            });
            s.update_filter();
            compare_with_full_scan(&s);
        }
        for i in 0..2200 {
            let text = ["H", "i", "t", "\n", "miss", "\n"][i % 6].into();
            s.history.append(Chunk {
                stream: "out",
                text,
            });
            s.update_filter();
            if i % 47 == 0 || i > 2190 {
                compare_with_full_scan(&s);
            }
        }
    }

    #[test]
    fn shrinking_rebuilds_search_and_resets_keep_the_selected_budget() {
        let mut s = State {
            filter: "hit".into(),
            ..Default::default()
        };
        let text = format!("hit first\n{}hit last", "中🙂".repeat(16000));
        s.history.append(Chunk {
            stream: "out",
            text: text.clone(),
        });
        s.refresh_filter();
        assert_eq!(s.search.hits.len(), 2);
        let small = 32 * 1024;
        assert!(s.set_history_limit(HistoryLimit::new(small)));
        compare_with_full_scan(&s);
        assert_eq!(s.search.hits.len(), 1);
        assert!(s.search.text.ends_with("hit last"));
        assert!(s.history.blocks[0].text.capacity() <= small);
        assert!(text.ends_with(&s.history.plain()));
        s.history.clear();
        s.history.append(Chunk {
            stream: "err",
            text,
        });
        assert!((small - 3..=small).contains(&s.history.bytes));
        assert!(!s.set_history_limit(HistoryLimit::new(64 * 1024)));
        s.history.append(Chunk {
            stream: "out",
            text: "a".repeat(small),
        });
        assert!((small * 2 - 3..=small * 2).contains(&s.history.bytes));
    }

    #[test]
    fn cleaned_ansi_blocks_do_not_retain_large_allocations() {
        let mut h = History::default();
        let text = format!("{}x", "\x1b[31m".repeat(1500));
        for _ in 0..32 {
            h.append(Chunk {
                stream: "out",
                text: text.clone(),
            });
        }
        assert_eq!(h.plain(), "x".repeat(32));
        assert!(h.blocks.iter().all(|b| b.text.capacity() <= 2));
        for _ in 0..HISTORY_BLOCKS {
            h.append(Chunk {
                stream: "out",
                text: "z".into(),
            });
        }
        assert_eq!(h.blocks.len(), HISTORY_BLOCKS);
        assert!(h.blocks.capacity() <= HISTORY_BLOCKS);
        assert_eq!(h.plain(), "z".repeat(HISTORY_BLOCKS));
    }

    #[test]
    fn ansi_crlf_and_nul_survive_pipe_boundaries() {
        let mut h = History::default();
        for (stream, text) in [
            ("out", "\x1b[3"),
            ("err", "错误\r"),
            ("out", "2m好\x1b[0m\0"),
            ("err", "\n!"),
        ] {
            h.append(Chunk {
                stream,
                text: text.to_string(),
            });
        }
        assert_eq!(h.plain(), "错误\n好�!");
    }

    #[test]
    fn batched_history_matches_individual_updates_at_both_limits() {
        for bytes in [32768, 65536, 131072] {
            let make = || History {
                limit: HistoryLimit::new(bytes),
                ..Default::default()
            };
            let mut batch = make();
            let mut reference = make();
            let sample = |i: usize| Chunk {
                stream: if i.is_multiple_of(3) { "err" } else { "out" },
                text: match i % 9 {
                    0 => "日志😀\r".into(),
                    1 => "\u{1b}[3".into(),
                    2 => "1mred\u{1b}[0m\r\n".into(),
                    3 => "\n警告\0".into(),
                    4 => "💚来信\n".repeat(8),
                    _ => "a".repeat(i % 64),
                },
            };
            for n in [40, 5, 1100, 1100, 12, 2010, 10] {
                batch.append_batch((0..n).map(sample));
                for i in 0..n {
                    reference.append(sample(i));
                }
                assert_eq!(batch.plain(), reference.plain());
                assert_eq!(batch.lines, reference.lines);
                assert_eq!(batch.end, reference.end);
                assert_eq!(batch.split_head, reference.split_head);
                assert_eq!(batch.lines, batch.plain().matches('\n').count());
                assert!(batch.bytes <= bytes && batch.lines <= MAX_LINES);
                assert!(batch.blocks.len() <= HISTORY_BLOCKS);
            }
        }
    }

    #[test]
    fn clean_in_place_preserves_multibyte_and_split_crlf() {
        let mut c = Cleaner::default();
        assert_eq!(c.clean("中文\r\n😀\r".into()), "中文\n😀\n");
        assert_eq!(c.clean("\n换行\rOK".into()), "换行\nOK");
        assert_eq!(c.clean("\x1b[31mred\x1b[0m".into()), "red");
    }
    #[test]
    fn short_render_and_filter_retain_history() {
        let mut s = State::default();
        s.history.append(Chunk {
            stream: "out",
            text: format!("First\n{}LOW", "价格\n".repeat(400)),
        });
        s.history.append(Chunk {
            stream: "err",
            text: "Er价\n".into(),
        });
        let (first, skip) = s.history.segments(true, 32);
        assert_eq!(first, 0);
        assert!(skip > 0);
        s.filter = "lower".into();
        s.refresh_filter();
        assert_eq!(s.search.text, "LOWEr价");
        assert_eq!(s.search.hits.len(), 1);
        assert!(s.history.plain().starts_with("First"));
        s.history.append(Chunk {
            stream: "out",
            text: "测".repeat(140000),
        });
        assert!(s.history.plain().len() <= MAX_BYTES);
        s.history.append(Chunk {
            stream: "out",
            text: "x\n".repeat(50000),
        });
        assert_eq!(s.history.plain().lines().count(), MAX_LINES);
    }
}
