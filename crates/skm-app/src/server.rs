//! The machine that owns the physical keyboard and mouse.

use crate::config::{config_dir, PeerStore};
use crate::pairing;
use crate::session::ClipboardSession;
use crate::transfer;
use crate::ServerArgs;
use anyhow::Context;
use skm_core::event::InputEvent;
use skm_core::fsm::{SwitchEngine, Transition};
use skm_core::keycode::{ModifierMapping, Modifiers};
use skm_core::proto::{Platform, Refusal, Welcome, PROTOCOL_VERSION};
use skm_core::screen::{ScreenGeometry, ScreenId, ScreenLayout};
use skm_core::Message;
use skm_net::{FrameReader, FrameWriter, Fingerprint, PeerFingerprint, TlsIdentity, TrustPolicy};
use skm_platform::{CaptureEvent, InputCapture, InputInjector};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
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

#[derive(Clone)]
struct HandshakeCtx {
    acceptor: TlsAcceptor,
    tls: Arc<TlsIdentity>,
    store: Arc<tokio::sync::Mutex<PeerStore>>,
    inbound: mpsc::UnboundedSender<(ScreenId, Message)>,
    register: mpsc::UnboundedSender<Registration>,
    server_screen: ScreenId,
    default_mapping: ModifierMapping,
    pair_mode: bool,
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
        // 「对面」填成本机名字时，布局会把屏幕链回自己，指针推出去再原地回来 ——
        // 看着就是推不动。这种情况直接拦下，而不是让用户对着不动的光标猜。
        if ScreenId::new(&target) == local {
            anyhow::bail!(
                "the opposite screen is named '{target}', which is this machine's own name.\n\
                 Give the two machines different names (for example mac-a and mac-b)."
            );
        }
        layout.link(local.clone(), edge, ScreenId::new(target));
    }
    if layout.is_empty() {
        anyhow::bail!(
            "no screen edges configured.\n\
             Pass at least one of --right, --left, --top or --bottom naming a client."
        );
    }

    // Names the edges actually point at, kept for a loud warning when a client
    // introduces itself under a different name.
    let linked_targets: Vec<ScreenId> = args
        .links()
        .into_iter()
        .map(|(_, target)| ScreenId::new(target))
        .collect();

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
        "服务端已就绪：屏幕 {local}，{w}x{h}，监听 {listen}（接收线程 v3）",
        w = geometry.width,
        h = geometry.height,
        listen = args.listen,
    ));
    crate::logbuf::note("对面连上后窗口会提示。把鼠标推到屏幕边缘并顶住约半秒即可穿梭。");

    // 作主机要捕获键盘，而 macOS 上这是独立于「辅助功能」的另一项授权。缺它时
    // 鼠标一切正常、键盘却一个事件都收不到，且本机快捷键照旧在本机生效 ——
    // 光看现象很难想到是权限问题，所以在这里明确点名。
    if !skm_platform::has_key_capture_permission() {
        tracing::warn!("input monitoring permission is missing; keyboard will not be captured");
        crate::logbuf::note("⚠️ 缺少「输入监控」权限，键盘不会被转发（鼠标不受影响）。");
        crate::logbuf::note(
            "请到 系统设置 → 隐私与安全性 → 输入监控 打开 SKM 的开关，再完全退出并重新打开本程序。",
        );
        crate::logbuf::note("注意：「输入监控」与「辅助功能」是两个独立开关，两个都要开。");
    } else {
        // 正向确认：排查「键盘没反应」时，先要知道权限这一关到底过没过。
        crate::logbuf::note("「输入监控」已授权：键盘可以被捕获。");
    }

    // 权限之外还有一道系统级屏蔽：安全输入状态下 keyDown/keyUp 会被系统扣下，
    // 只留 flagsChanged。此时权限开关怎么点都没用，必须让用户先退出这个状态。
    if skm_platform::is_secure_input_enabled() {
        tracing::warn!("secure event input is enabled; character keys will not reach any tap");
        crate::logbuf::note(
            "⚠️ 系统正处于「安全输入」状态：字符键会被系统扣下，只有修饰键能通过。",
        );
        crate::logbuf::note(
            "常见来源：锁屏 / 登录窗口 / 密码对话框，或开启了「安全键盘输入」的终端。\
             请先解锁屏幕、关闭密码框，或注销后重新登录，再点「开始共享」。",
        );
        crate::logbuf::note(
            "自查：ioreg -l -w 0 | grep kCGSSessionSecureInputPID —— 有输出就说明仍被占用。",
        );
    }
    #[cfg(target_os = "macos")]
    {
        touch_local_network();
        crate::logbuf::note(
            "本机是主机：请允许「本地网络」，并在系统设置 → 网络 → 防火墙 中允许 SKM 入站。弹出权限请点允许。",
        );
    }
    skm_platform::prevent_system_idle_sleep(true);
    skm_platform::prevent_display_idle_sleep(true);

    let (inbound_tx, mut inbound_rx) = mpsc::unbounded_channel::<(ScreenId, Message)>();
    let (register_tx, mut register_rx) = mpsc::unbounded_channel::<Registration>();
    let mut clients: HashMap<ScreenId, ClientHandle> = HashMap::new();
    let mut poll = tokio::time::interval(CLIPBOARD_POLL);

    let handshake = HandshakeCtx {
        acceptor,
        tls: Arc::clone(&tls),
        store: Arc::clone(&store),
        inbound: inbound_tx,
        register: register_tx,
        server_screen: local.clone(),
        default_mapping,
        pair_mode: args.pair,
    };
    let accept_running = Arc::new(AtomicBool::new(true));
    let accept_thread = spawn_accept_thread(
        listener,
        Arc::clone(&accept_running),
        handshake,
    );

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
                // 连上只是打通了链路；指针能不能穿过去取决于「边缘指向的名字」与
                // 对面自称是否一致。名字对不上时连得上却推不过去，最容易被当成
                // 「鼠标坏了」，所以这里把原因直接写进日志。
                if !linked_targets.contains(&reg.screen) {
                    crate::logbuf::note(&format!(
                        "⚠️ 对面自称「{}」，但屏幕边缘指向的是「{}」。鼠标推过去不会切换 —— \
                         请把两台机器的「本机/对面设备标识名」改成互相对应（例如 mac-a / mac-b）。",
                        reg.screen,
                        linked_targets
                            .iter()
                            .map(|s| s.as_str())
                            .collect::<Vec<_>>()
                            .join(" / ")
                    ));
                }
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
    accept_running.store(false, Ordering::SeqCst);
    wake_accept_thread(args.listen.port());
    let _ = accept_thread.join();
    skm_platform::prevent_display_idle_sleep(false);
    skm_platform::prevent_system_idle_sleep(false);
    Ok(())
}

