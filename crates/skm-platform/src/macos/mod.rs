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
pub mod idle;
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

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> u8;
    fn AXIsProcessTrustedWithOptions(options: core_foundation::dictionary::CFDictionaryRef) -> u8;
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    /// 查询本进程对 HID 事件的访问权限（macOS 10.15 起）。
    fn IOHIDCheckAccess(request: u32) -> u32;
}

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    /// 系统是否处于「安全输入」状态（密码框、锁屏、登录窗等）。
    ///
    /// 这一层会**屏蔽 keyDown/keyUp，只放行 flagsChanged**。于是 event tap 照样能建、
    /// 修饰键（Shift 切输入法之类）照样有反应，字符键却一个都收不到 —— 现象与
    /// 「输入监控没开」几乎一样，但权限开关怎么点都没用。必须在启动时单独点名，
    /// 否则只会在权限上反复空转。
    fn IsSecureEventInputEnabled() -> u8;
}

/// `kIOHIDRequestTypeListenEvent` —— 监听事件，对应「输入监控」那一项。
const HID_REQUEST_LISTEN: u32 = 1;
/// `kIOHIDAccessTypeGranted`
const HID_ACCESS_GRANTED: u32 = 0;

/// Whether the OS will let this process inject input (Mac as client).
///
/// Only Accessibility is required for that. Input Monitoring is for capturing keys
/// when Mac is the host; requiring it here made the app nag forever after the user
/// had already switched Accessibility on.
pub fn has_input_permission() -> bool {
    ax_trusted()
}

/// 捕获键盘另需「输入监控」权限，仅本机作主机时才用得到。
///
/// 它与「辅助功能」是两个彼此独立的授权，这是 macOS 上最容易踩的坑之一：
/// 辅助功能管的是控制鼠标与注入事件，而**监听键盘**归输入监控管。只开了前者时，
/// event tap 照样能建起来、鼠标增量照样收得到，键盘事件却一个都不会送进来 ——
/// 现象就是鼠标能穿梭过去、键盘完全没反应，且本机快捷键仍在本机生效。
///
/// 偏偏 `AXIsProcessTrusted()` 只反映辅助功能，光看它会显示「权限正常」，
/// 把真正缺失的那一项藏起来，用户完全无从判断。
///
/// 作客户端时只做注入，不需要这一项，所以单独提供而不并进
/// [`has_input_permission`]，免得客户端场景下反复误报。
/// 系统是否处于安全输入状态（锁屏、登录窗、密码对话框等）。
///
/// 作主机时若为 `true`，键盘字符键不会被任何 event tap 收到，修饰键却仍然有效。
pub fn is_secure_input_enabled() -> bool {
    // SAFETY: 无参数、无前置条件。
    unsafe { IsSecureEventInputEnabled() != 0 }
}

pub fn has_key_capture_permission() -> bool {
    // SAFETY: 单个整型入参，无前置条件。
    unsafe { IOHIDCheckAccess(HID_REQUEST_LISTEN) == HID_ACCESS_GRANTED }
}

/// Show the system Accessibility prompt once, if needed.
pub fn request_input_permission() {
    if ax_trusted() {
        return;
    }
    ax_prompt();
}

/// 诊断用：直接合成一次 Ctrl+方向键。
///
/// 存在的意义是把「注入配方对不对」和「网络/转发链路通不通」分开验证 ——
/// 用同一个已授权的 SKM 二进制在本地发一次，命中就切换空间，没命中就说明
/// 事件构造本身有问题，与主机无关。
pub fn diag_post_ctrl_arrow(arrow: &str, with_fn: bool, delay_ms: u64) -> crate::Result<()> {
    use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

    let vk: u16 = match arrow {
        "left" => 0x7B,
        "right" => 0x7C,
        "down" => 0x7D,
        "up" => 0x7E,
        other => return Err(crate::Error::Api(format!("unknown arrow '{other}'"))),
    };
    const KEY_CTRL: u16 = 0x3B;

    let mut flags = CGEventFlags::CGEventFlagControl;
    if with_fn {
        flags |= CGEventFlags::CGEventFlagSecondaryFn;
    }
    let pause = || std::thread::sleep(std::time::Duration::from_millis(delay_ms));

    let post = |key: u16, down: bool, flags: CGEventFlags| -> crate::Result<()> {
        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| crate::Error::Api("could not create event source".into()))?;
        let event = CGEvent::new_keyboard_event(source, key, down)
            .map_err(|_| crate::Error::Api("could not build key event".into()))?;
        event.set_flags(flags);
        event.post(CGEventTapLocation::HID);
        Ok(())
    };

    post(KEY_CTRL, true, flags)?;
    pause();
    post(vk, true, flags)?;
    pause();
    post(vk, false, flags)?;
    pause();
    post(KEY_CTRL, false, CGEventFlags::CGEventFlagNull)?;
    Ok(())
}

/// Jump to the Accessibility privacy list in System Settings.
pub fn open_input_permission_settings() {
    for url in [
        "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_Accessibility",
        "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
    ] {
        if std::process::Command::new("open")
            .arg(url)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            break;
        }
    }
}

/// 直接跳到「输入监控」列表。
///
/// 与辅助功能是两个不同的面板，必须分别打开 —— 这一项藏得更深，让用户自己
/// 按路径去找几乎找不到。两个 URL 分别对应 macOS 13 及以后的新版设置和更早
/// 的旧版，依次尝试。
pub fn open_key_capture_settings() {
    for url in [
        "x-apple.systempreferences:com.apple.settings.PrivacySecurity.extension?Privacy_ListenEvent",
        "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent",
    ] {
        if std::process::Command::new("open")
            .arg(url)
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
        {
            break;
        }
    }
}

fn ax_trusted() -> bool {
    unsafe { AXIsProcessTrusted() != 0 }
}

fn ax_prompt() {
    let key = CFString::new("AXTrustedCheckOptionPrompt");
    let value = CFBoolean::true_value();
    let options = CFDictionary::from_CFType_pairs(&[(key, value)]);
    unsafe {
        let _ = AXIsProcessTrustedWithOptions(options.as_concrete_TypeRef());
    }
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
