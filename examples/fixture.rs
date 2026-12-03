//! An inert process to find and stop. `window` adds a plain visible window.
//! A text file of the same name beside it is printed as a client's answer, until input ends.
//! Built as a console program so it can also run inside PowerShell like a CLI session.

use rustery_monitor::win::wide;
use std::ptr::{null, null_mut};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

fn main() {
    let answer = std::env::current_exe().unwrap().with_extension("txt");
    if let Ok(answer) = std::fs::read_to_string(answer) {
        println!("{answer}");
        std::io::stdin().lines().for_each(drop);
        return;
    }
    if std::env::args().nth(1).as_deref() != Some("window") {
        println!("fixture {}", std::process::id());
        std::thread::sleep(std::time::Duration::from_secs(600));
        return;
    }
    // SAFETY: a stock window class on this thread, pumped until it is destroyed.
    unsafe {
        let hwnd = CreateWindowExW(
            0,
            wide("STATIC").as_ptr(),
            wide("Rustery fixture").as_ptr(),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            200,
            200,
            320,
            160,
            null_mut(),
            null_mut(),
            null_mut(),
            null(),
        );
        assert!(!hwnd.is_null());
        let mut msg = MSG::default();
        while IsWindow(hwnd) != 0 && GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            DispatchMessageW(&msg);
        }
    }
}
