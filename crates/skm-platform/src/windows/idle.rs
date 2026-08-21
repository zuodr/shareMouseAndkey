//! Keep Windows from sleeping while SKM is sharing, and wake the display when
//! the pointer comes home.
//!
//! `SendInput` usually turns a monitor back on; `SetThreadExecutionState` is the
//! documented way to reset the idle timer and to stop the machine sleeping mid-session.

use std::sync::atomic::{AtomicBool, Ordering};
use windows::Win32::System::Power::{
    SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    EXECUTION_STATE,
};

static WANT_SYSTEM: AtomicBool = AtomicBool::new(false);
static WANT_DISPLAY: AtomicBool = AtomicBool::new(false);

/// Reset the idle timer so a sleeping monitor comes back on.
pub fn wake_display() {
    // Without ES_CONTINUOUS this is a one-shot "the user is here".
    unsafe {
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
    apply();
}

pub fn prevent_system_idle_sleep(on: bool) {
    WANT_SYSTEM.store(on, Ordering::Relaxed);
    apply();
}

pub fn prevent_display_idle_sleep(on: bool) {
    WANT_DISPLAY.store(on, Ordering::Relaxed);
    apply();
}

fn apply() {
    let mut flags: EXECUTION_STATE = ES_CONTINUOUS;
    if WANT_SYSTEM.load(Ordering::Relaxed) {
        flags |= ES_SYSTEM_REQUIRED;
    }
    if WANT_DISPLAY.load(Ordering::Relaxed) {
        flags |= ES_DISPLAY_REQUIRED;
    }
    unsafe {
        let _ = SetThreadExecutionState(flags);
    }
}
