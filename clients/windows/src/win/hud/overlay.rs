//! Nonactivating companion windows and event-driven GDI renderer.
use super::locale::{phase_label, tr};
use super::native::*;
use super::{ACTION_MESSAGE, ACTION_MIC, ACTION_OPEN, ACTION_STOP, MAIN_WINDOW};
use crate::hud::{self, BoxPx, Phase};
use std::cell::Cell;
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const STATUS_CLASS: PCWSTR = w!("FreefallHudStatus");
const CONTROL_CLASS: PCWSTR = w!("FreefallHudControl");
const POINT_CLASS: PCWSTR = w!("FreefallGuidePoint");
const CAPTION_CLASS: PCWSTR = w!("FreefallHudCaption");
const POINT_COLOR_KEY: u32 = 0x010203;

fn create_native(class: PCWSTR, title: PCWSTR, ex: WINDOW_EX_STYLE, area: BoxPx) -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(win_err)?;
        CreateWindowExW(
            ex,
            class,
            title,
            WS_POPUP,
            area.x,
            area.y,
            area.width,
            area.height,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(win_err)
    }
}

fn rounded(hwnd: HWND, b: BoxPx, radius: i32) -> Result<(), String> {
    // SAFETY: SetWindowRgn owns the region if successful, else we free it.
    unsafe {
        let rgn = CreateRoundRectRgn(0, 0, b.width + 1, b.height + 1, radius, radius);
        if rgn.0.is_null() {
            return Err("Unable to create the HUD shape".into());
        }
        if SetWindowRgn(hwnd, Some(rgn), true) == 0 {
            let _ = DeleteObject(rgn.into());
            return Err("Unable to apply the HUD shape".into());
        }
    }
    Ok(())
}

fn place(hwnd: HWND, b: BoxPx, show: bool, rounded_radius: bool) -> Result<(), String> {
    // SAFETY: position our own windows only, never activate them and never
    // raise the launcher or system pointer.
    unsafe {
        SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            b.x,
            b.y,
            b.width,
            b.height,
            SWP_NOACTIVATE | if show { SWP_SHOWWINDOW } else { SET_WINDOW_POS_FLAGS(0) },
        )
        .map_err(win_err)?;
        if rounded_radius {
            rounded(hwnd, b, hud::scale(hud::RADIUS * 2, dpi(hwnd)))?;
        }
        if show {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
    }
    Ok(())
}

/// All these HWNDs are UI-thread-owned; only this object shows/positions them.
/// A marker has no interactive region; its pixels are not mistaken for input.
pub struct HudWindows {
    status: HWND,
    control: HWND,
    point: HWND,
    caption: HWND,
    anchor: Cell<Option<POINT>>,
    work: Cell<BoxPx>,
    voice: Cell<bool>,
}

impl HudWindows {
    pub fn new() -> Result<Self, String> {
        register(STATUS_CLASS, Some(paint_wndproc), HBRUSH::default())?;
        register(CONTROL_CLASS, Some(paint_wndproc), HBRUSH::default())?;
        register(POINT_CLASS, Some(paint_wndproc), HBRUSH::default())?;
        register(CAPTION_CLASS, Some(paint_wndproc), HBRUSH::default())?;
        let work = cursor_work_area()?;
        let area = BoxPx {
            x: work.x,
            y: work.y,
            width: 1,
            height: 1,
        };
        let base = WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_LAYERED;
        let status = create_native(STATUS_CLASS, w!("Freefall"), base | WS_EX_TRANSPARENT, area)?;
        let mut out = Self {
            status,
            control: HWND::default(),
            point: HWND::default(),
            caption: HWND::default(),
            anchor: Cell::new(None),
            work: Cell::new(work),
            voice: Cell::new(false),
        };
        out.control = create_native(CONTROL_CLASS, w!("Stop"), base, area)?;
        out.point = create_native(POINT_CLASS, w!("Freefall Guide"), base | WS_EX_TRANSPARENT, area)?;
        out.caption = create_native(CAPTION_CLASS, w!("Freefall answer"), base | WS_EX_TRANSPARENT, area)?;
        // SAFETY: layered windows; status/control are opaque at 248/255,
        // marker has an exact color key and a hollow center.
        unsafe {
            SetLayeredWindowAttributes(status, COLORREF(0), 248, LWA_ALPHA).map_err(win_err)?;
            SetLayeredWindowAttributes(out.control, COLORREF(0), 255, LWA_ALPHA).map_err(win_err)?;
            SetLayeredWindowAttributes(out.point, color(POINT_COLOR_KEY), 255, LWA_COLORKEY).map_err(win_err)?;
            SetLayeredWindowAttributes(out.caption, COLORREF(0), 248, LWA_ALPHA).map_err(win_err)?;
        }
        for hwnd in [out.status, out.control, out.point, out.caption] {
            excluded(hwnd).map_err(|e| format!("{e}. Freefall needs Windows 10 2004 or later for a safe HUD."))?;
        }
        out.set_phase(Phase::Connecting, "");
        Ok(out)
    }

