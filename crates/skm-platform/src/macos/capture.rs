//! Capturing the physical keyboard and mouse with a Core Graphics event tap.
//!
//! # Why a dedicated thread
//!
//! An event tap only delivers callbacks while a `CFRunLoop` is running, so the tap owns
//! a thread whose entire job is to run one.
//!
//! # Modifier keys
//!
//! macOS does not report Shift, Control, Option or Command as key events. They arrive as
//! `FlagsChanged`, which says only what the *resulting* modifier state is. Whether a key
//! went down or up has to be recovered by testing that key's bit in the new flags - and
//! the left and right variants of each modifier are only distinguishable through the
//! device-dependent bits, not the documented `CGEventFlags` constants.
//!
//! # Pointer deltas
//!
//! Unlike Windows, macOS reports a true hardware delta on every motion event
//! (`MOUSE_EVENT_DELTA_X`/`Y`). The delta stays correct even while the tap swallows the
//! event and the cursor is frozen, so no cursor re-parking trick is needed here.

use super::keymap::keycode_to_hid;
use crate::{CaptureEvent, Error, InputCapture, Result};
use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, CFRunLoop, CFRunLoopRef};
use core_graphics::event::{
    CallbackResult, CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions,
    CGEventTapPlacement, CGEventTapProxy, CGEventType, EventField,
};
use skm_core::event::{InputEvent, MouseButton, WHEEL_DELTA};
use skm_core::keycode::Modifiers;
use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

/// Whether the modifier identified by `vk` is down, given the resulting flags.
///
/// The event already tells us *which* key changed (`vk`) and *what* the resulting
/// modifier state is (the public flags). Combining the two distinguishes left from
/// right without relying on undocumented device-dependent bits.
///
/// The earlier implementation used the IOKit `NX_DEVICE*` masks from `flags.bits()`.
/// Those bits are not documented and are not guaranteed across macOS releases: if a
/// release changes or drops them, `state.mods` simply never fills in. Ordinary letters
/// still forward (they carry no modifiers), while every Ctrl/Command chord silently
/// loses its modifier — which looks exactly like "shortcut keys don't work".
fn modifier_is_pressed(vk: u16, flags: CGEventFlags) -> bool {
    match vk {
        0x3B | 0x3E => flags.contains(CGEventFlags::CGEventFlagControl),
        0x38 | 0x3C => flags.contains(CGEventFlags::CGEventFlagShift),
        0x3A | 0x3D => flags.contains(CGEventFlags::CGEventFlagAlternate),
        0x36 | 0x37 => flags.contains(CGEventFlags::CGEventFlagCommand),
        // Caps Lock has no left/right variant and is reported by the documented flag.
        0x39 => flags.contains(CGEventFlags::CGEventFlagAlphaShift),
        _ => false,
    }
}

/// State the tap callback mutates. The callback is `Fn`, so interior mutability is
/// required; it only ever runs on the tap thread, making a `RefCell` sound and free.
struct TapState {
    sender: mpsc::UnboundedSender<CaptureEvent>,
    intercepting: Arc<AtomicBool>,
    mods: Modifiers,
    /// Top-left of the desktop bounding box; subtracted so CursorAt is 0-based.
    origin: (i32, i32),
    /// 拦截期间光标被钉住的位置。`None` 表示这一轮还没钉下。
    anchor: Option<core_graphics::geometry::CGPoint>,
    /// 上一次回调时的拦截状态，用来识别「刚进入拦截」那一刻 —— 锚点要在那时重设。
    ///
    /// 从别的线程通知反而更绕：状态变化在回调里自己就看得出来。
    was_intercepting: bool,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    /// 控制硬件鼠标的移动是否驱动屏幕上的光标。
    ///
    /// `boolean_t` 在 Darwin 上是 `int`，所以这里用 i32 而不是 bool，避免 ABI 不符。
    fn CGAssociateMouseAndMouseCursorPosition(connected: i32) -> i32;

    /// 直接把光标挪到指定位置，且不产生鼠标事件。
    fn CGWarpMouseCursorPosition(new_position: core_graphics::geometry::CGPoint) -> i32;
}

