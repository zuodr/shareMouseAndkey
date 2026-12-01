//! Desktop window: pick a role, fill in the other machine, click start.

use crate::config::{config_dir, PeerStore};
use crate::pairing::{self, PairAsk};
use crate::settings::{LogPref, OtherEdge, Role, Settings, ThemePref};
use crate::{ClientArgs, ServerArgs};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Layout, Margin, Rect,
    Sense, Shadow, Stroke, StrokeKind, Ui, Vec2,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::cell::Cell;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Copy)]
struct Palette {
    bg: Color32,
    surface: Color32,
    surface2: Color32,
    border: Color32,
    border_subtle: Color32,
    text: Color32,
    muted: Color32,
    submuted: Color32,
    accent: Color32,
    accent_hover: Color32,
    accent_dim: Color32,
    accent_border: Color32,
    on_accent: Color32,
    success: Color32,
    success_dim: Color32,
    success_border: Color32,
    danger: Color32,
    danger_dim: Color32,
    danger_border: Color32,
    warn: Color32,
    warn_dim: Color32,
    warn_border: Color32,
    log_bg: Color32,
    log_text: Color32,
}

const LIGHT: Palette = Palette {
    bg: Color32::from_rgb(248, 250, 252),           // Slate 50
    surface: Color32::from_rgb(255, 255, 255),      // Pure White card
    surface2: Color32::from_rgb(241, 245, 249),     // Slate 100
    border: Color32::from_rgb(226, 232, 240),       // Slate 200
    border_subtle: Color32::from_rgb(241, 245, 249),
    text: Color32::from_rgb(15, 23, 42),            // Slate 900
    muted: Color32::from_rgb(71, 85, 105),          // Slate 600
    submuted: Color32::from_rgb(148, 163, 184),     // Slate 400
    accent: Color32::from_rgb(37, 99, 235),         // Blue 600 (Vivid & Professional)
    accent_hover: Color32::from_rgb(29, 78, 216),   // Blue 700
    accent_dim: Color32::from_rgb(239, 246, 255),   // Blue 50
    accent_border: Color32::from_rgb(191, 219, 254),// Blue 200
    on_accent: Color32::from_rgb(255, 255, 255),
    success: Color32::from_rgb(16, 185, 129),       // Emerald 500
    success_dim: Color32::from_rgb(236, 253, 245),  // Emerald 50
    success_border: Color32::from_rgb(167, 243, 208),
    danger: Color32::from_rgb(239, 68, 68),         // Red 500
    danger_dim: Color32::from_rgb(254, 242, 242),   // Red 50
    danger_border: Color32::from_rgb(254, 202, 202),
    warn: Color32::from_rgb(217, 119, 6),           // Amber 600
    warn_dim: Color32::from_rgb(254, 243, 199),     // Amber 50
    warn_border: Color32::from_rgb(253, 230, 138),
    log_bg: Color32::from_rgb(241, 245, 249),       // Slate 100 Console
    log_text: Color32::from_rgb(30, 41, 59),        // Slate 800
};

const DARK: Palette = Palette {
    bg: Color32::from_rgb(13, 17, 23),              // Deep Obsidian Slate
    surface: Color32::from_rgb(22, 27, 34),         // GitHub/Linear Elevated Dark
    surface2: Color32::from_rgb(30, 36, 46),        // Inset Surface
    border: Color32::from_rgb(48, 54, 66),          // Subtle Dark Border
    border_subtle: Color32::from_rgb(35, 41, 52),
    text: Color32::from_rgb(240, 246, 252),         // Crisp White
    muted: Color32::from_rgb(148, 163, 184),        // Slate 400
    submuted: Color32::from_rgb(100, 116, 139),     // Slate 500
    accent: Color32::from_rgb(56, 139, 253),        // Azure Electric Blue
    accent_hover: Color32::from_rgb(88, 166, 255),
    accent_dim: Color32::from_rgb(22, 39, 66),      // Deep Blue Glow
    accent_border: Color32::from_rgb(38, 79, 142),
    on_accent: Color32::from_rgb(255, 255, 255),
    success: Color32::from_rgb(52, 211, 153),       // Emerald 400
    success_dim: Color32::from_rgb(16, 44, 28),
    success_border: Color32::from_rgb(35, 94, 53),
    danger: Color32::from_rgb(248, 113, 113),       // Red 400
    danger_dim: Color32::from_rgb(60, 20, 24),
    danger_border: Color32::from_rgb(120, 35, 40),
    warn: Color32::from_rgb(251, 191, 36),          // Amber 400
    warn_dim: Color32::from_rgb(52, 36, 12),
    warn_border: Color32::from_rgb(110, 75, 20),
    log_bg: Color32::from_rgb(10, 12, 16),          // Deep Dark Console
    log_text: Color32::from_rgb(201, 209, 217),
};

thread_local! {
    static PAL: Cell<Palette> = const { Cell::new(LIGHT) };
}

fn pal() -> Palette {
    PAL.with(|c| c.get())
}

/// 界面按这个逻辑尺寸设计。窗口变大变小时整体等比缩放，而不是只裁切或换行。
const DESIGN_W: f32 = 780.0;
const DESIGN_H: f32 = 800.0;

pub fn run() -> anyhow::Result<()> {
    match crate::instance::claim() {
        crate::instance::Claim::AlreadyRunning => {
            crate::instance::activate_existing();
            crate::instance::alert_already_running();
            return Ok(());
        }
        crate::instance::Claim::Primary(guard) => start_window(guard),
    }
}

