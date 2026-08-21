//! Capturing the physical keyboard and mouse with low-level Windows hooks.
//!
//! # Why a dedicated thread
//!
//! `SetWindowsHookEx` with `WH_MOUSE_LL` / `WH_KEYBOARD_LL` delivers callbacks on the
//! thread that installed the hook, and only while that thread pumps messages. The hook
//! therefore owns a thread whose entire job is a message loop.
//!
//! # The callback budget
//!
//! Windows silently removes a low-level hook whose callback exceeds
//! `LowLevelHooksTimeout` (300 ms by default, and shorter in practice under load). A
//! removed hook produces no error - input sharing simply stops working until restart.
//! The callback here therefore does the minimum possible: read two atomics, decode a few
//! struct fields, and push into a lock-free channel. Nothing allocates, nothing locks,
//! and nothing waits.
//!
//! # Pinning the pointer
//!
//! While intercepting, the pointer is parked at the centre of the desktop and warped
//! back after every motion event. Simply swallowing motion is not enough: once the
//! system cursor is pinned against a screen edge, Windows clamps the reported position
//! there and subsequent physical movement produces a delta of zero - the remote pointer
//! would refuse to travel any further in that direction.

use super::keymap::{scancode_to_hid, vk_to_hid};
use crate::{CaptureEvent, Error, InputCapture, Result};
use skm_core::event::{InputEvent, MouseButton};
use skm_core::keycode::Modifiers;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, MOUSE_MOVE_ABSOLUTE, RAWINPUT,
    RAWINPUTDEVICE, RAWINPUTHEADER, RIDEV_INPUTSINK, RID_INPUT, RIM_TYPEMOUSE,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, VIRTUAL_KEY, VK_CAPITAL,
    VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_NUMLOCK, VK_RCONTROL, VK_RMENU, VK_RSHIFT,
    VK_RWIN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    PostThreadMessageW, RegisterClassExW, SetCursorPos, SetWindowsHookExW, TranslateMessage,
    UnhookWindowsHookEx, HWND_MESSAGE, KBDLLHOOKSTRUCT, LLKHF_EXTENDED, LLKHF_INJECTED,
    LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL, WH_MOUSE_LL, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_INPUT, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN,
    WM_RBUTTONUP, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP, WNDCLASSEXW,
};

/// State the hook callbacks need.
///
/// Lives in thread-local storage rather than a global behind a lock: the callbacks only
/// ever run on the hook thread, so a `RefCell` borrow is both sound and free, and no
/// unrelated thread can ever stall a callback by holding a lock.
struct HookContext {
    sender: mpsc::UnboundedSender<CaptureEvent>,
    intercepting: Arc<AtomicBool>,
    skip_next_move: Arc<AtomicBool>,
    /// Set when intercepting starts so the hook drops latched Ctrl/Alt/Win bits.
    clear_mods: Arc<AtomicBool>,
    /// Where the pointer is parked while intercepting.
    centre: (i32, i32),
    /// Top-left of the virtual desktop; subtracted so the switch engine always
    /// sees 0-based coordinates.
    origin: (i32, i32),
    mods: Modifiers,
}

thread_local! {
    static HOOK_CTX: RefCell<Option<HookContext>> = const { RefCell::new(None) };
}

pub struct WindowsCapture {
    intercepting: Arc<AtomicBool>,
    /// Drop the first motion event after intercept starts: it is measured from the
    /// edge the pointer just left, not from the park point, and would otherwise
    /// fling the remote cursor.
    skip_next_move: Arc<AtomicBool>,
    /// Ask the hook thread to forget held modifiers after we fake their key-ups.
    clear_mods: Arc<AtomicBool>,
    /// Thread id of the hook thread, needed to post it a quit message.
    thread_id: Arc<AtomicU32>,
    thread: Option<std::thread::JoinHandle<()>>,
    /// Park point in virtual-desktop coordinates, used while intercepting.
    centre: (i32, i32),
}