/// 把光标按在 `anchor` 不动，且不生成任何事件。
///
/// 这是解除关联之外的第二道保险。`CGAssociateMouseAndMouseCursorPosition` 并非
/// 在所有机器上都可靠 —— tap 被系统禁用又恢复之后尤其如此 —— 它一旦失效，光标
/// 就会重新跟着手跑，而指针明明已经交给对面了。每次移动都拉回锚点这条路不依赖
/// 那个开关，成没成当场就看得见。
fn pin_cursor(anchor: core_graphics::geometry::CGPoint) {
    // SAFETY: 只传入一个按值传递的点，无前置条件。
    unsafe {
        CGWarpMouseCursorPosition(anchor);
    }
}

/// 接管（false）或归还（true）屏幕光标。
///
/// macOS 上光单靠丢弃事件是拦不住光标的：光标位置由 WindowServer 独立维护，
/// 硬件移动照样驱动它。指针明明已经交给对面机器了，本机光标还在跟着手乱跑。
/// 必须解除这层关联，鼠标才只剩下「产生增量事件」这一个作用。
///
/// 解除之后 event tap 依旧能收到移动事件、`MOUSE_EVENT_DELTA_*` 依旧有效，
/// 这正是转发所需要的。
fn set_cursor_association(connected: bool) {
    // SAFETY: 只有一个整型入参，无前置条件。
    let err = unsafe { CGAssociateMouseAndMouseCursorPosition(i32::from(connected)) };
    if err != 0 {
        tracing::warn!(err, connected, "无法切换光标关联状态");
    }
}

/// 装一道兜底：进程 panic 时把光标还回去。
///
/// 发布配置用的是 `panic = "abort"`，这种模式下 `Drop` 根本不会执行，正常的
/// 归还路径全部失效。而光标一旦没还，用户的鼠标就彻底不动了，只能重启或注销 ——
/// 这个后果比 panic 本身严重得多。panic 钩子在 abort 之前仍会被调用，正好用来
/// 兜住这一步。
fn install_cursor_panic_guard() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            set_cursor_association(true);
            previous(info);
        }));
    });
}

thread_local! {
    /// tap 的 mach port，供回调在 tap 被系统禁用后重新启用它。
    ///
    /// 只在 tap 线程上使用，因此 thread_local 足够，也不需要加锁。
    static TAP_PORT: RefCell<Option<core_foundation::mach_port::CFMachPort>> =
        const { RefCell::new(None) };
}

/// 把被系统关掉的 tap 重新打开。
///
/// macOS 会在回调响应过慢时自行禁用 event tap（`TapDisabledByTimeout`），此后
/// 一个事件都不再送来 —— 光标恢复自由移动、按键也不再被拦截，而程序毫不知情。
/// 这是 event tap 的必备处理：收到禁用通知就立刻重新启用。
fn reenable_tap() {
    TAP_PORT.with(|cell| {
        let Ok(borrow) = cell.try_borrow() else {
            return;
        };
        let Some(port) = borrow.as_ref() else {
            return;
        };
        // SAFETY: port 由本线程创建并持有，在 tap 线程结束前始终有效。
        unsafe {
            CGEventTapEnable(port.as_concrete_TypeRef(), true);
        }
    });
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapEnable(tap: core_foundation::mach_port::CFMachPortRef, enable: bool);
}

pub struct MacCapture {
    intercepting: Arc<AtomicBool>,
    /// Run loop of the tap thread, so `stop` can break it out of `CFRunLoopRun`.
    runloop: Arc<AtomicPtr<std::ffi::c_void>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl MacCapture {
    pub fn new() -> Result<Self> {
        if !super::has_input_permission() {
            return Err(Error::PermissionDenied(
                "Accessibility permission has not been granted".into(),
            ));
        }
        install_cursor_panic_guard();

        Ok(Self {
            intercepting: Arc::new(AtomicBool::new(false)),
            runloop: Arc::new(AtomicPtr::new(std::ptr::null_mut())),
            thread: None,
        })
    }
}

impl InputCapture for MacCapture {
    fn start(&mut self) -> Result<mpsc::UnboundedReceiver<CaptureEvent>> {
        if self.thread.is_some() {
            return Err(Error::AlreadyRunning);
        }

        let (tx, rx) = mpsc::unbounded_channel();
        let intercepting = Arc::clone(&self.intercepting);
        let runloop = Arc::clone(&self.runloop);
        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<Result<()>>();

        let handle = std::thread::Builder::new()
            .name("skm-tap".into())
            .spawn(move || tap_thread(tx, intercepting, runloop, ready_tx))
            .map_err(Error::Io)?;

        // Surface a permission failure here rather than as silently absent input.
        match ready_rx.recv() {
            Ok(Ok(())) => {
                self.thread = Some(handle);
                Ok(rx)
            }
            Ok(Err(e)) => Err(e),
            Err(_) => Err(Error::Api("tap thread exited before signalling".into())),
        }
    }