fn start_window(instance: crate::instance::InstanceGuard) -> anyhow::Result<()> {
    let (pair_tx, pair_rx) = mpsc::channel::<PairAsk>();
    pairing::install_gui_prompt(pair_tx);

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([DESIGN_W, DESIGN_H])
        .with_min_inner_size([320.0, 360.0])
        .with_title("SKM - 跨设备键鼠无缝共享");
    if let Some(icon) = app_icon() {
        viewport = viewport.with_icon(icon);
    }

    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "SKM",
        options,
        Box::new(move |cc| {
            install_cjk_fonts(&cc.egui_ctx);
            apply_theme(&cc.egui_ctx, false);
            Ok(Box::new(SkmGui::new(pair_rx, cc, instance)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("窗口启动失败: {e}"))
}

struct TrayBridge {
    hidden: AtomicBool,
    show: AtomicBool,
    quit: AtomicBool,
    hwnd: AtomicIsize,
}

struct SkmGui {
    settings: Settings,
    pair_rx: mpsc::Receiver<PairAsk>,
    pending_pair: Option<PairAsk>,
    session_rx: mpsc::Receiver<String>,
    session_tx: mpsc::Sender<String>,
    running: bool,
    pausing: bool,
    auto_started: bool,
    error: Option<String>,
    lan_addresses: Vec<LanAddress>,
    stop_tx: Option<tokio::sync::watch::Sender<bool>>,
    tray: Option<TrayHandle>,
    tray_bridge: Arc<TrayBridge>,
    /// 等待用户确认的重置操作。重置不可逆，必须先给出后果说明。
    pending_reset: Option<crate::reset::Scope>,
    last_dark: Option<bool>,
    last_zoom: f32,
    _instance: crate::instance::InstanceGuard,
}

impl SkmGui {
    fn new(
        pair_rx: mpsc::Receiver<PairAsk>,
        cc: &eframe::CreationContext<'_>,
        instance: crate::instance::InstanceGuard,
    ) -> Self {
        let ctx = cc.egui_ctx.clone();
        let (session_tx, session_rx) = mpsc::channel();
        let tray_bridge = Arc::new(TrayBridge {
            hidden: AtomicBool::new(false),
            show: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            hwnd: AtomicIsize::new(0),
        });
        remember_hwnd(&tray_bridge, cc);

        {
            let bridge = Arc::clone(&tray_bridge);
            let ctx = ctx.clone();
            crate::instance::spawn_restore_waiter(&instance, move || {
                tray_request_show(&bridge, &ctx);
            });
        }

        let this = Self {
            settings: Settings::load(),
            pair_rx,
            pending_pair: None,
            session_rx,
            session_tx,
            running: false,
            pausing: false,
            auto_started: false,
            error: None,
            lan_addresses: list_lan_addresses(),
            stop_tx: None,
            tray: create_tray(Arc::clone(&tray_bridge), ctx),
            tray_bridge,
            pending_reset: None,
            last_dark: None,
            last_zoom: 1.0,
            _instance: instance,
        };
        crate::live::set_share_files(this.settings.share_files);
        crate::live::set_log_level(this.settings.log_level.into());
        if !skm_platform::has_input_permission() {
            skm_platform::request_input_permission();
        }
        this
    }

    fn start(&mut self) {
        if self.running {
            return;
        }
        if !skm_platform::has_input_permission() {
            self.error = Some(
                "还没有「辅助功能」权限。请点击「打开系统设置授权」，打开 SKM 的开关后，点「我已打开开关，重启」生效。".into(),
            );
            return;
        }
        if self.settings.role == Role::Client && self.settings.host_ip.trim().is_empty() {
            self.error = Some("请填写主机的局域网 IP 地址。".into());
            return;
        }

        self.settings.save();
        self.error = None;
        self.running = true;
        self.pausing = false;
        crate::logbuf::note("正在启动共享服务…");

        let (stop_tx, stop_rx) = crate::stop::channel();
        self.stop_tx = Some(stop_tx);

        let settings = self.settings.clone();
        let tx = self.session_tx.clone();
        std::thread::Builder::new()
            .name("skm-session".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(4)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = tx.send(format!("无法启动运行时: {e}"));
                        return;
                    }
                };
                let result = match settings.role {
                    Role::Host => rt.block_on(crate::server::run_with_stop(host_args(&settings), stop_rx)),
                    Role::Client => {
                        rt.block_on(crate::client::run_with_stop(client_args(&settings), stop_rx))
                    }
                };
                let msg = match result {
                    Ok(()) => String::new(),
                    Err(e) => format!("{e:#}"),
                };
                let _ = tx.send(msg);
            })
            .expect("spawn session thread");
    }

    fn pause(&mut self) {
        if !self.running || self.pausing {
            return;
        }
        self.pausing = true;
        crate::logbuf::note("正在暂停共享…");
        if let Some(tx) = &self.stop_tx {
            let _ = tx.send(true);
        }
    }

    fn poll_session(&mut self) {
        while let Ok(msg) = self.session_rx.try_recv() {
            self.running = false;
            self.pausing = false;
            self.stop_tx = None;
            if !msg.is_empty() {
                self.error = Some(msg);
            }
        }
        while let Ok(ask) = self.pair_rx.try_recv() {
            if let Some(prev) = self.pending_pair.take() {
                let _ = prev.reply.send(false);
            }
            self.pending_pair = Some(ask);
        }
    }

    fn hide_to_tray(&mut self, ctx: &egui::Context) {
        if self.tray.is_none() {
            return;
        }
        self.tray_bridge.hidden.store(true, Ordering::SeqCst);
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        crate::logbuf::note("已转入系统托盘后台运行。点击托盘图标可唤出窗口，右键可退出。");
    }

    fn restore_from_tray(&mut self, ctx: &egui::Context) {
        self.tray_bridge.hidden.store(false, Ordering::SeqCst);
        crate::instance::show_window(self.tray_bridge.hwnd.load(Ordering::Relaxed));
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        ctx.request_repaint();
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        if self.tray_bridge.show.swap(false, Ordering::SeqCst) {
            self.restore_from_tray(ctx);
        }
        if self.tray_bridge.quit.swap(false, Ordering::SeqCst) {
            self.tray_bridge.hidden.store(false, Ordering::SeqCst);
            crate::instance::close_window(self.tray_bridge.hwnd.load(Ordering::Relaxed));
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn peers(&self) -> Vec<String> {
        PeerStore::load(&config_dir())
            .ok()
            .map(|s| s.names().map(str::to_string).collect())
            .unwrap_or_default()
    }

    fn forget_peer(&mut self, name: &str) {
        match PeerStore::load(&config_dir()) {
            Ok(mut store) => {
                if !store.is_paired(name) {
                    crate::logbuf::note(&format!("「{name}」本来就没有配对记录。"));
                    return;
                }
                if let Err(e) = store.forget(name) {
                    self.error = Some(format!("取消配对失败：{e}"));
                    return;
                }
                crate::logbuf::note(&format!(
                    "已取消与「{name}」的配对。下次连接请两端勾选「允许新设备配对」。"
                ));
                if self.peers().is_empty() {
                    self.settings.allow_pair = true;
                }
            }
            Err(e) => {
                self.error = Some(format!("读取配对记录失败：{e}"));
            }
        }
    }
}

impl eframe::App for SkmGui {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        remember_hwnd(&self.tray_bridge, frame);
        self.poll_session();
        self.poll_tray(ctx);

        if self.tray_bridge.hidden.load(Ordering::Relaxed) {
            ctx.request_repaint_after(Duration::from_millis(250));
            return;
        }

        if self.settings.auto_start && !self.auto_started && !self.running {
            self.auto_started = true;
            self.start();
        }

        ctx.request_repaint_after(Duration::from_millis(200));

        let dark = wants_dark(self.settings.theme, ctx);
        if self.last_dark != Some(dark) {
            apply_theme(ctx, dark);
            self.last_dark = Some(dark);
        }

        self.last_zoom = apply_layout_zoom(ctx, self.last_zoom);

        // ================= Bottom Activity / Log Console =================
        egui::TopBottomPanel::bottom("activity-log")
            .resizable(true)
            .min_height(140.0)
            .default_height(300.0)
            .frame(
                Frame::new()
                    .fill(pal().surface)
                    .stroke(Stroke::new(1.0_f32, pal().border))
                    .inner_margin(Margin::symmetric(12, 8)),
            )
            .show(ctx, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        egui::RichText::new("活动日志")
                            .size(13.0)
                            .strong()
                            .color(pal().text),
                    );
                    ui.add_space(8.0);

                    for (pref, label) in [
                        (LogPref::Quiet, "较少"),
                        (LogPref::Normal, "标准"),
                        (LogPref::Verbose, "详细"),
                    ] {
                        if segmented_choice(ui, label, self.settings.log_level == pref, true).clicked() {
                            self.settings.log_level = pref;
                            crate::live::set_log_level(pref.into());
                        }
                    }

                    ui.add_space(8.0);
                    if ghost_link(ui, "清空").clicked() {
                        crate::logbuf::clear();
                    }
                    if ghost_link(ui, "配置目录").clicked() {
                        open_config_dir();
                    }
                });
                ui.add_space(6.0);
                log_panel(ui);
            });

        // ================= Central Settings & Operations =================
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(pal().bg)
                    .inner_margin(Margin::symmetric(16, 14)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .max_width(ui.available_width())
                    .scroll_bar_visibility(
                        egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                    )
                    .show(ui, |ui| {
                        ui.set_max_width(ui.available_width());
                        // Header Bar
                        header(ui, self.running, self.pausing, self.settings.role);
                        ui.add_space(14.0);

                        // Card 1: Role Selection
                        section_header(ui, "运行角色", "选择这台电脑在键鼠共享网络中扮演的角色");
                        ui.add_space(6.0);
                        role_picker(ui, &mut self.settings, self.running);

                        // 两台 Mac 刚装好时默认名都是 `mac`，谁都没改过就撞在一起。
                        // 名字是屏幕的通行证：主机按对面名字找屏幕、按名字核对证书，
                        // 同名时对面会被当成自己，结果要么连不上，要么连上了推不过去。
                        if self.settings.name.trim() == self.settings.other_name.trim() {
                            ui.add_space(10.0);
                            alert(
                                ui,
                                pal().warn,
                                pal().warn_dim,
                                pal().warn_border,
                                "⚠️ 本机与对面的设备标识名相同。两台电脑必须用不同的名字，否则会连不上或鼠标推不过去。请到下方「⚙️ 高级网络与设备命名」把「对面设备标识名」改掉（例如 mac-a / mac-b）。",
                            );
                        }
                        ui.add_space(14.0);

                        // Card 2: Topology / Connection
                        if self.settings.role == Role::Host {
                            section_header(ui, "屏幕方位与网络", "配置对面屏幕相对本机的物理位置与局域网 IP");
                            ui.add_space(6.0);
                            card_frame(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("对面电脑物理位置")
                                        .size(13.0)
                                        .strong()
                                        .color(pal().text),
                                );
                                ui.add_space(6.0);
                                ui.add_enabled_ui(!self.running, |ui| {
                                    layout_picker(ui, &mut self.settings);
                                });
                                ui.add_space(12.0);

                                ui.separator();
                                ui.add_space(10.0);

                                ui.horizontal(|ui| {
                                    ui.label(
                                        egui::RichText::new("本机局域网 IP 地址（填至客户端）")
                                            .size(13.0)
                                            .strong()
                                            .color(pal().text),
                                    );
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        if ghost_link(ui, "🔄 刷新网络").clicked() {
                                            self.lan_addresses = list_lan_addresses();
                                            crate::logbuf::note(&format!(
                                                "已重新检测网络地址，共发现 {} 个可用网卡",
                                                self.lan_addresses.len()
                                            ));
                                        }
                                    });
                                });
                                ui.add_space(8.0);
                                if self.lan_addresses.is_empty() {
                                    alert(ui, pal().warn, pal().warn_dim, pal().warn_border, "⚠️ 未检测到可用的网络连接，请检查网线或 Wi-Fi 连接。");
                                } else {
                                    for addr in &self.lan_addresses {
                                        ip_row(ui, addr);
                                        ui.add_space(6.0);
                                    }
                                    if self.lan_addresses.len() > 1 {
                                        ui.label(
                                            egui::RichText::new("💡 提示：多网卡时，请在对面客户端填入与主机处于同一网段的 IP 地址。")
                                                .size(12.0)
                                                .color(pal().muted),
                                        );
                                    }
                                    #[cfg(target_os = "macos")]
                                    {
                                        ui.add_space(6.0);
                                        ui.label(
                                            egui::RichText::new("Mac 作主机时：系统设置 → 网络 → 防火墙 需允许 SKM 入站，否则对面会报加密握手失败。")
                                                .size(12.0)
                                                .color(pal().muted),
                                        );
                                    }
                                }
                            });
                        } else {
                            section_header(ui, "连接主机", "填写拥有物理键盘鼠标的主机局域网 IP");
                            ui.add_space(6.0);
                            card_frame(ui, |ui| {
                                ui.label(
                                    egui::RichText::new("主机局域网 IP 地址")
                                        .size(13.0)
                                        .strong()
                                        .color(pal().text),
                                );
                                ui.add_space(6.0);
                                ui.add_enabled_ui(!self.running, |ui| {
                                    framed_field(ui, |ui| {
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.settings.host_ip)
                                                .desired_width(f32::INFINITY)
                                                .hint_text("例如 192.168.1.100")
                                                .font(FontId::new(15.0, FontFamily::Monospace)),
                                        );
                                    });
                                });
                                ui.add_space(6.0);
                                ui.label(
                                    egui::RichText::new("请在对面「主机端」窗口的「本机局域网 IP」中查看并复制。Windows 当被控时，这里填 Mac 的地址。")
                                        .size(12.0)
                                        .color(pal().muted),
                                );
                            });
                        }
                        ui.add_space(14.0);

                        // Card 3: Features & Preferences
                        section_header(ui, "功能与偏好", "实时可调的传输选项与外观配置");
                        ui.add_space(6.0);
                        card_frame(ui, |ui| {
                            // File transfer toggle
                            let before = self.settings.share_files;
                            toggle_row(
                                ui,
                                &mut self.settings.share_files,
                                "📁 剪贴板文件跨端同步",
                                "复制文件/文件夹到对面（实时生效）。文字和截图始终同步，不必开这个开关。",
                                true,
                            );
                            if before != self.settings.share_files {
                                crate::live::set_share_files(self.settings.share_files);
                                crate::logbuf::note(if self.settings.share_files {
                                    "已开启文件传输。跨端复制文件时将自动同步。"
                                } else {
                                    "已关闭文件传输。仅同步文字与截图，文件留在本机。"
                                });
                            }

                            ui.separator();
                            ui.add_space(4.0);

                            // Pairing toggle
                            ui.add_enabled_ui(!self.running, |ui| {
                                toggle_row(
                                    ui,
                                    &mut self.settings.allow_pair,
                                    "🔐 允许新设备配对 (首次连接)",
                                    "首次连接或更换电脑时两端开启；已配对过建议保持关闭",
                                    !self.running,
                                );
                            });

                            ui.separator();
                            ui.add_space(4.0);

                            // Auto start toggle
                            toggle_row(
                                ui,
                                &mut self.settings.auto_start,
                                "⚡ 启动后自动开始共享",
                                "打开程序后无需手动点击，自动进入就绪共享状态",
                                true,
                            );

                            ui.separator();
                            ui.add_space(6.0);

                            // Theme segmented control
                            ui.horizontal(|ui| {
                                ui.label(
                                    egui::RichText::new("🎨 界面外观主题")
                                        .size(13.0)
                                        .strong()
                                        .color(pal().text),
                                );
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    for pref in [ThemePref::Dark, ThemePref::Light, ThemePref::System] {
                                        if segmented_choice(ui, pref.label(), self.settings.theme == pref, true).clicked() {
                                            self.settings.theme = pref;
                                            self.last_dark = None;
                                        }
                                        ui.add_space(4.0);
                                    }
                                });
                            });
                        });
                        ui.add_space(14.0);

                        // Paired status pill
                        let peers = self.peers();
                        if peers.is_empty() {
                            badge_row(
                                ui,
                                "配对状态",
                                "尚未与任何设备配对。首次连接请在两端勾选「允许新设备配对」后点开始。",
                                pal().muted,
                                pal().surface2,
                                pal().border,
                            );
                        } else {
                            let mut to_forget: Option<String> = None;
                            Frame::new()
                                .fill(pal().success_dim)
                                .stroke(Stroke::new(1.0_f32, pal().success_border))
                                .corner_radius(CornerRadius::same(10))
                                .inner_margin(Margin::symmetric(12, 10))
                                .show(ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.label(
                                        egui::RichText::new("已配对设备")
                                            .size(12.5)
                                            .strong()
                                            .color(pal().success),
                                    );
                                    ui.label(
                                        egui::RichText::new("TLS 双向证书绑定。取消后下次连接需重新核对配对码。")
                                            .size(11.5)
                                            .color(pal().muted),
                                    );
                                    ui.add_space(8.0);
                                    for name in &peers {
                                        let is_current = *name == self.settings.other_name;
                                        ui.horizontal(|ui| {
                                            ui.label(
                                                egui::RichText::new(name)
                                                    .size(14.0)
                                                    .strong()
                                                    .color(pal().text),
                                            );
                                            if is_current {
                                                ui.label(
                                                    egui::RichText::new("当前")
                                                        .size(11.0)
                                                        .color(pal().success),
                                                );
                                            }
                                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                                ui.add_enabled_ui(!self.running, |ui| {
                                                    let label = if is_current {
                                                        "取消当前配对"
                                                    } else {
                                                        "取消配对"
                                                    };
                                                    if small_danger_button(ui, label).clicked() {
                                                        to_forget = Some(name.clone());
                                                    }
                                                });
                                            });
                                        });
                                    }
                                    if self.running {
                                        ui.add_space(4.0);
                                        ui.label(
                                            egui::RichText::new("请先暂停共享，再取消配对。")
                                                .size(11.5)
                                                .color(pal().muted),
                                        );
                                    }
                                });
                            if let Some(name) = to_forget {
                                self.forget_peer(&name);
                            }
                        }

                        // Errors & Permission alerts
                        if let Some(err) = &self.error {
                            ui.add_space(10.0);
                            alert(ui, pal().danger, pal().danger_dim, pal().danger_border, err);
                        }
                        // 权限不足时以用户能看到的现象来说明，而不是抛出 UIPI 这种术语。
                if !skm_platform::has_full_input_privilege() {
                    ui.add_space(10.0);
                    alert(
                        ui,
                        pal().warn,
                        pal().warn_dim,
                        pal().warn_border,
                        "⚠️ 当前不是以管理员身份运行。以管理员身份启动的程序（例如 Cursor）切到前台时，鼠标推到边缘会没有反应。这是 Windows 的限制，需要本程序也以管理员身份运行。",
                    );
                    ui.add_space(6.0);
                    if outline_button(ui, "以管理员身份重启", true, 200.0, 46.0).clicked() {
                        if skm_platform::relaunch_with_full_privilege() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        } else {
                            // 用户在 UAC 弹窗上点了取消，留在原地继续用。
                            crate::logbuf::note("已取消提权，仍以普通权限运行。");
                        }
                    }
                }

                if !skm_platform::has_input_permission() {
                            ui.add_space(10.0);
                            alert(
                                ui,
                                pal().warn,
                                pal().warn_dim,
                                pal().warn_border,
                                "⚠️ 缺少「辅助功能」权限，鼠标无法转发。在系统设置打开 SKM 开关后，请务必点「我已打开开关，重启」生效（只关窗口旧进程仍在）。",
                            );
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                let gap = ui.spacing().item_spacing.x;
                                let w = ((ui.available_width() - gap) / 2.0).max(0.0);
                                if outline_button(ui, "打开辅助功能设置", true, w, 46.0).clicked() {
                                    skm_platform::request_input_permission();
                                    skm_platform::open_input_permission_settings();
                                }
                                if outline_button(ui, "我已打开开关，重启", true, w, 46.0).clicked() {
                                    crate::instance::relaunch_self();
                                }
                            });
                        }

                        // 「输入监控」与「辅助功能」是两个彼此独立的授权：前者管
                        // 键盘监听，后者管鼠标与注入。只开辅助功能时鼠标一切正常、
                        // 键盘却一个事件都收不到，光看现象根本想不到是权限问题，
                        // 所以单独列出来，并直接给出跳转 —— 这一项在设置里藏得很深。
                        //
                        // 只有本机作主机时才需要它，客户端只做注入，不该为此报警。
                        if self.settings.role == Role::Host
                            && !skm_platform::has_key_capture_permission()
                        {
                            ui.add_space(10.0);
                            alert(
                                ui,
                                pal().warn,
                                pal().warn_dim,
                                pal().warn_border,
                                "⚠️ 缺少「输入监控」权限，键盘不会转发到对面（鼠标不受影响）。它与上面的「辅助功能」是两个独立开关，两个都要打开。",
                            );
                            ui.add_space(8.0);
                            ui.horizontal_wrapped(|ui| {
                                let gap = ui.spacing().item_spacing.x;
                                let w = ((ui.available_width() - gap) / 2.0).max(0.0);
                                if outline_button(ui, "打开输入监控设置", true, w, 46.0).clicked() {
                                    skm_platform::open_key_capture_settings();
                                }
                                if outline_button(ui, "我已打开开关，重启", true, w, 46.0).clicked() {
                                    crate::instance::relaunch_self();
                                }
                            });
                        }

                        // 安全输入是权限之外的另一道闸：字符键会被系统扣下、
                        // 只有修饰键放行。不点名的话，用户会在权限开关上反复空转。
                        if self.settings.role == Role::Host && skm_platform::is_secure_input_enabled()
                        {
                            ui.add_space(10.0);
                            alert(
                                ui,
                                pal().warn,
                                pal().warn_dim,
                                pal().warn_border,
                                "⚠️ 系统处于「安全输入」状态（锁屏 / 登录窗 / 密码框 / 终端的安全键盘输入）。字符键会被系统拦下，键盘无法转发；修饰键仍有效。请先解锁屏幕或关闭密码框，注销重登最稳妥，然后再点「开始共享」。",
                            );
                        }

                        ui.add_space(16.0);

                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 8.0;
                            let has_tray = self.tray.is_some();
                            let hide_w = 108.0;
                            let gap = ui.spacing().item_spacing.x;
                            let main_w = if has_tray {
                                (ui.available_width() - hide_w - gap).max(160.0)
                            } else {
                                ui.available_width().max(0.0)
                            };

                            if self.running {
                                let label = if self.pausing { "正在暂停…" } else { "暂停共享" };
                                if primary_button(ui, label, true, self.pausing, !self.pausing, main_w).clicked() {
                                    self.pause();
                                }
                            } else if primary_button(ui, "开始共享", false, false, true, main_w).clicked() {
                                self.start();
                            }

                            if has_tray && outline_button(ui, "隐藏后台", true, hide_w, 54.0).clicked() {
                                self.hide_to_tray(ui.ctx());
                            }
                        });

                        ui.add_space(8.0);
                        ui.label(
                            egui::RichText::new("键盘映射：Windows Ctrl 在 Mac 端自动映射为 Command (⌘)")
                                .size(12.0)
                                .color(pal().submuted),
                        );

                        ui.add_space(12.0);

                        // Collapsible help & advanced
                        egui::CollapsingHeader::new(
                            egui::RichText::new("📖 使用指南").color(pal().muted).size(13.0),
                        )
                        .id_salt("mac-help")
                        .show(ui, |ui| {
                            ui.add_space(6.0);
                            card_frame(ui, |ui| {
                                ui.label(
                                    egui::RichText::new(
                                        "1. 将项目或 SKM.app 部署到 Mac\n\
                                         2. 首次启动时若弹出权限请求，点击「打开系统设置」，开启「辅助功能」中的 SKM\n\
                                         3. 授权后点击窗口上的「我已打开开关，重启」\n\
                                         4. 键鼠插在哪台电脑，哪台就选「主机端」；另一台选「客户端」并填写主机的局域网 IP\n\
                                         5. 两端都勾选「允许新设备配对」，先点主机的「开始共享」，再点客户端\n\
                                         6. Mac 作主机时，系统设置 → 网络 → 防火墙 需允许 SKM 入站\n\
                                         7. 鼠标推至设定的屏幕边缘，即可无缝穿梭操作",
                                    )
                                    .size(12.5)
                                    .color(pal().text),
                                );
                            });
                        });

                        ui.add_space(6.0);

                        ui.add_enabled_ui(!self.running, |ui| {
                            egui::CollapsingHeader::new(
                                egui::RichText::new("⚙️ 高级网络与设备命名").color(pal().muted).size(13.0),
                            )
                            .id_salt("advanced")
                            .show(ui, |ui| {
                                ui.add_space(6.0);
                                card_frame(ui, |ui| {
                                    labeled_edit(ui, "本机设备标识名", &mut self.settings.name);
                                    ui.add_space(8.0);
                                    labeled_edit(ui, "对面设备标识名", &mut self.settings.other_name);
                                    ui.add_space(8.0);
                                    ui.horizontal(|ui| {
                                        ui.label(egui::RichText::new("通信端口").size(13.0).color(pal().muted));
                                        ui.add_space(8.0);
                                        ui.add(
                                            egui::DragValue::new(&mut self.settings.port)
                                                .range(1..=65535)
                                                .prefix(""),
                                        );
                                    });
                                });

                                ui.add_space(12.0);
                                ui.label(
                                    egui::RichText::new("恢复初始状态")
                                        .size(13.0)
                                        .strong()
                                        .color(pal().text),
                                );
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(
                                        "排查到后来两台机器的配对记录常常互相错位，逐项去猜哪里不一致既慢又容易漏。\
                                         这里可以一步回到刚装好的样子，重新配一次即可。",
                                    )
                                    .size(12.5)
                                    .color(pal().muted),
                                );
                                ui.add_space(8.0);
                                ui.horizontal_wrapped(|ui| {
                                    let gap = ui.spacing().item_spacing.x;
                                    let w = ((ui.available_width() - gap) / 2.0).max(0.0);
                                    if outline_button(ui, "清除配对与设置", true, w, 46.0).clicked() {
                                        self.pending_reset = Some(crate::reset::Scope::KeepIdentity);
                                    }
                                    if outline_button(ui, "完全重置（含证书）", true, w, 46.0).clicked() {
                                        self.pending_reset = Some(crate::reset::Scope::Everything);
                                    }
                                });
                            });
                        });

                        ui.add_space(12.0);
                    });
            });

        self.show_pair_dialog(ctx);
        self.show_reset_dialog(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.settings.save();
    }
}

