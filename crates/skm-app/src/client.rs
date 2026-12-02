//! A machine that receives input from the server and applies it locally.

use crate::config::{config_dir, PeerStore};
use crate::pairing;
use crate::session::ClipboardSession;
use crate::transfer;
use crate::{resolve_address, ClientArgs};
use anyhow::Context;
use skm_core::proto::{Hello, Platform, Refusal, PROTOCOL_VERSION};
use skm_core::screen::ScreenId;
use skm_core::Message;
use skm_net::{FrameReader, FrameWriter, PeerFingerprint, TlsIdentity, TrustPolicy};
use std::sync::Arc;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;
use skm_platform::InputInjector;
use tokio::net::TcpStream;
use tokio::sync::mpsc;

const CLIPBOARD_POLL: std::time::Duration = std::time::Duration::from_millis(250);

/// Delay between reconnection attempts.
///
/// A client is expected to outlive any single server session - the other machine may
/// reboot - so losing the link is routine rather than fatal.
const RECONNECT_DELAY: std::time::Duration = std::time::Duration::from_secs(3);

/// How long to wait for the host to finish TLS after TCP has already connected.
const TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(12);

enum ClientTick {
    Incoming(Result<Message, skm_net::Error>),
    Pump,
    Poll,
}

pub async fn run(args: ClientArgs) -> anyhow::Result<()> {
    let (_keep_alive, stop) = crate::stop::channel();
    run_with_stop(args, stop).await
}

pub async fn run_with_stop(
    args: ClientArgs,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let screen = ScreenId::new(&args.name);
    let target = resolve_address(&args.connect)?;
    let download_dir = args
        .download_dir
        .unwrap_or_else(transfer::default_download_dir);

    let dir = config_dir();
    let tls = Arc::new(
        TlsIdentity::load_or_create(&dir, &args.name).context("loading machine certificate")?,
    );
    tracing::info!(fingerprint = %tls.fingerprint(), "this machine's identity");

    loop {
        let child_stop = stop.clone();
        tokio::select! {
            _ = crate::stop::until_set(&mut stop) => {
                crate::logbuf::note("已暂停");
                break;
            }
            result = connect_and_serve(
                &screen,
                &target,
                &download_dir,
                &tls,
                &dir,
                args.pair,
                child_stop,
            ) => {
                match result {
                    Ok(()) => tracing::info!("server closed the connection"),
                    Err(e) => {
                        tracing::warn!(error = %format!("{e:#}"), "connection ended");
                        let msg = format!("{e:#}");
                        // 先原样输出完整错误，再给下面的分类提示。分类只覆盖已知的
                        // 几种情况，一旦碰上没料到的原因（证书被拒、收到 alert 等），
                        // 只看提示是查不出所以然的 —— 原文必须留在日志里。
                        crate::logbuf::note(&format!("连接失败：{msg}"));
                        if msg.contains("timed out") {
                            crate::logbuf::note(
                                "加密握手超时：Mac 内核收下了连接，但 SKM 没有完成加密。\
                                 请看 Mac 日志——若没有「已开始独立接收连接」或「对面 TCP 已连上」，\
                                 说明 Mac 还在跑旧版。请完全退出托盘里的 SKM，在 Mac 上重新运行 bash make-macos-app.sh，再打开新的 SKM.app。",
                            );
                        } else if msg.contains("tls handshake eof") || msg.contains("handshake eof") {
                            crate::logbuf::note(
                                "加密握手被对面掐断。请看 Mac 日志：若有「正在加密」随后失败，请允许「本地网络」和防火墙；\
                                 若完全没有「接收线程 v3」，说明还在跑旧版 SKM.app。",
                            );
                        } else if msg.contains("TLS handshake") {
                            crate::logbuf::note(
                                "加密握手失败。请确认对面已点「开始共享」且角色是「主机端」，\
                                 本机填写的是主机的局域网 IP，两端都勾选「允许新设备配对」。\
                                 Mac 作主机时还要在防火墙里允许 SKM 入站。",
                            );
                        }
                    }
                }
                tokio::select! {
                    _ = crate::stop::until_set(&mut stop) => {
                        crate::logbuf::note("已暂停");
                        return Ok(());
                    }
                    _ = tokio::time::sleep(RECONNECT_DELAY) => {}
                }
                tracing::info!(delay = ?RECONNECT_DELAY, "reconnecting");
            }
        }
    }
    Ok(())
}