    pub(super) fn work(&self) -> BoxPx {
        self.work.get()
    }

    pub fn status_hwnd(&self) -> HWND {
        self.status
    }
    pub fn button_hwnd(&self) -> HWND {
        self.control
    }
    pub fn point_hwnd(&self) -> HWND {
        self.point
    }
    pub fn caption_hwnd(&self) -> HWND {
        self.caption
    }

    /// Before the task begins select the monitor of the current pointer,
    /// not on every mouse move. The HUD remains anchored and never chases
    /// the real pointer across screens.
    pub fn show(&self) -> Result<(), String> {
        let work = cursor_work_area()?;
        self.work.set(work);
        // First position in that monitor so GetDpiForWindow uses its scale.
        let probe = BoxPx {
            x: work.x,
            y: work.y,
            width: 1,
            height: 1,
        };
        place(self.status, probe, false, false)?;
        place(self.control, probe, false, false)?;
        self.reflow()
    }

    pub(super) fn reflow(&self) -> Result<(), String> {
        // Re-read the work area so a taskbar relocation or display change
        // cannot place the control outside the visible monitor.
        let work = self.work.get();
        let anchor = POINT {
            x: work.x + work.width / 2,
            y: work.y + work.height / 2,
        };
        let (work, _) = work_area(anchor)?;
        self.work.set(work);
        let (s, c) = hud::layout(work, dpi(self.status), self.voice.get());
        place(self.status, s, true, true)?;
        place(self.control, c, true, true)?;
        Ok(())
    }

    pub fn hide(&self) {
        // SAFETY: none of our windows are activated by hiding them.
        unsafe {
            for h in [self.status, self.control, self.point, self.caption] {
                let _ = ShowWindow(h, SW_HIDE);
            }
        }
    }

    pub fn set_phase(&self, phase: Phase, detail: &str) {
        unsafe {
            SetWindowLongPtrW(self.status, GWLP_USERDATA, phase.color() as isize);
        }
        let value = format!("{}\n{}", phase_label(phase), bounded(detail, 2_000));
        set_text(self.status, &value);
        // SAFETY: repaint only the status; no full-screen animation timer.
        unsafe {
            let _ = InvalidateRect(Some(self.status), None, false);
        }
    }

    pub(super) fn controls(&self, voice: bool, active: bool) -> Result<(), String> {
        self.voice.set(voice);
        // Actions and colours never depend on translated window text.
        unsafe {
            SetWindowLongPtrW(
                self.control,
                GWLP_USERDATA,
                if voice {
                    ACTION_MIC
                } else if active {
                    ACTION_STOP
                } else {
                    ACTION_OPEN
                } as isize,
            );
        }
        set_text(
            self.control,
            if voice {
                tr("Finish speech | Stop", "结束录音 | 停止")
            } else if active {
                tr("Stop", "停止")
            } else {
                tr("Open", "打开")
            },
        );
        if unsafe { IsWindowVisible(self.status).as_bool() } {
            self.reflow()?;
        }
        unsafe {
            let _ = InvalidateRect(Some(self.control), None, false);
        }
        Ok(())
    }

    /// A transient ring around a valid global point supplied by the core
    /// mapping. Check it is still on a display; never clamp a stale point
    /// into a different app or move the native cursor.
    pub fn point(&self, x: f64, y: f64) -> Result<(), String> {
        if !x.is_finite()
            || !y.is_finite()
            || x < i32::MIN as f64
            || x > i32::MAX as f64
            || y < i32::MIN as f64
            || y > i32::MAX as f64
        {
            self.clear_point();
            return Err("Guide point outside desktop".into());
        }
        let p = POINT {
            x: x.round() as i32,
            y: y.round() as i32,
        };
        let (_, monitor) = work_area(p)?;
        if p.x < monitor.left || p.y < monitor.top || p.x >= monitor.right || p.y >= monitor.bottom {
            self.clear_point();
            return Err("Guide point not on a display".into());
        }
        place(
            self.point,
            BoxPx {
                x: p.x,
                y: p.y,
                width: 1,
                height: 1,
            },
            false,
            false,
        )?;
        let n = hud::scale(42, dpi(self.point));
        place(
            self.point,
            BoxPx {
                x: p.x - n / 2,
                y: p.y - n / 2,
                width: n,
                height: n,
            },
            true,
            false,
        )?;
        unsafe {
            let _ = InvalidateRect(Some(self.point), None, false);
        }
        self.anchor.set(Some(p));
        if unsafe { IsWindowVisible(self.caption).as_bool() } {
            self.say(&window_text(self.caption))?;
        }
        Ok(())
    }