fn spawn_accept_thread(
    listener: TcpListener,
    running: Arc<AtomicBool>,
    ctx: HandshakeCtx,
) -> std::thread::JoinHandle<()> {
    let rt = tokio::runtime::Handle::current();
    std::thread::Builder::new()
        .name("skm-accept".into())
        .spawn(move || {
            let std_listener = match listener.into_std() {
                Ok(l) => l,
                Err(e) => {
                    crate::logbuf::note(&format!("无法接管监听套接字：{e}"));
                    return;
                }
            };
            if let Err(e) = std_listener.set_nonblocking(false) {
                crate::logbuf::note(&format!("无法设置阻塞接收：{e}"));
                return;
            }
            crate::logbuf::note(
                "已开始独立接收连接（系统线程）。对面连上时这里会立刻出现「正在加密」。",
            );
            while running.load(Ordering::SeqCst) {
                let (sock, addr) = match std_listener.accept() {
                    Ok(v) => v,
                    Err(e) => {
                        if running.load(Ordering::SeqCst) {
                            tracing::warn!(error = %e, "accept failed");
                        }
                        break;
                    }
                };
                // 停止时会先把 running 置否、再自连一次把阻塞的 accept 唤醒，
                // 所以那条唤醒连接在这里就被拦下了。
                //
                // 曾经这之后还有一句「源地址是回环就 continue」，用来滤那条唤醒
                // 连接——但它是多余的，而且极其隐蔽地有害：`continue` 会析构
                // sock，当场给对端发 FIN，却一行日志都不留。对端只看到「TCP 连上
                // 了、随即被关闭」，本机日志里则完全没有痕迹，无从查起。
                //
                // 而回环来源的连接完全可能是合法的：Mac 上装了 TUN 模式的代理，
                // 入站连接会经本机转发后再送到监听端口，源地址就成了回环。同机
                // 自测（主机与客户端跑在一台机器上）同理。
                if !running.load(Ordering::SeqCst) {
                    break;
                }
                tracing::info!(%addr, "tcp accepted, starting TLS");
                crate::logbuf::note(&format!("对面 TCP 已连上 {addr}，正在加密握手…"));
                let _ = sock.set_nodelay(true);
                // 交给 tokio 之前必须切成非阻塞。阻塞的套接字在异步读写里永远
                // 不会就绪，表现正是「对面 TCP 已连上」之后卡死到握手超时 ——
                // 所以这里的失败不能吞掉，否则下次再出问题依旧无从查起。
                if let Err(e) = sock.set_nonblocking(true) {
                    tracing::warn!(%addr, error = %e, "set_nonblocking failed");
                    crate::logbuf::note(&format!(
                        "套接字切换非阻塞失败 {addr}：{e}，本次连接无法完成握手。"
                    ));
                    continue;
                }
                let ctx = ctx.clone();
                rt.spawn(tokio::task::unconstrained(async move {
                    let stream = match TcpStream::from_std(sock) {
                        Ok(s) => s,
                        Err(e) => {
                            tracing::warn!(%addr, error = %e, "tokio wrap failed");
                            crate::logbuf::note(&format!("无法接管 {addr} 的套接字：{e}"));
                            return;
                        }
                    };
                    if let Err(e) = handshake(
                        stream,
                        addr,
                        ctx.server_screen,
                        ctx.default_mapping,
                        ctx.inbound,
                        ctx.register,
                        ctx.acceptor,
                        ctx.tls,
                        ctx.store,
                        ctx.pair_mode,
                    )
                    .await
                    {
                        tracing::warn!(%addr, error = %format!("{e:#}"), "client handshake failed");
                        crate::logbuf::note(&format!("与 {addr} 的加密握手失败：{e:#}"));
                    }
                }));
            }
        })
        .expect("spawn accept thread")
}

