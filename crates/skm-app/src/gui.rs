//! Desktop window: pick a role, fill in the other machine, click start.

use crate::config::{config_dir, PeerStore};
use crate::pairing::{self, PairAsk};
use crate::settings::{OtherEdge, Role, Settings};
use crate::{ClientArgs, ServerArgs};
use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, FontFamily, FontId, Frame, Layout, Margin, Rect,
    Sense, Shadow, Stroke, StrokeKind, Ui, Vec2,
};
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::Duration;

const BG: Color32 = Color32::from_rgb(246, 247, 249);
const SURFACE: Color32 = Color32::from_rgb(255, 255, 255);
const SURFACE2: Color32 = Color32::from_rgb(240, 242, 245);
const BORDER: Color32 = Color32::from_rgb(226, 228, 233);
const TEXT: Color32 = Color32::from_rgb(22, 24, 28);
const MUTED: Color32 = Color32::from_rgb(107, 114, 128);
const ACCENT: Color32 = Color32::from_rgb(37, 99, 235);
const ACCENT_DIM: Color32 = Color32::from_rgb(235, 242, 255);
const SUCCESS: Color32 = Color32::from_rgb(5, 150, 105);
const SUCCESS_DIM: Color32 = Color32::from_rgb(220, 245, 234);
const DANGER: Color32 = Color32::from_rgb(220, 38, 38);
const DANGER_DIM: Color32 = Color32::from_rgb(254, 226, 226);
const WARN: Color32 = Color32::from_rgb(180, 83, 9);
const WARN_DIM: Color32 = Color32::from_rgb(255, 237, 213);
const ON_ACCENT: Color32 = Color32::from_rgb(255, 255, 255);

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
        // 主机模式下要同时容纳方位选择、多个网卡地址和日志面板，之前的高度
        // 会把「开始共享」挤到滚动区之外。
        .with_inner_size([800.0, 800.0])
        .with_min_inner_size([660.0, 560.0])
        .with_title("SKM");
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
            apply_theme(&cc.egui_ctx);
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

        Self {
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
            _instance: instance,
        }
    }

    fn start(&mut self) {
        if self.running {
            return;
        }
        if !skm_platform::has_input_permission() {
            self.error = Some(
                "尚未授予输入权限。macOS 请在「系统设置 → 隐私与安全性」中为本程序打开「辅助功能」和「输入监控」，然后重新打开本窗口。".into(),
            );
            return;
        }
        if self.settings.role == Role::Client && self.settings.host_ip.trim().is_empty() {
            self.error = Some("请填写主机的局域网 IP。".into());
            return;
        }

        self.settings.save();
        self.error = None;
        self.running = true;
        self.pausing = false;
        crate::logbuf::note("正在启动…");

        let (stop_tx, stop_rx) = crate::stop::channel();
        self.stop_tx = Some(stop_tx);

        let settings = self.settings.clone();
        let tx = self.session_tx.clone();
        std::thread::Builder::new()
            .name("skm-session".into())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_multi_thread()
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
        crate::logbuf::note("正在暂停…");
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
        crate::logbuf::note("已转入后台。点击托盘图标可唤出窗口，右键可退出。");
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

        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .min_height(88.0)
            .default_height(150.0)
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .inner_margin(Margin::symmetric(16, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    section_label(ui, "日志");
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ghost_link(ui, "配置目录").clicked() {
                            open_config_dir();
                        }
                    });
                });
                ui.add_space(6.0);
                log_panel(ui);
            });

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(22, 16)),
            )
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .scroll_bar_visibility(
                        egui::containers::scroll_area::ScrollBarVisibility::AlwaysHidden,
                    )
                    .show(ui, |ui| {
                header(ui, self.running, self.settings.role);

                ui.add_space(12.0);
                section_label(ui, "这台电脑");
                ui.add_space(6.0);
                role_picker(ui, &mut self.settings, self.running);

                ui.add_space(12.0);
                if self.settings.role == Role::Host {
                    section_label(ui, "把鼠标推出哪一边，到对面电脑");
                    ui.add_space(6.0);
                    ui.add_enabled_ui(!self.running, |ui| {
                        layout_picker(ui, &mut self.settings);
                    });
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        section_label(ui, "本机地址（填到 Mac 上）");
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if ghost_link(ui, "刷新").clicked() {
                                self.lan_addresses = list_lan_addresses();
                                // 地址通常不会变，界面看不出差别。没有这条回执，
                                // 点了就像没反应。
                                crate::logbuf::note(&format!(
                                    "已重新检测网络地址，共 {} 个",
                                    self.lan_addresses.len()
                                ));
                            }
                        });
                    });
                    ui.add_space(6.0);
                    if self.lan_addresses.is_empty() {
                        alert(ui, WARN, WARN_DIM, "没有检测到可用的网络地址。");
                    } else {
                        for addr in &self.lan_addresses {
                            ip_row(ui, addr);
                            ui.add_space(6.0);
                        }
                        if self.lan_addresses.len() > 1 {
                            ui.label(
                                egui::RichText::new(
                                    "有多个地址时，选与 Mac 处在同一网络的那个；VPN 与虚拟机网卡填了连不通。",
                                )
                                .size(12.0)
                                .color(MUTED),
                            );
                        }
                    }
                } else {
                    section_label(ui, "主机地址");
                    ui.add_space(6.0);
                    ui.add_enabled_ui(!self.running, |ui| {
                        framed_field(ui, |ui| {
                            ui.add(
                                egui::TextEdit::singleline(&mut self.settings.host_ip)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("例如 192.168.1.10")
                                    .font(FontId::new(16.0, FontFamily::Proportional)),
                            );
                        });
                    });
                }

                ui.add_space(12.0);
                ui.add_enabled_ui(!self.running, |ui| {
                    ui.horizontal(|ui| {
                        toggle_chip(ui, &mut self.settings.allow_pair, "允许新设备配对");
                        ui.add_space(8.0);
                        toggle_chip(ui, &mut self.settings.auto_start, "下次自动开始");
                    });
                });

                let peers = self.peers();
                ui.add_space(8.0);
                if peers.is_empty() {
                    ui.label(
                        egui::RichText::new("还没有配对过。两端勾选「允许新设备配对」后点开始。")
                            .size(12.5)
                            .color(MUTED),
                    );
                } else {
                    ui.horizontal(|ui| {
                        status_dot(ui, SUCCESS);
                        ui.label(
                            egui::RichText::new(format!("已配对  {}", peers.join("、")))
                                .size(12.5)
                                .color(MUTED),
                        );
                    });
                }

                if let Some(err) = &self.error {
                    ui.add_space(10.0);
                    alert(ui, DANGER, DANGER_DIM, err);
                }
                if !skm_platform::has_input_permission() {
                    ui.add_space(10.0);
                    alert(
                        ui,
                        WARN,
                        WARN_DIM,
                        &format!(
                            "macOS 还没有授予辅助功能 / 输入监控权限。请在「系统设置 → 隐私与安全性」中添加 {}。",
                            permission_subject()
                        ),
                    );
                }

                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    let has_tray = self.tray.is_some();
                    let gap = ui.spacing().item_spacing.x;
                    let secondary_w = if has_tray { 132.0 } else { 0.0 };
                    let main_w = (ui.available_width()
                        - secondary_w
                        - if has_tray { gap } else { 0.0 })
                    .max(140.0);

                    if self.running {
                        let label = if self.pausing { "正在暂停…" } else { "暂停" };
                        if outline_button(ui, label, !self.pausing, main_w).clicked() {
                            self.pause();
                        }
                    } else if primary_button(ui, "开始共享", true, main_w).clicked() {
                        self.start();
                    }

                    if has_tray
                        && outline_button(ui, "转入后台", true, secondary_w).clicked()
                    {
                        self.hide_to_tray(ui.ctx());
                    }
                });
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("在 Mac 上：Windows 的 Ctrl = Mac 的 Command。")
                        .size(12.5)
                        .color(MUTED),
                );
                ui.add_space(8.0);
                egui::CollapsingHeader::new(
                    egui::RichText::new("Mac 怎么用").color(MUTED).size(13.0),
                )
                .id_salt("mac-help")
                .show(ui, |ui| {
                    ui.add_space(6.0);
                    ui.label(
                        egui::RichText::new(
                            "1. 把本项目拷到 Mac，在终端执行：cargo build --release\n\
                             2. 再执行：bash make-macos-app.sh   （生成可双击的 SKM.app）\n\
                             3. 系统设置 → 隐私与安全性 → 辅助功能、输入监控，都添加 SKM\n\
                             4. 双击 SKM.app 启动\n\
                             5. 角色选「客户端」，主机 IP 填上面显示的地址，点「开始共享」\n\
                             6. Windows 先点开始，Mac 再点开始。已配对过就不用再勾选配对。\n\
                             \n\
                             不打包成 SKM.app 也能跑（直接运行 ./target/release/skm-app），\n\
                             但那样授权对象是终端，且每次重新编译后权限都会失效。",
                        )
                        .size(13.0)
                        .color(TEXT),
                    );
                });
                ui.add_space(4.0);
                ui.add_enabled_ui(!self.running, |ui| {
                    egui::CollapsingHeader::new(
                        egui::RichText::new("高级").color(MUTED).size(13.0),
                    )
                    .id_salt("advanced")
                    .show(ui, |ui| {
                        ui.add_space(6.0);
                        labeled_edit(ui, "本机名称", &mut self.settings.name);
                        ui.add_space(8.0);
                        labeled_edit(ui, "对面名称", &mut self.settings.other_name);
                        ui.add_space(8.0);
                        ui.horizontal(|ui| {
                            ui.label(egui::RichText::new("端口").size(12.5).color(MUTED));
                            ui.add_space(8.0);
                            ui.add(
                                egui::DragValue::new(&mut self.settings.port)
                                    .range(1..=65535)
                                    .prefix(""),
                            );
                        });
                    });
                });
                    });
            });

        self.show_pair_dialog(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.settings.save();
    }
}

