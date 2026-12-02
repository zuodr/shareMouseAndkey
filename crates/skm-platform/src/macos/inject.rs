//! Injecting remote input into the local macOS session with `CGEventPost`.

use super::keymap::hid_to_keycode;
use crate::{Error, InputInjector, Result};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use skm_core::event::{InputEvent, MouseButton, WHEEL_DELTA};
use skm_core::keycode::{key, KeyCode, Modifiers};
use skm_core::screen::ScreenGeometry;
use std::collections::HashSet;

/// Wheel notches per `WHEEL_DELTA`. Windows reports 120 units per notch; macOS scroll
/// events are expressed in lines, so one notch becomes one line.
const LINES_PER_NOTCH: i32 = 1;

pub struct MacInjector {
    geometry: ScreenGeometry,
    origin: (i32, i32),
    /// Position this injector last placed the cursor at, in Core Graphics pixels.
    ///
    /// Tracked locally so incoming relative deltas become absolute warps, sidestepping
    /// the pointer acceleration curve that would otherwise desynchronise the machines.
    cursor: (i32, i32),
    held_keys: HashSet<KeyCode>,
    held_buttons: HashSet<MouseButton>,
    /// 上一次按下的按键、时刻与位置，用来合成连击计数。
    last_click: Option<(MouseButton, std::time::Instant, (i32, i32))>,
    /// 当前这一串连击的序号：1 单击、2 双击、3 三击。
    click_count: i64,
}

/// 位置容差：连击期间手会有轻微位移，超出则视为另起一次点击。
const CLICK_SLOP: i32 = 4;

/// 双击间隔的兜底值，仅在读不到系统设置时使用（macOS 出厂默认即 0.5 秒）。
const FALLBACK_DOUBLE_CLICK: std::time::Duration = std::time::Duration::from_millis(500);

/// 系统设置里的双击间隔。
///
/// 读系统值而不是写死：用户把「双击速度」调慢后，写死的阈值会把他有意的双击
/// 判成两次单击。
fn double_click_interval() -> std::time::Duration {
    let seconds = objc2_app_kit::NSEvent::doubleClickInterval();
    if seconds.is_finite() && seconds > 0.0 {
        std::time::Duration::from_secs_f64(seconds)
    } else {
        FALLBACK_DOUBLE_CLICK
    }
}

impl MacInjector {
    pub fn new() -> Result<Self> {
        let geometry = super::screen_geometry()?;
        let origin = super::virtual_desktop_origin();
        Ok(Self {
            geometry,
            origin,
            cursor: (
                origin.0 + geometry.width / 2,
                origin.1 + geometry.height / 2,
            ),
            held_keys: HashSet::new(),
            held_buttons: HashSet::new(),
            last_click: None,
            click_count: 0,
        })
    }

    pub fn refresh_geometry(&mut self) -> Result<()> {
        self.geometry = super::screen_geometry()?;
        self.origin = super::virtual_desktop_origin();
        Ok(())
    }

