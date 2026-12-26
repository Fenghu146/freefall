//! Native GUI entry point; the original CLI remains available separately.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    let result = freefall_windows::win::hud::main();
    if let Err(e) = result {
        if std::env::args().any(|a| a == "--self-test") {
            eprintln!("{e}");
        } else {
            freefall_windows::win::hud::show_error(&e);
        }
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("freefall-gui runs on Windows only");
    std::process::exit(2);
}
