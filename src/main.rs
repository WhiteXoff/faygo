#![cfg_attr(windows, windows_subsystem = "windows")]

// faygo — single-binary Faygo Connect client.
//
//   faygo            -> GUI (default, single-instance via org.faygo.Gui1)
//   faygo gui        -> GUI
//   faygo daemon     -> single-owner D-Bus VPN supervisor + live SNI tray
//   faygo tray       -> standalone SNI tray over org.faygo.Connect1
//   faygo <verb>     -> CLI commands

mod cli;
mod core;
mod daemon;
mod gui;
mod tray;

use std::process::exit;

#[cfg(windows)]
pub(crate) fn win_error_box(title: &str, msg: &str) {
    use windows_sys::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
    let mut t: Vec<u16> = title.encode_utf16().collect();
    t.push(0);
    let mut m: Vec<u16> = msg.encode_utf16().collect();
    m.push(0);
    unsafe {
        MessageBoxW(std::ptr::null_mut(), m.as_ptr(), t.as_ptr(), MB_OK | MB_ICONERROR);
    }
}

fn install_panic_hook() {
    #[cfg(windows)]
    std::panic::set_hook(Box::new(|info| {
        let msg = format!("panic: {info}");
        core::log_line(&msg);
        win_error_box("Faygo Connect — Ошибка", &msg);
    }));
}

fn main() {
    install_panic_hook();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(|s| s.as_str()) {
        None | Some("gui") | Some("--gui") | Some("-g") => {
            let minimized = args.iter().any(|a| a == "--minimized" || a == "--hidden" || a == "-m");
            exit(gui::run(minimized));
        }
        Some("daemon") => exit(daemon::run()),
        Some("tray") => exit(tray::run()),
        _ => exit(cli::dispatch(&args)),
    };
}
