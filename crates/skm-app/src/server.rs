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
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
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

enum ServerTick {
    Pump,
    Capture(CaptureEvent),
    Inbound((ScreenId, Message)),
    Poll,
}

/// How long the host waits for a client to finish the TLS handshake.
///
/// The TCP socket is already accepted; if encryption never completes the task
/// would otherwise sit until the OS times out, which looks like a silent stall.
const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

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
    let (_keep_alive, stop) = crate::stop::channel();
    run_with_stop(args, stop).await
}

pub async fn run_with_stop(
    args: ServerArgs,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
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
    crate::logbuf::note(&format!(
        "服务端已就绪：屏幕 {local}，{w}x{h}，监听 {listen}",
        w = geometry.width,
        h = geometry.height,
        listen = args.listen,
    ));
    crate::logbuf::note("对面连上后窗口会提示。把鼠标推到屏幕边缘并顶住约半秒即可穿梭。");
    #[cfg(target_os = "macos")]
    crate::logbuf::note("本机是主机：请在系统设置 → 网络 → 防火墙 中允许 SKM 入站（端口 24810）。");
    skm_platform::prevent_system_idle_sleep(true);
    skm_platform::prevent_display_idle_sleep(true);

    let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<(ScreenId, Message)>();
    let (register_tx, mut register_rx) = mpsc::unbounded_channel::<Registration>();
    let mut clients: HashMap<ScreenId, ClientHandle> = HashMap::new();
    let mut poll = tokio::time::interval(CLIPBOARD_POLL);

    // Accept must not share a select with the mouse hook. A busy capture stream would
    // otherwise leave new TCP sockets in the kernel backlog: the client sees "connected"
    // then TLS times out. This task only accepts and spawns handshakes.
    let accept_task = {
        let inbound_tx = inbound_tx.clone();
        let register_tx = register_tx.clone();
        let server_screen = local.clone();
        let acceptor = acceptor.clone();
        let tls = Arc::clone(&tls);
        let store = Arc::clone(&store);
        let pair_mode = args.pair;
        let mut accept_stop = stop.clone();
        tokio::spawn(async move {
            crate::logbuf::note("已开始独立接收连接。对面连上时这里会立刻出现「正在加密」。");
            loop {
                tokio::select! {
                    _ = crate::stop::until_set(&mut accept_stop) => break,
                    accepted = listener.accept() => {
                        let (stream, addr) = match accepted {
                            Ok(v) => v,
                            Err(e) => {
                                tracing::warn!(error = %e, "accept failed");
                                break;
                            }
                        };
                        tracing::info!(%addr, "tcp accepted, starting TLS");
                        crate::logbuf::note(&format!("对面 TCP 已连上 {addr}，正在加密握手…"));
                        let inbound = inbound_tx.clone();
                        let register = register_tx.clone();
                        let server_screen = server_screen.clone();
                        let acceptor = acceptor.clone();
                        let tls = Arc::clone(&tls);
                        let store = Arc::clone(&store);
                        tokio::spawn(async move {
                            if let Err(e) = handshake(
                                stream,
                                addr,
                                server_screen,
                                default_mapping,
                                inbound,
                                register,
                                acceptor,
                                tls,
                                store,
                                pair_mode,
                            )
                            .await
                            {
                                tracing::warn!(%addr, error = %format!("{e:#}"), "client handshake failed");
                                crate::logbuf::note(&format!("与 {addr} 的加密握手失败：{e:#}"));
                            }
                        });
                    }
                }
            }
        })
    };

    loop {
        tokio::select! {
            // Pause must be first: a busy mouse hook would otherwise starve the stop
            // flag forever under `biased`. Capture is first in the inner select so
            // file pumping cannot delay the moment intercepting starts.
            biased;

            _ = crate::stop::until_set(&mut stop) => {
                let _ = capture.set_intercepting(false);
                crate::logbuf::note("已暂停");
                break;
            }

            Some(reg) = register_rx.recv() => {
                tracing::info!(
                    screen = %reg.screen,
                    width = reg.geometry.width,
                    height = reg.geometry.height,
                    "client joined"
                );
                crate::logbuf::note(&format!(
                    "已连接 {}（{}x{}）。现在可以把鼠标推出屏幕边缘。",
                    reg.screen, reg.geometry.width, reg.geometry.height
                ));
                engine.register_screen(reg.screen.clone(), reg.geometry);
                clients.insert(reg.screen, reg.handle);
            }

            tick = async {
                tokio::select! {
                    biased;
                    Some(event) = capture_rx.recv() => ServerTick::Capture(event),
                    _ = std::future::ready(()), if session.has_outgoing() => ServerTick::Pump,
                    Some(pair) = inbound_rx.recv() => ServerTick::Inbound(pair),
                    _ = poll.tick() => ServerTick::Poll,
                }
            } => {
                match tick {
                    ServerTick::Pump => {
                        let msgs = session.pump_outgoing().await?;
                        broadcast(&clients, msgs);
                    }
                    ServerTick::Capture(event) => {
                        handle_capture(
                            event, &mut engine, &clients, &mut capture, &mut injector, &local,
                        )?;
                    }
                    ServerTick::Inbound((from, msg)) => {
                        if matches!(msg, Message::Refuse(_)) {
                            tracing::info!(screen = %from, "client disconnected");
                            clients.remove(&from);
                            if let Some(Transition::Switch { entry, .. }) = engine.drop_screen(&from)
                            {
                                capture.set_intercepting(false)?;
                                skm_platform::wake_display();
                                skm_platform::prevent_display_idle_sleep(true);
                                injector.warp_cursor(entry.0, entry.1)?;
                                tracing::warn!(
                                    screen = %from,
                                    "pointer recovered to the local screen"
                                );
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
                    ServerTick::Poll => {
                        let msgs = session.poll_local().await?;
                        broadcast(&clients, msgs);
                    }
                }
            }
        }
    }
    accept_task.abort();
    skm_platform::prevent_display_idle_sleep(false);
    skm_platform::prevent_system_idle_sleep(false);
    Ok(())
}

fn broadcast(clients: &HashMap<ScreenId, ClientHandle>, messages: Vec<Message>) {
    for msg in messages {
        for handle in clients.values() {
            let _ = handle.tx.send(msg.clone());
        }
    }
}

/// 自进程启动以来的毫秒数。
///
/// 用单调时钟而非墙上时钟：后者会被 NTP 校时或用户改系统时间拨动，那会让一次
/// 正在进行的边缘推动瞬间「超时」达标，或者永远达不到。
fn monotonic_ms() -> u64 {
    use std::sync::OnceLock;
    static START: OnceLock<std::time::Instant> = OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

fn log_local_cursor(engine: &SwitchEngine, x: i32, y: i32) {
    static FIRST: AtomicBool = AtomicBool::new(true);
    static LAST_MS: AtomicU64 = AtomicU64::new(0);

    let (w, h) = engine.local_size();
    if FIRST.swap(false, Ordering::Relaxed) {
        tracing::info!(x, y, width = w, height = h, "mouse hook is live");
        crate::logbuf::note(&format!(
            "鼠标钩子已工作：当前指针 ({x},{y})，屏幕 {w}x{h}",
            w = w,
            h = h
        ));
    }

    let near_right = x >= w.saturating_sub(16);
    let near_left = x <= 16;
    let near_top = y <= 16;
    let near_bottom = y >= h.saturating_sub(16);
    if !(near_right || near_left || near_top || near_bottom) {
        return;
    }

    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 400 {
        return;
    }
    LAST_MS.store(now, Ordering::Relaxed);
    tracing::info!(
        x,
        y,
        width = w,
        height = h,
        overshoot = engine.overshoot(),
        "near screen edge"
    );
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
            log_local_cursor(engine, x, y);
            apply_transition(
                engine.on_local_cursor(x, y, monotonic_ms()),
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
                skm_platform::wake_display();
                skm_platform::prevent_display_idle_sleep(true);
                injector.warp_cursor(entry.0, entry.1)?;
                tracing::debug!("pointer returned to the local screen");
            } else {
                skm_platform::prevent_display_idle_sleep(false);
                capture.set_intercepting(true)?;
                // The engine only hands over to screens it knows are connected,
                // so a missing handle here would be a bug rather than a machine
                // that is merely switched off.
                if let Some(handle) = clients.get(&to) {
                    // Drop leftover keys on the client before the pointer arrives.
                    let _ = handle.tx.send(Message::ReleaseAll);
                    let _ = handle.tx.send(Message::Enter {
                        x: entry.0,
                        y: entry.1,
                        mods: skm_core::keycode::Modifiers::empty(),
                    });
                    tracing::info!(screen = %to, x = entry.0, y = entry.1, "pointer moved to a remote screen");
                    crate::logbuf::note(&format!(
                        "指针已切到 {to}（入口 {x},{y}）",
                        x = entry.0,
                        y = entry.1
                    ));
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

    let tls_stream = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err(anyhow::Error::from(e).context("TLS handshake with the client failed"));
        }
        Err(_) => anyhow::bail!("TLS handshake with the client timed out"),
    };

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
            match writer.write_message(&msg).await {
                Ok(()) => {}
                Err(skm_net::Error::FrameTooLarge { len, max }) => {
                    tracing::warn!(
                        screen = %write_screen,
                        len,
                        max,
                        "dropped an oversized outbound frame"
                    );
                }
                Err(e) => {
                    tracing::debug!(screen = %write_screen, error = %e, "write failed");
                    break;
                }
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
