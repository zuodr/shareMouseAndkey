//! Machine identity, certificate pinning, and pairing.
//!
//! # Trust model
//!
//! There is no certificate authority on a home or office LAN, so trust is established
//! once, by the user, and pinned thereafter (trust on first use):
//!
//! 1. Each machine generates a long-lived self-signed certificate on first run.
//! 2. On first connection both ends display a [`PairingCode`] derived from *both*
//!    certificates. The user confirms the codes match.
//! 3. Each side pins the other's [`Fingerprint`]. Later connections verify against the
//!    pin and refuse anything else.
//!
//! Deriving the code from both certificates is what defeats a machine-in-the-middle: an
//! attacker terminating both halves necessarily produces a different code on each end,
//! so the two screens disagree and the user aborts.

use std::fmt;

/// SHA-256-strength digest of a peer's certificate, used as its stable identity.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Fingerprint([u8; 32]);

impl Fingerprint {
    /// Computes the fingerprint of a DER-encoded certificate.
    pub fn of_certificate(cert_der: &[u8]) -> Self {
        Self(*blake3::hash(cert_der).as_bytes())
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Lowercase hex, for storing in the config file.
    pub fn to_hex(&self) -> String {
        let mut s = String::with_capacity(64);
        for b in &self.0 {
            use fmt::Write as _;
            let _ = write!(s, "{b:02x}");
        }
        s
    }

    pub fn from_hex(hex: &str) -> Option<Self> {
        if hex.len() != 64 {
            return None;
        }
        let mut out = [0u8; 32];
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = u8::from_str_radix(hex.get(i * 2..i * 2 + 2)?, 16).ok()?;
        }
        Some(Self(out))
    }

    /// Groups of four hex characters, for reading aloud during support calls.
    pub fn to_display_groups(&self) -> String {
        let hex = self.to_hex();
        hex.as_bytes()
            .chunks(4)
            .take(8)
            .map(|c| String::from_utf8_lossy(c).to_string())
            .collect::<Vec<_>>()
            .join("-")
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_display_groups())
    }
}

/// A six-digit code shown on both machines during first pairing.
///
/// Short enough to compare at a glance, and bound to both certificates so it cannot be
/// replayed by a third party sitting in the middle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingCode(u32);

impl PairingCode {
    const MODULUS: u32 = 1_000_000;

    /// Derives the code from both peers' fingerprints.
    ///
    /// The inputs are sorted before hashing so that both ends compute the same value
    /// without needing to agree on who is the client and who is the server.
    pub fn derive(a: &Fingerprint, b: &Fingerprint) -> Self {
        let (first, second) = if a <= b { (a, b) } else { (b, a) };

        let mut hasher = blake3::Hasher::new();
        hasher.update(b"skm-pairing-v1");
        hasher.update(first.as_bytes());
        hasher.update(second.as_bytes());

        let digest = hasher.finalize();
        let raw = u32::from_be_bytes(digest.as_bytes()[..4].try_into().unwrap());
        Self(raw % Self::MODULUS)
    }

    pub const fn value(self) -> u32 {
        self.0
    }

    /// Zero-padded six digits, split for legibility.
    pub fn to_display(self) -> String {
        let s = format!("{:06}", self.0);
        format!("{}-{}", &s[..3], &s[3..])
    }
}

impl fmt::Display for PairingCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_display())
    }
}

/// This machine's certificate and private key, plus the peers it has pinned.
#[derive(Debug, Clone)]
pub struct Identity {
    cert_der: Vec<u8>,
    key_der: Vec<u8>,
    fingerprint: Fingerprint,
}

impl Identity {
    /// Wraps an existing DER certificate and PKCS#8 private key.
    pub fn from_der(cert_der: Vec<u8>, key_der: Vec<u8>) -> Self {
        let fingerprint = Fingerprint::of_certificate(&cert_der);
        Self {
            cert_der,
            key_der,
            fingerprint,
        }
    }

    pub fn certificate_der(&self) -> &[u8] {
        &self.cert_der
    }

    pub fn private_key_der(&self) -> &[u8] {
        &self.key_der
    }

    pub fn fingerprint(&self) -> &Fingerprint {
        &self.fingerprint
    }

    /// The code to display when pairing with the peer holding `peer`.
    pub fn pairing_code_with(&self, peer: &Fingerprint) -> PairingCode {
        PairingCode::derive(&self.fingerprint, peer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(seed: u8) -> Fingerprint {
        Fingerprint::from_bytes([seed; 32])
    }

    #[test]
    fn fingerprint_survives_hex_round_trip() {
        let f = Fingerprint::of_certificate(b"a certificate");
        let hex = f.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(Fingerprint::from_hex(&hex), Some(f));
    }

    #[test]
    fn malformed_hex_is_rejected() {
        assert_eq!(Fingerprint::from_hex("too short"), None);
        assert_eq!(Fingerprint::from_hex(&"z".repeat(64)), None);
    }

    #[test]
    fn different_certificates_get_different_fingerprints() {
        assert_ne!(
            Fingerprint::of_certificate(b"cert a"),
            Fingerprint::of_certificate(b"cert b")
        );
    }

    #[test]
    fn both_ends_derive_the_same_pairing_code() {
        let (a, b) = (fp(1), fp(2));
        // Argument order must not matter; the two machines compute independently.
        assert_eq!(PairingCode::derive(&a, &b), PairingCode::derive(&b, &a));
    }

    #[test]
    fn a_man_in_the_middle_produces_mismatched_codes() {
        let (alice, bob, attacker) = (fp(1), fp(2), fp(99));

        // What each end would see if an attacker terminated both halves.
        let alice_sees = PairingCode::derive(&alice, &attacker);
        let bob_sees = PairingCode::derive(&bob, &attacker);
        let genuine = PairingCode::derive(&alice, &bob);

        assert_ne!(alice_sees, genuine);
        assert_ne!(bob_sees, genuine);
        assert_ne!(
            alice_sees, bob_sees,
            "the two screens must disagree so the user aborts"
        );
    }

    #[test]
    fn pairing_code_is_always_six_digits() {
        for seed in 0..40u8 {
            let code = PairingCode::derive(&fp(seed), &fp(seed.wrapping_add(1)));
            assert!(code.value() < 1_000_000);
            // "123-456" is 7 characters including the separator.
            assert_eq!(code.to_display().len(), 7, "code {code} lost its padding");
        }
    }

    #[test]
    fn identity_exposes_the_fingerprint_of_its_own_certificate() {
        let id = Identity::from_der(b"cert".to_vec(), b"key".to_vec());
        assert_eq!(id.fingerprint(), &Fingerprint::of_certificate(b"cert"));
    }
}
