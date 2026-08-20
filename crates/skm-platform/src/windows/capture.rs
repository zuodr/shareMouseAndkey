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

use super::keymap::scancode_to_hid;
use crate::{CaptureEvent, Error, InputCapture, Result};
use skm_core::event::{InputEvent, MouseButton};
use skm_core::keycode::Modifiers;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_CAPITAL, VK_NUMLOCK};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetCursorPos, GetMessageW, PostThreadMessageW, SetCursorPos,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, KBDLLHOOKSTRUCT,
    LLKHF_EXTENDED, LLKHF_INJECTED, LLMHF_INJECTED, MSG, MSLLHOOKSTRUCT, WH_KEYBOARD_LL,
    WH_MOUSE_LL, WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN, WM_MBUTTONUP,
    WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_RBUTTONUP,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN, WM_XBUTTONUP,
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
    /// Where the pointer is parked while intercepting.
    centre: (i32, i32),
    /// Top-left of the virtual desktop; subtracted so the switch engine always
    /// sees 0-based coordinates.
    origin: (i32, i32),
    /// Last observed pointer position, used to derive deltas when passing through.
    last_pos: (i32, i32),
    mods: Modifiers,
}

thread_local! {
    static HOOK_CTX: RefCell<Option<HookContext>> = const { RefCell::new(None) };
}

pub struct WindowsCapture {
    intercepting: Arc<AtomicBool>,
    /// Drop the first motion event after capture starts: it is measured from the
    /// edge the pointer just left, not from the park point, and would otherwise
    /// fling the remote cursor.
    skip_next_move: Arc<AtomicBool>,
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

        let origin = super::virtual_desktop_origin();
        let centre = self.centre;

        let (tx, rx) = mpsc::unbounded_channel();
        let intercepting = Arc::clone(&self.intercepting);
        let skip_next_move = Arc::clone(&self.skip_next_move);
        let thread_id = Arc::clone(&self.thread_id);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        let handle = std::thread::Builder::new()
            .name("skm-hook".into())
            .spawn(move || {
                hook_thread(
                    tx,
                    intercepting,
                    skip_next_move,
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
            // Park immediately so the next hardware packet is measured from the
            // centre rather than from the edge the pointer just crossed.
            // SAFETY: coordinates sit inside the virtual desktop.
            unsafe {
                let _ = SetCursorPos(self.centre.0, self.centre.1);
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
    centre: (i32, i32),
    origin: (i32, i32),
    thread_id: Arc<AtomicU32>,
    ready: std::sync::mpsc::Sender<Result<()>>,
) {
    // SAFETY: GetCurrentThreadId has no preconditions.
    let tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() };
    thread_id.store(tid, Ordering::Release);

    let start_pos = current_cursor_pos().unwrap_or(centre);
    HOOK_CTX.with(|ctx| {
        *ctx.borrow_mut() = Some(HookContext {
            sender,
            intercepting,
            skip_next_move,
            centre,
            origin,
            last_pos: start_pos,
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

    let _ = ready.send(Ok(()));

    // SAFETY: standard message pump; MSG is fully initialised by GetMessageW.
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, Some(HWND(std::ptr::null_mut())), 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = UnhookWindowsHookEx(mouse_hook);
        let _ = UnhookWindowsHookEx(keyboard_hook);
    }

    HOOK_CTX.with(|ctx| *ctx.borrow_mut() = None);
}

fn current_cursor_pos() -> Option<(i32, i32)> {
    let mut p = POINT::default();
    // SAFETY: writing into a stack POINT we own.
    unsafe { GetCursorPos(&mut p).ok().map(|_| (p.x, p.y)) }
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
                    ctx.last_pos = pos;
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
                    ctx.last_pos = pos;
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

        if info.flags.0 & LLKHF_INJECTED.0 != 0 {
            return false;
        }

        let msg = wparam.0 as u32;
        let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
        if !pressed && !matches!(msg, WM_KEYUP | WM_SYSKEYUP) {
            return false;
        }

        let extended = info.flags.0 & LLKHF_EXTENDED.0 != 0;
        let Some(key) = scancode_to_hid(info.scanCode as u16, extended) else {
            // Unknown key: pass it through to the local machine rather than eating it.
            return false;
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

        let intercepting = ctx.intercepting.load(Ordering::Acquire);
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
