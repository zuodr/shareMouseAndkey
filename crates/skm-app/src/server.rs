//! The machine that owns the physical keyboard and mouse.

use crate::config::{config_dir, PeerStore};
use crate::pairing;
use crate::session::ClipboardSession;
use crate::transfer;
use crate::ServerArgs;
use anyhow::Context;
use skm_core::event::InputEvent;
use skm_core::fsm::{SwitchEngine, Transition};
use skm_core::keycode::ModifierMapping;
use skm_core::proto::{Platform, Refusal, Welcome, PROTOCOL_VERSION};
use skm_core::screen::{ScreenGeometry, ScreenId, ScreenLayout};
use skm_core::Message;
use skm_net::{FrameReader, FrameWriter, Fingerprint, PeerFingerprint, TlsIdentity, TrustPolicy};
use skm_platform::{CaptureEvent, InputCapture, InputInjector};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::io::AsyncWrite;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio::sync::mpsc;

/// How often the local clipboard is examined for changes.
///
/// macOS offers no clipboard notification, so polling is the portable mechanism. 250 ms
/// is below the threshold where a user notices a delay between copying and pasting.
const CLIPBOARD_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// A connected client screen.
struct ClientHandle {
    tx: mpsc::UnboundedSender<Message>,
    /// Ctrl/Command translation for this particular client, decided by its platform.
    mapping: ModifierMapping,
}

/// A client that finished its handshake and is ready to join the layout.
struct Registration {
    screen: ScreenId,
    geometry: ScreenGeometry,
    handle: ClientHandle,
}

pub async fn run(args: ServerArgs) -> anyhow::Result<()> {
    let local = ScreenId::new(&args.name);
    let geometry = skm_platform::screen_geometry().context("reading screen geometry")?;

    let mut layout = ScreenLayout::new();
    for (edge, target) in args.links() {
        layout.link(local.clone(), edge, ScreenId::new(target));
    }
    if layout.is_empty() {
        anyhow::bail!(
            "no screen edges configured.\n\
             Pass at least one of --right, --left, --top or --bottom naming a client."
        );
    }

    let mut engine = SwitchEngine::new(local.clone(), geometry)
        .with_layout(layout)
        .with_resistance(args.edge_resistance);

    let mut capture = skm_platform::new_capture().context("starting input capture")?;
    let mut capture_rx = capture.start().context("installing input hooks")?;
    // Used only to place the local cursor when the pointer comes home.
    let mut injector = skm_platform::new_injector().context("preparing local cursor control")?;

    let clipboard = skm_platform::new_clipboard(local.clone()).context("opening clipboard")?;
    let mut session =
        ClipboardSession::new(clipboard, transfer::default_download_dir()).await?;

    let listener = TcpListener::bind(args.listen)
        .await
        .with_context(|| format!("listening on {}", args.listen))?;

    let dir = config_dir();
    let tls = Arc::new(
        TlsIdentity::load_or_create(&dir, &args.name).context("loading machine certificate")?,
    );
    let store = Arc::new(tokio::sync::Mutex::new(
        PeerStore::load(&dir).context("loading paired machines")?,
    ));

    // At TLS time the connecting machine's name is still unknown, so the policy can only
    // ask whether its certificate belongs to *some* paired machine. The name-to-
    // certificate binding is enforced after the Hello, in `authorise`.
    let policy = if args.pair {
        tracing::info!("pairing mode: new machines may be enrolled");
        TrustPolicy::FirstUse
    } else {
        let known = store.lock().await.fingerprints();
        if known.is_empty() {
            anyhow::bail!(
                "no machines have been paired yet.\n\
                 Start this server once with --pair, and the client with --pair too."
            );
        }
        TrustPolicy::PinnedAny(known)
    };

    let acceptor = TlsAcceptor::from(Arc::new(
        tls.server_config(policy, PeerFingerprint::new())
            .context("building the TLS configuration")?,
    ));

    let default_mapping = if args.no_modifier_swap {
        ModifierMapping::Passthrough
    } else {
        ModifierMapping::SwapCtrlMeta
    };

    tracing::info!(
        screen = %local,
        listen = %args.listen,
        width = geometry.width,
        height = geometry.height,
        "server ready"
    );

    let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<(ScreenId, Message)>();
    let (register_tx, mut register_rx) = mpsc::unbounded_channel::<Registration>();
    let mut clients: HashMap<ScreenId, ClientHandle> = HashMap::new();
    let mut poll = tokio::time::interval(CLIPBOARD_POLL);

    loop {
        tokio::select! {
            // Draining outbound file chunks takes priority so a transfer does not stall
            // waiting for unrelated traffic.
            biased;

            _ = std::future::ready(()), if session.has_outgoing() => {
                let msgs = session.pump_outgoing().await?;
                broadcast(&clients, msgs);
            }

            accepted = listener.accept() => {
                let (stream, addr) = accepted.context("accepting a client")?;
                let inbound = inbound_tx.clone();
                let register = register_tx.clone();
                let server_screen = local.clone();
                let acceptor = acceptor.clone();
                let tls = Arc::clone(&tls);
                let store = Arc::clone(&store);
                let pair_mode = args.pair;
                tokio::spawn(async move {
                    if let Err(e) = handshake(
                        stream, addr, server_screen, default_mapping, inbound, register,
                        acceptor, tls, store, pair_mode,
                    ).await {
                        tracing::warn!(%addr, error = %e, "client handshake failed");
                    }
                });
            }

            Some(reg) = register_rx.recv() => {
                tracing::info!(screen = %reg.screen, "client joined");
                engine.register_screen(reg.screen.clone(), reg.geometry);
                clients.insert(reg.screen, reg.handle);
            }

            Some(event) = capture_rx.recv() => {
                handle_capture(
                    event, &mut engine, &clients, &mut capture, &mut injector, &local,
                )?;
            }

            Some((from, msg)) = inbound_rx.recv() => {
                if matches!(msg, Message::Refuse(_)) {
                    tracing::info!(screen = %from, "client disconnected");
                    clients.remove(&from);
                    // Recover the pointer if it was on that screen; otherwise it would
                    // stay on a machine that can no longer be driven.
                    if let Some(Transition::Switch { entry, .. }) = engine.drop_screen(&from) {
                        capture.set_intercepting(false)?;
                        injector.warp_cursor(entry.0, entry.1)?;
                        tracing::warn!(screen = %from, "pointer recovered to the local screen");
                    }
                    continue;
                }
                let replies = session.handle(msg).await?;
                if let Some(handle) = clients.get(&from) {
                    for reply in replies {
                        let _ = handle.tx.send(reply);
                    }
                }
            }

            _ = poll.tick() => {
                if let Some(announcement) = session.poll_local().await? {
                    broadcast(&clients, vec![announcement]);
                }
            }
        }
    }
}