impl SkmGui {
    /// 重置前的确认框。
    ///
    /// 两档的后果差别很大 —— 「完全重置」会换掉本机证书，对面记录里的旧指纹随之
    /// 失效，必须让用户在动手前就看清楚，而不是事后才发现对面连不上了。
    fn show_reset_dialog(&mut self, ctx: &egui::Context) {
        let Some(scope) = self.pending_reset else {
            return;
        };
        let mut decision: Option<bool> = None;

        egui::Modal::new(egui::Id::new("reset-modal")).show(ctx, |ui| {
            ui.set_width(420.0);
            ui.vertical_centered(|ui| {
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new("恢复初始状态")
                        .size(18.0)
                        .strong()
                        .color(pal().text),
                );
            });
            ui.add_space(10.0);
            ui.label(
                egui::RichText::new(crate::reset::confirm_text(scope))
                    .size(13.5)
                    .color(pal().muted),
            );
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                let gap = ui.spacing().item_spacing.x;
                let w = ((ui.available_width() - gap) / 2.0).max(0.0);
                if outline_button(ui, "取消", true, w, 44.0).clicked() {
                    decision = Some(false);
                }
                if confirm_button(ui, "确认重置", w).clicked() {
                    decision = Some(true);
                }
            });
        });

        match decision {
            Some(true) => {
                self.pending_reset = None;
                self.apply_reset(scope);
            }
            Some(false) => self.pending_reset = None,
            None => {}
        }
    }

    fn apply_reset(&mut self, scope: crate::reset::Scope) {
        // 正在共享时先停下：会话持有配对记录的副本，留着它跑会把刚清掉的东西
        // 又写回去。
        if self.running {
            self.pause();
        }

        let outcome = crate::reset::run(scope);
        if outcome.removed.is_empty() {
            crate::logbuf::note("本来就是初始状态，没有需要清除的内容。");
        } else {
            crate::logbuf::note(&format!("已清除：{}", outcome.removed.join("、")));
        }
        for failure in &outcome.failed {
            crate::logbuf::note(&format!("清除失败 —— {failure}"));
        }

        // 内存里的设置也要跟着回到默认，否则下次退出又会把旧值写回文件。
        self.settings = crate::settings::Settings::default();
        self.settings.allow_pair = true;
        self.error = None;

        if outcome.is_clean() {
            crate::logbuf::note(
                "已回到初始状态。两端都勾选「允许新设备配对」，重新连接一次即可。",
            );
        }
    }

    fn show_pair_dialog(&mut self, ctx: &egui::Context) {
        let Some(ask) = self.pending_pair.as_ref() else {
            return;
        };
        let label = ask.label.clone();
        let code = ask.code.clone();
        let mut decision = None;

        // Modal 自带可拦截点击的背景；原先用 painter 画灰层，只能挡住画面，点下去仍落到后面的控件。
        egui::Modal::new(egui::Id::new("pair-modal"))
            .backdrop_color(Color32::from_black_alpha(180))
            .frame(
                Frame::new()
                    .fill(pal().surface)
                    .stroke(Stroke::new(1.0_f32, pal().border))
                    .corner_radius(CornerRadius::same(16))
                    .shadow(Shadow {
                        offset: [0, 16],
                        blur: 32,
                        spread: 0,
                        color: Color32::from_black_alpha(140),
                    })
                    .inner_margin(Margin::same(24)),
            )
            .show(ctx, |ui| {
                ui.set_max_width((ctx.screen_rect().width() - 48.0).clamp(240.0, 360.0));
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("安全配对请求")
                            .size(13.0)
                            .strong()
                            .color(pal().accent),
                    );
                });
                ui.add_space(8.0);
                ui.label(
                    egui::RichText::new(format!("「{label}」请求接入键鼠共享"))
                        .size(18.0)
                        .strong()
                        .color(pal().text),
                );
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("请核对两台电脑上显示的 6 位配对码是否完全一致。一致后点确认，数字不符请立即拒绝。")
                        .size(12.5)
                        .color(pal().muted),
                );
                ui.add_space(16.0);

                Frame::new()
                    .fill(pal().accent_dim)
                    .stroke(Stroke::new(1.0_f32, pal().accent_border))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(16, 16))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new(&code)
                                    .size(38.0)
                                    .strong()
                                    .color(pal().accent)
                                    .family(FontFamily::Monospace),
                            );
                        });
                    });

                ui.add_space(20.0);
                ui.horizontal_wrapped(|ui| {
                    let gap = ui.spacing().item_spacing.x;
                    let w = ((ui.available_width() - gap) / 2.0).max(0.0);
                    if danger_button(ui, "拒绝连接", w).clicked() {
                        decision = Some(false);
                    }
                    if confirm_button(ui, "确认匹配", w).clicked() {
                        decision = Some(true);
                    }
                });
            });

        if let Some(ok) = decision {
            if let Some(ask) = self.pending_pair.take() {
                let _ = ask.reply.send(ok);
                crate::logbuf::note(if ok {
                    "已确认配对，两端设备现已建立信任连接。"
                } else {
                    "已拒绝配对连接。"
                });
            }
        }
    }
}