    fn source() -> Result<CGEventSource> {
        // HIDSystemState makes injected events behave like hardware ones, which is what
        // lets them reach applications that filter synthetic input.
        CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| Error::PermissionDenied("could not create an event source".into()))
    }

    /// Whether a pointer button is currently held, which decides whether motion is a
    /// plain move or a drag.
    fn drag_button(&self) -> Option<MouseButton> {
        for b in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
            if self.held_buttons.contains(&b) {
                return Some(b);
            }
        }
        None
    }

    fn post_mouse(&self, event_type: CGEventType, button: CGMouseButton) -> Result<()> {
        let source = Self::source()?;
        let point = CGPoint::new(self.cursor.0 as f64, self.cursor.1 as f64);
        let event = CGEvent::new_mouse_event(source, event_type, point, button)
            .map_err(|_| Error::Api("could not build a mouse event".into()))?;
        event.post(CGEventTapLocation::HID);
        Ok(())
    }

    fn move_to(&mut self, x: i32, y: i32) -> Result<()> {
        // Clamp in desktop-local space, then shift back by the origin so displays
        // positioned above or left of the main one are addressed correctly.
        let (cx, cy) = self
            .geometry
            .clamp(x - self.origin.0, y - self.origin.1);
        self.cursor = (cx + self.origin.0, cy + self.origin.1);

        // A move while a button is down must be reported as a drag, or the target
        // application will not see the gesture as a drag at all.
        let (event_type, button) = match self.drag_button() {
            Some(MouseButton::Left) => (CGEventType::LeftMouseDragged, CGMouseButton::Left),
            Some(MouseButton::Right) => (CGEventType::RightMouseDragged, CGMouseButton::Right),
            Some(MouseButton::Middle) => (CGEventType::OtherMouseDragged, CGMouseButton::Center),
            _ => (CGEventType::MouseMoved, CGMouseButton::Left),
        };
        self.post_mouse(event_type, button)
    }

    /// Event type and CG button for a press or release.
    fn button_event(button: MouseButton, pressed: bool) -> (CGEventType, CGMouseButton, i64) {
        match button {
            MouseButton::Left if pressed => {
                (CGEventType::LeftMouseDown, CGMouseButton::Left, 0)
            }
            MouseButton::Left => (CGEventType::LeftMouseUp, CGMouseButton::Left, 0),
            MouseButton::Right if pressed => {
                (CGEventType::RightMouseDown, CGMouseButton::Right, 1)
            }
            MouseButton::Right => (CGEventType::RightMouseUp, CGMouseButton::Right, 1),
            MouseButton::Middle if pressed => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, 2)
            }
            MouseButton::Middle => (CGEventType::OtherMouseUp, CGMouseButton::Center, 2),
            // macOS has no dedicated thumb-button events; they are "other" buttons
            // distinguished by their button number.
            MouseButton::Back if pressed => (CGEventType::OtherMouseDown, CGMouseButton::Center, 3),
            MouseButton::Back => (CGEventType::OtherMouseUp, CGMouseButton::Center, 3),
            MouseButton::Forward if pressed => {
                (CGEventType::OtherMouseDown, CGMouseButton::Center, 4)
            }
            MouseButton::Forward => (CGEventType::OtherMouseUp, CGMouseButton::Center, 4),
        }
    }

    /// 本次按下属于连击中的第几次。
    ///
    /// macOS 不靠事件的时间间隔去推断双击，而是直接读事件里的 clickState 字段。
    /// 真实鼠标由系统填好这个值；合成事件若不显式设置就恒为 1，接收方永远只
    /// 看到一连串单击 —— 表现就是双击打不开东西。
    fn next_click_count(&mut self, button: MouseButton) -> i64 {
        let now = std::time::Instant::now();
        let pos = self.cursor;

        let continues = self.last_click.is_some_and(|(prev_button, at, prev_pos)| {
            prev_button == button
                && now.duration_since(at) <= double_click_interval()
                && (prev_pos.0 - pos.0).abs() <= CLICK_SLOP
                && (prev_pos.1 - pos.1).abs() <= CLICK_SLOP
        });

        self.click_count = if continues { self.click_count + 1 } else { 1 };
        self.last_click = Some((button, now, pos));
        self.click_count
    }

    fn post_button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let (event_type, cg_button, number) = Self::button_event(button, pressed);
        let source = Self::source()?;
        let point = CGPoint::new(self.cursor.0 as f64, self.cursor.1 as f64);
        let event = CGEvent::new_mouse_event(source, event_type, point, cg_button)
            .map_err(|_| Error::Api("could not build a mouse button event".into()))?;

        // The button number distinguishes the thumb buttons, which otherwise all arrive
        // as the same "other" button.
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, number);

        // 按下时推进连击序号，抬起沿用同一个值：一次点击的按下与抬起必须携带
        // 相同的 clickState，否则接收方会认为这两半属于不同的点击。
        if pressed {
            self.next_click_count(button);
        }
        event.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, self.click_count.max(1));

        event.post(CGEventTapLocation::HID);

        if pressed {
            self.held_buttons.insert(button);
        } else {
            self.held_buttons.remove(&button);
        }
        Ok(())
    }

    fn post_key(&self, code: KeyCode, pressed: bool, mods: Modifiers) -> Result<()> {
        let Some(vk) = hid_to_keycode(code) else {
            tracing::debug!(usage = code.raw(), "no macOS key code for HID usage, dropping");
            return Ok(());
        };
        let source = Self::source()?;
        let event = CGEvent::new_keyboard_event(source, vk, pressed)
            .map_err(|_| Error::Api("could not build a keyboard event".into()))?;

        let mut flags = flags_from_mods(mods);
        if needs_secondary_fn(code, mods) {
            flags |= CGEventFlags::CGEventFlagSecondaryFn;
        }
        event.set_flags(flags);
        event.post(CGEventTapLocation::HID);
        Ok(())
    }
}

/// 合成事件是否需要补上 `SecondaryFn` 标志。
///
/// macOS 的「切换空间 / Mission Control」由 Dock 在 HID 层匹配 Ctrl+方向键，
/// 但它认定的手势带有 `maskSecondaryFn`。只带 Control 的合成事件会被静默忽略 ——
/// 表现就是普通快捷键（Cmd+C 之类）正常，Ctrl+方向键完全没反应。事件源与投递
/// 位置我们已经是对的（HIDSystemState + kCGHIDEventTap），只差这一个标志。
///
/// 只对按住 Control 时的四个方向键生效：Ctrl+方向键在 macOS 上本来就是系统手势，
/// 不会和文本编辑里的方向键冲突（那是 Option+方向键）。
fn needs_secondary_fn(code: KeyCode, mods: Modifiers) -> bool {
    mods.intersects(Modifiers::ANY_CTRL)
        && (code == key::LEFT || code == key::RIGHT || code == key::UP || code == key::DOWN)
}