impl SkmGui {
    fn show_pair_dialog(&mut self, ctx: &egui::Context) {
        let Some(ask) = self.pending_pair.as_ref() else {
            return;
        };
        let label = ask.label.clone();
        let code = ask.code.clone();
        let mut decision = None;

        let screen = ctx.screen_rect();
        let painter = ctx.layer_painter(egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::new("pair-dim"),
        ));
        painter.rect_filled(screen, 0.0, Color32::from_black_alpha(168));

        egui::Window::new("配对确认")
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .order(egui::Order::Foreground)
            .frame(
                Frame::new()
                    .fill(SURFACE)
                    .stroke(Stroke::new(1.0_f32, BORDER))
                    .corner_radius(CornerRadius::same(16))
                    .shadow(Shadow {
                        offset: [0, 12],
                        blur: 24,
                        spread: 0,
                        color: Color32::from_black_alpha(120),
                    })
                    .inner_margin(Margin::same(24)),
            )
            .show(ctx, |ui| {
                ui.set_width(340.0);
                ui.label(
                    egui::RichText::new("核对配对码")
                        .size(13.0)
                        .color(ACCENT),
                );
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new(format!("「{label}」想要连接"))
                        .size(18.0)
                        .strong()
                        .color(TEXT),
                );
                ui.add_space(6.0);
                ui.label(
                    egui::RichText::new("两边数字必须完全一致，否则请拒绝。")
                        .size(13.0)
                        .color(MUTED),
                );
                ui.add_space(18.0);
                Frame::new()
                    .fill(SURFACE2)
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(16, 18))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical_centered(|ui| {
                            ui.label(
                                egui::RichText::new(&code)
                                    .size(40.0)
                                    .strong()
                                    .color(TEXT)
                                    .family(FontFamily::Monospace),
                            );
                        });
                    });
                ui.add_space(18.0);
                ui.horizontal(|ui| {
                    if danger_button(ui, "拒绝", 150.0).clicked() {
                        decision = Some(false);
                    }
                    ui.add_space(10.0);
                    if confirm_button(ui, "确认配对", 150.0).clicked() {
                        decision = Some(true);
                    }
                });
            });

        if let Some(ok) = decision {
            if let Some(ask) = self.pending_pair.take() {
                let _ = ask.reply.send(ok);
                crate::logbuf::note(if ok {
                    "已确认配对"
                } else {
                    "已拒绝配对"
                });
            }
        }
    }
}

