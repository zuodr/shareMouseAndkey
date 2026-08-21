//! Options that can change while a session is already running.
//!
//! File sharing is one of them: walking a copied folder and streaming it across the
//! LAN is expensive, and many people only wanted the clipboard for text. The GUI
//! writes these flags; the session reads them on every poll, so a checkbox mid-share
//! takes effect on the next copy.

use std::sync::atomic::{AtomicBool, Ordering};

static SHARE_FILES: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Quiet = 0,
    Normal = 1,
    Verbose = 2,
}

impl LogLevel {
    /// Directives for `tracing_subscriber::EnvFilter`.
    pub fn filter(self) -> &'static str {
        match self {
            Self::Quiet => "skm_app=warn,skm_net=error,skm_platform=warn",
            Self::Normal => "skm_app=info,skm_net=warn,skm_platform=warn",
            Self::Verbose => "skm_app=debug,skm_net=debug,skm_platform=debug",
        }
    }
}

pub fn share_files() -> bool {
    SHARE_FILES.load(Ordering::Relaxed)
}

pub fn set_share_files(on: bool) {
    SHARE_FILES.store(on, Ordering::Relaxed);
}

pub fn set_log_level(level: LogLevel) {
    crate::logbuf::reload_filter(level.filter());
}