    fn stop(&mut self) -> Result<()> {
        // 无条件归还光标，且要在所有提前返回之前 —— 少还一次，用户的鼠标就再
        // 也动不了了，只能重启或注销。
        set_cursor_association(true);

        let Some(handle) = self.thread.take() else {
            return Ok(());
        };
        self.intercepting.store(false, Ordering::Release);

        let ptr = self.runloop.load(Ordering::Acquire);
        if !ptr.is_null() {
            // SAFETY: the pointer was published by the tap thread and remains valid
            // until that thread returns, which cannot happen before this call.
            unsafe {
                core_foundation::runloop::CFRunLoopStop(ptr as CFRunLoopRef);
            }
        }
        let _ = handle.join();
        Ok(())
    }

    fn set_intercepting(&mut self, intercept: bool) -> Result<()> {
        self.intercepting.store(intercept, Ordering::Release);
        // 拦截期间把光标从鼠标上摘下来，否则指针已经交给对面了，本机光标还在
        // 跟着手动。归还时务必接回去。
        set_cursor_association(!intercept);
        Ok(())
    }

    fn is_intercepting(&self) -> bool {
        self.intercepting.load(Ordering::Acquire)
    }
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn tap_thread(
    sender: mpsc::UnboundedSender<CaptureEvent>,
    intercepting: Arc<AtomicBool>,
    runloop_slot: Arc<AtomicPtr<std::ffi::c_void>>,
    ready: std::sync::mpsc::Sender<Result<()>>,
) {
    let state = RefCell::new(TapState {
        sender,
        intercepting,
        mods: Modifiers::empty(),
        origin: super::virtual_desktop_origin(),
        anchor: None,
        was_intercepting: false,
    });

    let events = vec![
        CGEventType::MouseMoved,
        CGEventType::LeftMouseDragged,
        CGEventType::RightMouseDragged,
        CGEventType::OtherMouseDragged,
        CGEventType::LeftMouseDown,
        CGEventType::LeftMouseUp,
        CGEventType::RightMouseDown,
        CGEventType::RightMouseUp,
        CGEventType::OtherMouseDown,
        CGEventType::OtherMouseUp,
        CGEventType::ScrollWheel,
        CGEventType::KeyDown,
        CGEventType::KeyUp,
        CGEventType::FlagsChanged,
    ];

    // 改用 new_unchecked 而不是 with_enabled：后者虽然省事，却把 tap 关在自己
    // 内部，拿不到它的 mach port —— 而 tap 一旦被系统禁用，重新启用正需要那个
    // port。安全性与 with_enabled 相同：tap 与 state 同在本函数的栈上，运行循环
    // 也在本函数内跑完，回调不可能比它们活得更久。
    let tap = unsafe {
        CGEventTap::new_unchecked(
            CGEventTapLocation::HID,
            CGEventTapPlacement::HeadInsertEventTap,
            // `Default` 才能丢弃事件；listen-only 的 tap 拦不住本机输入。
            CGEventTapOptions::Default,
            events,
            |_proxy: CGEventTapProxy, event_type: CGEventType, event: &CGEvent| {
                handle_event(&state, event_type, event)
            },
        )
    };

    let Ok(tap) = tap else {
        let _ = ready.send(Err(Error::PermissionDenied(
            "could not create an event tap; grant Accessibility and Input Monitoring".into(),
        )));
        return;
    };

    let Ok(source) = tap.mach_port().create_runloop_source(0) else {
        let _ = ready.send(Err(Error::Api("could not create a run loop source".into())));
        return;
    };

    // 存下 port，回调收到禁用通知时靠它把 tap 重新打开。
    TAP_PORT.with(|cell| {
        *cell.borrow_mut() = Some(tap.mach_port().clone());
    });

    let current = CFRunLoop::get_current();
    // SAFETY: source 刚由本线程创建，且比下面的运行循环活得久。
    unsafe {
        current.add_source(&source, kCFRunLoopCommonModes);
    }
    tap.enable();

    // 先公布运行循环再报就绪，这样 stop 拿到的一定是可用的。
    runloop_slot.store(
        current.as_concrete_TypeRef() as *mut std::ffi::c_void,
        Ordering::Release,
    );
    let _ = ready.send(Ok(()));

    CFRunLoop::run_current();

    TAP_PORT.with(|cell| *cell.borrow_mut() = None);
    runloop_slot.store(std::ptr::null_mut(), Ordering::Release);
}

/// Translates one tapped event, reporting whether to keep or swallow it.
fn handle_event(
    state: &RefCell<TapState>,
    event_type: CGEventType,
    event: &CGEvent,
) -> CallbackResult {
    let Ok(mut state) = state.try_borrow_mut() else {
        // Re-entrancy would mean the callback interrupted itself; pass the event through
        // rather than risk eating input.
        return CallbackResult::Keep;
    };
    let intercepting = state.intercepting.load(Ordering::Acquire);

    // 每一轮拦截重新钉一次锚点。用「上一次的状态」来识别这一刻，比从别的线程
    // 通知过来简单得多。归还时清空，免得下一轮沿用上一轮的旧位置。
    if intercepting != state.was_intercepting {
        state.anchor = None;
        state.was_intercepting = intercepting;
        if !intercepting {
            // 归还控制权时顺手再接一次关联。set_intercepting 里已经做过，这里
            // 是重复的一道 —— 光标还不回去的后果太重，宁可多做一次。
            set_cursor_association(true);
        }
    }

    // 必须最先处理：这两个通知不在注册的事件列表里，却会直接送到回调。
    // 收到它们说明 tap 已被系统关闭，不重新启用的话此后一个事件都不会再来。
    if matches!(
        event_type,
        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
    ) {
        tracing::warn!(?event_type, "event tap 被系统禁用，正在重新启用");
        reenable_tap();
        return CallbackResult::Keep;
    }

    let captured = match event_type {
        CGEventType::MouseMoved
        | CGEventType::LeftMouseDragged
        | CGEventType::RightMouseDragged
        | CGEventType::OtherMouseDragged => {
            let dx = event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_X) as i32;
            let dy = event.get_integer_value_field(EventField::MOUSE_EVENT_DELTA_Y) as i32;

            if intercepting {
                // 把光标钉回锚点。丢弃事件只能挡住「事件」，挡不住光标 ——
                // 光标位置由 WindowServer 独立维护，解除关联那一手若没生效，
                // 它照样跟着手跑。这里每次都拉回去，不依赖那个开关是否奏效。
                let anchor = *state.anchor.get_or_insert_with(|| event.location());
                pin_cursor(anchor);

                (dx != 0 || dy != 0).then_some(CaptureEvent::Input(InputEvent::MouseMove {
                    dx,
                    dy,
                }))
            } else {
                let point = event.location();
                let at = CaptureEvent::CursorAt {
                    x: point.x as i32 - state.origin.0,
                    y: point.y as i32 - state.origin.1,
                };
                let _ = state.sender.send(at);
                // Hardware deltas stay valid at the screen edge on macOS, so they are
                // the signal that the user is pushing past the bezel.
                (dx != 0 || dy != 0).then_some(CaptureEvent::Input(InputEvent::MouseMove {
                    dx,
                    dy,
                }))
            }
        }

        CGEventType::LeftMouseDown => button_event(MouseButton::Left, true),
        CGEventType::LeftMouseUp => button_event(MouseButton::Left, false),
        CGEventType::RightMouseDown => button_event(MouseButton::Right, true),
        CGEventType::RightMouseUp => button_event(MouseButton::Right, false),
        CGEventType::OtherMouseDown | CGEventType::OtherMouseUp => {
            let number = event.get_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER);
            let button = match number {
                2 => MouseButton::Middle,
                3 => MouseButton::Back,
                4 => MouseButton::Forward,
                // An unrecognised button is passed through untouched rather than
                // guessed at, which would fire the wrong action on the remote machine.
                _ => return CallbackResult::Keep,
            };
            button_event(button, matches!(event_type, CGEventType::OtherMouseDown))
        }