fn apply_theme(ctx: &egui::Context) {
    let mut style = (*ctx.style()).clone();
    style.visuals.dark_mode = false;
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.panel_fill = BG;
    style.visuals.window_fill = SURFACE;
    style.visuals.extreme_bg_color = SURFACE2;
    style.visuals.faint_bg_color = SURFACE2;
    style.visuals.hyperlink_color = ACCENT;
    style.visuals.selection.bg_fill = Color32::from_rgb(191, 219, 254);
    style.visuals.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    style.visuals.widgets.noninteractive.bg_fill = SURFACE;
    style.visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, MUTED);
    style.visuals.widgets.noninteractive.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.inactive.bg_fill = SURFACE;
    style.visuals.widgets.inactive.weak_bg_fill = SURFACE2;
    style.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0_f32, BORDER);
    style.visuals.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, TEXT);
    style.visuals.widgets.inactive.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.hovered.bg_fill = ACCENT_DIM;
    style.visuals.widgets.hovered.weak_bg_fill = ACCENT_DIM;
    style.visuals.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT);
    style.visuals.widgets.hovered.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.active.bg_fill = Color32::from_rgb(219, 234, 254);
    style.visuals.widgets.active.corner_radius = CornerRadius::same(8);
    style.visuals.widgets.open.corner_radius = CornerRadius::same(8);
    style.visuals.window_corner_radius = CornerRadius::same(14);
    style.visuals.menu_corner_radius = CornerRadius::same(10);
    style.visuals.window_stroke = Stroke::new(1.0_f32, BORDER);
    style.visuals.window_shadow = Shadow::NONE;
    // 不画滚动条：egui 的条会因为裁剪被挪到内容上面，挡住「复制」等按钮。
    // 鼠标滚轮和拖动仍可滚动。
    style.spacing.scroll = egui::style::ScrollStyle::solid();
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.button_padding = Vec2::new(12.0, 7.0);
    style.spacing.indent = 12.0;
    style.text_styles.insert(
        egui::TextStyle::Heading,
        FontId::new(22.0, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Body,
        FontId::new(14.5, FontFamily::Proportional),
    );
    style.text_styles.insert(
        egui::TextStyle::Button,
        FontId::new(14.5, FontFamily::Proportional),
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

fn header(ui: &mut Ui, running: bool, role: Role) {
    ui.horizontal(|ui| {
        draw_mark(ui);
        ui.add_space(10.0);
        ui.vertical(|ui| {
            ui.add_space(2.0);
            ui.label(egui::RichText::new("SKM").size(20.0).strong().color(TEXT));
            ui.label(
                egui::RichText::new("一套键鼠，两台电脑")
                    .size(12.5)
                    .color(MUTED),
            );
        });
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let (label, fill, fg, dot) = if running {
                ("运行中", SUCCESS_DIM, SUCCESS, SUCCESS)
            } else {
                ("未连接", SURFACE2, MUTED, MUTED)
            };
            Frame::new()
                .fill(fill)
                .corner_radius(CornerRadius::same(20))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        status_dot(ui, dot);
                        ui.label(
                            egui::RichText::new(label).size(12.5).color(fg).strong(),
                        );
                    });
                });
            ui.add_space(8.0);
            let role_l = match role {
                Role::Host => "主机",
                Role::Client => "客户端",
            };
            ui.label(egui::RichText::new(role_l).size(12.5).color(MUTED));
        });
    });
}