impl WindowsCapture {
    pub fn new() -> Result<Self> {
        super::ensure_dpi_awareness();
        let geometry = super::screen_geometry()?;
        let (ox, oy) = super::virtual_desktop_origin();
        Ok(Self {
            intercepting: Arc::new(AtomicBool::new(false)),
            skip_next_move: Arc::new(AtomicBool::new(false)),
            clear_mods: Arc::new(AtomicBool::new(false)),
            thread_id: Arc::new(AtomicU32::new(0)),
            thread: None,
            centre: (ox + geometry.width / 2, oy + geometry.height / 2),
        })
    }
}

impl InputCapture for WindowsCapture {
    fn start(&mut self) -> Result<mpsc::UnboundedReceiver<CaptureEvent>> {
        if self.thread.is_some() {
            return Err(Error::AlreadyRunning);
        }
        super::disable_background_throttling();

        let origin = super::virtual_desktop_origin();
        let centre = self.centre;

        let (tx, rx) = mpsc::unbounded_channel();
        let intercepting = Arc::clone(&self.intercepting);
        let skip_next_move = Arc::clone(&self.skip_next_move);
        let clear_mods = Arc::clone(&self.clear_mods);
        let thread_id = Arc::clone(&self.thread_id);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        let handle = std::thread::Builder::new()
            .name("skm-hook".into())
            .spawn(move || {
                hook_thread(
                    tx,
                    intercepting,
                    skip_next_move,
                    clear_mods,
                    centre,
                    origin,
                    thread_id,
                    ready_tx,
                )
            })
            .map_err(Error::Io)?;

        // Wait for the hook to be installed so a failure surfaces here rather than as
        // mysteriously absent input later.
        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.thread = Some(handle);
                Ok(rx)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(Error::Api("hook thread exited before signalling".into())),
        }
    }

    fn stop(&mut self) -> Result<()> {
        let Some(handle) = self.thread.take() else {
            return Ok(());
        };
        self.intercepting.store(false, Ordering::Release);

        let tid = self.thread_id.load(Ordering::Acquire);
        if tid != 0 {
            // SAFETY: posting WM_QUIT to a thread id we own; a stale id simply fails.
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        let _ = handle.join();
        Ok(())
    }

    fn set_intercepting(&mut self, intercept: bool) -> Result<()> {
        let was = self.intercepting.swap(intercept, Ordering::AcqRel);
        if was == intercept {
            return Ok(());
        }
        if intercept {
            self.skip_next_move.store(true, Ordering::Release);
            self.clear_mods.store(true, Ordering::Release);
            // Windows still believes any modifier held before the switch is down.
            // Fake key-ups so local shortcuts (Win, Ctrl+C, Alt+Tab) stop firing.
            release_held_modifiers();
            // Only park when the hook is live; unit tests construct a capture without
            // installing hooks and must not yank the real cursor.
            if self.thread.is_some() {
                // SAFETY: coordinates sit inside the virtual desktop.
                unsafe {
                    let _ = SetCursorPos(self.centre.0, self.centre.1);
                }
            }
        } else {
            self.skip_next_move.store(false, Ordering::Release);
        }
        Ok(())
    }

    fn is_intercepting(&self) -> bool {
        self.intercepting.load(Ordering::Acquire)
    }
}

impl Drop for WindowsCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

