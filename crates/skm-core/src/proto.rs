//! Wire protocol messages.
//!
//! Encoded with `postcard`, whose varint integers keep the high-frequency pointer
//! packets small - a typical `MouseMove` serialises to a handful of bytes, which matters
//! when a 1000 Hz mouse is in play.

use crate::clipboard::{ClipboardOffer, ClipboardPayload};
use crate::event::InputEvent;
use crate::keycode::Modifiers;
use crate::screen::{ScreenGeometry, ScreenId};
use serde::{Deserialize, Serialize};

/// Bumped whenever the message layout changes incompatibly. Peers refuse to talk across
/// a mismatch rather than misinterpreting each other's bytes.
pub const PROTOCOL_VERSION: u16 = 1;

/// Largest accepted frame payload. Bounds memory a malicious or malfunctioning peer can
/// force us to allocate; file payloads are chunked well below this.
pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Inline clipboard (text / HTML / image) must fit in one frame, with room for
/// postcard wrapping. Files are not subject to this: they stream in [`FILE_CHUNK_BYTES`].
pub const MAX_INLINE_PAYLOAD_BYTES: usize = MAX_FRAME_BYTES - 512 * 1024;

/// Bytes per file chunk. Sized to stay comfortably inside a single TCP window while
/// keeping per-chunk overhead negligible.
pub const FILE_CHUNK_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    Windows,
    MacOs,
    Linux,
}

impl Platform {
    /// The platform this binary was compiled for.
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Linux
        }
    }

    /// Whether crossing between these two platforms needs Ctrl/Cmd translation.
    /// Windows and Linux agree on Ctrl; macOS is the odd one out.
    pub const fn needs_modifier_swap(self, other: Self) -> bool {
        matches!(self, Self::MacOs) != matches!(other, Self::MacOs)
    }
}

/// First message from a connecting client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hello {
    pub protocol_version: u16,
    pub screen_id: ScreenId,
    pub geometry: ScreenGeometry,
    pub platform: Platform,
    /// Human-readable build string, surfaced in the UI for support purposes.
    pub app_version: String,
}

/// Server's acceptance of a [`Hello`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Welcome {
    pub protocol_version: u16,
    pub server_screen: ScreenId,
    pub server_platform: Platform,
    /// True when the server will translate Ctrl/Cmd for this client, so the UI can show
    /// the effective mapping.
    pub modifier_swap: bool,
}

/// Why a connection was refused or torn down.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// Carries the version the *other* side speaks, so the UI can say which to upgrade.
    ProtocolMismatch { expected: u16, got: u16 },
    /// The pairing code did not match.
    AuthFailed,
    /// Another client already claimed this screen name.
    DuplicateScreen(ScreenId),
    Shutdown,
}

/// Identifies one file-streaming session, so overlapping transfers cannot mix chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TransferId(pub u64);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Message {
    // ---- handshake ----
    Hello(Hello),
    Welcome(Welcome),
    Refuse(Refusal),

    // ---- input forwarding (server to the active client) ----
    /// The pointer just entered this client's screen.
    Enter {
        x: i32,
        y: i32,
        /// Modifier state at the moment of the crossing, so the client can align its own
        /// state instead of inheriting whatever it last saw.
        mods: Modifiers,
    },
    /// The pointer left this client's screen. The client releases any keys it is holding.
    Leave,
    Input(InputEvent),
    /// Forces every held key and button up. Sent on disconnect and on screen changes to
    /// prevent a modifier from latching down on an inactive machine.
    ReleaseAll,

    // ---- clipboard (either direction) ----
    ClipboardOffer(ClipboardOffer),
    /// Pull the bytes for one inline format of a previously offered clipboard.
    ClipboardRequest {
        seq: u64,
        format: crate::clipboard::ClipboardFormat,
    },
    ClipboardData {
        seq: u64,
        payload: ClipboardPayload,
    },

    // ---- file streaming (either direction) ----
    /// Begin streaming the file at `index` within offer `seq`.
    FileRequest {
        transfer: TransferId,
        seq: u64,
        index: u32,
    },
    FileChunk {
        transfer: TransferId,
        offset: u64,
        #[serde(with = "serde_bytes")]
        data: Vec<u8>,
        /// Set on the final chunk, carrying the BLAKE3 digest of the whole file so the
        /// receiver can verify before handing the file to the user.
        last: Option<[u8; 32]>,
    },
    FileError {
        transfer: TransferId,
        reason: String,
    },
    /// Receiver aborts an in-flight transfer (user cancelled, disk full).
    FileCancel {
        transfer: TransferId,
    },

    // ---- housekeeping ----
    /// Sent when a machine's desktop is resized or a monitor is attached.
    GeometryChanged(ScreenGeometry),
    Ping {
        nonce: u64,
    },
    Pong {
        nonce: u64,
    },
}

impl Message {
    /// Whether this message must reach the peer even under backpressure.
    ///
    /// Pointer motion may be dropped or merged when the link is congested, but a key
    /// release must never be: losing one leaves a modifier stuck down on the target.
    pub const fn is_droppable(&self) -> bool {
        matches!(self, Self::Input(ev) if ev.is_coalescable())
    }

    pub fn encode(&self) -> Result<Vec<u8>, crate::Error> {
        postcard::to_stdvec(self).map_err(|e| crate::Error::Encode(e.to_string()))
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, crate::Error> {
        postcard::from_bytes(bytes).map_err(|e| crate::Error::Decode(e.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keycode::key;

    #[test]
    fn round_trips_through_the_wire_format() {
        let msg = Message::Input(InputEvent::Key {
            code: key::C,
            pressed: true,
            repeat: false,
            mods: Modifiers::LEFT_META,
        });
        let bytes = msg.encode().unwrap();
        assert_eq!(Message::decode(&bytes).unwrap(), msg);
    }

    #[test]
    fn pointer_packets_stay_small() {
        let msg = Message::Input(InputEvent::MouseMove { dx: 3, dy: -2 });
        let bytes = msg.encode().unwrap();
        // Varint encoding must keep a motion packet tiny; this guards against a change
        // that silently makes the hottest message on the wire expensive.
        assert!(bytes.len() <= 8, "motion packet grew to {} bytes", bytes.len());
    }

    #[test]
    fn only_pointer_motion_may_be_dropped() {
        assert!(Message::Input(InputEvent::MouseMove { dx: 1, dy: 0 }).is_droppable());
        assert!(!Message::Input(InputEvent::Key {
            code: key::LEFT_SHIFT,
            pressed: false,
            repeat: false,
            mods: Modifiers::empty(),
        })
        .is_droppable());
        assert!(!Message::ReleaseAll.is_droppable());
    }

    #[test]
    fn modifier_swap_is_needed_only_across_macos() {
        assert!(Platform::MacOs.needs_modifier_swap(Platform::Windows));
        assert!(Platform::Windows.needs_modifier_swap(Platform::MacOs));
        assert!(!Platform::Windows.needs_modifier_swap(Platform::Linux));
        assert!(!Platform::MacOs.needs_modifier_swap(Platform::MacOs));
    }

    #[test]
    fn decoding_rejects_garbage() {
        assert!(Message::decode(&[0xFF, 0xFF, 0xFF, 0xFF]).is_err());
    }
}
