//! On-demand, hardware-only log tail. All COM objects stay on the owning UI thread.
use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};
use std::{
    ffi::c_void,
    ptr::{null, null_mut},
};
use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct2D::{
                Common::{D2D_RECT_F, D2D_SIZE_U, D2D1_COLOR_F},
                *,
            },
            DirectWrite::*,
        },
    },
    core::{GUID, HRESULT, Interface, PCWSTR, Type, w},
};
use windows_numerics::Vector2;
use windows_sys::Win32::{
    Foundation::{FreeLibrary, HMODULE},
    System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
};

// Do not pin either graphics DLL in the executable's import table. The
// final renderer returns exactly the references we acquired, even if a
// factory fails. Other components may continue to use their own references.
struct Library(HMODULE);
impl Library {
    unsafe fn load(name: PCWSTR) -> Option<Self> {
        let module =
            unsafe { LoadLibraryExW(name.as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32) };
        if module.is_null() {
            None
        } else {
            Some(Self(module))
        }
    }
}
impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            FreeLibrary(self.0);
        }
    }
}

const fn rgb(r: u8, g: u8, b: u8) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: r as f32 / 255.,
        g: g as f32 / 255.,
        b: b as f32 / 255.,
        a: 1.,
    }
}

struct Factories {
    d2d: ID2D1Factory,
    write: IDWriteFactory,
    // Rust drops fields in declaration order, after all pane resources.
    _d2d: Library,
    _dwrite: Library,
}
impl Factories {
    fn new() -> Option<Self> {
        type CreateD2D = unsafe extern "system" fn(
            D2D1_FACTORY_TYPE,
            *const GUID,
            *const D2D1_FACTORY_OPTIONS,
            *mut *mut c_void,
        ) -> HRESULT;
        type CreateWrite = unsafe extern "system" fn(
            DWRITE_FACTORY_TYPE,
            *const GUID,
            *mut *mut c_void,
        ) -> HRESULT;
        // SAFETY: exact Windows SDK signatures. Both exports come from
        // System32. All COM objects are released before their owning modules.
        unsafe {
            let d2d_module = Library::load(w!("d2d1.dll"))?;
            let write_module = Library::load(w!("dwrite.dll"))?;
            let d2d_create = std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateD2D>(
                GetProcAddress(d2d_module.0, c"D2D1CreateFactory".as_ptr().cast())?,
            );
            let write_create =
                std::mem::transmute::<unsafe extern "system" fn() -> isize, CreateWrite>(
                    GetProcAddress(write_module.0, c"DWriteCreateFactory".as_ptr().cast())?,
                );
            let mut ptr = null_mut();
            d2d_create(
                D2D1_FACTORY_TYPE_SINGLE_THREADED,
                &ID2D1Factory::IID,
                null(),
                &mut ptr,
            )
            .ok()
            .ok()?;
            let d2d = ID2D1Factory::from_abi(ptr).ok()?;
            let mut ptr = null_mut();
            write_create(DWRITE_FACTORY_TYPE_ISOLATED, &IDWriteFactory::IID, &mut ptr)
                .ok()
                .ok()?;
            let write = IDWriteFactory::from_abi(ptr).ok()?;
            Some(Self {
                d2d,
                write,
                _d2d: d2d_module,
                _dwrite: write_module,
            })
        }
    }
}

// No COM reference remains in the cache when the last pane leaves GPU mode.
fn factories() -> Option<Rc<Factories>> {
    thread_local! {
        static LAST: RefCell<Weak<Factories>> = const { RefCell::new(Weak::new()) };
    }
    if let Some(shared) = LAST.with_borrow(Weak::upgrade) {
        return Some(shared);
    }
    let shared = Rc::new(Factories::new()?);
    LAST.set(Rc::downgrade(&shared));
    Some(shared)
}

pub struct Renderer {
    // A single frame, never a history of layouts. Drop DirectWrite objects
    // before the shared factories and the libraries that implement them.
    frame: Option<Frame>,
    brush: ID2D1SolidColorBrush,
    target: ID2D1HwndRenderTarget,
    format: IDWriteTextFormat,
    shared: Rc<Factories>,
    width: f32,
    height: f32,
    line: f32,
    top_padding: f32,
}

struct Frame {
    layout: IDWriteTextLayout,
    height: f32,
    bottom: f32,
    copies: usize,
}

// Each logical line consumes at least one display row. Keep a guard row
// above the clip and do not cut a wrapped line or a UTF-16 character.
fn visible_tail(text: &[u16], rows: usize) -> &[u16] {
    let mut left = rows;
    for (index, &unit) in text.iter().enumerate().rev() {
        if unit == 10 {
            if left == 0 {
                return &text[index + 1..];
            }
            left -= 1;
        }
    }
    text
}

// Repeated status lines need shaping only once, even if they wrap. The
// trailing newline occupies its own blank row in DirectWrite. Distinct
// lines stay together in the usual single layout and draw call.
fn repeated_rows(text: &[u16]) -> (&[u16], usize, bool) {
    let body = text.strip_suffix(&[10]).unwrap_or(text);
    if let Some(end) = body.iter().position(|&unit| unit == 10)
        && end > 0
        && (body.len() + 1).is_multiple_of(end + 1)
    {
        let period = end + 1;
        if body[period..] == body[..body.len() - period] {
            return (
                &body[..end],
                (body.len() + 1) / period,
                body.len() != text.len(),
            );
        }
    }
    (text, 1, false)
}

