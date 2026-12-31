//! Keep the native auto-checkbox for keyboard, accessibility and BM_* messages.
//! Draw its caption once: classic disabled buttons emboss text on dark surfaces.
use super::*;
use windows_sys::Win32::UI::{
    Input::KeyboardAndMouse::IsWindowEnabled,
    Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
};

pub(super) unsafe fn install(hwnd: HWND) {
    SetWindowSubclass(hwnd, Some(checkbox_proc), 1, 0);
}

unsafe extern "system" fn checkbox_proc(
    hwnd: HWND,
    msg: u32,
    wp: WPARAM,
    lp: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            paint(hwnd, dc);
            EndPaint(hwnd, &ps);
            0
        }
        WM_PRINTCLIENT => {
            paint(hwnd, wp as HDC);
            0
        }
        WM_ERASEBKGND => 1,
        WM_NCDESTROY => {
            RemoveWindowSubclass(hwnd, Some(checkbox_proc), id);
            DefSubclassProc(hwnd, msg, wp, lp)
        }
        WM_ENABLE | BM_SETCHECK | BM_SETSTATE | WM_SETFOCUS | WM_KILLFOCUS | WM_UPDATEUISTATE => {
            let result = DefSubclassProc(hwnd, msg, wp, lp);
            if IsWindow(hwnd) != 0 {
                InvalidateRect(hwnd, null(), 0);
            }
            result
        }
        _ => DefSubclassProc(hwnd, msg, wp, lp),
    }
}

unsafe fn paint(hwnd: HWND, dc: HDC) {
    if dc.is_null() {
        return;
    }
    let saved = SaveDC(dc);
    if saved == 0 {
        return;
    }
    let dpi = GetDpiForWindow(hwnd).max(96);
    let px = |n| draw::px(n, dpi);
    let mut rc = RECT::default();
    GetClientRect(hwnd, &mut rc);
    let enabled = IsWindowEnabled(hwnd) != 0;
    let state = SendMessageW(hwnd, BM_GETSTATE, 0, 0) as u32;
    let checked = state & BST_CHECKED != 0;
    let focused = enabled && state & BST_FOCUS != 0;
    let brush = GetStockObject(DC_BRUSH);
    SetDCBrushColor(dc, BG);
    FillRect(dc, &rc, brush);

    let edge = if !enabled {
        if checked { MUTED } else { BUTTON }
    } else if state & BST_PUSHED != 0 {
        ACCENT_PRESSED
    } else if checked || focused {
        ACCENT
    } else {
        MUTED
    };
    let size = px(14);
    let top = (rc.bottom - size) / 2;
    let mut square = RECT {
        left: 0,
        top,
        right: size,
        bottom: top + size,
    };
    SetDCBrushColor(dc, edge);
    FillRect(dc, &square, brush);
    if checked {
        // A solid tick scales with the control. No font fallback or extra GDI objects.
        let tick = [(2, 7), (4, 6), (6, 8), (11, 3), (12, 5), (6, 11)].map(|(x, y)| POINT {
            x: px(x),
            y: top + px(y),
        });
        SelectObject(dc, GetStockObject(NULL_PEN));
        SelectObject(dc, brush);
        SetDCBrushColor(dc, ON_ACCENT);
        Polygon(dc, tick.as_ptr(), tick.len() as i32);
    } else {
        InflateRect(&mut square, -px(1), -px(1));
        SetDCBrushColor(dc, INPUT);
        FillRect(dc, &square, brush);
    }

    let mut text = [0u16; 128];
    let len = GetWindowTextW(hwnd, text.as_mut_ptr(), text.len() as i32);
    SelectObject(dc, SendMessageW(hwnd, WM_GETFONT, 0, 0) as HFONT);
    SetTextColor(dc, if enabled { TEXT } else { MUTED });
    SetBkMode(dc, TRANSPARENT as i32);
    rc.left = px(20);
    DrawTextW(
        dc,
        text.as_ptr(),
        len,
        &mut rc,
        DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
    if focused && SendMessageW(hwnd, WM_QUERYUISTATE, 0, 0) as u32 & UISF_HIDEFOCUS == 0 {
        let mut extent = SIZE::default();
        GetTextExtentPoint32W(dc, text.as_ptr(), len, &mut extent);
        rc.right = rc.right.min(rc.left + extent.cx + px(2));
        rc.left -= px(2);
        DrawFocusRect(dc, &rc);
    }
    RestoreDC(dc, saved);
}
