//! Keep the Mac from sleeping while SKM is sharing, and wake the display when
//! the pointer arrives.
//!
//! Injected `CGEvent`s do **not** count as user activity. A sleeping panel therefore
//! stays dark after a Windows→Mac switch unless we tell IOKit the user is back.

use core_foundation::base::TCFType;
use core_foundation::string::CFString;
use std::sync::atomic::{AtomicU32, Ordering};

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOPMAssertionDeclareUserActivity(
        name: core_foundation::string::CFStringRef,
        user_type: u32,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionCreateWithName(
        assertion_type: core_foundation::string::CFStringRef,
        assertion_level: u32,
        assertion_name: core_foundation::string::CFStringRef,
        assertion_id: *mut u32,
    ) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

/// `kIOPMUserActiveLocal` — activity at this machine, which wakes a sleeping display.
const USER_ACTIVE_LOCAL: u32 = 0;
/// `kIOPMAssertionLevelOn`
const ASSERTION_ON: u32 = 255;

static SYSTEM_ID: AtomicU32 = AtomicU32::new(0);
static DISPLAY_ID: AtomicU32 = AtomicU32::new(0);
static ACTIVITY_ID: AtomicU32 = AtomicU32::new(0);

/// Wake a sleeping display now. Harmless if the panel is already on.
pub fn wake_display() {
    let name = CFString::new("SKM pointer entered this screen");
    let mut id: u32 = 0;
    unsafe {
        let _ = IOPMAssertionDeclareUserActivity(
            name.as_concrete_TypeRef(),
            USER_ACTIVE_LOCAL,
            &mut id,
        );
    }
    // Keep the new activity assertion until the next crossing so the wake is not
    // cancelled. The previous one is released to avoid leaking assertion slots.
    let previous = ACTIVITY_ID.swap(id, Ordering::Relaxed);
    if previous != 0 {
        unsafe {
            let _ = IOPMAssertionRelease(previous);
        }
    }
}

pub fn prevent_system_idle_sleep(on: bool) {
    set_named(
        &SYSTEM_ID,
        on,
        "PreventUserIdleSystemSleep",
        "SKM is sharing this machine",
    );
}

pub fn prevent_display_idle_sleep(on: bool) {
    set_named(
        &DISPLAY_ID,
        on,
        "PreventUserIdleDisplaySleep",
        "SKM pointer is on this screen",
    );
}

fn set_named(slot: &AtomicU32, on: bool, ty: &str, name: &str) {
    if on {
        if slot.load(Ordering::Relaxed) != 0 {
            return;
        }
        let ty = CFString::new(ty);
        let name = CFString::new(name);
        let mut id: u32 = 0;
        let status = unsafe {
            IOPMAssertionCreateWithName(
                ty.as_concrete_TypeRef(),
                ASSERTION_ON,
                name.as_concrete_TypeRef(),
                &mut id,
            )
        };
        if status == 0 && id != 0 {
            slot.store(id, Ordering::Relaxed);
        }
    } else {
        let id = slot.swap(0, Ordering::Relaxed);
        if id != 0 {
            unsafe {
                let _ = IOPMAssertionRelease(id);
            }
        }
    }
}
