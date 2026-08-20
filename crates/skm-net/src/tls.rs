//! TLS transport with pinned self-signed certificates.
//!
//! # Why not ordinary certificate validation
//!
//! There is no certificate authority on a LAN and machines are addressed by changing
//! DHCP addresses, so neither a CA chain nor hostname validation can establish who the
//! peer is. Instead each machine keeps a long-lived self-signed certificate and pins the
//! other's fingerprint on first pairing - the same model as SSH known-hosts.
//!
//! Both directions are authenticated: the client checks the server's certificate *and*
//! presents one of its own, so a stranger on the network cannot connect to a running
//! server either.

use crate::identity::{Fingerprint, Identity};
use crate::{Error, Result};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Certificate lifetime. Long, because rotation would break every existing pairing and
/// these certificates identify a machine rather than a public service.
const CERT_VALIDITY_DAYS: i64 = 3650;

/// Records the fingerprint a peer presented during the handshake.
///
/// Needed because pairing must show the user a code derived from the *actual*
/// certificate seen on the wire, not one supplied out of band.
#[derive(Debug, Default)]
pub struct PeerFingerprint(Mutex<Option<Fingerprint>>);

impl PeerFingerprint {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    pub fn get(&self) -> Option<Fingerprint> {
        self.0.lock().ok().and_then(|g| g.clone())
    }

    fn set(&self, fp: Fingerprint) {
        if let Ok(mut g) = self.0.lock() {
            *g = Some(fp);
        }
    }
}

/// How much to trust the certificate a peer presents.
#[derive(Debug, Clone)]
pub enum TrustPolicy {
    /// First pairing: accept the certificate but record it, so the user can compare
    /// pairing codes before any real data flows.
    FirstUse,
    /// Established pairing: accept only this exact certificate.
    Pinned(Fingerprint),
    /// Accept any one of several paired certificates.
    ///
    /// A server cannot know *which* client is connecting until the application-level
    /// handshake that follows, so at TLS time it can only ask whether the certificate
    /// belongs to some paired machine. Binding that certificate to a specific screen
    /// name is then enforced by the caller once the name is known.
    PinnedAny(Vec<Fingerprint>),
}

impl TrustPolicy {
    fn check(&self, presented: &CertificateDer<'_>, seen: &PeerFingerprint) -> Result<()> {
        let fp = Fingerprint::of_certificate(presented);
        seen.set(fp.clone());

        match self {
            Self::FirstUse => Ok(()),
            Self::Pinned(expected) if expected == &fp => Ok(()),
            Self::Pinned(expected) => Err(Error::FingerprintMismatch {
                expected: expected.to_hex(),
                got: fp.to_hex(),
            }),
            Self::PinnedAny(allowed) if allowed.contains(&fp) => Ok(()),
            Self::PinnedAny(allowed) => Err(Error::FingerprintMismatch {
                expected: format!("one of {} paired machines", allowed.len()),
                got: fp.to_hex(),
            }),
        }
    }
}

fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// This machine's TLS credentials.
pub struct TlsIdentity {
    identity: Identity,
}

impl TlsIdentity {
    /// Loads the machine certificate, generating one on first run.
    ///
    /// The certificate is the machine's identity: regenerating it would invalidate every
    /// pairing, so an existing file is always preferred over creating a new one.
    pub fn load_or_create(dir: &Path, name: &str) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let cert_path = dir.join("machine-cert.der");
        let key_path = dir.join("machine-key.der");

        if cert_path.exists() && key_path.exists() {
            let cert = std::fs::read(&cert_path)?;
            let key = std::fs::read(&key_path)?;
            return Ok(Self {
                identity: Identity::from_der(cert, key),
            });
        }

        let (cert, key) = generate_self_signed(name)?;
        std::fs::write(&cert_path, &cert)?;
        std::fs::write(&key_path, &key)?;
        restrict_key_permissions(&key_path);