async fn connect_and_serve(
    screen: &ScreenId,
    target: &str,
    download_dir: &std::path::Path,
    tls: &Arc<TlsIdentity>,
    config_dir: &std::path::Path,
    pair_mode: bool,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let geometry = skm_platform::screen_geometry().context("reading screen geometry")?;
    let mut store = PeerStore::load(config_dir).context("loading paired machines")?;

    // The server's name is only learned from its Welcome, so at TLS time the client can
    // only ask whether the certificate belongs to some machine it has already paired
    // with. The name binding is checked immediately afterwards.
    let policy = if pair_mode {
        TrustPolicy::FirstUse
    } else {
        let known = store.fingerprints();
        if known.is_empty() {
            anyhow::bail!(
                "this machine has not been paired with any server.\n\
                 Start both sides once with --pair."
            );
        }
        TrustPolicy::PinnedAny(known)
    };

    let connector = TlsConnector::from(Arc::new(
        tls.client_config(policy, PeerFingerprint::new())
            .context("building the TLS configuration")?,
    ));

    let stream = TcpStream::connect(target)
        .await
        .with_context(|| format!("connecting to {target}"))?;
    stream.set_nodelay(true)?;
    tracing::info!(%target, "tcp connected, starting TLS");

    let sni = ServerName::try_from(skm_net::tls::SNI_NAME)?.to_owned();
    let tls_stream = match tokio::time::timeout(
        TLS_HANDSHAKE_TIMEOUT,
        connector.connect(sni, stream),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err(anyhow::Error::from(e).context(
                "TLS handshake with the server failed",
            ));
        }
                        Err(_) => anyhow::bail!(
                            "TLS handshake with the server timed out. \
                             The host accepted TCP but never finished encryption. \
                             If the Mac log has no line 「对面 TCP 已连上」, it is still running an old SKM.app — quit the tray copy and rebuild."
                        ),
    };

    let server_fp = {
        let (_, conn) = tls_stream.get_ref();
        pairing::peer_fingerprint(conn.peer_certificates())?
    };

    let (read_half, write_half) = tokio::io::split(tls_stream);
    let mut reader = FrameReader::new(read_half);
    let mut writer = FrameWriter::new(write_half);

    writer
        .write_message(&Message::Hello(Hello {
            protocol_version: PROTOCOL_VERSION,
            screen_id: screen.clone(),
            geometry,
            platform: Platform::current(),
            app_version: env!("CARGO_PKG_VERSION").to_string(),
        }))
        .await?;

    match reader.read_message().await? {
        Message::Welcome(welcome) => {
            let name = welcome.server_screen.as_str();
            // Bind the certificate to the name the server just claimed, so a different
            // paired machine cannot pose as this server.
            match pairing::decide(store.get(name).as_ref(), &server_fp, pair_mode) {
                pairing::PairingDecision::Accept => {}
                pairing::PairingDecision::NeedsConfirmation => {
                    if !pairing::confirm(tls.fingerprint(), &server_fp, name).await? {
                        anyhow::bail!("pairing with '{name}' was declined");
                    }
                    store.pair(name, &server_fp)?;
                    tracing::info!(server = name, "paired and remembered");
                }
                pairing::PairingDecision::RejectUnknown => {
                    anyhow::bail!("{}", pairing::unknown_peer_help(name));
                }
                pairing::PairingDecision::RejectMismatch { expected, got } => {
                    anyhow::bail!(
                        "certificate for server '{name}' does not match the paired one.\n\
                         expected {expected}\n\
                         got      {got}"
                    );
                }
            }

            tracing::info!(
                server = %welcome.server_screen,
                platform = ?welcome.server_platform,
                modifier_swap = welcome.modifier_swap,
                "connected"
            );
            crate::logbuf::note(&format!(
                "已连上主机「{}」",
                welcome.server_screen
            ));
        }
        Message::Refuse(Refusal::ProtocolMismatch { expected, got }) => {
            anyhow::bail!(
                "the server speaks protocol {expected} but this build speaks {got}; \
                 update both machines to the same version"
            );
        }
        Message::Refuse(reason) => anyhow::bail!("server refused the connection: {reason:?}"),
        other => anyhow::bail!("unexpected reply to Hello: {other:?}"),
    }

    let mut injector = skm_platform::new_injector().context("preparing input injection")?;
    let clipboard = skm_platform::new_clipboard(screen.clone()).context("opening clipboard")?;
    let mut session = ClipboardSession::new(clipboard, download_dir.to_path_buf()).await?;
    skm_platform::prevent_system_idle_sleep(true);

    // Outbound queue, so clipboard replies and file chunks never block the read loop.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Message>();
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            match writer.write_message(&msg).await {
                Ok(()) => {}
                Err(skm_net::Error::FrameTooLarge { len, max }) => {
                    tracing::warn!(len, max, "dropped an oversized outbound frame");
                }
                Err(_) => break,
            }
        }
    });

    let mut poll = tokio::time::interval(CLIPBOARD_POLL);
    let result = loop {
        tokio::select! {
            biased;
            _ = crate::stop::until_set(&mut stop) => break Ok(()),
            tick = async {
                tokio::select! {
                    incoming = reader.read_message() => ClientTick::Incoming(incoming),
                    _ = std::future::ready(()), if session.has_outgoing() => ClientTick::Pump,
                    _ = poll.tick() => ClientTick::Poll,
                }
            } => {
                match tick {
                    ClientTick::Incoming(Ok(msg)) => {
                        if let Err(e) = apply(msg, &mut injector, &mut session, &out_tx).await {
                            break Err(e);
                        }
                    }
                    ClientTick::Incoming(Err(skm_net::Error::PeerClosed)) => break Ok(()),
                    ClientTick::Incoming(Err(e)) => break Err(anyhow::Error::from(e)),
                    ClientTick::Pump => {
                        for msg in session.pump_outgoing().await? {
                            let _ = out_tx.send(msg);
                        }
                    }
                    ClientTick::Poll => {
                        for msg in session.poll_local().await? {
                            let _ = out_tx.send(msg);
                        }
                    }
                }
            }
        }
    };

    // Whatever went wrong, nothing may be left held down on this machine.
    let _ = injector.release_all();
    skm_platform::prevent_display_idle_sleep(false);
    skm_platform::prevent_system_idle_sleep(false);
    writer_task.abort();
    result
}