/// Body of the hook thread: install hooks, pump messages, unhook on exit.
fn hook_thread(
    sender: mpsc::UnboundedSender<CaptureEvent>,
    intercepting: Arc<AtomicBool>,
    skip_next_move: Arc<AtomicBool>,
    clear_mods: Arc<AtomicBool>,
    centre: (i32, i32),
    origin: (i32, i32),
    thread_id: Arc<AtomicU32>,
    ready: std::sync::mpsc::Sender<Result<()>>,
) {
    // 必须赶在装钩子之前：被降频的线程更容易超过 LowLevelHooksTimeout，
    // 一旦超时系统会静默摘掉钩子，输入共享就此无声停摆。
    super::protect_input_thread();

    // SAFETY: GetCurrentThreadId has no preconditions.
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    thread_id.store(tid, Ordering::Release);

    HOOK_CTX.with(|ctx| {
        *ctx.borrow_mut() = Some(HookContext {
            sender,
            intercepting,
            skip_next_move,
            clear_mods,
            centre,
            origin,
            mods: current_lock_modifiers(),
        });
    });

    // SAFETY: both callbacks have the required signature and live for the program's
    // lifetime; a null module handle is correct for a hook in this process.
    let hooks = unsafe {
        let mouse = SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), None, 0);
        let keyboard = SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), None, 0);
        (mouse, keyboard)
    };

    let (mouse_hook, keyboard_hook) = match hooks {
        (Ok(m), Ok(k)) => (m, k),
        _ => {
            let _ = ready.send(Err(Error::PermissionDenied(
                "could not install low-level input hooks".into(),
            )));
            return;
        }
    };

    // Raw Input reports hardware deltas even while the OS clamps the cursor at a
    // screen edge, which is what lets a push past the bezel be distinguished from
    // a cursor that has simply stopped.
    let raw_hwnd = unsafe { install_raw_mouse() };
    if let Err(ref e) = raw_hwnd {
        tracing::warn!(
            error = %e,
            "Raw Input unavailable; edge crossing will rely on cursor position only"
        );
    }

    let _ = ready.send(Ok(()));

    // SAFETY: standard message pump; MSG is fully initialised by GetMessageW.
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, Some(HWND(std::ptr::null_mut())), 0, 0).as_bool() {
            if msg.message == WM_INPUT {
                dispatch_raw_mouse(msg.lParam);
                // 文档要求把 WM_INPUT 交回 DefWindowProc，系统借此回收这条原始
                // 输入的缓冲。跳过它会让内核侧的队列一直堆积。
                DefWindowProcW(msg.hwnd, msg.message, msg.wParam, msg.lParam);
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnhookWindowsHookEx(mouse_hook);
        let _ = UnhookWindowsHookEx(keyboard_hook);
        if let Ok(hwnd) = raw_hwnd {
            let _ = DestroyWindow(hwnd);
        }
    }

    HOOK_CTX.with(|ctx| *ctx.borrow_mut() = None);
}

/// Message-only window + Raw Input registration, so hardware mouse deltas arrive as
/// `WM_INPUT` even when the cursor is clamped against a screen edge.
unsafe fn install_raw_mouse() -> Result<HWND> {
    let class = w!("skm-raw-input");
    let instance = unsafe { GetModuleHandleW(None) }
        .map_err(|e| Error::Api(format!("GetModuleHandleW failed: {e}")))?;

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        lpfnWndProc: Some(raw_wnd_proc),
        hInstance: instance.into(),
        lpszClassName: class,
        ..Default::default()
    };
    // SAFETY: `wc` is fully initialised; a duplicate class name simply returns the
    // existing atom, which is fine on restart of the hook thread.
    let atom = unsafe { RegisterClassExW(&wc) };
    if atom == 0 {
        // Already registered from a previous hook-thread start, or a genuine
        // failure. CreateWindowExW below will tell us which.
        tracing::debug!("RegisterClassExW returned 0 for the Raw Input class");
    }

    // SAFETY: HWND_MESSAGE creates a message-only window that never appears on screen.
    let hwnd = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE::default(),
            class,
            w!(""),
            WINDOW_STYLE::default(),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )
    }
    .map_err(|e| Error::Api(format!("CreateWindowExW failed: {e}")))?;

    let devices = [RAWINPUTDEVICE {
        usUsagePage: 0x01, // HID Generic Desktop
        usUsage: 0x02,     // Mouse
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    }];
    unsafe {
        RegisterRawInputDevices(&devices, std::mem::size_of::<RAWINPUTDEVICE>() as u32)
    }
    .map_err(|e| Error::Api(format!("RegisterRawInputDevices failed: {e}")))?;

    Ok(hwnd)
}

