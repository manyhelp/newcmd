//! GDI paints only the bars around the native text controls. All geometry is in DIPs.
#![allow(unsafe_op_in_unsafe_fn)]
use std::ptr::null_mut;
use windows_sys::Win32::{Foundation::*, Graphics::Gdi::*};

pub const BG: u32 = 0x101319;
pub const BOARD: u32 = 0x0c0f14;
pub const BAR: u32 = 0x191e27;
pub const LINE: u32 = 0x333c49;
pub const TEXT: u32 = 0xe5ebf5;
pub const SOFT: u32 = 0x9caec5;
// RGB here, converted once to COLORREF for native controls.
pub const ACCENT: u32 = 0x73aeff;
pub const ON_ACCENT: u32 = 0x081c39;
const ACCENT_HOVER: u32 = 0x96c3ff;
pub const ACCENT_PRESSED: u32 = 0x5997ed;
pub const RED: u32 = 0xff858e;
pub const SEL: u32 = 0x2c3542;
pub const DIM: u32 = 0x566172;
pub const fn rgb(c: u32) -> u32 {
    c.swap_bytes() >> 8
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}
pub fn px(n: i32, dpi: u32) -> i32 {
    (n * dpi as i32 + 48) / 96
}
pub fn dip(n: i32, dpi: u32) -> i32 {
    (n * 96 + dpi as i32 / 2) / dpi as i32
}
#[derive(Clone, Copy, Default)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}
pub fn area(x: i32, y: i32, w: i32, h: i32) -> Area {
    Area { x, y, w, h }
}
impl Area {
    pub fn rect(self, dpi: u32) -> RECT {
        RECT {
            left: px(self.x, dpi),
            top: px(self.y, dpi),
            right: px(self.x + self.w, dpi),
            bottom: px(self.y + self.h, dpi),
        }
    }
    pub fn inset(self, n: i32) -> Self {
        area(self.x + n, self.y + n, self.w - 2 * n, self.h - 2 * n)
    }
    pub fn has(self, x: i32, y: i32) -> bool {
        x >= self.x && y >= self.y && x < self.x + self.w && y < self.y + self.h
    }
}
pub const REG: usize = 0;
pub const BOLD: usize = 1;
pub const SMALL: usize = 2;
pub const MONO: usize = 3;
pub const ICON: usize = 4;
pub struct Fonts(pub [HFONT; 5]);
impl Fonts {
    pub unsafe fn new(dpi: u32) -> Self {
        let font = |face: &str, size, weight| {
            CreateFontW(
                -px(size, dpi),
                0,
                0,
                0,
                weight,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                0,
                0,
                CLEARTYPE_QUALITY as u32,
                0,
                wide(face).as_ptr(),
            )
        };
        Self([
            font("Microsoft YaHei UI", 13, 400),
            font("Microsoft YaHei UI", 13, 600),
            font("Microsoft YaHei UI", 12, 400),
            font("Consolas", 12, 400),
            font("Segoe MDL2 Assets", 14, 400),
        ])
    }
}
impl Drop for Fonts {
    fn drop(&mut self) {
        for font in self.0 {
            unsafe {
                DeleteObject(font);
            }
        }
    }
}

pub struct Hit {
    pub pos: Area,
    pub cmd: i32,
    pub hint: String,
    pub double: bool,
}

// The bounding box of a hot button and a hint at the bottom often spans
// almost the entire client. Preserve the separate rectangles until BitBlt.
#[repr(C)]
#[derive(Default)]
struct Damage {
    header: RGNDATAHEADER,
    rects: [RECT; 8],
}
impl Damage {
    unsafe fn pending(hwnd: HWND) -> Self {
        let mut data = Self::default();
        let region = CreateRectRgn(0, 0, 0, 0);
        if !region.is_null() {
            if GetUpdateRgn(hwnd, region, 0) == COMPLEXREGION
                && GetRegionData(
                    region,
                    size_of::<Self>() as u32,
                    (&mut data as *mut Self).cast(),
                ) == 0
            {
                data.header.nCount = 0;
            }
            DeleteObject(region);
        }
        data
    }

