//! Windows implementation of the platform traits.

pub mod capture;
pub mod clipboard;
pub mod formats;
pub mod idle;
pub mod inject;
pub mod keymap;

/// Marker placed in `dwExtraInfo` so our own `SendInput` events can be recognised
/// by the low-level hooks. Third-party injected keys must not use this value.
pub(crate) const SKM_INJECT_COOKIE: usize = 0x534B4D31;

pub use capture::WindowsCapture;
pub use clipboard::WindowsClipboard;
pub use inject::WindowsInjector;

use crate::{Error, Result};
use skm_core::screen::ScreenGeometry;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
    SM_YVIRTUALSCREEN,
};

/// Opts this process into per-monitor DPI awareness.
///
/// Without it Windows reports *scaled* coordinates to a non-aware process: a 3840x2160
/// display at 150% scaling appears to be 2560x1440, and every cursor position the
/// product computes is silently wrong on any machine that is not at 100% scaling.
///
/// Must run before any window is created or any metric is queried. Safe to call twice -
/// the second call simply fails and is ignored.
pub fn ensure_dpi_awareness() {
    // SAFETY: no arguments to validate; the call only affects this process and is
    // documented as safe to invoke before UI creation.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Bounding box of the whole virtual desktop, spanning every attached monitor.
pub fn screen_geometry() -> Result<ScreenGeometry> {
    ensure_dpi_awareness();
    // SAFETY: GetSystemMetrics takes a documented index and returns 0 on failure.
    let (w, h) = unsafe {
        (
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    if w <= 0 || h <= 0 {
        return Err(Error::Api("virtual screen reported zero size".into()));
    }
    Ok(ScreenGeometry::new(w, h))
}

/// Top-left corner of the virtual desktop.
///
/// Non-zero whenever a secondary monitor sits above or to the left of the primary one,
/// in which case absolute coordinates must be offset by it.
pub(crate) fn virtual_desktop_origin() -> (i32, i32) {
    // SAFETY: as above.
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
        )
    }
}

/// 让本进程免于系统的后台节流。
///
/// Windows 会给「不在前台」的进程套上 EcoQoS：降调度优先级、把线程挪到能效核、
/// 压低 CPU 频率。对普通程序无所谓，对这里是致命的 —— 边缘穿梭要靠持续到达的
/// 鼠标事件累积推力，事件率一掉，用户推到边上却怎么也过不去，把窗口切回前台
/// 又立刻恢复。这正是那个「后台待一会就卡住」的来源。
///
/// 失败不影响功能，只是回到被节流的状态，所以静默忽略。
pub fn disable_background_throttling() {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, SetProcessInformation, ProcessPowerThrottling,
        ABOVE_NORMAL_PRIORITY_CLASS, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        PROCESS_POWER_THROTTLING_EXECUTION_SPEED, PROCESS_POWER_THROTTLING_STATE,
    };

    // ControlMask 选中「执行速度」这一项，StateMask 留 0 表示关闭对它的节流。
    let mut state = PROCESS_POWER_THROTTLING_STATE {
        Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };

    // SAFETY: 结构体已按文档填好版本与长度，句柄取自当前进程。
    unsafe {
        let process = GetCurrentProcess();
        if let Err(e) = SetProcessInformation(
            process,
            ProcessPowerThrottling,
            &mut state as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
        ) {
            tracing::debug!(error = %e, "无法关闭进程节流，可能是较旧的 Windows");
        }

        // 略高于普通优先级即可。用 HIGH 会和系统进程抢，得不偿失。
        if let Err(e) = SetPriorityClass(process, ABOVE_NORMAL_PRIORITY_CLASS) {
            tracing::debug!(error = %e, "无法提升进程优先级");
        }
    }
}

/// 把当前线程标为输入处理线程：优先级拉高，并免于线程级节流。
///
/// 低级钩子的回调必须在 `LowLevelHooksTimeout`（默认 300ms）内返回，否则系统会
/// 静默摘掉钩子，表现为输入共享毫无征兆地停止工作。被降频的线程更容易撞上这个
/// 上限，所以钩子线程要单独保护。
pub(crate) fn protect_input_thread() {
    use windows::Win32::System::Threading::{
        GetCurrentThread, SetThreadInformation, SetThreadPriority, ThreadPowerThrottling,
        THREAD_POWER_THROTTLING_CURRENT_VERSION, THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        THREAD_POWER_THROTTLING_STATE, THREAD_PRIORITY_ABOVE_NORMAL,
    };

    let mut state = THREAD_POWER_THROTTLING_STATE {
        Version: THREAD_POWER_THROTTLING_CURRENT_VERSION,
        ControlMask: THREAD_POWER_THROTTLING_EXECUTION_SPEED,
        StateMask: 0,
    };

    // SAFETY: 同上，句柄取自当前线程。
    unsafe {
        let thread = GetCurrentThread();
        if let Err(e) = SetThreadInformation(
            thread,
            ThreadPowerThrottling,
            &mut state as *mut _ as *mut core::ffi::c_void,
            std::mem::size_of::<THREAD_POWER_THROTTLING_STATE>() as u32,
        ) {
            tracing::debug!(error = %e, "无法关闭线程节流");
        }
        if let Err(e) = SetThreadPriority(thread, THREAD_PRIORITY_ABOVE_NORMAL) {
            tracing::debug!(error = %e, "无法提升钩子线程优先级");
        }
    }
}

/// 本进程是否以管理员身份运行。
///
/// 这决定了输入能否被完整捕获。Windows 的 UIPI 规定：低完整性级别的进程，其
/// 低级钩子收不到发往更高级别进程的输入。也就是说，只要前台窗口属于一个以
/// 管理员身份运行的程序（Cursor、以管理员启动的编辑器或终端等），普通权限的
/// 本程序就一个鼠标事件都拿不到 —— 表现为指针推到边缘毫无反应，切到别的窗口
/// 又立刻正常。
pub fn is_elevated() -> bool {
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // SAFETY: 查询自身令牌；句柄用完即关。
    unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }

        let mut elevation = TOKEN_ELEVATION::default();
        let mut returned = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut returned,
        )
        .is_ok();

        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// 以管理员身份重新启动本程序，成功则返回 `true`，由调用方负责退出当前实例。
///
/// 走 `runas` 动词触发 UAC；用户在提示框上点取消会返回错误，此时应当留在原地
/// 继续以普通权限运行，而不是把自己关掉。
pub fn relaunch_elevated() -> bool {
    use windows::core::HSTRING;
    use windows::Win32::UI::Shell::ShellExecuteW;
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let exe = HSTRING::from(exe.as_os_str());
    let verb = HSTRING::from("runas");

    // SAFETY: 两个字符串在调用期间有效；返回值小于等于 32 表示失败。
    let result = unsafe {
        ShellExecuteW(
            None,
            &verb,
            &exe,
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    result.0 as isize > 32
}