fn draw_mark(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(36.0), Sense::hover());
    let p = ui.painter();
    p.rect(
        Rect::from_min_size(rect.min + Vec2::new(2.0, 6.0), Vec2::new(20.0, 14.0)),
        CornerRadius::same(3),
        Color32::from_rgb(42, 64, 130),
        Stroke::new(1.0_f32, ACCENT),
        StrokeKind::Inside,
    );
    p.rect(
        Rect::from_min_size(rect.min + Vec2::new(12.0, 14.0), Vec2::new(20.0, 14.0)),
        CornerRadius::same(3),
        ACCENT,
        Stroke::NONE,
        StrokeKind::Inside,
    );
}

fn section_label(ui: &mut Ui, text: &str) {
    ui.label(
        egui::RichText::new(text)
            .size(11.5)
            .color(MUTED)
            .strong(),
    );
}

fn role_picker(ui: &mut Ui, settings: &mut Settings, running: bool) {
    ui.add_enabled_ui(!running, |ui| {
        ui.horizontal_wrapped(|ui| {
            if compact_choice(ui, "主机 · 键鼠插在这台", settings.role == Role::Host).clicked()
            {
                settings.apply_role_defaults(Role::Host);
            }
            ui.add_space(8.0);
            if compact_choice(ui, "客户端 · 被控制", settings.role == Role::Client).clicked()
            {
                settings.apply_role_defaults(Role::Client);
            }
        });
    });
}

