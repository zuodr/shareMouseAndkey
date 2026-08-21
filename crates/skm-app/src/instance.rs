//! One GUI at a time: a second launch tells the first window to show itself.

pub enum Claim {
    Primary(InstanceGuard),
    AlreadyRunning,
}

/// Keeps the singleton lock alive for the life of the process.
pub struct InstanceGuard {
    #[cfg(windows)]
    _mutex: isize,
    #[cfg(windows)]
    restore: isize,
    #[cfg(unix)]
    _lock: Option<std::os::unix::net::UnixListener>,
}

pub fn claim() -> Claim {
    #[cfg(windows)]
    {
        win::claim()
    }
    #[cfg(unix)]
    {
        unix::claim()
    }
    #[cfg(not(any(windows, unix)))]
    {
        Claim::Primary(InstanceGuard {})
    }
}

/// Wake the already-running window and tell the user it is still open.
pub fn activate_existing() {
    #[cfg(windows)]
    win::activate_existing();
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").args(["-a", "SKM"]).spawn();
    }
}

pub fn alert_already_running() {
    #[cfg(windows)]
    win::alert_already_running();
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("osascript")
            .args([
                "-e",
                r#"display dialog "SKM 已经在运行，已切换到现有窗口。" with title "程序已在运行" buttons {"好"} default button 1"#,
            ])
            .status();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        eprintln!("SKM 已经在运行。");
    }
}

/// Wait until another process (or ourselves) asks the window to come back.
pub fn spawn_restore_waiter(guard: &InstanceGuard, on_restore: impl Fn() + Send + 'static) {
    #[cfg(windows)]
    {
        let handle = guard.restore;
        if handle == 0 {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("skm-restore".into())
            .spawn(move || loop {
                if win::wait_restore(handle) {
                    on_restore();
                } else {
                    break;
                }
            });
    }
    #[cfg(not(windows))]
    {
        let _ = (guard, on_restore);
    }
}

pub fn show_window(hwnd_bits: isize) {
    #[cfg(windows)]
    win::show_hwnd(hwnd_bits);
    #[cfg(not(windows))]
    let _ = hwnd_bits;
}

/// Quit this process and start a fresh copy of the same .app.
///
/// Accessibility grants often do not attach to a process that started before the
/// user flipped the switch. Clicking the Dock icon reactivates that old process,
/// so the permission check keeps failing until we actually exec a new one.
pub fn relaunch_self() -> ! {
    #[cfg(target_os = "macos")]
    {
        macos_relaunch();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let exe = std::env::current_exe().unwrap_or_default();
        if !exe.as_os_str().is_empty() {
            let _ = std::process::Command::new(&exe).args(std::env::args_os().skip(1)).spawn();
        }
        std::process::exit(0);
    }
}

#[cfg(target_os = "macos")]
fn macos_relaunch() -> ! {
    let sock = crate::config::config_dir().join("gui.lock.sock");
    let _ = std::fs::remove_file(&sock);

    let app = std::env::current_exe().ok().and_then(|exe| {
        exe.ancestors()
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("app"))
            .map(|p| p.to_path_buf())
    });

    if let Some(app) = app {
        let path = app.to_string_lossy().replace('\'', "'\\''");
        let _ = std::process::Command::new("/bin/sh")
            .args(["-c", &format!("sleep 0.7; /usr/bin/open -n '{path}'")])
            .spawn();
    }
    std::process::exit(0);
}

pub fn close_window(hwnd_bits: isize) {
    #[cfg(windows)]
    win::close_hwnd(hwnd_bits);
    #[cfg(not(windows))]
    let _ = hwnd_bits;
}

#[cfg(unix)]
mod unix {
    use super::{Claim, InstanceGuard};
    use std::os::unix::net::{UnixListener, UnixStream};

    pub fn claim() -> Claim {
        let dir = crate::config::config_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("gui.lock.sock");

        if UnixStream::connect(&path).is_ok() {
            return Claim::AlreadyRunning;
        }
        let _ = std::fs::remove_file(&path);
        match UnixListener::bind(&path) {
            Ok(listener) => Claim::Primary(InstanceGuard {
                _lock: Some(listener),
            }),
            Err(_) => Claim::AlreadyRunning,
        }
    }
}

#[cfg(windows)]
mod win {
    use super::{Claim, InstanceGuard};
    use windows::core::w;
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, HANDLE, HWND, LPARAM, WPARAM, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateMutexW, OpenEventW, SetEvent, WaitForSingleObject, EVENT_MODIFY_STATE,
        INFINITE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AllowSetForegroundWindow, BringWindowToTop, FindWindowW, MessageBoxW, PostMessageW,
        SetForegroundWindow, ShowWindow, ASFW_ANY, MB_ICONINFORMATION, MB_OK, SW_RESTORE, SW_SHOW,
        WM_CLOSE,
    };

    const MUTEX_NAME: windows::core::PCWSTR = w!("Local\\SKM.GuiSingleton");
    const EVENT_NAME: windows::core::PCWSTR = w!("Local\\SKM.GuiRestore");
    const WINDOW_TITLE: windows::core::PCWSTR = w!("SKM");

    pub fn claim() -> Claim {
        unsafe {
            let mutex = match CreateMutexW(None, true, MUTEX_NAME) {
                Ok(h) => h,
                Err(_) => {
                    return Claim::Primary(InstanceGuard {
                        _mutex: 0,
                        restore: create_restore_event(),
                    });
                }
            };
            if GetLastError() == ERROR_ALREADY_EXISTS {
                let _ = CloseHandle(mutex);
                return Claim::AlreadyRunning;
            }
            Claim::Primary(InstanceGuard {
                _mutex: handle_bits(mutex),
                restore: create_restore_event(),
            })
        }
    }

    fn create_restore_event() -> isize {
        unsafe {
            CreateEventW(None, false, false, EVENT_NAME)
                .map(handle_bits)
                .unwrap_or(0)
        }
    }

    pub fn activate_existing() {
        unsafe {
            if let Ok(event) = OpenEventW(EVENT_MODIFY_STATE, false, EVENT_NAME) {
                let _ = SetEvent(event);
                let _ = CloseHandle(event);
            }
        }
        show_existing_window();
    }

    pub fn alert_already_running() {
        unsafe {
            let _ = MessageBoxW(
                None,
                w!("SKM 已经在运行，已切换到现有窗口。"),
                w!("程序已在运行"),
                MB_OK | MB_ICONINFORMATION,
            );
        }
    }

    pub fn wait_restore(handle_bits: isize) -> bool {
        if handle_bits == 0 {
            return false;
        }
        let handle = HANDLE(handle_bits as *mut core::ffi::c_void);
        unsafe { WaitForSingleObject(handle, INFINITE) == WAIT_OBJECT_0 }
    }

    pub fn show_hwnd(hwnd_bits: isize) {
        if hwnd_bits == 0 {
            show_existing_window();
            return;
        }
        show_window(HWND(hwnd_bits as *mut core::ffi::c_void));
    }

    pub fn close_hwnd(hwnd_bits: isize) {
        if hwnd_bits == 0 {
            return;
        }
        let hwnd = HWND(hwnd_bits as *mut core::ffi::c_void);
        unsafe {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }

    fn show_existing_window() {
        unsafe {
            if let Ok(hwnd) = FindWindowW(windows::core::PCWSTR::null(), WINDOW_TITLE) {
                show_window(hwnd);
            }
        }
    }

    fn show_window(hwnd: HWND) {
        unsafe {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }
    }

    fn handle_bits(handle: HANDLE) -> isize {
        handle.0 as isize
    }
}