    fn pieces<'a>(&'a self, paint: &'a RECT) -> &'a [RECT] {
        let bounds = self.header.rcBound;
        let count = self.header.nCount as usize;
        // Too fragmented or changed between GetUpdateRgn and BeginPaint.
        if count < 2
            || count > self.rects.len()
            || bounds.left != paint.left
            || bounds.top != paint.top
            || bounds.right != paint.right
            || bounds.bottom != paint.bottom
        {
            return std::slice::from_ref(paint);
        }
        &self.rects[..count]
    }
}

fn overlaps(a: RECT, b: RECT) -> bool {
    a.left < b.right && a.top < b.bottom && b.left < a.right && b.top < a.bottom
}

// An origin translated in physical pixels preserves DPI rounding at every
// edge. A tile is owned only for this paint, including when the window resizes.
struct Tile {
    rect: RECT,
    dc: HDC,
    bitmap: HBITMAP,
}
impl Tile {
    unsafe fn new(dest: HDC, rect: RECT) -> Option<Self> {
        let dc = CreateCompatibleDC(dest);
        if dc.is_null() {
            return None;
        }
        let bitmap = CreateCompatibleBitmap(dest, rect.right - rect.left, rect.bottom - rect.top);
        if bitmap.is_null() {
            DeleteDC(dc);
            return None;
        }
        let tile = Self { rect, dc, bitmap };
        if SelectObject(dc, bitmap).is_null()
            || SetViewportOrgEx(dc, -rect.left, -rect.top, null_mut()) == 0
        {
            return None;
        }
        Some(tile)
    }
}
impl Drop for Tile {
    fn drop(&mut self) {
        if !self.bitmap.is_null() {
            unsafe {
                // Release the DC's selection before deleting the bitmap.
                DeleteDC(self.dc);
                DeleteObject(self.bitmap);
            }
        }
    }
}

