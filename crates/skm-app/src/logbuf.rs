//! Shared log buffer so the GUI window can show the same lines tracing writes.

use std::io::{self, Write};
use std::sync::{Mutex, OnceLock};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::reload;

const MAX: usize = 80_000;

type FilterHandle = reload::Handle<EnvFilter, tracing_subscriber::Registry>;

static FILTER: OnceLock<FilterHandle> = OnceLock::new();

struct LogState {
    text: String,
    leftover: Vec<u8>,
}

fn buf() -> &'static Mutex<LogState> {
    static LOG: OnceLock<Mutex<LogState>> = OnceLock::new();
    LOG.get_or_init(|| {
        Mutex::new(LogState {
            text: String::new(),
            leftover: Vec::new(),
        })
    })
}

fn trim_excess(text: &mut String) {
    let excess = text.len().saturating_sub(MAX);
    if excess == 0 {
        return;
    }
    let mut drain_to = excess;
    while drain_to > 0 && !text.is_char_boundary(drain_to) {
        drain_to -= 1;
    }
    text.drain(..drain_to);
}

pub fn append(text: &str) {
    if let Ok(mut g) = buf().lock() {
        g.text.push_str(text);
        trim_excess(&mut g.text);
    }
}

fn append_bytes(bytes: &[u8]) {
    let Ok(mut g) = buf().lock() else {
        return;
    };
    g.leftover.extend_from_slice(bytes);
    loop {
        let (valid, invalid_len) = match std::str::from_utf8(&g.leftover) {
            Ok(_) => (g.leftover.len(), None),
            Err(err) => (err.valid_up_to(), err.error_len()),
        };
        if valid > 0 {
            let chunk: Vec<u8> = g.leftover.drain(..valid).collect();
            if let Ok(s) = std::str::from_utf8(&chunk) {
                g.text.push_str(s);
            }
        }
        match invalid_len {
            Some(len) => {
                let n = len.max(1).min(g.leftover.len());
                if n == 0 {
                    break;
                }
                g.leftover.drain(..n);
                g.text.push('\u{FFFD}');
            }
            None => break,
        }
    }
    trim_excess(&mut g.text);
}

pub fn snapshot() -> String {
    buf().lock().map(|g| g.text.clone()).unwrap_or_default()
}

pub fn clear() {
    if let Ok(mut g) = buf().lock() {
        g.text.clear();
        g.leftover.clear();
    }
}

/// Installs the tracing subscriber. Call once from `main`.
pub fn init(filter: EnvFilter) {
    use tracing_subscriber::{fmt, prelude::*, reload};

    let (layer, handle) = reload::Layer::new(filter);
    let _ = FILTER.set(handle);
    tracing_subscriber::registry()
        .with(layer)
        .with(
            fmt::layer()
                .with_writer(LogWriter)
                .with_target(false)
                .with_ansi(false),
        )
        .init();
}

pub fn reload_filter(directive: &str) {
    let Ok(filter) = EnvFilter::try_new(directive) else {
        return;
    };
    if let Some(handle) = FILTER.get() {
        let _ = handle.reload(filter);
    }
}

/// Print to stderr and the GUI log. Use for short user-facing status lines.
/// 仅在「详细」档写入日志面板。
///
/// 用于排查时才有价值、平时只会刷屏的信息。注意 `note` 不经过 tracing 的
/// filter，所以这里必须自己判断级别。
pub fn note_verbose(line: &str) {
    if crate::live::is_verbose() {
        note(line);
    }
}

pub fn note(line: &str) {
    eprintln!("{line}");
    append(&format!("{line}\n"));
}

#[derive(Clone, Default)]
pub struct LogWriter;

impl Write for LogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write(buf);
        append_bytes(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        io::stderr().flush()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogWriter {
    type Writer = LogWriter;

    fn make_writer(&'a self) -> Self::Writer {
        LogWriter
    }
}