fn broadcast(clients: &HashMap<ScreenId, ClientHandle>, messages: Vec<Message>) {
    for msg in messages {
        for handle in clients.values() {
            let _ = handle.tx.send(msg.clone());
        }
    }
}

/// Routes one captured input event through the switch engine.
fn handle_capture(
    event: CaptureEvent,
    engine: &mut SwitchEngine,
    clients: &HashMap<ScreenId, ClientHandle>,
    capture: &mut Box<dyn InputCapture>,
    injector: &mut Box<dyn InputInjector>,
    local: &ScreenId,
) -> anyhow::Result<()> {
    match event {
        CaptureEvent::CursorAt { x, y } => {
            // While the pointer is free on this machine the OS clamps it at the border,
            // so handover is detected from a stalled edge position rather than a delta.
            apply_transition(
                engine.on_local_cursor(x, y),
                engine,
                clients,
                capture,
                injector,
                local,
                None,
            )?;
        }
        CaptureEvent::HookReinstalled => {
            tracing::warn!("input hook was reinstalled after the OS removed it");
        }
        CaptureEvent::Input(InputEvent::MouseMove { dx, dy }) => {
            if engine.is_remote() {
                apply_transition(
                    engine.on_pointer_delta(dx, dy),
                    engine,
                    clients,
                    capture,
                    injector,
                    local,
                    Some(InputEvent::MouseMove { dx, dy }),
                )?;
            } else if engine.against_local_edge() {
                // Hardware deltas while the OS-clamped cursor sits on a border: this is
                // the actual "keep pushing" signal, which absolute positions alone miss.
                apply_transition(
                    engine.on_pointer_delta(dx, dy),
                    engine,
                    clients,
                    capture,
                    injector,
                    local,
                    None,
                )?;
            }
        }
        CaptureEvent::Input(other) => {
            if engine.is_remote() {
                send_to_active(engine, clients, other);
            }
        }
    }
    Ok(())
}