pub struct Canvas<'a> {
    tiles: Vec<Tile>,
    dpi: u32,
    fonts: &'a Fonts,
    pub hot: i32,
    pub hits: Vec<Hit>,
}
impl<'a> Canvas<'a> {
    // Paint into a compatible bitmap, never over the child text windows (WS_CLIPCHILDREN).
    pub unsafe fn paint(
        hwnd: HWND,
        dpi: u32,
        fonts: &'a Fonts,
        hot: i32,
        draw: impl FnOnce(&mut Self),
    ) -> Option<Vec<Hit>> {
        let damage = Damage::pending(hwnd);
        let mut ps = PAINTSTRUCT::default();
        let dest = BeginPaint(hwnd, &mut ps);
        let bounds = ps.rcPaint;
        if dest.is_null() || bounds.left >= bounds.right || bounds.top >= bounds.bottom {
            EndPaint(hwnd, &ps);
            return None;
        }
        let pieces = damage.pieces(&bounds);
        let mut tiles = Vec::with_capacity(pieces.len());
        for &rect in pieces {
            if let Some(tile) = Tile::new(dest, rect) {
                tiles.push(tile);
            } else {
                // Under GDI resource pressure, paint through the clipped
                // BeginPaint DC directly. EndPaint owns its lifetime.
                tiles.clear();
                tiles.push(Tile {
                    rect: bounds,
                    dc: dest,
                    bitmap: null_mut(),
                });
                break;
            }
        }
        for tile in &tiles {
            SetBkMode(tile.dc, TRANSPARENT as i32);
            SetDCBrushColor(tile.dc, rgb(BG));
            FillRect(tile.dc, &tile.rect, GetStockObject(DC_BRUSH));
        }
        let mut cv = Self {
            tiles,
            dpi,
            fonts,
            hot,
            hits: Vec::with_capacity(54),
        };
        // Layout runs once so small paints still rebuild the complete hit map.
        draw(&mut cv);
        for tile in &cv.tiles {
            if !tile.bitmap.is_null() {
                let r = tile.rect;
                BitBlt(
                    dest,
                    r.left,
                    r.top,
                    r.right - r.left,
                    r.bottom - r.top,
                    tile.dc,
                    r.left,
                    r.top,
                    SRCCOPY,
                );
            }
        }
        EndPaint(hwnd, &ps);
        Some(cv.hits)
    }
    fn targets(&self, rect: RECT) -> impl Iterator<Item = HDC> + '_ {
        self.tiles
            .iter()
            .filter(move |tile| overlaps(tile.rect, rect))
            .map(|t| t.dc)
    }
    pub fn fill(&self, r: Area, color: u32) {
        if r.w <= 0 || r.h <= 0 {
            return;
        }
        let rect = r.rect(self.dpi);
        for dc in self.targets(rect) {
            unsafe {
                SetDCBrushColor(dc, rgb(color));
                FillRect(dc, &rect, GetStockObject(DC_BRUSH));
            }
        }
    }
    pub fn pill(&self, r: Area, color: u32, rad: i32) {
        let mut rect = r.rect(self.dpi);
        rect.right += 1;
        rect.bottom += 1;
        for dc in self.targets(rect) {
            unsafe {
                SelectObject(dc, GetStockObject(NULL_PEN));
                SelectObject(dc, GetStockObject(DC_BRUSH));
                SetDCBrushColor(dc, rgb(color));
                let d = px(2 * rad, self.dpi);
                RoundRect(dc, rect.left, rect.top, rect.right, rect.bottom, d, d);
            }
        }
    }
    pub fn text_width(&self, msg: &str, font: usize) -> i32 {
        unsafe {
            let mut size = SIZE::default();
            let text = wide(msg);
            let dc = self.tiles[0].dc;
            SelectObject(dc, self.fonts.0[font]);
            GetTextExtentPoint32W(dc, text.as_ptr(), text.len() as i32 - 1, &mut size);
            dip(size.cx, self.dpi)
        }
    }
    pub fn label(&self, r: Area, msg: &str, font: usize, color: u32, center: bool) {
        if r.w <= 0 || msg.is_empty() {
            return;
        }
        let rect = r.rect(self.dpi);
        let mut text = None;
        for dc in self.targets(rect) {
            unsafe {
                SelectObject(dc, self.fonts.0[font]);
                SetTextColor(dc, rgb(color));
                let s = text.get_or_insert_with(|| wide(msg));
                let mut bounds = rect;
                DrawTextW(
                    dc,
                    s.as_ptr(),
                    (s.len() - 1) as i32,
                    &mut bounds,
                    DT_SINGLELINE
                        | DT_VCENTER
                        | DT_NOPREFIX
                        | DT_END_ELLIPSIS
                        | if center { DT_CENTER } else { DT_LEFT },
                );
            }
        }
    }
    pub fn hit(&mut self, pos: Area, cmd: i32, hint: &str, double: bool) {
        self.hits.push(Hit {
            pos,
            cmd,
            hint: hint.to_owned(),
            double,
        });
    }
    pub fn tool(
        &mut self,
        pos: Area,
        cmd: i32,
        glyph: &str,
        hint: &str,
        color: u32,
        enabled: bool,
    ) {
        if enabled {
            if self.hot == cmd {
                self.pill(pos.inset(1), 0x333f50, 4)
            }
            self.hit(pos, cmd, hint, false);
        }
        self.label(pos, glyph, ICON, if enabled { color } else { DIM }, true);
    }
    pub fn button(&mut self, pos: Area, cmd: i32, label: &str, accent: bool, enabled: bool) {
        let hot = enabled && self.hot == cmd;
        let bg = if accent && enabled {
            if hot { ACCENT_HOVER } else { ACCENT }
        } else if hot {
            0x374252
        } else if enabled {
            SEL
        } else {
            0x1d232c
        };
        self.pill(pos, bg, 5);
        self.label(
            pos,
            label,
            REG,
            if !enabled {
                DIM
            } else if accent {
                ON_ACCENT
            } else {
                TEXT
            },
            true,
        );
        if enabled {
            self.hit(pos, cmd, label, false)
        }
    }
    pub fn layout_icon(&self, x: i32, y: i32, n: usize, col: u32, bg: u32) {
        self.fill(area(x, y, 15, 12), col);
        self.fill(area(x + 1, y + 1, 13, 10), bg);
        if n >= 2 {
            self.fill(area(x + 7, y, 1, 12), col);
        }
        if n >= 3 {
            let d = if n == 3 { 7 } else { 0 };
            self.fill(area(x + d, y + 6, 15 - d, 1), col);
        }
    }
}