fn apply_layout_zoom(ctx: &egui::Context, last_zoom: f32) -> f32 {
    let size = ctx.input(|i| i.screen_rect.size());
    if size.x < 32.0 || size.y < 32.0 {
        return last_zoom;
    }

    // screen_rect 已经是逻辑点。当前 zoom 下，把设计稿完整放进窗口：
    // 下一帧逻辑尺寸 ≈ 设计稿，不会把高 DPI 再乘一遍。
    let current = ctx.zoom_factor().max(0.05);
    let fit = (size.x / DESIGN_W).min(size.y / DESIGN_H);
    let zoom = (current * fit).clamp(0.40, 1.25);

    if (current - zoom).abs() > 0.012 {
        ctx.set_zoom_factor(zoom);
        ctx.request_repaint();
    }
    zoom
}

fn wants_dark(pref: ThemePref, ctx: &egui::Context) -> bool {
    match pref {
        ThemePref::Dark => true,
        ThemePref::Light => false,
        ThemePref::System => match ctx.system_theme() {
            Some(egui::Theme::Dark) => true,
            Some(egui::Theme::Light) => false,
            None => false,
        },
    }
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    let p = if dark { DARK } else { LIGHT };
    PAL.with(|c| c.set(p));
    let mut style = (*ctx.style()).clone();
    style.visuals.dark_mode = dark;
    style.visuals.override_text_color = Some(p.text);
    style.visuals.panel_fill = p.bg;
    style.visuals.window_fill = p.surface;
    style.visuals.extreme_bg_color = p.surface2;
    style.visuals.faint_bg_color = p.surface2;
    style.visuals.hyperlink_color = p.accent;
    style.visuals.selection.bg_fill = if dark {
        Color32::from_rgb(30, 64, 120)
    } else {
        Color32::from_rgb(219, 234, 254)
    };
    style.visuals.selection.stroke = Stroke::new(1.0_f32, p.accent);
    style.visuals.widgets.noninteractive.bg_fill = p.surface;
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, p.muted);
    style.visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.inactive.bg_fill = p.surface;
    style.visuals.widgets.inactive.weak_bg_fill = p.surface2;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, p.border);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, p.text);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.hovered.bg_fill = p.accent_dim;
    style.visuals.widgets.hovered.weak_bg_fill = p.accent_dim;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, p.accent);
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.active.bg_fill = p.accent_dim;
    style.visuals.widgets.active.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.open.corner_radius = CornerRadius::same(8);
    style.visuals.window_corner_radius = CornerRadius::same(14);
    style.visuals.menu_corner_radius = CornerRadius::same(10);
    style.visuals.window_stroke = Stroke::new(1.0_f32, p.border);
    style.visuals.window_shadow = Shadow::NONE;
    style.spacing.scroll = egui::style::ScrollStyle::solid();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    style.spacing.indent = 12.0;
    style.text_styles.insert(
        egui::TextStyle::Heading,
        FontId::new(20.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        FontId::new(14.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        FontId::new(14.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Small,
        FontId::new(12.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Monospace,
        FontId::new(12.5, FontFamily::Monospace),
    );
    ctx.set_style(style);
}

fn header_pill(ui: &mut Ui, text: &str, fg: Color32, bg: Color32, border: Color32) {
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(8, 3))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(11.0).strong().color(fg));
        });
}