        CGEventType::ScrollWheel => {
            // Scroll wheel deltas are in lines; convert to the Windows notch unit used
            // on the wire so both platforms agree on scroll magnitude.
            let dy = event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1)
                as i32;
            let dx = event.get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2)
                as i32;
            (dx != 0 || dy != 0).then_some(CaptureEvent::Input(InputEvent::MouseWheel {
                dx: dx * WHEEL_DELTA,
                dy: dy * WHEEL_DELTA,
            }))
        }

        CGEventType::KeyDown | CGEventType::KeyUp => {
            let vk = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
            let Some(code) = keycode_to_hid(vk) else {
                return CallbackResult::Keep;
            };
            let pressed = matches!(event_type, CGEventType::KeyDown);
            let repeat = event.get_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT) != 0;

            if pressed && code.raw() == 0x39 {
                state.mods.toggle(Modifiers::CAPS_LOCK);
            }
            Some(CaptureEvent::Input(InputEvent::Key {
                code,
                pressed,
                repeat,
                mods: state.mods,
            }))
        }

        CGEventType::FlagsChanged => {
            let vk = event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
            let Some(code) = keycode_to_hid(vk) else {
                return CallbackResult::Keep;
            };
            let pressed = modifier_is_pressed(vk, event.get_flags());

            if let Some(bit) = code.modifier_bit() {
                state.mods.set(bit, pressed);
            }
            Some(CaptureEvent::Input(InputEvent::Key {
                code,
                pressed,
                repeat: false,
                mods: state.mods,
            }))
        }

        _ => None,
    };

    if let Some(ev) = captured {
        // Unbounded, so the callback never blocks waiting on a slow consumer.
        let _ = state.sender.send(ev);
    }

    if intercepting {
        CallbackResult::Drop
    } else {
        CallbackResult::Keep
    }
}

