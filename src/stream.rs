//! Accelerate continuous stdout only. On interaction we restore the same native
//! Rich Edit transcript used for navigation, selection and accessibility.
use crate::gpu;
use std::{
    ptr::{null, null_mut},
    time::{Duration, Instant},
};
use windows_sys::Win32::{
    Foundation::{HWND, RECT},
    Graphics::Gdi::*,
    UI::WindowsAndMessaging::*,
};
use windows_sys::core::w;

pub const IDLE: usize = 0x42c7;
const BURST: usize = 2048;
const GAP: Duration = Duration::from_millis(620);

#[derive(Default)]
pub struct Stream {
    last: Option<Instant>,
    consecutive: u8,
    gpu: bool,
    failed: bool,
    device: Option<gpu::Renderer>,
    text: Vec<u16>,
    size: (i32, i32),
    font: i32,
    line: i32,
    gdi: Option<Font>,
}

struct Font(HFONT);
impl Drop for Font {
    fn drop(&mut self) {
        unsafe {
            DeleteObject(self.0);
        }
    }
}

// Compare the previous preview while encoding the new one. Reuse its
// allocation, copying only after the first changed unit. Input can be split
// across different pipe reads even when the resulting screen is identical.
fn update_text<'a>(text: &mut Vec<u16>, parts: impl Iterator<Item = &'a str>) -> bool {
    let mut units = parts.flat_map(str::encode_utf16);
    for index in 0..text.len() {
        let Some(unit) = units.next() else {
            text.truncate(index);
            return true;
        };
        if text[index] != unit {
            text.truncate(index);
            text.push(unit);
            text.extend(units);
            return true;
        }
    }
    let old = text.len();
    text.extend(units);
    text.len() != old
}

impl Stream {
    fn gpu_ready(&self) -> bool {
        self.gpu && !self.failed && (self.device.is_some() || self.consecutive >= 7)
    }