fn header(ui: &mut Ui, running: bool, pausing: bool, role: Role) {
    ui.horizontal(|ui| {
        draw_mark(ui);
        ui.add_space(10.0);
        ui.vertical(|ui| {
            ui.label(
                egui::RichText::new("SKM")
                    .size(20.0)
                    .strong()
                    .color(pal().text),
            );
            ui.label(
                egui::RichText::new("跨平台键鼠无缝共享与文件传输")
                    .size(12.0)
                    .color(pal().muted),
            );
        });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (status_text, bg, fg, border) = if running {
                if pausing {
                    ("正在暂停", pal().warn_dim, pal().warn, pal().warn_border)
                } else {
                    ("正在共享", pal().success_dim, pal().success, pal().success_border)
                }
            } else {
                ("未连接", pal().surface2, pal().muted, pal().border)
            };
            header_pill(ui, status_text, fg, bg, border);
            ui.add_space(6.0);
            let role_label = match role {
                Role::Host => "主机端",
                Role::Client => "客户端",
            };
            header_pill(ui, role_label, pal().muted, pal().surface, pal().border);
        });
    });
}

fn draw_mark(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
    let p = ui.painter();

    // Primary display
    p.rect(
        Rect::from_min_size(rect.min + Vec2::new(1.0, 5.0), Vec2::new(18.0, 15.0)),
        CornerRadius::same(4),
        pal().accent_dim,
        Stroke::new(1.5_f32, pal().accent),
        StrokeKind::Inside,
    );
    // Display base
    p.rect_filled(
        Rect::from_min_size(rect.min + Vec2::new(6.0, 21.0), Vec2::new(8.0, 3.0)),
        CornerRadius::same(1),
        pal().muted,
    );

    // Secondary display
    p.rect(
        Rect::from_min_size(rect.min + Vec2::new(16.0, 11.0), Vec2::new(18.0, 15.0)),
        CornerRadius::same(4),
        pal().accent,
        Stroke::new(1.0_f32, pal().on_accent),
        StrokeKind::Inside,
    );
    // Display base
    p.rect_filled(
        Rect::from_min_size(rect.min + Vec2::new(21.0, 27.0), Vec2::new(8.0, 3.0)),
        CornerRadius::same(1),
        pal().accent,
    );
}