impl Renderer {
    pub fn new(
        hwnd: *mut core::ffi::c_void,
        w: u32,
        h: u32,
        font_px: i32,
        line_px: i32,
    ) -> Option<Self> {
        if hwnd.is_null() || w == 0 || h == 0 || font_px <= 0 || line_px <= 0 {
            return None;
        }
        let shared = factories()?;
        // The pixel size and font size have already been scaled by the host.
        unsafe {
            let target = shared
                .d2d
                .CreateHwndRenderTarget(
                    &D2D1_RENDER_TARGET_PROPERTIES {
                        r#type: D2D1_RENDER_TARGET_TYPE_HARDWARE,
                        dpiX: 96.,
                        dpiY: 96.,
                        ..Default::default()
                    },
                    &D2D1_HWND_RENDER_TARGET_PROPERTIES {
                        hwnd: HWND(hwnd),
                        pixelSize: D2D_SIZE_U {
                            width: w,
                            height: h,
                        },
                        presentOptions: D2D1_PRESENT_OPTIONS_IMMEDIATELY,
                    },
                )
                .ok()?;
            let brush = target
                .CreateSolidColorBrush(&rgb(0xd5, 0xdd, 0xe8), None)
                .ok()?;
            // Let DirectWrite resolve missing CJK glyphs from the system collection.
            let format = shared
                .write
                .CreateTextFormat(
                    w!("Consolas"),
                    None,
                    DWRITE_FONT_WEIGHT_NORMAL,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    font_px as f32,
                    w!("zh-CN"),
                )
                .ok()?;
            format.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP).ok()?;
            let line = line_px as f32;
            let baseline = (line * 0.5 + font_px as f32 * 0.35).round().min(line);
            format
                .SetLineSpacing(DWRITE_LINE_SPACING_METHOD_UNIFORM, line, baseline)
                .ok()?;
            Some(Self {
                frame: None,
                brush,
                target,
                format,
                shared,
                width: w as f32,
                height: h as f32,
                line,
                top_padding: (h % line_px as u32) as f32,
            })
        }
    }

    pub fn invalidate_text(&mut self) {
        self.frame = None;
    }

    fn shape(&self, text: &[u16]) -> Option<Frame> {
        let tail = visible_tail(text, (self.height / self.line) as usize);
        let (content, copies, blank_row) = repeated_rows(tail);
        if content.len() > u32::MAX as usize {
            return None;
        }
        unsafe {
            let layout = self
                .shared
                .write
                .CreateTextLayout(content, &self.format, self.width, self.height)
                .ok()?;
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics).ok()?;
            Some(Frame {
                layout,
                height: metrics.height,
                bottom: self.height - if blank_row { self.line } else { 0. },
                copies,
            })
        }
    }

    pub fn paint(&mut self, text: &[u16]) -> bool {
        // Shape lazily so several updates before WM_PAINT cost one layout.
        if self.frame.is_none() {
            self.frame = self.shape(text);
        }
        let Some(frame) = &self.frame else {
            return false;
        };
        unsafe {
            self.target.BeginDraw();
            self.target.Clear(Some(&rgb(0x0c, 0x0f, 0x14)));
            // Do not expose half a line or draw beyond the control at the top.
            self.target.PushAxisAlignedClip(
                &D2D_RECT_F {
                    left: 0.,
                    top: self.top_padding,
                    right: self.width,
                    bottom: self.height,
                },
                D2D1_ANTIALIAS_MODE_ALIASED,
            );
            let mut y = frame.bottom;
            for _ in 0..frame.copies {
                y -= frame.height;
                self.target.DrawTextLayout(
                    Vector2 { X: 0., Y: y },
                    &frame.layout,
                    &self.brush,
                    D2D1_DRAW_TEXT_OPTIONS_NONE,
                );
                if y <= 0. {
                    break;
                }
            }
            self.target.PopAxisAlignedClip();
            self.target.EndDraw(None, None).is_ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_tail_respects_newlines_and_wrapped_rows() {
        let units: Vec<_> = "旧行\n中😀文\n第三行\n".encode_utf16().collect();
        assert_eq!(visible_tail(&units, 3), units);
        assert_eq!(
            String::from_utf16(visible_tail(&units, 2)).unwrap(),
            "中😀文\n第三行\n"
        );
        let single = vec![65; 8192];
        assert_eq!(visible_tail(&single, 1), single);
    }

    #[test]
    fn repeated_lines_preserve_blank_and_partial_last_rows() {
        for (s, expected) in [
            ("中文\n中文\n中文\n", 3),
            ("test\ntest", 2),
            ("a\nb\n", 1),
            ("test\ntest\ntes", 1),
            ("a\na\n\n", 1),
            ("\n\n", 1),
            ("", 1),
        ] {
            let units: Vec<_> = s.encode_utf16().collect();
            let (line, copies, blank) = repeated_rows(&units);
            assert_eq!(copies, expected, "{s:?}");
            let mut rebuilt = vec![line; copies].join(&10);
            if blank {
                rebuilt.push(10);
            }
            assert_eq!(rebuilt, units);
        }
    }
}
