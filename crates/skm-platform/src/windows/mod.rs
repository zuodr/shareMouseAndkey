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
