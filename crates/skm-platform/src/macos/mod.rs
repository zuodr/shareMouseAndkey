//! macOS implementation of the platform traits.
//!
//! # Permissions
//!
//! Input capture needs Accessibility, and reading key events additionally needs Input
//! Monitoring. Neither can be requested silently: the user must enable them in System
//! Settings and relaunch. Both are checked before anything else so the failure is a
//! clear message rather than an app that runs but never sees a keystroke.

pub mod capture;
pub mod clipboard;
pub mod inject;
pub mod keymap;

pub use capture::MacCapture;
pub use clipboard::MacClipboard;
pub use inject::MacInjector;

use crate::{Error, Result};
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use core_graphics::display::CGDisplay;
use skm_core::screen::ScreenGeometry;
use std::ffi::{c_char, c_void};

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn AXIsProcessTrustedWithOptions(options: core_foundation::dictionary::CFDictionaryRef) -> bool;
}

extern "C" {
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

/// macOS `RTLD_DEFAULT` is `(void *)-2`.
const RTLD_DEFAULT: *mut c_void = -2isize as *mut c_void;

type CgBoolFn = unsafe extern "C" fn() -> bool;

/// Whether the OS will let this process capture and inject input.
pub fn has_input_permission() -> bool {
    if !ax_trusted() {
        return false;
    }
    match cg_preflight("CGPreflightListenEventAccess\0") {
        Some(true) | None => true,
        Some(false) => false,
    }
}

/// Pop the system permission dialogs (Accessibility + Input Monitoring).
///
/// Safe to call more than once: if the user already denied, macOS will not show the
/// sheet again, and we open System Settings instead so they can flip the switch.
pub fn request_input_permission() {
    if has_input_permission() {
        return;
    }
    ax_prompt();
    let _ = cg_call("CGRequestListenEventAccess\0");
    let _ = cg_call("CGRequestPostEventAccess\0");
}

/// Jump to the Accessibility privacy list in System Settings.
pub fn open_input_permission_settings() {
    for url in [
        "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_Accessibility",
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
    ] {
        if std::process::Command::new("open").arg(url).status().map(|s| s.success()).unwrap_or(false) {
            break;
        }
    }
}

fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() }
}

fn ax_prompt() {
    let key = CFString::new("AXTrustedCheckOptionPrompt");
    let value = CFBoolean::true_value();
    let options = CFDictionary::from_CFType_pairs(&[(key, value)]);
    unsafe {
        AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef());
    }
}

fn cg_preflight(symbol: &str) -> Option<bool> {
    cg_call(symbol)
}

fn cg_call(symbol: &str) -> Option<bool> {
    let f = unsafe { dlsym(RTLD_DEFAULT, symbol.as_ptr() as *const c_char) };
    if f.is_null() {
        return None;
    }
    let f: CgBoolFn = unsafe { std::mem::transmute(f) };
    Some(unsafe { f() })
}

/// Bounding box of every attached display.
///
/// Reported in Core Graphics coordinates, whose origin is the top-left of the main
/// display - matching Windows, and unlike AppKit's bottom-left origin. Mixing the two
/// conventions would invert the vertical axis on every screen transition.
pub fn screen_geometry() -> Result<ScreenGeometry> {
    let displays = CGDisplay::active_displays()
        .map_err(|e| Error::Api(format!("could not enumerate displays: {e:?}")))?;

    if displays.is_empty() {
        return Err(Error::Api("no active displays".into()));
    }

    let (mut min_x, mut min_y) = (f64::MAX, f64::MAX);
    let (mut max_x, mut max_y) = (f64::MIN, f64::MIN);

    for id in displays {
        let bounds = CGDisplay::new(id).bounds();
        min_x = min_x.min(bounds.origin.x);
        min_y = min_y.min(bounds.origin.y);
        max_x = max_x.max(bounds.origin.x + bounds.size.width);
        max_y = max_y.max(bounds.origin.y + bounds.size.height);
    }

    let width = (max_x - min_x).round() as i32;
    let height = (max_y - min_y).round() as i32;
    if width <= 0 || height <= 0 {
        return Err(Error::Api("displays reported a zero-sized desktop".into()));
    }
    Ok(ScreenGeometry::new(width, height))
}

/// Top-left corner of the desktop, non-zero when a display sits above or left of the
/// main one.
pub(crate) fn virtual_desktop_origin() -> (i32, i32) {
    let Ok(displays) = CGDisplay::active_displays() else {
        return (0, 0);
    };
    let (mut min_x, mut min_y) = (f64::MAX, f64::MAX);
    for id in displays {
        let bounds = CGDisplay::new(id).bounds();
        min_x = min_x.min(bounds.origin.x);
        min_y = min_y.min(bounds.origin.y);
    }
    if min_x == f64::MAX {
        return (0, 0);
    }
    (min_x.round() as i32, min_y.round() as i32)
}
