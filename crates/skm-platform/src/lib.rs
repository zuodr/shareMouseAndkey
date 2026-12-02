//! Platform abstraction over input capture, input injection, and the clipboard.
//!
//! Every OS-specific call in the product lives behind one of the traits here, so the
//! server and client logic in `skm-app` compiles unchanged on Windows and macOS.

use skm_core::clipboard::{ClipboardFormat, ClipboardOffer, ClipboardPayload};
use skm_core::event::InputEvent;
use skm_core::screen::ScreenGeometry;
use std::path::PathBuf;
use tokio::sync::mpsc;

#[cfg(target_os = "windows")]
pub mod windows;

#[cfg(target_os = "macos")]
pub mod macos;

/// The macOS key table is pure data with no platform calls, so it is compiled into test
/// builds everywhere. A transcription error in it would mistype every keystroke, and
/// catching that should not require access to a Mac.
#[cfg(all(not(target_os = "macos"), test))]
#[path = "macos/keymap.rs"]
mod macos_keymap;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("platform call failed: {0}")]
    Api(String),

    /// The OS denied access to an input or accessibility API.
    ///
    /// On macOS this means the app is missing Accessibility or Input Monitoring
    /// permission; on Windows it usually means an elevated window is in the foreground.
    #[error("permission denied: {0}")]
    PermissionDenied(String),

    #[error("clipboard is busy or locked by another application")]
    ClipboardBusy,

    #[error("clipboard format {0} is not available")]
    FormatUnavailable(&'static str),

    #[error("capture is already running")]
    AlreadyRunning,

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("not supported on this platform: {0}")]
    Unsupported(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

/// Something observed by the capture layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent {
    /// An input action to forward, already normalised to the platform-neutral model.
    Input(InputEvent),
    /// The real local cursor moved while the local screen was active.
    ///
    /// Reported separately from [`InputEvent::MouseMove`] because the switch engine
    /// needs the absolute truth: another application may have warped the cursor by
    /// means that produce no delta.
    CursorAt { x: i32, y: i32 },
    /// The capture hook was torn down by the OS and had to be reinstalled.
    ///
    /// Windows silently unhooks a low-level hook whose callback exceeds
    /// `LowLevelHooksTimeout`. Surfacing it lets the UI warn instead of appearing dead.
    HookReinstalled,
}

/// Captures the physical keyboard and mouse on the server machine.
///
/// # Threading
///
/// Implementations run the OS hook on a dedicated thread and deliver events through the
/// channel returned by [`Self::start`]. The hook callback itself must do almost nothing:
/// on Windows a callback slower than `LowLevelHooksTimeout` is silently removed by the
/// system, which the user experiences as input sharing "just stopping". Packaging the
/// event and pushing it into a lock-free channel is the entire budget.
pub trait InputCapture: Send {
    /// Installs the hook and begins delivering events.
    fn start(&mut self) -> Result<mpsc::UnboundedReceiver<CaptureEvent>>;

    /// Removes the hook and releases the pointer if it was pinned.
    fn stop(&mut self) -> Result<()>;

    /// Switches between observing and intercepting.
    ///
    /// When `true`, input is consumed rather than passed to the local machine, and the
    /// cursor is pinned in place so it cannot drift while the user drives a remote
    /// screen. When `false`, everything passes through untouched.
    fn set_intercepting(&mut self, intercept: bool) -> Result<()>;

    fn is_intercepting(&self) -> bool;
}

/// Applies remote input to the local machine on a client.
pub trait InputInjector: Send {
    fn inject(&mut self, event: InputEvent) -> Result<()>;

    /// Places the cursor at an absolute position, used when the pointer enters this
    /// screen from a neighbour.
    fn warp_cursor(&mut self, x: i32, y: i32) -> Result<()>;

    /// Releases every key and button this injector is currently holding down.
    ///
    /// Essential on screen exit and disconnect: a modifier left latched down on an
    /// unattended machine makes it unusable until reboot.
    fn release_all(&mut self) -> Result<()>;
}

/// Reads and writes the system clipboard.
pub trait ClipboardBackend: Send {
    /// Describes what the clipboard currently holds, without moving any payload.
    ///
    /// `include_files` is false when the user has turned file sync off, so a copied
    /// folder is not walked and announced.
    ///
    /// Returns `None` when the clipboard holds nothing this product can transfer.
    fn current_offer(&mut self, seq: u64, include_files: bool) -> Result<Option<ClipboardOffer>>;

    /// Reads one inline format. Not valid for [`ClipboardFormat::Files`], which streams.
    fn read(&mut self, format: ClipboardFormat) -> Result<ClipboardPayload>;

    /// Absolute paths of the files currently on the clipboard.
    fn read_file_paths(&mut self) -> Result<Vec<PathBuf>>;

    fn write(&mut self, payload: &ClipboardPayload) -> Result<()>;

    /// Puts local files onto the clipboard so the user can paste them into any app.
    fn write_files(&mut self, paths: &[PathBuf]) -> Result<()>;

    /// Change counter that advances whenever the clipboard is modified.
    ///
    /// macOS exposes no clipboard change notification, only `NSPasteboard.changeCount`,
    /// so the portable contract is a counter the caller polls.
    fn change_count(&mut self) -> Result<u64>;
}

