//! Platform-neutral core for the shared keyboard/mouse product.
//!
//! This crate holds everything that must behave identically on Windows and macOS: the
//! input model, the wire protocol, screen geometry, and the switching state machine.
//! It performs no I/O and links against no system libraries, so it is fully testable on
//! any host - including the platform-crossing logic that cannot otherwise be exercised
//! without two physical machines.

pub mod clipboard;
pub mod event;
pub mod fsm;
pub mod keycode;
pub mod proto;
pub mod screen;

pub use clipboard::{
    html_to_plain, normalize_plain_text, ClipboardFormat, ClipboardOffer, ClipboardPayload,
    FileEntry, MAX_CLIPBOARD_FILES,
};
pub use event::{InputEvent, MotionAccumulator, MouseButton, WHEEL_DELTA};
pub use fsm::{SwitchEngine, Transition};
pub use keycode::{KeyCode, ModifierMapping, Modifiers};
pub use proto::{Hello, Message, Platform, Refusal, TransferId, Welcome, PROTOCOL_VERSION};
pub use screen::{Edge, ScreenGeometry, ScreenId, ScreenLayout};

/// Errors originating in the core model. I/O and transport failures live in `skm-net`.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("failed to encode message: {0}")]
    Encode(String),

    #[error("failed to decode message: {0}")]
    Decode(String),

    #[error("protocol version mismatch: this build speaks {expected}, peer speaks {got}")]
    ProtocolMismatch { expected: u16, got: u16 },

    #[error("unknown screen: {0}")]
    UnknownScreen(ScreenId),
}

pub type Result<T> = std::result::Result<T, Error>;