fn layout_picker(ui: &mut Ui, settings: &mut Settings) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(12))
        .show(ui, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (edge, name) in [
                    (OtherEdge::Left, "左边"),
                    (OtherEdge::Right, "右边"),
                    (OtherEdge::Top, "上边"),
                    (OtherEdge::Bottom, "下边"),
                ] {
                    if compact_choice(ui, name, settings.other_edge == edge).clicked() {
                        settings.other_edge = edge;
                    }
                    ui.add_space(6.0);
                }
            });
            ui.add_space(8.0);
            ui.label(
                egui::RichText::new(format!(
                    "鼠标从本机{}推出去，进入「{}」",
                    settings.other_edge.label(),
                    settings.other_name
                ))
                .size(13.0)
                .color(MUTED),
            );
        });
}

fn compact_choice(ui: &mut Ui, text: &str, selected: bool) -> egui::Response {
    let fill = if selected { ACCENT_DIM } else { SURFACE2 };
    let stroke = Stroke::new(1.0_f32, if selected { ACCENT } else { BORDER });
    let fg = if selected { ACCENT } else { TEXT };
    Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(12, 7))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(13.5).color(fg));
        })
        .response
        .interact(Sense::click())
}

fn ip_row(ui: &mut Ui, addr: &LanAddress) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::symmetric(12, 8))
        .show(ui, |ui| {
            // 一律用 label 直接排，不要嵌套 with_layout：被嵌套的布局会去分配
            // available_width / available_height，在滚动区里那就是「剩下的全部
            // 空间」，于是第一行把整块区域吃光。label 只占自身内容的大小。
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(&addr.ip)
                        .size(15.0)
                        .family(FontFamily::Monospace)
                        .color(TEXT),
                );
                ui.add_space(8.0);
                // 网卡名是用户区分真实网络与虚拟网卡的唯一线索。
                ui.label(
                    egui::RichText::new(&addr.interface)
                        .size(12.0)
                        .color(MUTED),
                );
                // 右对齐只包住按钮本身，高度由按钮决定。
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if small_button(ui, "复制").clicked() {
                        ui.ctx().copy_text(addr.ip.clone());
                        crate::logbuf::note(&format!("已复制地址 {}", addr.ip));
                    }
                });
            });
        });
}

fn framed_field(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    Frame::new()
        .fill(SURFACE)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::symmetric(12, 10))
        .show(ui, add);
}

fn labeled_edit(ui: &mut Ui, label: &str, value: &mut String) {
    ui.label(egui::RichText::new(label).size(12.5).color(MUTED));
    ui.add_space(4.0);
    framed_field(ui, |ui| {
        ui.add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY));
    });
}

fn toggle_chip(ui: &mut Ui, on: &mut bool, label: &str) {
    let fill = if *on { ACCENT_DIM } else { SURFACE };
    let stroke = Stroke::new(1.0_f32, if *on { ACCENT } else { BORDER });
    let fg = if *on { ACCENT } else { MUTED };
    let response = Frame::new()
        .fill(fill)
        .stroke(stroke)
        .corner_radius(CornerRadius::same(20))
        .inner_margin(Margin::symmetric(12, 6))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(label).size(12.5).color(fg));
        })
        .response
        .interact(Sense::click());
    if response.clicked() {
        *on = !*on;
    }
}