        Ok(Self {
            identity: Identity::from_der(cert, key),
        })
    }

    /// Builds credentials in memory, for tests and for ephemeral sessions.
    pub fn ephemeral(name: &str) -> Result<Self> {
        let (cert, key) = generate_self_signed(name)?;
        Ok(Self {
            identity: Identity::from_der(cert, key),
        })
    }

    pub fn fingerprint(&self) -> &Fingerprint {
        self.identity.fingerprint()
    }

    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    fn cert_and_key(&self) -> Result<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)> {
        let cert = CertificateDer::from(self.identity.certificate_der().to_vec());
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
            self.identity.private_key_der().to_vec(),
        ));
        Ok((vec![cert], key))
    }

    /// Server-side configuration requiring a client certificate.
    pub fn server_config(
        &self,
        policy: TrustPolicy,
        seen: Arc<PeerFingerprint>,
    ) -> Result<ServerConfig> {
        let (chain, key) = self.cert_and_key()?;
        ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Tls(e.to_string()))?
            .with_client_cert_verifier(Arc::new(PinnedClientVerifier { policy, seen }))
            .with_single_cert(chain, key)
            .map_err(|e| Error::Tls(e.to_string()))
    }

    /// Client-side configuration that pins the server and presents our own certificate.
    pub fn client_config(
        &self,
        policy: TrustPolicy,
        seen: Arc<PeerFingerprint>,
    ) -> Result<ClientConfig> {
        let (chain, key) = self.cert_and_key()?;
        ClientConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| Error::Tls(e.to_string()))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinnedServerVerifier { policy, seen }))
            .with_client_auth_cert(chain, key)
            .map_err(|e| Error::Tls(e.to_string()))
    }
}

fn generate_self_signed(name: &str) -> Result<(Vec<u8>, Vec<u8>)> {
    use rcgen::{CertificateParams, DistinguishedName as RcgenDn, DnType, KeyPair};

    let mut params = CertificateParams::new(vec![name.to_string()])
        .map_err(|e| Error::CertGeneration(e.to_string()))?;

    let mut dn = RcgenDn::new();
    dn.push(DnType::CommonName, name);
    dn.push(DnType::OrganizationName, "skm");
    params.distinguished_name = dn;

    params.not_before = rcgen::date_time_ymd(2024, 1, 1);
    let expiry = time::OffsetDateTime::now_utc() + time::Duration::days(CERT_VALIDITY_DAYS);
    params.not_after = expiry;

    let key_pair = KeyPair::generate().map_err(|e| Error::CertGeneration(e.to_string()))?;
    let cert = params
        .self_signed(&key_pair)
        .map_err(|e| Error::CertGeneration(e.to_string()))?;

    Ok((cert.der().to_vec(), key_pair.serialize_der()))
}

/// Removes group and world access from the private key.
#[cfg(unix)]
fn restrict_key_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
fn restrict_key_permissions(_path: &Path) {
    // Windows inherits the user profile's ACL, which already excludes other users.
}

#[derive(Debug)]
struct PinnedServerVerifier {
    policy: TrustPolicy,
    seen: Arc<PeerFingerprint>,
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        // Hostname is deliberately ignored: machines move between addresses, and the
        // fingerprint is what actually identifies the peer.
        self.policy
            .check(end_entity, &self.seen)
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        // Signature checking is still fully enforced; only the trust anchor is custom.
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Debug)]
struct PinnedClientVerifier {
    policy: TrustPolicy,
    seen: Arc<PeerFingerprint>,
}

impl ClientCertVerifier for PinnedClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        // Empty: the client already knows which certificate to present, and advertising
        // subjects would leak nothing useful.
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> std::result::Result<ClientCertVerified, rustls::Error> {
        self.policy
            .check(end_entity, &self.seen)
            .map_err(|e| rustls::Error::General(e.to_string()))?;
        Ok(ClientCertVerified::assertion())
    }

    fn client_auth_mandatory(&self) -> bool {
        // An anonymous client must not be able to drive this machine's keyboard.
        true
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}

