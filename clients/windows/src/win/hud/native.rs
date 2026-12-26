//! Small Win32 utilities shared by launcher and overlay; no session state.
use crate::hud::{self, BoxPx};
use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::EnableWindow;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

pub(super) fn win_err(error: windows::core::Error) -> String {
    error.to_string()
}

pub(super) fn wide(s: &str) -> Vec<u16> {
    // Win32 labels are NUL-terminated; an embedded NUL in remote text
    // is not allowed to change the mode or the control window's actions.
    s.replace('\0', " ").encode_utf16().chain(Some(0)).collect()
}

pub(super) fn color(rgb: u32) -> COLORREF {
    COLORREF(((rgb & 255) << 16) | (rgb & 0xff00) | (rgb >> 16))
}

pub(super) fn bounded(s: &str, max: usize) -> String {
    // Character-safe truncation; control characters are never needed in HUD.
    s.chars().filter(|c| !c.is_control() || *c == '\n').take(max).collect()
}

pub(super) fn set_text(window: HWND, value: &str) {
    let text = wide(value);
    // SAFETY: text lives through this synchronous call on the UI thread.
    unsafe {
        let _ = SetWindowTextW(window, PCWSTR(text.as_ptr()));
    }
}

pub(super) fn window_text(window: HWND) -> String {
    // SAFETY: an owned HWND, buffer remains valid for the call.
    unsafe {
        let len = GetWindowTextLengthW(window).clamp(0, 16_384) as usize;
        let mut text = vec![0u16; len + 1];
        let count = GetWindowTextW(window, &mut text).max(0) as usize;
        String::from_utf16_lossy(&text[..count])
    }
}

pub(super) fn child_handle(parent: HWND, id: i32) -> Option<HWND> {
    // SAFETY: parent is our own top-level window.
    unsafe { GetDlgItem(Some(parent), id).ok() }
}

pub(super) fn child_text(parent: HWND, id: i32) -> String {
    child_handle(parent, id).map(window_text).unwrap_or_default()
}

pub(super) fn set_child_text(parent: HWND, id: i32, text: &str) {
    if let Some(child) = child_handle(parent, id) {
        set_text(child, text);
    }
}

pub(super) fn enable_child(parent: HWND, id: i32, enabled: bool) {
    if let Some(child) = child_handle(parent, id) {
        // SAFETY: our own child control.
        unsafe {
            let _ = EnableWindow(child, enabled);
        }
    }
}

pub(super) fn message(parent: Option<HWND>, title: &str, text: &str, flags: MESSAGEBOX_STYLE) -> MESSAGEBOX_RESULT {
    let title = wide(title);
    let text = wide(text);
    // SAFETY: both strings live until the native dialog returns.
    unsafe { MessageBoxW(parent, PCWSTR(text.as_ptr()), PCWSTR(title.as_ptr()), flags) }
}

pub fn show_error(text: &str) {
    message(None, "Freefall", text, MB_OK | MB_ICONERROR);
}

pub(super) fn register(class: PCWSTR, wndproc: WNDPROC, background: HBRUSH) -> Result<(), String> {
    // SAFETY: a stable static class name and wndproc.
    unsafe {
        let instance = GetModuleHandleW(None).map_err(win_err)?;
        let wc = WNDCLASSW {
            lpfnWndProc: wndproc,
            hInstance: instance.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW).map_err(win_err)?,
            hbrBackground: background,
            ..Default::default()
        };
        if RegisterClassW(&wc) == 0 {
            // A test or second launcher in the same process can reuse it.
            let mut info = WNDCLASSW::default();
            if GetClassInfoW(Some(instance.into()), class, &mut info).is_err() {
                return Err(windows::core::Error::from_thread().to_string());
            }
        }
    }
    Ok(())
}

/// Windows 10 2004+ genuinely supports EXCLUDEFROMCAPTURE. Older systems
/// can silently substitute WDA_MONITOR (black area), so read back the value.
pub(super) fn excluded(hwnd: HWND) -> Result<(), String> {
    // SAFETY: HWND is a top-level window we own.
    unsafe {
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).map_err(win_err)?;
        let mut actual = 0;
        GetWindowDisplayAffinity(hwnd, &mut actual).map_err(win_err)?;
        if actual != WDA_EXCLUDEFROMCAPTURE.0 {
            return Err("Windows could not exclude the Freefall HUD from its own capture".into());
        }
    }
    Ok(())
}

pub(super) fn work_area(point: POINT) -> Result<(BoxPx, RECT), String> {
    // SAFETY: native monitor handle for these global coordinates.
    unsafe {
        let mon = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(mon, &mut info).as_bool() {
            return Err("No usable monitor for Freefall".into());
        }
        let r = info.rcWork;
        Ok((
            BoxPx {
                x: r.left,
                y: r.top,
                width: r.right - r.left,
                height: r.bottom - r.top,
            },
            info.rcMonitor,
        ))
    }
}

pub(super) fn cursor_work_area() -> Result<BoxPx, String> {
    let mut pointer = POINT::default();
    // SAFETY: valid out parameter, no input sent.
    unsafe {
        GetCursorPos(&mut pointer).map_err(win_err)?;
    }
    work_area(pointer).map(|(work, _)| work)
}

pub(super) fn dpi(hwnd: HWND) -> u32 {
    // SAFETY: a valid owned window; fallback used if DPI is unavailable.
    unsafe { GetDpiForWindow(hwnd).max(96) }
}

pub(super) fn font(dpi: u32, size: i32, weight: i32) -> HFONT {
    // SAFETY: GDI creates a handle we own; select it out before deleting.
    unsafe {
        CreateFontW(
            -hud::scale(size, dpi),
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}