    pub fn active(&self) -> bool {
        !self.text.is_empty()
    }
    pub fn heavy(&mut self, bytes: usize) -> bool {
        let now = Instant::now();
        let close = self.last.is_some_and(|t| now.duration_since(t) < GAP);
        self.last = Some(now);
        self.consecutive = if bytes < BURST {
            0
        } else if close {
            self.consecutive.saturating_add(1)
        } else {
            1
        };
        self.consecutive >= 3
    }
    pub fn stop(&mut self, hwnd: HWND) {
        if self.text.capacity() != 0 || self.device.is_some() || self.gdi.is_some() {
            unsafe {
                KillTimer(hwnd, IDLE);
                RemovePropW(hwnd, w!("NewCmd.TailBackend"));
            }
            self.device = None;
            self.gdi = None;
            self.text = Vec::new();
        }
        self.consecutive = 0;
        self.last = None;
    }
    pub fn enable(&mut self, enabled: bool) {
        self.gpu = enabled;
        self.failed = false;
    }
    pub fn queue<'a>(
        &mut self,
        hwnd: HWND,
        rect: RECT,
        font: i32,
        line: i32,
        parts: impl Iterator<Item = &'a str>,
    ) -> bool {
        let size = (rect.right, rect.bottom);
        if size.0 <= 0 || size.1 <= 0 {
            return false;
        }
        let resized = self.font != font || self.line != line || self.size != size;
        if resized {
            self.device = None;
            self.gdi = None;
        }
        self.size = size;
        self.font = font;
        self.line = line;
        let changed = update_text(&mut self.text, parts);
        if changed && let Some(device) = &mut self.device {
            device.invalidate_text();
        }
        if self.text.is_empty() {
            self.stop(hwnd);
            return false;
        }
        unsafe {
            if SetTimer(hwnd, IDLE, 850, None) == 0 {
                self.stop(hwnd);
                return false;
            }
            // Continuing output extends the idle deadline even if the visible
            // text repeats. Do not skip the initial transition from GDI to GPU.
            if changed || resized || (self.device.is_none() && self.gpu_ready()) {
                InvalidateRect(hwnd, null(), 0);
            }
        }
        true
    }
    // Hardware is deliberately lazy. No DX device is allocated for quiet
    // processes. A lost target falls back to GDI without delaying later frames.
    pub fn paint(&mut self, hwnd: HWND) -> bool {
        let mut ps = PAINTSTRUCT::default();
        let dc = unsafe { BeginPaint(hwnd, &mut ps) };
        if dc.is_null() {
            return false;
        }
        let mut done = false;
        // Ignore short-lived bursts. Creating a driver device for a one-off
        // stack trace would have a higher cost than drawing a handful of rows.
        if self.gpu_ready() {
            if self.device.is_none() {
                self.device = gpu::Renderer::new(
                    hwnd,
                    self.size.0 as u32,
                    self.size.1 as u32,
                    self.font,
                    self.line,
                );
            }
            done = self
                .device
                .as_mut()
                .is_some_and(|renderer| renderer.paint(&self.text));
            if done {
                self.gdi = None;
            } else {
                self.failed = true;
                self.device = None;
            }
        }
        if !done {
            done = self.paint_gdi(dc);
        }
        unsafe {
            if done {
                // Expose the active renderer for non-intrusive acceptance checks.
                let mode = if self.device.is_some() {
                    2usize
                } else {
                    1usize
                };
                SetPropW(hwnd, w!("NewCmd.TailBackend"), mode as _);
            }
            EndPaint(hwnd, &ps);
        }
        done
    }
    fn paint_gdi(&mut self, dc: HDC) -> bool {
        unsafe {
            if self.gdi.is_none() {
                let f = CreateFontW(
                    -self.font,
                    0,
                    0,
                    0,
                    400,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET.into(),
                    0,
                    0,
                    CLEARTYPE_QUALITY.into(),
                    0,
                    w!("Consolas"),
                );
                if f.is_null() {
                    return false;
                }
                self.gdi = Some(Font(f));
            }
            let old = SelectObject(dc, self.gdi.as_ref().unwrap().0);
            let bg = SetBkColor(dc, 0x140f0c);
            let fg = SetTextColor(dc, 0xe8ddd5);
            let ok = self.rows(dc);
            SetTextColor(dc, fg);
            SetBkColor(dc, bg);
            SelectObject(dc, old);
            ok
        }
    }
    // Work backwards by logical line. Only measure and draw the rows inside
    // the client area. An opaque row replaces clearing a second, full bitmap.
    fn rows(&self, dc: HDC) -> bool {
        let (width, mut bottom) = self.size;
        let mut lines = Vec::with_capacity(8);
        'lines: for mut text in self.text.rsplit(|u| *u == 10) {
            lines.clear();
            loop {
                let mut fit = 0;
                let mut size = Default::default();
                if !text.is_empty()
                    && unsafe {
                        GetTextExtentExPointW(
                            dc,
                            text.as_ptr(),
                            (text.len() as i32).min(width + 1),
                            width,
                            &mut fit,
                            null_mut(),
                            &mut size,
                        )
                    } == 0
                {
                    return false;
                }
                if fit == 0 && !text.is_empty() {
                    return false;
                }
                let (head, tail) = text.split_at(fit as usize);
                lines.push(head);
                if tail.is_empty() {
                    break;
                }
                text = tail;
            }
            for row in lines.iter().rev() {
                if bottom < self.line {
                    break 'lines;
                }
                let top = bottom - self.line;
                let r = RECT {
                    left: 0,
                    top,
                    right: width,
                    bottom,
                };
                if unsafe {
                    ExtTextOutW(
                        dc,
                        0,
                        top + (self.line - self.font) / 2,
                        ETO_CLIPPED | ETO_OPAQUE,
                        &r,
                        row.as_ptr(),
                        row.len() as u32,
                        null(),
                    )
                } == 0
                {
                    return false;
                }
                bottom = top;
                if bottom <= 0 {
                    return true;
                }
            }
        }
        let r = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom,
        };
        unsafe { ExtTextOutW(dc, 0, 0, ETO_OPAQUE, &r, null(), 0, null()) != 0 }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn repeated_previews_reuse_the_buffer_across_fragment_boundaries() {
        let mut text = Vec::with_capacity(64);
        let original = text.as_ptr();
        for (parts, changed) in [
            (["中😀", "文"], true),
            (["中", "😀文"], false),
            (["中😁文", "!"], true),
            (["中😁文", ""], true),
            (["中😁文", "更多"], true),
            (["", ""], true),
            (["", ""], false),
        ] {
            assert_eq!(update_text(&mut text, parts.into_iter()), changed);
            assert_eq!(String::from_utf16(&text).unwrap(), parts.concat());
            assert_eq!(text.as_ptr(), original);
        }
    }

    #[test]
    fn promote_repeating_output_only_after_seven_batches() {
        let mut s = Stream::default();
        s.enable(true);
        for batch in 1..=8 {
            s.heavy(BURST);
            assert_eq!(s.gpu_ready(), batch >= 7);
        }
        s.failed = true;
        assert!(!s.gpu_ready());
        s.enable(false);
        assert!(!s.gpu_ready());
    }

    #[test]
    fn only_accelerate_sustained_output() {
        let mut s = Stream::default();
        assert!(!s.heavy(BURST));
        assert!(!s.heavy(BURST));
        assert!(s.heavy(BURST));
        assert!(!s.heavy(10));
        assert!(!s.heavy(BURST));
        s.last = Some(Instant::now() - GAP);
        assert!(!s.heavy(BURST));
        assert!(!s.heavy(BURST));
    }
}