fn section_header(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.vertical(|ui| {
        ui.label(
            egui::RichText::new(title)
                .size(13.5)
                .strong()
                .color(pal().text),
        );
        ui.label(
            egui::RichText::new(subtitle)
                .size(12.0)
                .color(pal().muted),
        );
    });
}

fn card_frame(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(pal().surface)
        .stroke(Stroke::new(1.0_f32, pal().border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(14))
        .show(ui, add);
}

fn role_picker(ui: &mut Ui, settings: &mut Settings, running: bool) {
    ui.add_enabled_ui(!running, |ui| {
        ui.columns(2, |cols| {
            if role_card(
                &mut cols[0],
                "主机端",
                "键鼠插在本机，推到边缘控制对面",
                settings.role == Role::Host,
            ) {
                settings.apply_role_defaults(Role::Host);
            }
            if role_card(
                &mut cols[1],
                "客户端",
                "被主机控制，指针移入后在此打字",
                settings.role == Role::Client,
            ) {
                settings.apply_role_defaults(Role::Client);
            }
        });
    });
}

fn role_card(ui: &mut Ui, title: &str, subtitle: &str, selected: bool) -> bool {
    let fill = if selected { pal().accent_dim } else { pal().surface };
    let stroke = Stroke::new(
        if selected { 1.5_f32 } else { 1.0_f32 },
        if selected { pal().accent } else { pal().border },
    );
    let title_color = if selected { pal().accent } else { pal().text };

    let resp = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.set_min_width(0.0);
            ui.label(egui::RichText::new(title).size(14.0).strong().color(title_color));
            ui.add_space(2.0);
            ui.label(
                egui::RichText::new(subtitle)
                    .size(11.5)
                    .color(pal().muted),
            );
        })
        .response
        .interact(Sense::click());

    resp.clicked()
}