fn alert(ui: &mut Ui, fg: Color32, bg: Color32, text: &str) {
    Frame::new()
        .fill(bg)
        .corner_radius(CornerRadius::same(10))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(13.0).color(fg));
        });
}

fn log_panel(ui: &mut Ui) {
    let log = crate::logbuf::snapshot();
    let height = ui.available_height().max(72.0);
    Frame::new()
        .fill(SURFACE2)
        .stroke(Stroke::new(1.0_f32, BORDER))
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
                                "等待开始…".into()
                            } else {
                                log
                            })
                            .size(13.0)
                            .color(TEXT)
                            .family(FontFamily::Proportional),
                        )
                        .wrap(),
                    );
                });
        });
}

/// 主按钮。宽度由调用方给出。
///
/// 不用 `available_width`：那是「本行剩余全部宽度」，两个按钮并排时先画的会把
/// 后面的挤没，文字被裁掉。
fn primary_button(ui: &mut Ui, text: &str, enabled: bool, width: f32) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(width, 46.0), sense);
    let hovered = enabled && response.hovered();
    let fill = if !enabled {
        SURFACE2
    } else if hovered {
        Color32::from_rgb(29, 78, 216)
    } else {
        ACCENT
    };
    let fg = if enabled { ON_ACCENT } else { MUTED };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(12), fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(16.0, FontFamily::Proportional),
        fg,
    );
    if enabled && hovered {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response
}

/// 次要按钮。宽度由调用方给出，理由同 [`primary_button`]。
fn outline_button(ui: &mut Ui, text: &str, enabled: bool, width: f32) -> egui::Response {
    let sense = if enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, mut response) = ui.allocate_exact_size(Vec2::new(width, 46.0), sense);
    let hovered = enabled && response.hovered();
    let fill = if hovered { ACCENT_DIM } else { SURFACE };
    let stroke = Stroke::new(1.0_f32, if enabled { ACCENT } else { BORDER });
    let fg = if enabled { ACCENT } else { MUTED };
    ui.painter()
        .rect(rect, CornerRadius::same(12), fill, stroke, StrokeKind::Inside);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(16.0, FontFamily::Proportional),
        fg,
    );
    if enabled && hovered {
        response = response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
    response
}

fn small_button(ui: &mut Ui, text: &str) -> egui::Response {
    Frame::new()
        .fill(SURFACE2)
        .stroke(Stroke::new(1.0_f32, BORDER))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 5))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).size(12.5).color(TEXT));
        })
        .response
        .interact(Sense::click())
}

fn ghost_link(ui: &mut Ui, text: &str) -> egui::Response {
    ui.add(egui::Button::new(egui::RichText::new(text).size(12.5).color(MUTED)).frame(false))
}

fn confirm_button(ui: &mut Ui, text: &str, width: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::click());
    let fill = if response.hovered() {
        Color32::from_rgb(29, 78, 216)
    } else {
        ACCENT
    };
    ui.painter()
        .rect_filled(rect, CornerRadius::same(10), fill);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(15.0, FontFamily::Proportional),
        ON_ACCENT,
    );
    response
}

fn danger_button(ui: &mut Ui, text: &str, width: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 40.0), Sense::click());
    ui.painter().rect(
        rect,
        CornerRadius::same(10),
        SURFACE2,
        Stroke::new(1.0_f32, DANGER),
        StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        text,
        FontId::new(15.0, FontFamily::Proportional),
        DANGER,
    );
    response
}

fn status_dot(ui: &mut Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(8.0), Sense::hover());
    ui.painter()
        .circle_filled(rect.center(), 4.0, color);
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
    /// 网卡的名称。列出来是为了让用户认出哪个是自己真正在用的网络 ——
    /// 单看 IP 分不出「以太网」和 VPN 虚拟网卡。
    interface: String,
    ip: String,
}