    pub fn clear_point(&self) {
        self.anchor.set(None);
        unsafe {
            let _ = ShowWindow(self.point, SW_HIDE);
        }
    }

    /// Readable, multi-line on-screen text, associated with a guide point
    /// where available. It does not accept mouse input or obscure the target
    /// intentionally; the separate stop window remains interactive.
    pub fn say(&self, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            self.clear_caption();
            return Ok(());
        }
        let anchor = self.anchor.get();
        let work = if let Some(p) = anchor {
            work_area(p)?.0
        } else {
            self.work.get()
        };
        place(
            self.caption,
            BoxPx {
                x: work.x,
                y: work.y,
                width: 1,
                height: 1,
            },
            false,
            false,
        )?;
        let b = hud::caption_layout(work, dpi(self.caption), anchor.map(|p| (p.x, p.y)));
        set_text(self.caption, &bounded(text, 1_000));
        place(self.caption, b, true, true)?;
        unsafe {
            let _ = InvalidateRect(Some(self.caption), None, false);
        }
        Ok(())
    }

    pub fn clear_caption(&self) {
        unsafe {
            let _ = ShowWindow(self.caption, SW_HIDE);
        }
    }
}

impl Drop for HudWindows {
    fn drop(&mut self) {
        // SAFETY: on the window-creating thread, handles were created by us.
        unsafe {
            for hwnd in [self.status, self.control, self.point, self.caption] {
                if !hwnd.0.is_null() {
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

fn is_class(hwnd: HWND, expected: &str) -> bool {
    let mut name = [0u16; 64];
    // SAFETY: caller owns HWND and buffer.
    let n = unsafe { GetClassNameW(hwnd, &mut name) }.max(0) as usize;
    String::from_utf16_lossy(&name[..n]) == expected
}

pub(super) fn draw_text(
    hdc: HDC,
    rc: RECT,
    text: &str,
    rgb: u32,
    dpi: u32,
    typography: (i32, i32),
    flags: DRAW_TEXT_FORMAT,
) {
    let mut buf: Vec<u16> = text.encode_utf16().collect();
    if buf.is_empty() {
        return;
    }
    let mut rc = rc;
    let f = font(dpi, typography.0, typography.1);
    // SAFETY: HDC from BeginPaint, valid local text buffer; GDI font released.
    unsafe {
        let old = SelectObject(hdc, f.into());
        SetBkMode(hdc, TRANSPARENT);
        SetTextColor(hdc, color(rgb));
        DrawTextW(hdc, &mut buf, &mut rc, flags | DT_NOPREFIX);
        SelectObject(hdc, old);
        let _ = DeleteObject(f.into());
    }
}

pub(super) fn fill(hdc: HDC, rect: &RECT, rgb: u32) {
    // SAFETY: transient brush used while painting only.
    unsafe {
        let brush = CreateSolidBrush(color(rgb));
        FillRect(hdc, rect, brush);
        let _ = DeleteObject(brush.into());
    }
}

fn disc(hdc: HDC, x: i32, y: i32, radius: i32, rgb: u32) {
    // SAFETY: transient brush, no pen border.
    unsafe {
        let brush = CreateSolidBrush(color(rgb));
        let oldb = SelectObject(hdc, brush.into());
        let oldp = SelectObject(hdc, GetStockObject(NULL_PEN));
        let _ = Ellipse(hdc, x - radius, y - radius, x + radius, y + radius);
        SelectObject(hdc, oldp);
        SelectObject(hdc, oldb);
        let _ = DeleteObject(brush.into());
    }
}

fn ring(hdc: HDC, rect: &RECT, dpi: u32) {
    fill(hdc, rect, POINT_COLOR_KEY);
    // Two outlines keep the marker legible against dark/light app content.
    // Color key leaves its center and exterior transparent to the user.
    unsafe {
        let oldb = SelectObject(hdc, GetStockObject(HOLLOW_BRUSH));
        for (width, rgb) in [(5, 0xFFFFFF), (3, hud::CANOPY)] {
            let pen = CreatePen(PS_SOLID, hud::scale(width, dpi), color(rgb));
            let old = SelectObject(hdc, pen.into());
            let pad = hud::scale(4, dpi);
            let _ = Ellipse(
                hdc,
                rect.left + pad,
                rect.top + pad,
                rect.right - pad,
                rect.bottom - pad,
            );
            SelectObject(hdc, old);
            let _ = DeleteObject(pen.into());
        }
        SelectObject(hdc, oldb);
    }
}

fn paint(hwnd: HWND) {
    let mut ps = PAINTSTRUCT::default();
    // SAFETY: WM_PAINT paired with EndPaint on this thread. One repaint
    // occurs when state/position changes; no busy render loop.
    unsafe {
        let dc = BeginPaint(hwnd, &mut ps);
        let mut r = RECT::default();
        let _ = GetClientRect(hwnd, &mut r);
        let dp = dpi(hwnd);
        let px = |n| hud::scale(n, dp);
        if is_class(hwnd, "FreefallGuidePoint") {
            ring(dc, &r, dp);
        } else if is_class(hwnd, "FreefallHudCaption") {
            fill(dc, &r, hud::SURFACE);
            let title = RECT {
                left: px(13),
                top: px(8),
                right: r.right - px(12),
                bottom: px(28),
            };
            draw_text(dc, title, "Freefall", hud::CANOPY, dp, (12, 600), DT_SINGLELINE);
            let body = RECT {
                top: px(30),
                bottom: r.bottom - px(10),
                ..title
            };
            draw_text(
                dc,
                body,
                &window_text(hwnd),
                hud::INK,
                dp,
                (14, 400),
                DT_WORDBREAK | DT_END_ELLIPSIS,
            );
        } else if is_class(hwnd, "FreefallHudControl") {
            let label = window_text(hwnd);
            fill(dc, &r, hud::SURFACE);
            let style = DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS;
            if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == ACTION_MIC as isize {
                let right = (r.right * 3) / 5;
                let left = RECT { right, ..r };
                let rr = RECT { left: right, ..r };
                draw_text(
                    dc,
                    left,
                    tr("Finish speech", "结束录音"),
                    hud::INK,
                    dp,
                    (12, 600),
                    style,
                );
                fill(
                    dc,
                    &RECT {
                        left: right,
                        right: right + 1,
                        top: px(9),
                        bottom: r.bottom - px(9),
                    },
                    0x4B4D56,
                );
                draw_text(dc, rr, tr("Stop", "停止"), hud::CUTAWAY, dp, (13, 600), style);
            } else {
                draw_text(
                    dc,
                    r,
                    &label,
                    if GetWindowLongPtrW(hwnd, GWLP_USERDATA) == ACTION_STOP as isize {
                        hud::CUTAWAY
                    } else {
                        hud::INK
                    },
                    dp,
                    (14, 600),
                    style,
                );
            }
        } else {
            fill(dc, &r, hud::SURFACE);
            let title = window_text(hwnd);
            let (phase, detail) = title.split_once('\n').unwrap_or((&title, ""));
            let accent = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as u32;
            disc(dc, px(18), r.bottom / 2, px(5), accent);
            let body = RECT {
                left: px(30),
                top: px(6),
                right: r.right - px(12),
                bottom: px(23),
            };
            draw_text(
                dc,
                body,
                phase,
                hud::INK,
                dp,
                (13, 600),
                DT_SINGLELINE | DT_END_ELLIPSIS,
            );
            let body = RECT {
                top: px(25),
                bottom: r.bottom - px(4),
                ..body
            };
            draw_text(
                dc,
                body,
                detail,
                hud::INK2,
                dp,
                (12, 400),
                DT_SINGLELINE | DT_END_ELLIPSIS,
            );
        }
        let _ = EndPaint(hwnd, &ps);
    }
}

extern "system" fn paint_wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_PAINT => {
            paint(hwnd);
            LRESULT(0)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST if !is_class(hwnd, "FreefallHudControl") => LRESULT(HTTRANSPARENT as isize),
        WM_LBUTTONUP if is_class(hwnd, "FreefallHudControl") => {
            let control = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as usize;
            let mut rect = RECT::default();
            let _ = unsafe { GetClientRect(hwnd, &mut rect) };
            // This window alone is interactive, with no SetCapture or focus.
            // Stop is always at far right; model cannot dismiss its own consent.
            let x = (lp.0 & 0xffff) as i16 as i32;
            let action = if control == ACTION_OPEN {
                ACTION_OPEN
            } else if control == ACTION_MIC && x < rect.right * 3 / 5 {
                ACTION_MIC
            } else {
                ACTION_STOP
            };
            MAIN_WINDOW.with(|parent| {
                let w = parent.get();
                if !w.0.is_null() {
                    let _ = unsafe { PostMessageW(Some(w), ACTION_MESSAGE, WPARAM(action), LPARAM(0)) };
                }
            });
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
}
