//! Options that can change while a session is already running.
//!
//! File sharing is one of them: walking a copied folder and streaming it across the
//! LAN is expensive, and many people only wanted the clipboard for text. The GUI
//! writes these flags; the session reads them on every poll, so a checkbox mid-share
//! takes effect on the next copy.

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

static SHARE_FILES: AtomicBool = AtomicBool::new(false);

/// 当前日志详细程度。
///
/// tracing 的 filter 只管带级别的宏，而写进窗口日志面板的那些提示是直接追加的，
/// 不经过 filter。想让某条提示「只在详细模式下出现」，就得能查到当前级别。
static LOG_LEVEL: AtomicU8 = AtomicU8::new(LogLevel::Normal as u8);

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
    LOG_LEVEL.store(level as u8, Ordering::Relaxed);
    crate::logbuf::reload_filter(level.filter());
}

/// 只记录级别，不重载 filter。
///
/// 供启动时使用：那一刻 filter 还没装好，只需把级别记下来，让不经过 tracing
/// 的面板提示能查到。之后从界面改档时走 [`set_log_level`]，两件事一起做。
pub fn record_log_level(level: LogLevel) {
    LOG_LEVEL.store(level as u8, Ordering::Relaxed);
}

/// 是否处于「详细」档。
///
/// 供那些平时嫌吵、排查时又必需的提示使用，例如逐次记录按键捕获。
pub fn is_verbose() -> bool {
    LOG_LEVEL.load(Ordering::Relaxed) >= LogLevel::Verbose as u8
}