fn wake_accept_thread(port: u16) {
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let _ = std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(400));
}

/// macOS 15+ silently filters LAN payloads until the app has Local Network permission.
/// A multicast datagram forces the system prompt; the TCP handshake itself is not enough.
#[cfg(target_os = "macos")]
fn touch_local_network() {
    if let Ok(sock) = std::net::UdpSocket::bind("0.0.0.0:0") {
        let _ = sock.set_broadcast(true);
        let _ = sock.send_to(b"skm", "224.0.0.251:5353");
    }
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

/// 记录按键已被捕获。做了限流，避免连续打字把日志面板刷爆。
///
/// 记录按键已被捕获。做了限流，避免连续打字把日志面板刷爆。
///
/// `remote` 是这次按键发生时指针是否在对面。它和「有没有捕获到」是两件事：
/// 捕获到了但 `remote=false` 说明指针不在对面，按键当然不会转发；一条都
/// 捕获不到才说明事件根本没进本程序（权限或别的钩子拦截）。
///
/// 只在「详细」档露面：正常使用时每隔一秒半冒一行毫无意义，反而把真正要紧的
/// 信息挤出可视区；而排查「对面键盘没反应」时，它是判断事件有没有进到本程序的
/// 唯一依据。
fn log_key_capture(usage: u16, pressed: bool, remote: bool, mods: Modifiers) {
    if !pressed {
        return;
    }
    static LAST_MS: AtomicU64 = AtomicU64::new(0);
    static COUNT: AtomicU64 = AtomicU64::new(0);

    let n = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let last = LAST_MS.load(Ordering::Relaxed);
    if now.saturating_sub(last) < 1500 {
        return;
    }
    LAST_MS.store(now, Ordering::Relaxed);

    tracing::debug!(usage, total = n, remote, mods = mods.bits(), "key captured");
    if remote {
        crate::logbuf::note_verbose(&format!(
            "键盘已捕获并转发 usage=0x{usage:02X} mods=0x{:04X}（累计 {n} 次）。若对面仍无反应，问题在对面的注入端。",
            mods.bits()
        ));
    } else {
        crate::logbuf::note_verbose(&format!(
            "键盘已捕获 usage=0x{usage:02X} mods=0x{:04X}（累计 {n} 次），但指针不在对面，因此没有转发。\
             若你正把鼠标推到对面后打字，说明穿梭状态没建立，先看日志里的「已连接」和指针位置。",
            mods.bits()
        ));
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
            // 按键到底有没有进到这里，是排查「对面键盘没反应」的分水岭：
            // 有记录 = 捕获正常，问题在转发或对面注入；
            // 一条都没有 = 事件根本没到本程序，多半被别的低级键盘钩子（输入法、
            // 安全软件之类）抢先拦下了。缺了这条线索只能靠猜。
            if let InputEvent::Key { code, pressed, mods, .. } = other {
                log_key_capture(code.raw(), pressed, engine.is_remote(), mods);
            }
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

    match tokio::time::timeout(Duration::from_secs(3), stream.readable()).await {
        Ok(Ok(())) => {}
        Ok(Err(e)) => anyhow::bail!("socket became unreadable before TLS: {e}"),
        Err(_) => anyhow::bail!(
            "TCP from {addr} produced no TLS data in 3s. Allow Local Network and the firewall for SKM."
        ),
    }
    {
        let mut head = [0u8; 8];
        match stream.peek(&mut head).await {
            Ok(0) => anyhow::bail!("peer {addr} closed before sending TLS"),
            Ok(n) => {
                tracing::info!(%addr, first = ?&head[..n], "bytes before TLS");
                if head[0] != 0x16 {
                    anyhow::bail!(
                        "peer {addr} did not start TLS (first byte {:#04x})",
                        head[0]
                    );
                }
            }
            Err(e) => anyhow::bail!("peek before TLS failed: {e}"),
        }
    }

    let tls_stream = match tokio::time::timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            return Err(anyhow::Error::from(e).context("TLS handshake with the client failed"));
        }
        Err(_) => anyhow::bail!("TLS handshake with the client timed out"),
    };
    tracing::info!(%addr, "TLS established");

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

    // 屏幕名就是通道地址：主机按对面名字查找客户端。对面若自称与本机同名，
    // 输入就会被发给一个「本机自己」的屏幕，推过去什么也不会发生。两台 Mac 刚
    // 装好时默认名都是 `mac`，这一步几乎是必然踩到的坑。证书核对用的名字与此
    // 无关 —— 证书是首次运行时签的，改名不会让它失效。
    if hello.screen_id == server_screen {
        writer
            .write_message(&Message::Refuse(Refusal::DuplicateScreen(
                hello.screen_id.clone(),
            )))
            .await?;
        anyhow::bail!(
            "client at {addr} calls itself '{}', which is this machine's own screen name. \
             Give the two machines different names (for example mac-a and mac-b) in \
             'Advanced network and device naming' on both.",
            hello.screen_id
        );
    }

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