/// Applies a switch-engine decision: forward motion while remote, or hand the pointer
/// across a screen boundary.
fn apply_transition(
    transition: Transition,
    engine: &SwitchEngine,
    clients: &HashMap<ScreenId, ClientHandle>,
    capture: &mut Box<dyn InputCapture>,
    injector: &mut Box<dyn InputInjector>,
    local: &ScreenId,
    stay_event: Option<InputEvent>,
) -> anyhow::Result<()> {
    match transition {
        Transition::Stay { .. } => {
            if engine.is_remote() {
                if let Some(event) = stay_event {
                    send_to_active(engine, clients, event);
                }
            }
        }
        Transition::Switch {
            from,
            to,
            entry,
            to_local,
        } => {
            // Release everything held on the screen being left, so a modifier
            // cannot latch down on a machine that is about to go idle.
            if &from != local {
                if let Some(handle) = clients.get(&from) {
                    let _ = handle.tx.send(Message::Leave);
                    let _ = handle.tx.send(Message::ReleaseAll);
                }
            }

            if to_local {
                capture.set_intercepting(false)?;
                injector.warp_cursor(entry.0, entry.1)?;
                tracing::debug!("pointer returned to the local screen");
            } else {
                capture.set_intercepting(true)?;
                // The engine only hands over to screens it knows are connected,
                // so a missing handle here would be a bug rather than a machine
                // that is merely switched off.
                if let Some(handle) = clients.get(&to) {
                    let _ = handle.tx.send(Message::Enter {
                        x: entry.0,
                        y: entry.1,
                        mods: skm_core::keycode::Modifiers::empty(),
                    });
                    tracing::info!(screen = %to, x = entry.0, y = entry.1, "pointer moved to a remote screen");
                } else {
                    tracing::error!(screen = %to, "handed over to an unknown client");
                    capture.set_intercepting(false)?;
                }
            }
        }
    }
    Ok(())
}

fn send_to_active(
    engine: &SwitchEngine,
    clients: &HashMap<ScreenId, ClientHandle>,
    event: InputEvent,
) {
    let Some(handle) = clients.get(engine.active()) else {
        return;
    };
    // Translate Ctrl/Command per client, which is what makes Cmd+C on a Mac keyboard
    // arrive as Ctrl+C on a Windows target.
    let translated = match event {
        InputEvent::Key {
            code,
            pressed,
            repeat,
            mods,
        } => InputEvent::Key {
            code: handle.mapping.apply(code),
            pressed,
            repeat,
            mods: handle.mapping.apply_modifiers(mods),
        },
        other => other,
    };
    let _ = handle.tx.send(Message::Input(translated));
}