/// 记录按键已从主机送达本机，限流避免刷屏。
///
/// 只在「详细」档出现。它是判断链路断点最直接的一条：主机日志有「已捕获并转发」、
/// 本机日志也有「已收到」，却仍然打不出字，问题就在目标窗口或输入法，而不在传输。
fn log_key_received(usage: u16, pressed: bool, mods: skm_core::keycode::Modifiers) {
    if !pressed {
        return;
    }
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    static COUNT: AtomicU64 = AtomicU64::new(0);

    let n = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    if now.saturating_sub(LAST_MS.load(Ordering::Relaxed)) < 1500 {
        return;
    }
    LAST_MS.store(now, Ordering::Relaxed);

    tracing::debug!(usage = format_args!("{usage:#04x}"), mods = format_args!("{:#06x}", mods.bits()), total = n, "key received from host");
    crate::logbuf::note_verbose(&format!(
        "已收到按键 usage=0x{usage:02X} mods=0x{:04X}（累计 {n} 次）。",
        mods.bits()
    ));
}

async fn apply(
    msg: Message,
    injector: &mut Box<dyn InputInjector>,
    session: &mut ClipboardSession,
    out: &mpsc::UnboundedSender<Message>,
) -> anyhow::Result<()> {
    match msg {
        Message::Input(event) => {
            // 「主机说已转发」和「本机确实收到」是两件事。把按键到达这一侧也记下来，
            // 排查时才分得清是链路没送到，还是送到了却被目标窗口/输入法吃掉。
            if let skm_core::event::InputEvent::Key { code, pressed, mods, .. } = &event {
                log_key_received(code.raw(), *pressed, *mods);
            }
            if let Err(e) = injector.inject(event) {
                // A blocked injection (an elevated window has focus) must not kill the
                // session - the next event may well succeed.
                tracing::debug!(error = %e, "injection was rejected");
                crate::logbuf::note_verbose(&format!("注入失败：{e}"));
            }
        }
        Message::Enter { x, y, .. } => {
            let _ = injector.release_all();
            skm_platform::wake_display();
            skm_platform::prevent_display_idle_sleep(true);
            injector.warp_cursor(x, y)?;
            tracing::debug!(x, y, "pointer entered this screen");
        }
        Message::Leave => {
            skm_platform::prevent_display_idle_sleep(false);
            let _ = injector.release_all();
            tracing::debug!("pointer left this screen");
        }
        Message::ReleaseAll => {
            let _ = injector.release_all();
        }
        Message::Ping { nonce } => {
            let _ = out.send(Message::Pong { nonce });
        }
        Message::Refuse(reason) => anyhow::bail!("server ended the session: {reason:?}"),
        clipboard_or_file => {
            for reply in session.handle(clipboard_or_file).await? {
                let _ = out.send(reply);
            }
        }
    }
    Ok(())
}
