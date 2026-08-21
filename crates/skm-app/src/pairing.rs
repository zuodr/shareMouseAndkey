//! Deciding whether a peer may connect, and walking the user through first pairing.

use anyhow::{bail, Result};
use skm_net::{Fingerprint, PairingCode};
use std::sync::Mutex;
use tokio_rustls::rustls::pki_types::CertificateDer;

/// A pairing request waiting for a yes/no in the GUI.
pub struct PairAsk {
    pub label: String,
    pub code: String,
    pub reply: tokio::sync::oneshot::Sender<bool>,
}

static GUI_TX: Mutex<Option<std::sync::mpsc::Sender<PairAsk>>> = Mutex::new(None);

/// Route pairing confirmation to the desktop window instead of stdin.
pub fn install_gui_prompt(tx: std::sync::mpsc::Sender<PairAsk>) {
    *GUI_TX.lock().expect("pairing prompt lock") = Some(tx);
}

/// What to do with a peer that just completed a TLS handshake.
#[derive(Debug, PartialEq, Eq)]
pub enum PairingDecision {
    /// Already paired and the certificate matches. Proceed silently.
    Accept,
    /// Not paired yet, and this run was started in pairing mode. Ask the user.
    NeedsConfirmation,
    /// Not paired, and pairing was not requested. Refuse.
    RejectUnknown,
    /// Paired, but the certificate is not the one on record.
    ///
    /// Either the peer reinstalled and lost its key, or something is impersonating it.
    /// Both cases demand explicit human action rather than silent re-pairing.
    RejectMismatch {
        expected: String,
        got: String,
    },
}

/// Decides how to treat a peer, given what is on record for its screen name.
pub fn decide(
    known: Option<&Fingerprint>,
    presented: &Fingerprint,
    pairing_mode: bool,
) -> PairingDecision {
    match known {
        Some(expected) if expected == presented => PairingDecision::Accept,
        Some(expected) => PairingDecision::RejectMismatch {
            expected: expected.to_display_groups(),
            got: presented.to_display_groups(),
        },
        None if pairing_mode => PairingDecision::NeedsConfirmation,
        None => PairingDecision::RejectUnknown,
    }
}

/// Extracts the peer's certificate fingerprint from a completed handshake.
pub fn peer_fingerprint(certs: Option<&[CertificateDer<'static>]>) -> Result<Fingerprint> {
    let Some(cert) = certs.and_then(|c| c.first()) else {
        // Mutual authentication is mandatory, so this should be unreachable; treated as
        // a hard failure rather than an assumption.
        bail!("peer presented no certificate");
    };
    Ok(Fingerprint::of_certificate(cert))
}

/// Shows the pairing code and waits for the user to confirm it matches the other screen.
///
/// In the GUI this is a modal on the window. On the CLI it reads stdin on a blocking
/// thread so the async runtime keeps servicing existing connections.
pub async fn confirm(
    local: &Fingerprint,
    peer: &Fingerprint,
    peer_label: &str,
) -> Result<bool> {
    let code = PairingCode::derive(local, peer).to_string();
    let label = peer_label.to_string();

    let gui = GUI_TX.lock().expect("pairing prompt lock").clone();
    if let Some(tx) = gui {
        let (reply, wait) = tokio::sync::oneshot::channel();
        if tx
            .send(PairAsk {
                label: label.clone(),
                code: code.clone(),
                reply,
            })
            .is_err()
        {
            return Ok(false);
        }
        crate::logbuf::note(&format!("等待确认与「{label}」的配对码 {code}"));
        return Ok(wait.await.unwrap_or(false));
    }

    tokio::task::spawn_blocking(move || {
        use std::io::{BufRead, Write};

        println!();
        println!("─────────────────────────────────────────");
        println!("  配对请求: {label}");
        println!("  配对码:   {code}");
        println!("─────────────────────────────────────────");
        println!("  请确认另一台机器显示的配对码完全一致。");
        println!("  不一致说明连接被第三方中转，务必拒绝。");
        print!("  一致请输入 y 并回车确认: ");
        let _ = std::io::stdout().flush();

        let mut line = String::new();
        if std::io::stdin().lock().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim(), "y" | "Y" | "yes")
    })
    .await
    .map_err(Into::into)
}

/// Message shown when an unknown machine is turned away.
pub fn unknown_peer_help(name: &str) -> String {
    format!(
        "尚未与「{name}」配对。请在两端勾选「允许新设备配对」（命令行则加 --pair）后再连。"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(seed: u8) -> Fingerprint {
        Fingerprint::from_bytes([seed; 32])
    }

    #[test]
    fn a_paired_machine_is_accepted() {
        let known = fp(1);
        assert_eq!(decide(Some(&known), &fp(1), false), PairingDecision::Accept);
    }

    #[test]
    fn an_unknown_machine_is_refused_outside_pairing_mode() {
        assert_eq!(decide(None, &fp(9), false), PairingDecision::RejectUnknown);
    }

    #[test]
    fn an_unknown_machine_prompts_during_pairing() {
        assert_eq!(decide(None, &fp(9), true), PairingDecision::NeedsConfirmation);
    }

    #[test]
    fn a_changed_certificate_is_refused_even_while_pairing() {
        // Pairing mode must not silently overwrite an existing trust relationship;
        // that would turn --pair into a way to hijack an established pairing.
        let known = fp(1);
        match decide(Some(&known), &fp(2), true) {
            PairingDecision::RejectMismatch { .. } => {}
            other => panic!("a substituted certificate must be refused, got {other:?}"),
        }
    }

    #[test]
    fn the_mismatch_report_names_both_fingerprints() {
        let PairingDecision::RejectMismatch { expected, got } = decide(Some(&fp(1)), &fp(2), false)
        else {
            panic!("expected a mismatch");
        };
        assert_ne!(expected, got);
        assert!(!expected.is_empty() && !got.is_empty());
    }

    #[test]
    fn a_handshake_without_a_certificate_is_an_error() {
        assert!(peer_fingerprint(None).is_err());
        assert!(peer_fingerprint(Some(&[])).is_err());
    }

    #[test]
    fn a_certificate_yields_a_stable_fingerprint() {
        let cert = CertificateDer::from(b"a certificate".to_vec());
        let a = peer_fingerprint(Some(&[cert.clone()])).unwrap();
        let b = peer_fingerprint(Some(&[cert])).unwrap();
        assert_eq!(a, b);
    }
}