pub fn copy(hwnd: HWND, text: &str) -> Result<(), String> {
    use windows_sys::Win32::System::{DataExchange::*, Memory::*, Ole::CF_UNICODETEXT};
    let content = wide(text);
    unsafe {
        let mem = GlobalAlloc(GMEM_MOVEABLE, content.len() * 2);
        if mem.is_null() {
            return Err("剪贴板分配失败".into());
        }
        let ptr = GlobalLock(mem) as *mut u16;
        if ptr.is_null() {
            GlobalFree(mem);
            return Err("无法写入剪贴板".into());
        }
        std::ptr::copy_nonoverlapping(content.as_ptr(), ptr, content.len());
        GlobalUnlock(mem);
        if OpenClipboard(hwnd) == 0 {
            GlobalFree(mem);
            return Err("剪贴板正在使用，请稍后重试".into());
        }
        let handle = if EmptyClipboard() != 0 {
            SetClipboardData(CF_UNICODETEXT as u32, mem)
        } else {
            null_mut()
        };
        CloseClipboard();
        if handle.is_null() {
            GlobalFree(mem);
            return Err("复制失败".into());
        }
    }
    Ok(())
}

// Update just the clock glyphs. A timer tick must not invalidate full panes,
// allocate a screen-sized bitmap or touch a Rich Edit selection.
pub unsafe fn draw_clock(hwnd: HWND, dpi: u32, font: HFONT, area: Area, text: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::IsWindowVisible;
    if IsWindowVisible(hwnd) == 0 {
        return;
    }
    let dc = GetDC(hwnd);
    if dc.is_null() {
        return;
    }
    let old = SelectObject(dc, font);
    SetTextColor(dc, rgb(SOFT));
    SetBkColor(dc, rgb(BAR));
    let rect = area.rect(dpi);
    let text = wide(text);
    let len = (text.len() - 1) as i32;
    let mut size = SIZE::default();
    GetTextExtentPoint32W(dc, text.as_ptr(), len, &mut size);
    let x = rect.left + (rect.right - rect.left - size.cx) / 2;
    let y = rect.top + (rect.bottom - rect.top - size.cy) / 2;
    ExtTextOutW(
        dc,
        x,
        y,
        ETO_OPAQUE | ETO_CLIPPED,
        &rect,
        text.as_ptr(),
        len as u32,
        std::ptr::null(),
    );
    SelectObject(dc, old);
    ReleaseDC(hwnd, dc);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn separated_hover_and_hint_stay_sparse_at_fractional_dpi() {
        let mut damage = Damage::default();
        let top = area(740, 8, 80, 30).rect(120);
        let bottom = area(32, 777, 961, 23).rect(120);
        let bounds = area(32, 8, 961, 792).rect(120);
        damage.header.rcBound = bounds;
        damage.header.nCount = 2;
        damage.rects[..2].copy_from_slice(&[top, bottom]);
        let pieces = damage.pieces(&bounds);
        assert_eq!(pieces.len(), 2);
        let middle = area(40, 120, 880, 580).rect(120);
        assert!(pieces.iter().all(|r| !overlaps(*r, middle)));
        assert!(overlaps(top, area(738, 10, 4, 4).rect(120)));
        assert!(!overlaps(top, area(820, 8, 1, 30).rect(120)));
        assert_eq!(damage.pieces(&middle).len(), 1);
        damage.header.nCount = 9;
        assert_eq!(damage.pieces(&bounds).len(), 1);
    }
}
