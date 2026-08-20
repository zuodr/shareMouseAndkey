//! Transport for the shared keyboard/mouse link: framing, TLS, and pairing.

pub mod codec;
pub mod identity;
pub mod tls;

pub use codec::{FrameReader, FrameWriter};
pub use identity::{Fingerprint, Identity, PairingCode};
pub use tls::{PeerFingerprint, TlsIdentity, TrustPolicy};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error(transparent)]
    Core(skm_core::Error),

    /// The peer closed the connection cleanly. Normal on shutdown, not an alarm.
    #[error("peer closed the connection")]
    PeerClosed,

    #[error("frame of {len} bytes exceeds the {max} byte limit")]
    FrameTooLarge { len: usize, max: usize },

    #[error("malformed frame: {0}")]
    MalformedFrame(String),

    #[error("tls error: {0}")]
    Tls(String),

    #[error("certificate generation failed: {0}")]
    CertGeneration(String),

    /// The peer presented a certificate that does not match the one pinned on first
    /// pairing, which is what a machine-in-the-middle would look like.
    #[error("certificate fingerprint mismatch: expected {expected}, got {got}")]
    FingerprintMismatch { expected: String, got: String },

    #[error("pairing rejected: {0}")]
    PairingRejected(String),
}

pub type Result<T> = std::result::Result<T, Error>;