unsafe extern "system" fn raw_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: forwarding to the system default; this window never paints.
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn dispatch_raw_mouse(lparam: LPARAM) {
    HOOK_CTX.with(|cell| {
        let Ok(borrow) = cell.try_borrow() else {
            return;
        };
        let Some(ctx) = borrow.as_ref() else {
            return;
        };
        if ctx.intercepting.load(Ordering::Acquire) {
            // The low-level hook already reports deltas from the park point.
            return;
        }

        let hraw = HRAWINPUT(lparam.0 as *mut core::ffi::c_void);
        let header_size = std::mem::size_of::<RAWINPUTHEADER>() as u32;
        let mut size = 0u32;
        // SAFETY: first call with a null buffer asks for the required size.
        unsafe {
            GetRawInputData(hraw, RID_INPUT, None, &mut size, header_size);
        }
        if size == 0 {
            return;
        }
        let mut buf = vec![0u8; size as usize];
        let written = unsafe {
            GetRawInputData(
                hraw,
                RID_INPUT,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                &mut size,
                header_size,
            )
        };
        if written == 0 || written as usize > buf.len() {
            return;
        }
        // SAFETY: GetRawInputData filled a RAWINPUT of `written` bytes.
        let raw = unsafe { &*(buf.as_ptr() as *const RAWINPUT) };
        if raw.header.dwType != RIM_TYPEMOUSE.0 {
            return;
        }
        let mouse = unsafe { raw.data.mouse };
        if mouse.usFlags.0 & MOUSE_MOVE_ABSOLUTE.0 != 0 {
            return;
        }
        let (dx, dy) = (mouse.lLastX, mouse.lLastY);
        if dx == 0 && dy == 0 {
            return;
        }
        let _ = ctx
            .sender
            .send(CaptureEvent::Input(InputEvent::MouseMove { dx, dy }));
    });
}

/// Reads Caps Lock and Num Lock, which are toggles rather than held keys and so cannot
/// be tracked by watching key events alone.
fn current_lock_modifiers() -> Modifiers {
    let mut m = Modifiers::empty();
    // SAFETY: GetAsyncKeyState takes a virtual key and has no preconditions.
    unsafe {
        if GetAsyncKeyState(VK_CAPITAL.0 as i32) & 1 != 0 {
            m |= Modifiers::CAPS_LOCK;
        }
        if GetAsyncKeyState(VK_NUMLOCK.0 as i32) & 1 != 0 {
            m |= Modifiers::NUM_LOCK;
        }
    }
    m
}

fn key_is_down(vk: VIRTUAL_KEY) -> bool {
    // High bit set means the key is currently down.
    unsafe { GetAsyncKeyState(vk.0 as i32) as u16 & 0x8000 != 0 }
}

fn scancode_keyup(scan: u16, extended: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: KEYBD_EVENT_FLAGS(flags.0),
                time: 0,
                dwExtraInfo: super::SKM_INJECT_COOKIE,
            },
        },
    }
}

fn scancode_keydown(scan: u16, extended: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scan,
                dwFlags: KEYBD_EVENT_FLAGS(flags.0),
                time: 0,
                dwExtraInfo: super::SKM_INJECT_COOKIE,
            },
        },
    }
}

