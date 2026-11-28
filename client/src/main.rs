// Launch as a GUI application on Windows: no console window when started from
// Explorer, the Start Menu, or a desktop shortcut.
#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod api;
mod audio;
mod avatar;
mod config;
mod events;
mod native;
mod net;
mod screen;
mod sounds;
mod theme;
mod ui;
mod updater;

use eframe::egui;

#[cfg(target_os = "windows")]
mod single_instance {
    use std::ffi::c_void;

    const ERROR_ALREADY_EXISTS: u32 = 183;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;

    unsafe extern "system" {
        fn CreateMutexW(attrs: *const c_void, initial_owner: i32, name: *const u16) -> *mut c_void;
        fn GetLastError() -> u32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn FindWindowW(class_name: *const u16, window_name: *const u16) -> *mut c_void;
        fn ShowWindow(hwnd: *mut c_void, cmd_show: i32) -> i32;
        fn SetForegroundWindow(hwnd: *mut c_void) -> i32;
    }

    pub struct InstanceGuard(*mut c_void);

    impl Drop for InstanceGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub fn restore_main_window() {
        unsafe {
            let title = wide("Wireline");
            let hwnd = FindWindowW(std::ptr::null(), title.as_ptr());
            if !hwnd.is_null() {
                ShowWindow(hwnd, SW_SHOW);
                ShowWindow(hwnd, SW_RESTORE);
                SetForegroundWindow(hwnd);
            }
        }
    }

    /// Acquires a per-user Windows named mutex. If Wireline is already running
    /// (even hidden in the system tray), brings its existing window to the front
    /// and returns `None` so this duplicate process exits immediately.
    pub fn acquire() -> Option<InstanceGuard> {
        let name = wide("Local\\WirelineDesktopSingleInstanceMutex");
        let handle = unsafe { CreateMutexW(std::ptr::null(), 1, name.as_ptr()) };
        if handle.is_null() {
            return Some(InstanceGuard(std::ptr::null_mut()));
        }
        if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
            unsafe {
                CloseHandle(handle);
            }
            restore_main_window();
            return None;
        }
        Some(InstanceGuard(handle))
    }
}

fn main() -> eframe::Result<()> {
    #[cfg(target_os = "windows")]
    let _instance_guard = match single_instance::acquire() {
        Some(g) => g,
        None => return Ok(()),
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Wireline")
            .with_inner_size([1120.0, 740.0])
            .with_min_inner_size([760.0, 520.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Wireline",
        options,
        Box::new(|cc| Ok(Box::new(ui::SkyApp::new(cc)))),
    )
}