/// Performs the handshake, then pumps the connection until it closes.
#[allow(clippy::too_many_arguments)]
async fn handshake(
    stream: TcpStream,
    addr: std::net::SocketAddr,
    server_screen: ScreenId,
    default_mapping: ModifierMapping,
    inbound: mpsc::UnboundedSender<(ScreenId, Message)>,
    register: mpsc::UnboundedSender<Registration>,
    acceptor: TlsAcceptor,
    tls: Arc<TlsIdentity>,
    store: Arc<tokio::sync::Mutex<PeerStore>>,
    pair_mode: bool,
) -> anyhow::Result<()> {
    // Input latency matters more than packet efficiency, so disable Nagle's algorithm.
    stream.set_nodelay(true)?;

    let tls_stream = acceptor
        .accept(stream)
        .await
        .context("TLS handshake with the client failed")?;

    // Taken straight from the completed handshake rather than a shared slot, so
    // concurrent connections cannot observe each other's certificates.
    let peer_fp = {
        let (_, conn) = tls_stream.get_ref();
        pairing::peer_fingerprint(conn.peer_certificates())?
    };

    let (read_half, write_half) = tokio::io::split(tls_stream);
    let mut reader = FrameReader::new(read_half);
    let mut writer = FrameWriter::new(write_half);

    let Message::Hello(hello) = reader.read_message().await? else {
        anyhow::bail!("client did not open with a Hello");
    };

    // Now that the client has named itself, confirm that name really belongs to the
    // certificate it presented - otherwise any paired machine could claim to be another.
    authorise(&hello.screen_id, &peer_fp, &tls, &store, pair_mode, &mut writer).await?;

    if hello.protocol_version != PROTOCOL_VERSION {
        writer
            .write_message(&Message::Refuse(Refusal::ProtocolMismatch {
                expected: PROTOCOL_VERSION,
                got: hello.protocol_version,
            }))
            .await?;
        anyhow::bail!(
            "protocol mismatch: server speaks {PROTOCOL_VERSION}, client speaks {}",
            hello.protocol_version
        );
    }

    let server_platform = Platform::current();
    let swap = server_platform.needs_modifier_swap(hello.platform);
    let mapping = if swap {
        default_mapping
    } else {
        ModifierMapping::Passthrough
    };

    writer
        .write_message(&Message::Welcome(Welcome {
            protocol_version: PROTOCOL_VERSION,
            server_screen,
            server_platform,
            modifier_swap: swap,
        }))
        .await?;

    tracing::info!(
        %addr,
        screen = %hello.screen_id,
        platform = ?hello.platform,
        version = hello.app_version,
        modifier_swap = swap,
        "client accepted"
    );

    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();
    let screen = hello.screen_id.clone();

    register
        .send(Registration {
            screen: screen.clone(),
            geometry: hello.geometry,
            handle: ClientHandle { tx, mapping },
        })
        .map_err(|_| anyhow::anyhow!("server shut down during handshake"))?;

    // Writer task: drains the outbound queue for this client.
    let write_screen = screen.clone();
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Err(e) = writer.write_message(&msg).await {
                tracing::debug!(screen = %write_screen, error = %e, "write failed");
                break;
            }
        }
    });

    // Reader loop: hands everything to the main loop, tagged with its origin.
    let result = loop {
        match reader.read_message().await {
            Ok(msg) => {
                if inbound.send((screen.clone(), msg)).is_err() {
                    break Ok(());
                }
            }
            Err(skm_net::Error::PeerClosed) => break Ok(()),
            Err(e) => break Err(anyhow::Error::from(e)),
        }
    };

    // Tell the main loop to forget this client, using Refuse as the disconnect signal.
    let _ = inbound.send((screen, Message::Refuse(Refusal::Shutdown)));
    writer_task.abort();
    result.map(|_| ())
}

/// Confirms that the name a client claims matches the certificate it authenticated with.
///
/// TLS only established that the certificate belongs to *a* paired machine. Without this
/// step, any paired client could announce itself as another screen and receive input
/// intended for that machine.
async fn authorise<W: AsyncWrite + Unpin>(
    name: &ScreenId,
    presented: &Fingerprint,
    tls: &TlsIdentity,
    store: &tokio::sync::Mutex<PeerStore>,
    pair_mode: bool,
    writer: &mut FrameWriter<W>,
) -> anyhow::Result<()> {
    let known = { store.lock().await.get(name.as_str()) };
    let decision = pairing::decide(known.as_ref(), presented, pair_mode);

    match decision {
        pairing::PairingDecision::Accept => Ok(()),

        pairing::PairingDecision::NeedsConfirmation => {
            let approved = pairing::confirm(tls.fingerprint(), presented, name.as_str()).await?;
            if !approved {
                let _ = writer.write_message(&Message::Refuse(Refusal::AuthFailed)).await;
                anyhow::bail!("pairing with '{name}' was declined");
            }
            store.lock().await.pair(name.as_str(), presented)?;
            tracing::info!(screen = %name, "paired and remembered");
            Ok(())
        }

        pairing::PairingDecision::RejectUnknown => {
            let _ = writer.write_message(&Message::Refuse(Refusal::AuthFailed)).await;
            anyhow::bail!("{}", pairing::unknown_peer_help(name.as_str()));
        }

        pairing::PairingDecision::RejectMismatch { expected, got } => {
            let _ = writer.write_message(&Message::Refuse(Refusal::AuthFailed)).await;
            anyhow::bail!(
                "certificate for '{name}' does not match the paired one.\n\
                 expected {expected}\n\
                 got      {got}\n\
                 If that machine was reinstalled, remove it from peers.toml and pair again."
            );
        }
    }
}
