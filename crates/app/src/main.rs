//! The window, and the icon next to the clock. It only shows what the background program says and passes
//! on what the user asks for, so closing it stops nothing.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod update;
#[cfg(windows)]
mod windows;

fn main() {
    #[cfg(windows)]
    windows::main();
    #[cfg(not(windows))]
    eprintln!("The window is only there on Windows so far. Use trove-engine here.");
}