fn button_event(button: MouseButton, pressed: bool) -> Option<CaptureEvent> {
    Some(CaptureEvent::Input(InputEvent::MouseButton {
        button,
        pressed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modifier_keys_follow_the_public_flags() {
        use CGEventFlags as F;
        assert!(modifier_is_pressed(0x3B, F::CGEventFlagControl)); // left Ctrl
        assert!(modifier_is_pressed(0x3E, F::CGEventFlagControl)); // right Ctrl
        assert!(!modifier_is_pressed(0x3B, F::CGEventFlagShift));
        assert!(modifier_is_pressed(0x38, F::CGEventFlagShift)); // left Shift
        assert!(modifier_is_pressed(0x3C, F::CGEventFlagShift)); // right Shift
        assert!(modifier_is_pressed(0x37, F::CGEventFlagCommand)); // left Cmd
        assert!(modifier_is_pressed(0x36, F::CGEventFlagCommand)); // right Cmd
        assert!(modifier_is_pressed(0x3A, F::CGEventFlagAlternate)); // left Option
        assert!(modifier_is_pressed(0x3D, F::CGEventFlagAlternate)); // right Option
        assert!(modifier_is_pressed(0x39, F::CGEventFlagAlphaShift)); // Caps Lock
        // A non-modifier key must never be treated as one.
        assert!(!modifier_is_pressed(0x00, F::CGEventFlagControl));
    }

    #[test]
    fn every_modifier_key_is_known_to_the_key_table() {
        use super::super::keymap::keycode_to_hid;
        for vk in [0x3B, 0x3E, 0x38, 0x3C, 0x37, 0x36, 0x3A, 0x3D] {
            let code = keycode_to_hid(vk).expect("modifier must be in the key table");
            assert!(
                code.is_modifier(),
                "virtual key {vk:#04x} should map to a modifier usage"
            );
        }
    }
}
