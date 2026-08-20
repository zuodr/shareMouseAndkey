//! End-to-end TLS tests over a real socket.
//!
//! The unit tests in `tls.rs` exercise the pinning predicate directly. These drive an
//! actual handshake, which is the only way to confirm the verifiers are wired into
//! rustls correctly - a verifier that is never consulted would pass those unit tests
//! while accepting every certificate on the wire.

use skm_core::event::InputEvent;
use skm_core::Message;
use skm_net::tls::SNI_NAME;
use skm_net::{FrameReader, FrameWriter, PeerFingerprint, TlsIdentity, TrustPolicy};
use std::sync::Arc;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::{TlsAcceptor, TlsConnector};

/// Runs one client/server session and reports whether it completed.
async fn attempt(
    server_policy: TrustPolicy,
    client_policy: TrustPolicy,
    server_id: Arc<TlsIdentity>,
    client_id: Arc<TlsIdentity>,
) -> anyhow::Result<Message> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;

    let server_config = server_id.server_config(server_policy, PeerFingerprint::new())?;
    let acceptor = TlsAcceptor::from(Arc::new(server_config));

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await?;
        let tls = acceptor.accept(stream).await?;
        let (read, write) = tokio::io::split(tls);
        let mut reader = FrameReader::new(read);
        let mut writer = FrameWriter::new(write);

        let msg = reader.read_message().await?;
        // Echo it back so the client can confirm the channel works in both directions.
        writer.write_message(&msg).await?;
        writer.flush().await?;
        Ok::<_, anyhow::Error>(())
    });

    let client_config = client_id.client_config(client_policy, PeerFingerprint::new())?;
    let connector = TlsConnector::from(Arc::new(client_config));

    let stream = TcpStream::connect(addr).await?;
    let name = ServerName::try_from(SNI_NAME)?.to_owned();
    let tls = connector.connect(name, stream).await?;

    let (read, write) = tokio::io::split(tls);
    let mut reader = FrameReader::new(read);
    let mut writer = FrameWriter::new(write);

    let sent = Message::Input(InputEvent::MouseMove { dx: 7, dy: -4 });
    writer.write_message(&sent).await?;
    writer.flush().await?;

    let echoed = reader.read_message().await?;
    server.await??;
    Ok(echoed)
}

#[tokio::test]
async fn correctly_pinned_peers_complete_a_handshake() {
    let server = Arc::new(TlsIdentity::ephemeral("server").unwrap());
    let client = Arc::new(TlsIdentity::ephemeral("client").unwrap());

    let result = attempt(
        TrustPolicy::Pinned(client.fingerprint().clone()),
        TrustPolicy::Pinned(server.fingerprint().clone()),
        Arc::clone(&server),
        Arc::clone(&client),
    )
    .await
    .expect("a correctly pinned pair must connect");

    assert_eq!(result, Message::Input(InputEvent::MouseMove { dx: 7, dy: -4 }));
}

#[tokio::test]
async fn a_client_refuses_an_impostor_server() {
    let server = Arc::new(TlsIdentity::ephemeral("server").unwrap());
    let client = Arc::new(TlsIdentity::ephemeral("client").unwrap());
    let impostor = TlsIdentity::ephemeral("impostor").unwrap();

    // The client expects the impostor's certificate but reaches the real server.
    let result = attempt(
        TrustPolicy::Pinned(client.fingerprint().clone()),
        TrustPolicy::Pinned(impostor.fingerprint().clone()),
        server,
        client,
    )
    .await;

    assert!(
        result.is_err(),
        "connecting to a server whose certificate does not match the pin must fail"
    );
}

#[tokio::test]
async fn a_server_refuses_an_unknown_client() {
    let server = Arc::new(TlsIdentity::ephemeral("server").unwrap());
    let client = Arc::new(TlsIdentity::ephemeral("client").unwrap());
    let stranger = TlsIdentity::ephemeral("stranger").unwrap();

    // The server only trusts `stranger`, but `client` is the one that connects. Without
    // mutual authentication, anyone on the LAN could drive the server's keyboard.
    let result = attempt(
        TrustPolicy::Pinned(stranger.fingerprint().clone()),
        TrustPolicy::Pinned(server.fingerprint().clone()),
        server,
        client,
    )
    .await;

    assert!(
        result.is_err(),
        "an unpinned client must not be able to connect"
    );
}

#[tokio::test]
async fn first_use_pairing_records_the_real_certificate() {
    let server = Arc::new(TlsIdentity::ephemeral("server").unwrap());
    let client = Arc::new(TlsIdentity::ephemeral("client").unwrap());

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server_seen = PeerFingerprint::new();
    let server_config = server
        .server_config(TrustPolicy::FirstUse, Arc::clone(&server_seen))
        .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(server_config));

    let task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let _ = acceptor.accept(stream).await;
    });

    let client_seen = PeerFingerprint::new();
    let client_config = client
        .client_config(TrustPolicy::FirstUse, Arc::clone(&client_seen))
        .unwrap();
    let connector = TlsConnector::from(Arc::new(client_config));
    let stream = TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from(SNI_NAME).unwrap().to_owned();
    let _ = connector.connect(name, stream).await;
    let _ = task.await;

    // Each side must have observed the other's genuine certificate, which is what the
    // pairing code is derived from.
    assert_eq!(
        client_seen.get().as_ref(),
        Some(server.fingerprint()),
        "client should have recorded the server certificate"
    );
    assert_eq!(
        server_seen.get().as_ref(),
        Some(client.fingerprint()),
        "server should have recorded the client certificate"
    );
}