fn layout_picker(ui: &mut Ui, settings: &mut Settings) {
    ui.horizontal_wrapped(|ui| {
        for (edge, name) in [
            (OtherEdge::Left, "← 左边"),
            (OtherEdge::Right, "→ 右边 (默认)"),
            (OtherEdge::Top, "↑ 上边"),
            (OtherEdge::Bottom, "↓ 下边"),
        ] {
            if segmented_choice(ui, name, settings.other_edge == edge, true).clicked() {
                settings.other_edge = edge;
            }
            ui.add_space(6.0);
        }
    });

    ui.add_space(8.0);

    // Visual Flow Topology Box
    Frame::new()
        .fill(pal().surface2)
        .stroke(Stroke::new(1.0_f32, pal().border_subtle))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(
                    egui::RichText::new("屏幕拓扑")
                        .size(12.5)
                        .strong()
                        .color(pal().text),
                );
                ui.label(
                    egui::RichText::new(format!(
                        "鼠标推向本机【{}】并顶住约半秒，指针穿梭进入「{}」",
                        settings.other_edge.label(),
                        settings.other_name
                    ))
                    .size(12.5)
                    .color(pal().muted),
                );
            });
        });
}

fn segmented_choice(ui: &mut Ui, text: &str, selected: bool, enabled: bool) -> egui::Response {
    let fill = if selected { pal().accent } else { pal().surface2 };
    let stroke = Stroke::new(1.0_f32, if selected { pal().accent } else { pal().border });
    let fg = if selected { pal().on_accent } else { pal().text };

    let sense = if enabled { Sense::click() } else { Sense::hover() };

    Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(12.5).color(fg).strong());
        })
        .response
        .interact(sense)
}

fn toggle_row(ui: &mut Ui, on: &mut bool, title: &str, desc: &str, enabled: bool) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.set_max_width((ui.available_width() - 76.0).max(80.0));
            ui.label(egui::RichText::new(title).size(13.0).strong().color(pal().text));
            ui.label(egui::RichText::new(desc).size(11.5).color(pal().muted));
        });

        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let label = if *on { "已开启" } else { "已关闭" };
            let fill = if *on { pal().accent } else { pal().surface2 };
            let fg = if *on { pal().on_accent } else { pal().muted };
            let stroke = Stroke::new(1.0_f32, if *on { pal().accent } else { pal().border });
            let sense = if enabled { Sense::click() } else { Sense::hover() };
            let resp = Frame::new()
                .fill(fill)
                .stroke(stroke)
                .corner_radius(CornerRadius::same(12))
                .inner_margin(Margin::symmetric(8, 3))
                .show(ui, |ui| {
                    ui.label(egui::RichText::new(label).size(11.0).strong().color(fg));
                })
                .response
                .interact(sense);

            if resp.clicked() {
                *on = !*on;
            }
        });
    });
}

fn badge_row(ui: &mut Ui, title: &str, content: &str, fg: Color32, bg: Color32, border: Color32) {
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(title).size(12.5).strong().color(fg));
                ui.label(egui::RichText::new(content).size(12.5).color(pal().text));
            });
        });
}

fn ip_row(ui: &mut Ui, addr: &LanAddress) {
    Frame::new()
        .fill(pal().surface2)
        .stroke(Stroke::new(1.0_f32, pal().border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&addr.ip)
                        .size(14.5)
                        .family(FontFamily::Monospace)
                        .strong()
                        .color(pal().text),
                );
                ui.add_space(8.0);
                Frame::new()
                    .fill(pal().surface)
                    .stroke(Stroke::new(1.0_f32, pal().border))
                    .corner_radius(CornerRadius::same(4))
                    .inner_margin(Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.label(
                            egui::RichText::new(&addr.interface)
                                .size(11.0)
                                .color(pal().muted),
                        );
                    });
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_button(ui, "复制").clicked() {
                        ui.ctx().copy_text(addr.ip.clone());
                        crate::logbuf::note(&format!("已复制地址: {}", addr.ip));
                    }
                });
            });
        });
}

fn framed_field(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(pal().surface2)
        .stroke(Stroke::new(1.0_f32, pal().border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, add);
}

fn labeled_edit(ui: &mut Ui, label: &str, value: &mut String) {
    ui.label(egui::RichText::new(label).size(12.5).color(pal().muted));
    ui.add_space(3.0);
    framed_field(ui, |ui| {
        ui.add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY));
    });
}

fn alert(ui: &mut Ui, fg: Color32, bg: Color32, border: Color32, text: &str) {
    Frame::new()
        .fill(bg)
        .stroke(Stroke::new(1.0_f32, border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(12.5).color(fg));
        });
}

fn log_panel(ui: &mut Ui) {
    let log = crate::logbuf::snapshot();
    let height = ui.available_height().max(120.0);
    Frame::new()
        .fill(pal().log_bg)
        .stroke(Stroke::new(1.0_f32, pal().border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(8))
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .stick_to_bottom(true)
                .max_height(height)
                .auto_shrink([false, false])
                .scroll_bar_visibility(
                    egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                )
                .show(ui, |ui| {
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(if log.is_empty() {
                                "等待服务启动…".into()
                            } else {
                                log
                            })
                            .size(12.0)
                            .color(pal().log_text)
                            .family(FontFamily::Monospace),
                        )
                        .wrap(),
                    );
                });
        });
}

fn primary_button(
    ui: &mut Ui,
    text: &str,
    running: bool,
    pausing: bool,
    enabled: bool,
    width: f32,
) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(width, 54.0), sense);
    let hovered = enabled && response.hovered();

    let fill = if !enabled {
        pal().surface2
    } else if running {
        if pausing {
            pal().warn_dim
        } else if hovered {
            pal().warn
        } else {
            pal().warn
        }
    } else if hovered {
        pal().accent_hover
    } else {
        pal().accent
    };

    let fg = if !enabled {
        pal().muted
    } else if running && pausing {
        pal().warn
    } else {
        pal().on_accent
    };

    ui.painter()
        .rect_filled(rect, CornerRadius::same(12), fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(17.0, FontFamily::Proportional),
        fg,
    );
    if enabled && hovered {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response
}

fn outline_button(ui: &mut Ui, text: &str, enabled: bool, width: f32, height: f32) -> egui::Response {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(width, height), sense);
    let hovered = enabled && response.hovered();
    let fill = if hovered { pal().surface2 } else { pal().surface };
    let stroke = Stroke::new(1.0_f32, if enabled { pal().border } else { pal().border_subtle });
    let fg = if enabled { pal().text } else { pal().muted };

    ui.painter()
        .rect(rect, CornerRadius::same(12), fill, stroke, StrokeKind::Inside);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(14.0, FontFamily::Proportional),
        fg,
    );
    if enabled && hovered {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response
}

fn small_button(ui: &mut Ui, text: &str) -> egui::Response {
    Frame::new()
        .fill(pal().surface)
        .stroke(Stroke::new(1.0_f32, pal().border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(12.0).strong().color(pal().accent));
        })
        .response
        .interact(Sense::click())
}

fn small_danger_button(ui: &mut Ui, text: &str) -> egui::Response {
    Frame::new()
        .fill(pal().danger_dim)
        .stroke(Stroke::new(1.0_f32, pal().danger_border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(12.0).strong().color(pal().danger));
        })
        .response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
}

fn ghost_link(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(egui::RichText::new(text).size(12.0).color(pal().muted)).frame(false))
}

fn confirm_button(ui: &mut Ui, text: &str, width: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::click());
    let fill = if response.hovered() {
        pal().accent_hover
    } else {
        pal().accent
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(8), fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(14.5, FontFamily::Proportional),
        pal().on_accent,
    );
    response
}