/// Name presented in the TLS SNI field.
///
/// Fixed rather than derived from the address: the certificate is pinned by fingerprint,
/// so SNI carries no security weight and a constant avoids failures when a machine's
/// address changes.
pub const SNI_NAME: &str = "skm.local";

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_generated_certificate_has_a_usable_key() {
        let id = TlsIdentity::ephemeral("test-machine").expect("generate");
        assert!(!id.identity().certificate_der().is_empty());
        assert!(!id.identity().private_key_der().is_empty());
    }

    #[test]
    fn two_machines_get_different_identities() {
        let a = TlsIdentity::ephemeral("a").unwrap();
        let b = TlsIdentity::ephemeral("b").unwrap();
        assert_ne!(a.fingerprint(), b.fingerprint());
    }

    #[test]
    fn an_identity_persists_across_restarts() {
        let dir = std::env::temp_dir().join("skm_tls_persist_test");
        let _ = std::fs::remove_dir_all(&dir);

        let first = TlsIdentity::load_or_create(&dir, "persistent").unwrap();
        let second = TlsIdentity::load_or_create(&dir, "persistent").unwrap();

        // Regenerating would silently break every existing pairing.
        assert_eq!(
            first.fingerprint(),
            second.fingerprint(),
            "restart must reuse the stored certificate"
        );

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pinning_accepts_the_expected_certificate() {
        let id = TlsIdentity::ephemeral("pinned").unwrap();
        let cert = CertificateDer::from(id.identity().certificate_der().to_vec());
        let seen = PeerFingerprint::new();

        let policy = TrustPolicy::Pinned(id.fingerprint().clone());
        assert!(policy.check(&cert, &seen).is_ok());
        assert_eq!(seen.get().as_ref(), Some(id.fingerprint()));
    }

    #[test]
    fn pinning_rejects_a_substituted_certificate() {
        let genuine = TlsIdentity::ephemeral("genuine").unwrap();
        let impostor = TlsIdentity::ephemeral("impostor").unwrap();
        let seen = PeerFingerprint::new();

        let policy = TrustPolicy::Pinned(genuine.fingerprint().clone());
        let impostor_cert = CertificateDer::from(impostor.identity().certificate_der().to_vec());

        match policy.check(&impostor_cert, &seen) {
            Err(Error::FingerprintMismatch { .. }) => {}
            other => panic!("a swapped certificate must be refused, got {other:?}"),
        }
    }

    #[test]
    fn first_use_accepts_but_records_the_fingerprint() {
        let peer = TlsIdentity::ephemeral("newcomer").unwrap();
        let cert = CertificateDer::from(peer.identity().certificate_der().to_vec());
        let seen = PeerFingerprint::new();

        assert!(TrustPolicy::FirstUse.check(&cert, &seen).is_ok());
        // Recording it is what lets the UI show a pairing code for the real certificate.
        assert_eq!(seen.get().as_ref(), Some(peer.fingerprint()));
    }

    #[test]
    fn pinned_any_accepts_only_enrolled_machines() {
        let a = TlsIdentity::ephemeral("a").unwrap();
        let b = TlsIdentity::ephemeral("b").unwrap();
        let outsider = TlsIdentity::ephemeral("outsider").unwrap();
        let seen = PeerFingerprint::new();

        let policy = TrustPolicy::PinnedAny(vec![
            a.fingerprint().clone(),
            b.fingerprint().clone(),
        ]);

        for enrolled in [&a, &b] {
            let cert = CertificateDer::from(enrolled.identity().certificate_der().to_vec());
            assert!(policy.check(&cert, &seen).is_ok());
        }

        let cert = CertificateDer::from(outsider.identity().certificate_der().to_vec());
        assert!(
            policy.check(&cert, &seen).is_err(),
            "a machine that never paired must be refused"
        );
    }

    #[test]
    fn an_empty_pin_set_accepts_nobody() {
        let anyone = TlsIdentity::ephemeral("anyone").unwrap();
        let cert = CertificateDer::from(anyone.identity().certificate_der().to_vec());
        // Before any pairing has happened, the door must be closed.
        assert!(TrustPolicy::PinnedAny(Vec::new())
            .check(&cert, &PeerFingerprint::new())
            .is_err());
    }

    #[test]
    fn both_ends_can_build_their_configurations() {
        let server = TlsIdentity::ephemeral("server").unwrap();
        let client = TlsIdentity::ephemeral("client").unwrap();

        assert!(server
            .server_config(
                TrustPolicy::Pinned(client.fingerprint().clone()),
                PeerFingerprint::new()
            )
            .is_ok());
        assert!(client
            .client_config(
                TrustPolicy::Pinned(server.fingerprint().clone()),
                PeerFingerprint::new()
            )
            .is_ok());
    }
}