/// Size of this machine's whole virtual desktop.
pub fn screen_geometry() -> Result<ScreenGeometry> {
    #[cfg(target_os = "windows")]
    {
        windows::screen_geometry()
    }
    #[cfg(target_os = "macos")]
    {
        macos::screen_geometry()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Err(Error::Unsupported("screen geometry"))
    }
}

/// Whether the OS has granted the permissions input capture and injection require.
///
/// Always true on Windows. On macOS the user must grant Accessibility and Input
/// Monitoring, and the app is dead in the water until they do - so this is checked at
/// startup rather than failing mysteriously on the first keystroke.
pub fn has_input_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::has_input_permission()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Ask the OS to show its permission prompts. No-op on Windows.
pub fn request_input_permission() {
    #[cfg(target_os = "macos")]
    {
        macos::request_input_permission();
    }
}

/// Open the macOS privacy pane for Accessibility. No-op on Windows.
pub fn open_input_permission_settings() {
    #[cfg(target_os = "macos")]
    {
        macos::open_input_permission_settings();
    }
}

/// Creates the input capture backend for this platform.
///
/// These factories are what keep `cfg` attributes out of the application layer: the
/// server and client logic is written once against the traits above.
pub fn new_capture() -> Result<Box<dyn InputCapture>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsCapture::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacCapture::new()?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Err(Error::Unsupported("input capture"))
    }
}

/// Creates the input injection backend for this platform.
pub fn new_injector() -> Result<Box<dyn InputInjector>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsInjector::new()?))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacInjector::new()?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Err(Error::Unsupported("input injection"))
    }
}

/// Wake a sleeping display. Injected mouse events do not do this on their own
/// (especially on macOS), so this is called when the pointer arrives.
pub fn wake_display() {
    #[cfg(target_os = "windows")]
    {
        windows::idle::wake_display();
    }
    #[cfg(target_os = "macos")]
    {
        macos::idle::wake_display();
    }
}

/// Stop the machine going to sleep while a sharing session is running.
pub fn prevent_system_idle_sleep(on: bool) {
    #[cfg(target_os = "windows")]
    {
        windows::idle::prevent_system_idle_sleep(on);
    }
    #[cfg(target_os = "macos")]
    {
        macos::idle::prevent_system_idle_sleep(on);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = on;
    }
}

/// Stop the display blanking while the pointer is on this machine.
pub fn prevent_display_idle_sleep(on: bool) {
    #[cfg(target_os = "windows")]
    {
        windows::idle::prevent_display_idle_sleep(on);
    }
    #[cfg(target_os = "macos")]
    {
        macos::idle::prevent_display_idle_sleep(on);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = on;
    }
}

/// Creates the clipboard backend for this platform.
pub fn new_clipboard(screen: skm_core::screen::ScreenId) -> Result<Box<dyn ClipboardBackend>> {
    #[cfg(target_os = "windows")]
    {
        Ok(Box::new(windows::WindowsClipboard::new(screen)))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(Box::new(macos::MacClipboard::new(screen)?))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = screen;
        Err(Error::Unsupported("clipboard"))
    }
}

/// 本进程是否有权捕获**所有**窗口的输入。
///
/// Windows 上等同于「是否以管理员身份运行」：UIPI 不允许低权限进程的钩子看到
/// 发往高权限进程的输入，因此以管理员启动的程序（如 Cursor）占据前台时，普通
/// 权限的本程序会完全收不到鼠标事件。
///
/// 其他平台没有这层限制，输入权限由各自的授权机制决定（见
/// [`has_input_permission`]），故一律返回 `true`。
pub fn has_full_input_privilege() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::is_elevated()
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// 以管理员身份重启本程序；返回 `true` 表示新实例已启动，调用方应退出自己。
///
/// 仅 Windows 有意义，其他平台直接返回 `false`。
pub fn relaunch_with_full_privilege() -> bool {
    #[cfg(target_os = "windows")]
    {
        windows::relaunch_elevated()
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// 本机作主机时，捕获键盘所需的权限是否齐备。
///
/// 仅 macOS 有这一层：那里「辅助功能」与「输入监控」是两个独立授权，只开前者
/// 会让鼠标可用而键盘完全收不到。其他平台没有对应概念，一律返回 `true`。
pub fn has_key_capture_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::has_key_capture_permission()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// 系统是否处于安全输入状态（锁屏、登录窗、密码框）。
///
/// 仅 macOS 有：此时 keyDown/keyUp 被系统屏蔽，只剩 flagsChanged，表现为
/// 「修饰键有反应、字符键全无」——与缺少输入监控几乎一样，但改权限无效。
/// 其他平台返回 `false`。
pub fn is_secure_input_enabled() -> bool {
    #[cfg(target_os = "macos")]
    {
        macos::is_secure_input_enabled()
    }
    #[cfg(not(target_os = "macos"))]
    {
        false
    }
}

/// 诊断用：在本机合成一次 Ctrl+方向键（仅 macOS）。
///
/// 用来判断「切换空间」失效是注入配方的问题还是转发链路的问题。
pub fn diag_post_ctrl_arrow(arrow: &str, with_fn: bool, delay_ms: u64) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        macos::diag_post_ctrl_arrow(arrow, with_fn, delay_ms)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (arrow, with_fn, delay_ms);
        Err(Error::Unsupported("ctrl+arrow diagnostics"))
    }
}

/// 跳到「输入监控」授权列表（仅 macOS 有此概念）。
pub fn open_key_capture_settings() {
    #[cfg(target_os = "macos")]
    {
        macos::open_key_capture_settings();
    }
}