fn flags_from_mods(mods: Modifiers) -> CGEventFlags {
    let mut flags = CGEventFlags::CGEventFlagNull;
    if mods.intersects(Modifiers::ANY_SHIFT) {
        flags |= CGEventFlags::CGEventFlagShift;
    }
    if mods.intersects(Modifiers::ANY_CTRL) {
        flags |= CGEventFlags::CGEventFlagControl;
    }
    if mods.intersects(Modifiers::ANY_ALT) {
        flags |= CGEventFlags::CGEventFlagAlternate;
    }
    if mods.intersects(Modifiers::ANY_META) {
        flags |= CGEventFlags::CGEventFlagCommand;
    }
    if mods.contains(Modifiers::CAPS_LOCK) {
        flags |= CGEventFlags::CGEventFlagAlphaShift;
    }
    flags
}

impl InputInjector for MacInjector {
    fn inject(&mut self, event: InputEvent) -> Result<()> {
        match event {
            InputEvent::MouseMove { dx, dy } => {
                let (x, y) = (self.cursor.0 + dx, self.cursor.1 + dy);
                self.move_to(x, y)
            }
            InputEvent::MouseButton { button, pressed } => self.post_button(button, pressed),
            InputEvent::MouseWheel { dx, dy } => {
                let source = Self::source()?;
                // Wheel deltas arrive in Windows units; convert to whole lines.
                let lines_y = (dy / WHEEL_DELTA) * LINES_PER_NOTCH;
                let lines_x = (dx / WHEEL_DELTA) * LINES_PER_NOTCH;
                if lines_x == 0 && lines_y == 0 {
                    return Ok(());
                }
                let event = CGEvent::new_scroll_event(
                    source,
                    ScrollEventUnit::LINE,
                    2,
                    lines_y as i32,
                    lines_x as i32,
                    0,
                )
                .map_err(|_| Error::Api("could not build a scroll event".into()))?;
                event.post(CGEventTapLocation::HID);
                Ok(())
            }
            InputEvent::Key {
                code,
                pressed,
                repeat,
                mods,
            } => {
                self.post_key(code, pressed, mods)?;
                if pressed {
                    self.held_keys.insert(code);
                } else if !repeat {
                    self.held_keys.remove(&code);
                }
                Ok(())
            }
        }
    }

    fn warp_cursor(&mut self, x: i32, y: i32) -> Result<()> {
        // Engine coordinates are 0-based within the desktop bounding box.
        self.move_to(x + self.origin.0, y + self.origin.1)
    }

    fn release_all(&mut self) -> Result<()> {
        let keys: Vec<KeyCode> = self.held_keys.drain().collect();
        for code in keys {
            // Best effort during teardown: a failure here must not stop the remaining
            // keys from being released.
            if let Err(e) = self.post_key(code, false, Modifiers::empty()) {
                tracing::warn!(error = %e, "could not release a held key");
            }
        }

        // WindowServer can keep modifier flags latched even when we never injected
        // those keys (a missed key-up, or a reconnect). Empty-flag key-ups reset it,
        // which is why tapping Win on the host used to "unlock" typing on the Mac.
        for code in [key::LEFT_CTRL, key::LEFT_META, key::LEFT_ALT, key::LEFT_SHIFT] {
            let _ = self.post_key(code, false, Modifiers::empty());
        }

        let buttons: Vec<MouseButton> = self.held_buttons.iter().copied().collect();
        for button in buttons {
            if let Err(e) = self.post_button(button, false) {
                tracing::warn!(error = %e, "could not release a held button");
            }
        }
        self.held_buttons.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_plus_arrows_need_secondary_fn() {
        let ctrl = Modifiers::LEFT_CTRL;
        for code in [key::LEFT, key::RIGHT, key::UP, key::DOWN] {
            assert!(needs_secondary_fn(code, ctrl), "{code:?} with ctrl");
        }
    }

    #[test]
    fn plain_arrows_and_other_modifiers_do_not() {
        for code in [key::LEFT, key::RIGHT, key::UP, key::DOWN] {
            assert!(!needs_secondary_fn(code, Modifiers::empty()));
            assert!(!needs_secondary_fn(code, Modifiers::LEFT_ALT));
            assert!(!needs_secondary_fn(code, Modifiers::LEFT_META));
            assert!(!needs_secondary_fn(code, Modifiers::LEFT_SHIFT));
        }
        assert!(!needs_secondary_fn(key::A, Modifiers::LEFT_CTRL));
    }
}
