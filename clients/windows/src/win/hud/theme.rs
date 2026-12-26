//! Native controls retain tab order, keyboard focus and accessibility names.
use super::native::{color, dpi, window_text};
use super::overlay::{draw_text, fill};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::UI::Controls::{DRAWITEMSTRUCT, ODS_DISABLED, ODS_FOCUS, ODS_SELECTED};
use windows::Win32::UI::WindowsAndMessaging::GetDlgCtrlID;

pub(super) fn colors(wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        let dc = HDC(wp.0 as *mut _);
        let id = GetDlgCtrlID(HWND(lp.0 as *mut _));
        let input = matches!(id, 101 | 103 | 106 | 112);
        let bg = if input { COLOR_WINDOW } else { COLOR_BTNFACE };
        SetBkColor(dc, COLORREF(GetSysColor(bg)));
        SetTextColor(
            dc,
            color(match id {
                201 => 0x182132,
                202 | 206 | 208 => 0x505968,
                _ => 0x263345,
            }),
        );
        LRESULT(GetSysColorBrush(bg).0 as isize)
    }
}

pub(super) fn button(item: &DRAWITEMSTRUCT, primary: bool) {
    let dc = item.hDC;
    let mut r = item.rcItem;
    let d = dpi(item.hwndItem);
    let px = |n| crate::hud::scale(n, d);
    let pressed = item.itemState.0 & ODS_SELECTED.0 != 0;
    let disabled = item.itemState.0 & ODS_DISABLED.0 != 0;
    let bg = match (disabled, primary, pressed) {
        (true, _, _) => 0xe2e4e7,
        (_, true, true) => 0xe9552c,
        (_, true, false) => 0xff794d,
        (_, false, true) => 0xd7e0ec,
        _ => 0xffffff,
    };
    unsafe {
        fill(dc, &r, GetSysColor(COLOR_BTNFACE).swap_bytes() >> 8);
        let brush = CreateSolidBrush(color(bg));
        let old = SelectObject(dc, brush.into());
        let pen = SelectObject(dc, GetStockObject(NULL_PEN));
        let _ = RoundRect(dc, r.left, r.top, r.right, r.bottom, px(16), px(16));
        SelectObject(dc, pen);
        SelectObject(dc, old);
        let _ = DeleteObject(brush.into());
        draw_text(
            dc,
            r,
            &window_text(item.hwndItem),
            if disabled { 0x68758c } else { 0x172236 },
            d,
            (14, 600),
            DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS,
        );
        if item.itemState.0 & ODS_FOCUS.0 != 0 {
            let _ = InflateRect(&mut r, -px(4), -px(4));
            let _ = DrawFocusRect(dc, &r);
        }
    }
}
