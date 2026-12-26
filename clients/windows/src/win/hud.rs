//! Windows GUI entry points. UI drawing is separated from task orchestration
//! and from the small shared Win32 utilities. The core remains shared with
//! the terminal and Linux clients.
mod launcher;
mod locale;
mod native;
mod overlay;
mod preferences;
mod task;
mod theme;

pub use launcher::main;
pub use native::show_error;
pub use overlay::HudWindows;

use std::cell::Cell;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::WM_APP;

const ACTION_MESSAGE: u32 = WM_APP + 1;
const ACTION_STOP: usize = 1;
const ACTION_MIC: usize = 2;
const ACTION_OPEN: usize = 3;

thread_local! {
    static MAIN_WINDOW: Cell<HWND> = const { Cell::new(HWND(std::ptr::null_mut())) };
}