/// 列出本机所有可用于局域网连接的 IPv4 地址。
///
/// 不能只取一个：早先的做法是用 UDP 连一个外网地址、回读本地端点，那拿到的是
/// *路由表选中* 的网卡。装了 VPN 或虚拟机时，被选中的往往是虚拟网卡，填到对面
/// 机器上根本连不通。真实网卡是哪张只有用户知道，所以全列出来由他挑。
fn list_lan_addresses() -> Vec<LanAddress> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        return Vec::new();
    };

    let mut out: Vec<LanAddress> = interfaces
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.addr {
            // 只要 IPv4：配对流程与手册都以 IPv4 表述，混入 IPv6 只会让人困惑。
            if_addrs::IfAddr::V4(v4) => Some(LanAddress {
                interface: i.name,
                ip: v4.ip.to_string(),
            }),
            if_addrs::IfAddr::V6(_) => None,
        })
        // 169.254.x.x 是 DHCP 失败后自动分配的，永远连不通。
        .filter(|a| !a.ip.starts_with("169.254."))
        .collect();

    out.sort_by(|a, b| {
        lan_rank(&a.ip)
            .cmp(&lan_rank(&b.ip))
            .then_with(|| a.ip.cmp(&b.ip))
    });
    out
}

/// 排序权重，越小越可能是用户真正的局域网地址。
///
/// 只是把最可能的排在最前，不做过滤：三个网段都是合法的私有地址，
/// 猜错而把正确的那个藏起来，比多列一行糟糕得多。
fn lan_rank(ip: &str) -> u8 {
    if ip.starts_with("192.168.") {
        0 // 家庭与办公路由器的默认网段
    } else if ip.starts_with("10.") {
        1 // 企业网，也常见于 VPN
    } else {
        2 // 172.16-31 多被 Docker、WSL 与虚拟网卡占用
    }
}

/// 系统记录输入权限时所针对的对象。
///
/// macOS 按「启动这个进程的东西」授予辅助功能与输入监控：双击 .app 时是这个
/// app 自身，直接运行裸二进制时则是终端。提示错了，用户会把权限授到一个不生效
/// 的对象上，然后看到程序毫无反应却找不到原因。
fn permission_subject() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        let bundled = std::env::current_exe()
            .map(|p| p.to_string_lossy().contains(".app/Contents/MacOS/"))
            .unwrap_or(false);
        if bundled {
            "SKM"
        } else {
            "终端（或 iTerm）"
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        "本程序"
    }
}

/// 图标的原始 RGBA 像素，窗口与托盘共用同一份。
fn icon_rgba() -> Option<(Vec<u8>, u32, u32)> {
    let bytes = include_bytes!("../../../assets/icon.png");
    let img = image::load_from_memory(bytes).ok()?.to_rgba8();
    let (w, h) = img.dimensions();
    Some((img.into_raw(), w, h))
}

/// 窗口左上角与任务栏显示的图标。
///
/// 与编译进可执行文件的那份是两回事：资源里的图标决定文件在资源管理器中的样子，
/// 这一份决定窗口运行起来的样子，两者都要给。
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
    let show = MenuItem::new("显示窗口", true, None);
    let quit = MenuItem::new("退出", true, None);
    menu.append(&show).ok()?;
    menu.append(&PredefinedMenuItem::separator()).ok()?;
    menu.append(&quit).ok()?;

    let show_id = show.id().clone();
    let quit_id = quit.id().clone();

    let icon = tray_icon::TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_menu_on_left_click(false)
        .with_tooltip("SKM 共享键鼠")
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
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\msyh.ttf",
        r"C:\Windows\Fonts\simkai.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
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
        // 192.168 是家用与办公路由器的默认网段，最可能是用户真正在用的那个；
        // 172.16-31 常被 Docker、WSL 与 VPN 占用，排在最后。
        assert!(lan_rank("192.168.1.5") < lan_rank("10.0.0.5"));
        assert!(lan_rank("10.0.0.5") < lan_rank("172.18.0.1"));
    }

    #[test]
    fn enumeration_reports_this_machine() {
        let addrs = list_lan_addresses();
        for a in &addrs {
            println!("  {:<16} {}", a.ip, a.interface);
        }

        // 回环与 DHCP 失败地址都不该出现，它们对连接毫无用处。
        for a in &addrs {
            assert!(!a.ip.starts_with("127."), "回环地址不应出现: {}", a.ip);
            assert!(!a.ip.starts_with("169.254."), "自动分配地址不应出现: {}", a.ip);
            assert!(!a.interface.is_empty(), "网卡名不应为空");
        }
    }
}