/// Lift Ctrl/Alt/Shift/Win on the host when the pointer leaves, so leftover
/// modifiers cannot fire Windows shortcuts. A dummy Ctrl tap is sent around a
/// Win key-up so releasing Win does not open the Start menu.
///
/// Win is released *before* Ctrl, and the dummy Ctrl is only injected when left
/// Ctrl is not already down — otherwise the dummy down would be cancelled by
/// the real left-Ctrl up in the same batch and Start would still open.
fn release_held_modifiers() {
    let lwin = key_is_down(VK_LWIN);
    let rwin = key_is_down(VK_RWIN);
    let lctrl = key_is_down(VK_LCONTROL);
    let win_down = lwin || rwin;
    let need_guard = win_down && !lctrl;

    let mut inputs: Vec<INPUT> = Vec::new();
    if need_guard {
        inputs.push(scancode_keydown(0x1D, false));
    }
    if lwin {
        inputs.push(scancode_keyup(0x5B, true));
    }
    if rwin {
        inputs.push(scancode_keyup(0x5C, true));
    }
    let rest = [
        (lctrl, 0x1Du16, false),
        (key_is_down(VK_RCONTROL), 0x1D, true),
        (key_is_down(VK_LSHIFT), 0x2A, false),
        (key_is_down(VK_RSHIFT), 0x36, false),
        (key_is_down(VK_LMENU), 0x38, false),
        (key_is_down(VK_RMENU), 0x38, true),
    ];
    for (down, scan, ext) in rest {
        if down {
            inputs.push(scancode_keyup(scan, ext));
        }
    }
    if need_guard {
        inputs.push(scancode_keyup(0x1D, false));
    }
    if inputs.is_empty() {
        return;
    }
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

/// Suppresses the event, preventing it from reaching the local machine.
const SUPPRESS: LRESULT = LRESULT(1);

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let suppress = HOOK_CTX.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            // Re-entrancy would mean a callback interrupted itself; pass through rather
            // than risk swallowing input.
            return false;
        };
        let Some(ctx) = borrow.as_mut() else {
            return false;
        };

        // SAFETY: for WH_MOUSE_LL the OS guarantees lparam points at a MSLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };

        // Ignore anything this product injected itself, which is what prevents the warp
        // back to centre from being read as fresh user motion.
        if info.flags & LLMHF_INJECTED != 0 {
            return false;
        }

        let intercepting = ctx.intercepting.load(Ordering::Acquire);
        let pos = (info.pt.x, info.pt.y);

        let event = match wparam.0 as u32 {
            WM_MOUSEMOVE => {
                if intercepting {
                    if ctx.skip_next_move.swap(false, Ordering::AcqRel) {
                        unsafe {
                            let _ = SetCursorPos(ctx.centre.0, ctx.centre.1);
                        }
                        return true;
                    }
                    let (dx, dy) = (pos.0 - ctx.centre.0, pos.1 - ctx.centre.1);
                    if dx == 0 && dy == 0 {
                        return true;
                    }
                    // Re-park the pointer so the next delta is measured from the centre
                    // again and never gets clamped at a screen edge.
                    // SAFETY: coordinates are within the virtual desktop.
                    unsafe {
                        let _ = SetCursorPos(ctx.centre.0, ctx.centre.1);
                    }
                    Some(CaptureEvent::Input(InputEvent::MouseMove { dx, dy }))
                } else {
                    // Switch engine geometry is 0-based; hook positions are not, whenever
                    // a monitor sits left of or above the primary display.
                    Some(CaptureEvent::CursorAt {
                        x: pos.0 - ctx.origin.0,
                        y: pos.1 - ctx.origin.1,
                    })
                }
            }
            WM_LBUTTONDOWN => button(MouseButton::Left, true),
            WM_LBUTTONUP => button(MouseButton::Left, false),
            WM_RBUTTONDOWN => button(MouseButton::Right, true),
            WM_RBUTTONUP => button(MouseButton::Right, false),
            WM_MBUTTONDOWN => button(MouseButton::Middle, true),
            WM_MBUTTONUP => button(MouseButton::Middle, false),
            WM_XBUTTONDOWN | WM_XBUTTONUP => {
                // The thumb button is in the high word of mouseData.
                let which = (info.mouseData >> 16) as u16;
                let b = if which == 1 {
                    MouseButton::Back
                } else {
                    MouseButton::Forward
                };
                button(b, wparam.0 as u32 == WM_XBUTTONDOWN)
            }
            WM_MOUSEWHEEL => {
                let delta = (info.mouseData >> 16) as i16 as i32;
                Some(CaptureEvent::Input(InputEvent::MouseWheel { dx: 0, dy: delta }))
            }
            WM_MOUSEHWHEEL => {
                let delta = (info.mouseData >> 16) as i16 as i32;
                Some(CaptureEvent::Input(InputEvent::MouseWheel { dx: delta, dy: 0 }))
            }
            _ => None,
        };

        if let Some(ev) = event {
            // Unbounded send never blocks, which is what keeps this callback inside its
            // timeout budget even if the consumer is momentarily behind.
            let _ = ctx.sender.send(ev);
        }
        intercepting
    });

    if suppress {
        return SUPPRESS;
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn button(button: MouseButton, pressed: bool) -> Option<CaptureEvent> {
    Some(CaptureEvent::Input(InputEvent::MouseButton {
        button,
        pressed,
    }))
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code < 0 {
        return unsafe { CallNextHookEx(None, code, wparam, lparam) };
    }

    let suppress = HOOK_CTX.with(|cell| {
        let Ok(mut borrow) = cell.try_borrow_mut() else {
            return false;
        };
        let Some(ctx) = borrow.as_mut() else {
            return false;
        };

        // SAFETY: for WH_KEYBOARD_LL the OS guarantees a KBDLLHOOKSTRUCT.
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };

        let injected = info.flags.0 & LLKHF_INJECTED.0 != 0;
        if injected && info.dwExtraInfo == super::SKM_INJECT_COOKIE {
            // Our own fake key-ups (modifier flush) must reach Windows.
            return false;
        }

        let intercepting = ctx.intercepting.load(Ordering::Acquire);
        if injected && !intercepting {
            return false;
        }

        if ctx.clear_mods.swap(false, Ordering::AcqRel) {
            ctx.mods = current_lock_modifiers();
        }

        let msg = wparam.0 as u32;
        let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        if !pressed && !matches!(msg, WM_KEYUP | WM_SYSKEYUP) {
            return false;
        }

        let extended = info.flags.0 & LLKHF_EXTENDED.0 != 0;
        let key = scancode_to_hid(info.scanCode as u16, extended).or_else(|| vk_to_hid(info.vkCode));
        let Some(key) = key else {
            // Unknown keys (IME, Fn, odd Win reports) must not reach Windows while
            // the pointer is on another machine.
            return intercepting;
        };

        // Track modifier state so every key event carries a complete picture, letting a
        // client resynchronise even if it missed a key-up.
        if let Some(bit) = key.modifier_bit() {
            ctx.mods.set(bit, pressed);
        }
        if pressed {
            match key.raw() {
                0x39 => ctx.mods.toggle(Modifiers::CAPS_LOCK),
                0x53 => ctx.mods.toggle(Modifiers::NUM_LOCK),
                _ => {}
            }
        }

        let _ = ctx.sender.send(CaptureEvent::Input(InputEvent::Key {
            code: key,
            pressed,
            // The hook cannot distinguish auto-repeat, so repeats arrive as fresh
            // presses; the injector treats a press of a held key as a repeat anyway.
            repeat: false,
            mods: ctx.mods,
        }));
        intercepting
    });

    if suppress {
        return SUPPRESS;
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use skm_core::event::WHEEL_DELTA;

    #[test]
    fn wheel_delta_is_extracted_from_the_high_word() {
        // Windows packs the wheel delta into the high word as a signed 16-bit value.
        let forward: u32 = (WHEEL_DELTA as u32) << 16;
        assert_eq!((forward >> 16) as i16 as i32, WHEEL_DELTA);

        let backward: u32 = ((-WHEEL_DELTA) as u32) << 16;
        assert_eq!((backward >> 16) as i16 as i32, -WHEEL_DELTA);
    }

    #[test]
    fn thumb_button_selector_is_in_the_high_word() {
        let xbutton1: u32 = 1 << 16;
        let xbutton2: u32 = 2 << 16;
        assert_eq!((xbutton1 >> 16) as u16, 1);
        assert_eq!((xbutton2 >> 16) as u16, 2);
    }

    #[test]
    fn capture_starts_not_intercepting() {
        let cap = WindowsCapture::new().expect("construct");
        assert!(
            !cap.is_intercepting(),
            "must observe passively until told otherwise"
        );
    }

    #[test]
    fn intercept_flag_round_trips() {
        let mut cap = WindowsCapture::new().expect("construct");
        cap.set_intercepting(true).unwrap();
        assert!(cap.is_intercepting());
        cap.set_intercepting(false).unwrap();
        assert!(!cap.is_intercepting());
    }
}