fn danger_button(ui: &mut Ui, text: &str, width: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::click());
    ui.painter().rect(
        rect,
        CornerRadius::same(8),
        pal().danger_dim,
        Stroke::new(1.0_f32, pal().danger),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(14.5, FontFamily::Proportional),
        pal().danger,
    );
    response
}

fn host_args(settings: &Settings) -> ServerArgs {
    let mut args = ServerArgs {
        name: settings.name.clone(),
        listen: SocketAddr::from(([0, 0, 0, 0], settings.port)),
        right: None,
        left: None,
        top: None,
        bottom: None,
        edge_resistance: skm_core::fsm::DEFAULT_EDGE_RESISTANCE,
        no_modifier_swap: false,
        pair: settings.allow_pair,
    };
    let other = Some(settings.other_name.clone());
    match settings.other_edge {
        OtherEdge::Right => args.right = other,
        OtherEdge::Left => args.left = other,
        OtherEdge::Top => args.top = other,
        OtherEdge::Bottom => args.bottom = other,
    }
    args
}

fn client_args(settings: &Settings) -> ClientArgs {
    ClientArgs {
        name: settings.name.clone(),
        connect: settings.host_ip.trim().to_string(),
        download_dir: None,
        pair: settings.allow_pair,
    }
}

/// 本机的一个可用地址。
#[derive(Clone)]
struct LanAddress {
    interface: String,
    ip: String,
}

fn list_lan_addresses() -> Vec<LanAddress> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };

    let mut out: Vec<LanAddress> = interfaces
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.addr {
            if_addrs::IfAddr::V4(v4) => Some(LanAddress {
                interface: i.name,
                ip: v4.ip.to_string(),
            }),
            if_addrs::IfAddr::V6(_) => None,
        })
        .filter(|a| !a.ip.starts_with("169.254."))
        .collect();

    out.sort_by(|a, b| {
        lan_rank(&a.ip)
            .cmp(&lan_rank(&b.ip))
            .then_with(|| a.ip.cmp(&b.ip))
    });
    out
}

fn lan_rank(ip: &str) -> u8 {
    if ip.starts_with("192.168.") {
        0
    } else if ip.starts_with("10.") {
        1
    } else {
        2
    }
}

fn icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let bytes = include_bytes!("../../../assets/icon.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some((img.into_raw(), w, h))
}

fn app_icon() -> Option<egui::IconData> {
    let (rgba, width, height) = icon_rgba()?;
    Some(egui::IconData {
        rgba,
        width,
        height,
    })
}

struct TrayHandle {
    _icon: tray_icon::TrayIcon,
}

fn create_tray(bridge: Arc<TrayBridge>, ctx: egui::Context) -> Option<TrayHandle> {
    use tray_icon::menu::{Menu, MenuEvent, MenuItem, PredefinedMenuItem};
    use tray_icon::{MouseButton, MouseButtonState, TrayIconEvent};

    let (rgba, width, height) = icon_rgba()?;
    let icon = tray_icon::Icon::from_rgba(rgba, width, height).ok()?;

    let menu = Menu::new();
    let show = MenuItem::new("显示主界面", true, None);
    let quit = MenuItem::new("退出程序", true, None);
    menu.append(&show).ok()?;
    menu.append(&PredefinedMenuItem::separator()).ok()?;
    menu.append(&quit).ok()?;

    let show_id = show.id().clone();
    let quit_id = quit.id().clone();

    let icon = tray_icon::TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("SKM - 跨设备键鼠共享")
        .with_icon(icon)
        .build()
        .ok()?;

    let show_bridge = Arc::clone(&bridge);
    let show_ctx = ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        match event {
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Down | MouseButtonState::Up,
                ..
            }
            | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            } => tray_request_show(&show_bridge, &show_ctx),
            _ => {}
        }
    }));

    let menu_bridge = Arc::clone(&bridge);
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == show_id {
            tray_request_show(&menu_bridge, &ctx);
        } else if event.id == quit_id {
            tray_request_quit(&menu_bridge, &ctx);
        }
    }));

    Some(TrayHandle { _icon: icon })
}

fn tray_request_show(bridge: &TrayBridge, ctx: &egui::Context) {
    bridge.hidden.store(false, Ordering::SeqCst);
    bridge.show.store(true, Ordering::SeqCst);
    crate::instance::show_window(bridge.hwnd.load(Ordering::Relaxed));
    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    ctx.request_repaint();
}

fn tray_request_quit(bridge: &TrayBridge, ctx: &egui::Context) {
    bridge.quit.store(true, Ordering::SeqCst);
    bridge.hidden.store(false, Ordering::SeqCst);
    crate::instance::close_window(bridge.hwnd.load(Ordering::Relaxed));
    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    ctx.request_repaint();
}

fn remember_hwnd(bridge: &TrayBridge, source: &impl HasWindowHandle) {
    if bridge.hwnd.load(Ordering::Relaxed) != 0 {
        return;
    }
    let Ok(handle) = source.window_handle() else {
        return;
    };
    if let RawWindowHandle::Win32(w) = handle.as_raw() {
        bridge.hwnd.store(w.hwnd.get(), Ordering::Relaxed);
    }
}

fn open_config_dir() {
    let dir = config_dir();
    let _ = std::fs::create_dir_all(&dir);
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(&dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(&dir).spawn();
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
    }
}

fn install_cjk_fonts(ctx: &egui::Context) {
    let Some(bytes) = load_cjk_font() else {
        return;
    };
    let mut data = egui::FontData::from_owned(bytes);
    data.index = 0;
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert("cjk".to_owned(), data.into());
    fonts
        .families
        .entry(egui::FontFamily::Proportional)
        .or_default()
        .insert(0, "cjk".to_owned());
    fonts
        .families
        .entry(egui::FontFamily::Monospace)
        .or_default()
        .insert(0, "cjk".to_owned());
    ctx.set_fonts(fonts);
}

fn load_cjk_font() -> Option<Vec<u8>> {
    #[cfg(windows)]
    const CANDIDATES: &[&str] = &[
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\msyhl.ttc",
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\simkai.ttf",
        r"C:\Windows\Fonts\simsun.ttc",
    ];
    #[cfg(target_os = "macos")]
    const CANDIDATES: &[&str] = &[
        "/System/Library/Fonts/PingFang.ttc",
        "/System/Library/Fonts/STHeiti Medium.ttc",
        "/System/Library/Fonts/Hiragino Sans GB.ttc",
        "/Library/Fonts/Arial Unicode.ttf",
    ];
    #[cfg(not(any(windows, target_os = "macos")))]
    const CANDIDATES: &[&str] = &[];

    for path in CANDIDATES {
        if let Ok(bytes) = std::fs::read(path) {
            return Some(bytes);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ordinary_lan_ranges_sort_ahead_of_virtual_adapters() {
        assert!(lan_rank("192.168.1.5") < lan_rank("10.0.0.5"));
        assert!(lan_rank("10.0.0.5") < lan_rank("172.18.0.1"));
    }

    #[test]
    fn enumeration_reports_this_machine() {
        let addrs = list_lan_addresses();
        for a in &addrs {
            println!("  {:<16} {}", a.ip, a.interface);
        }

        for a in &addrs {
            assert!(!a.ip.starts_with("127."), "回环地址不应出现: {}", a.ip);
            assert!(!a.ip.starts_with("169.254."), "自动分配地址不应出现: {}", a.ip);
            assert!(!a.interface.is_empty(), "网卡名不应为空");
        }
    }
}
