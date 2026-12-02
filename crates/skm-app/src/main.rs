//! Shared keyboard and mouse. Double-click for the window; subcommands stay on the CLI.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod client;
mod first_run;
mod clipboard_sync;
mod config;
mod gui;
mod instance;
mod live;
mod logbuf;
mod pairing;
mod reset;
mod server;
mod session;
mod settings;
mod stop;
mod transfer;

use clap::{Parser, Subcommand};
use skm_core::screen::Edge;
use std::net::SocketAddr;

/// Default port. Chosen to sit alongside the conventional KVM-software range without
/// colliding with an installed Synergy or Barrier on the same machine.
const DEFAULT_PORT: u16 = 24810;

#[derive(Parser)]
#[command(
    name = "skm",
    version,
    about = "Share one keyboard and mouse across machines",
    after_help = "不带子命令时打开图形界面。"
)]
struct Cli {
    /// Increase log detail; repeat for more.
    #[arg(short, long, action = clap::ArgAction::Count, global = true)]
    verbose: u8,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Run on the machine whose keyboard and mouse are being shared.
    Server(ServerArgs),
    /// Run on a machine that receives input from the server.
    Client(ClientArgs),
    /// List the machines this one has paired with.
    Peers,
    /// Forget a pairing, so the machine must pair again before reconnecting.
    Unpair {
        /// Screen name of the machine to forget.
        name: String,
    },
    /// 诊断：在本机直接合成一次 Ctrl+方向键（仅 macOS）。
    ///
    /// 用来区分「注入配方不对」和「转发链路不通」：本地能切换空间，说明配方正确，
    /// 问题在主机→客户端的转发；不能，说明事件构造本身有问题。
    #[command(hide = true)]
    DiagHotkey {
        /// 方向：left / right / up / down。
        #[arg(long, default_value = "left")]
        arrow: String,
        /// 合成事件是否带 Fn(SecondaryFn) 标志。
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        with_fn: bool,
        /// 每个按键事件之间的间隔（毫秒）。
        #[arg(long, default_value_t = 30)]
        delay_ms: u64,
    },
}

#[derive(Parser)]
struct ServerArgs {
    /// Name identifying this machine's screen.
    #[arg(long, default_value = "server")]
    name: String,

    /// Address to listen on.
    #[arg(long, default_value_t = SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)))]
    listen: SocketAddr,

    /// Screen reached by pushing off the right edge.
    #[arg(long, value_name = "SCREEN")]
    right: Option<String>,

    /// Screen reached by pushing off the left edge.
    #[arg(long, value_name = "SCREEN")]
    left: Option<String>,

    /// Screen reached by pushing off the top edge.
    #[arg(long, value_name = "SCREEN")]
    top: Option<String>,

    /// Screen reached by pushing off the bottom edge.
    #[arg(long, value_name = "SCREEN")]
    bottom: Option<String>,

    /// Pixels of sustained push needed before the pointer crosses to another screen.
    #[arg(long, default_value_t = skm_core::fsm::DEFAULT_EDGE_RESISTANCE)]
    edge_resistance: i32,

    /// Do not translate Ctrl and Command between Windows and macOS.
    #[arg(long)]
    no_modifier_swap: bool,

    /// Allow a new machine to pair. Required the first time two machines connect.
    #[arg(long)]
    pair: bool,
}

impl ServerArgs {
    /// The configured edges, paired with the screen each one leads to.
    fn links(&self) -> Vec<(Edge, String)> {
        [
            (Edge::Right, &self.right),
            (Edge::Left, &self.left),
            (Edge::Top, &self.top),
            (Edge::Bottom, &self.bottom),
        ]
        .into_iter()
        .filter_map(|(edge, name)| name.as_ref().map(|n| (edge, n.clone())))
        .collect()
    }
}

#[derive(Parser)]
struct ClientArgs {
    /// Name identifying this machine's screen. Must match the name the server links to.
    #[arg(long, default_value = "client")]
    name: String,

    /// Address of the server, as `host` or `host:port`.
    #[arg(long, value_name = "HOST[:PORT]")]
    connect: String,

    /// Directory for files received through the clipboard.
    #[arg(long)]
    download_dir: Option<std::path::PathBuf>,

    /// Allow pairing with a server this machine has not connected to before.
    #[arg(long)]
    pair: bool,
}

fn main() -> anyhow::Result<()> {
    if std::env::args_os().len() > 1 {
        #[cfg(windows)]
        attach_parent_console();
    }

    let cli = Cli::parse();
    init_logging(cli.verbose);

    match cli.command {
        None => {
            // 必须在建窗口之前：搬的是自身所在目录，搬完要重启。
            first_run::offer_move_to_applications();
            return gui::run();
        }
        Some(Command::Peers) => return list_peers(),
        Some(Command::Unpair { name }) => return unpair(&name),
        Some(Command::Server(_) | Command::Client(_) | Command::DiagHotkey { .. }) => {}
    }

    if !skm_platform::has_input_permission() {
        anyhow::bail!(
            "input permission has not been granted.\n\
             On macOS, enable this app under System Settings > Privacy & Security >\n\
             Accessibility, and again under Input Monitoring, then restart it."
        );
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    match cli.command {
        Some(Command::Server(args)) => runtime.block_on(server::run(args)),
        Some(Command::Client(args)) => runtime.block_on(client::run(args)),
        Some(Command::DiagHotkey {
            arrow,
            with_fn,
            delay_ms,
        }) => {
            skm_platform::diag_post_ctrl_arrow(&arrow, with_fn, delay_ms)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            println!("posted Ctrl+{arrow} with_fn={with_fn} delay={delay_ms}ms");
            Ok(())
        }
        None | Some(Command::Peers | Command::Unpair { .. }) => unreachable!(),
    }
}

fn list_peers() -> anyhow::Result<()> {
    let dir = config::config_dir();
    let store = config::PeerStore::load(&dir)?;

    let names: Vec<&str> = store.names().collect();
    if names.is_empty() {
        println!("尚未与任何机器配对。首次连接时两端勾选「允许新设备配对」。");
        return Ok(());
    }

    println!("已配对的机器（{}）：", dir.display());
    for name in names {
        let fingerprint = store
            .get(name)
            .map(|f| f.to_display_groups())
            .unwrap_or_else(|| "<无法解析>".into());
        println!("  {name:<16} {fingerprint}");
    }
    Ok(())
}

fn unpair(name: &str) -> anyhow::Result<()> {
    let dir = config::config_dir();
    let mut store = config::PeerStore::load(&dir)?;

    if !store.is_paired(name) {
        println!("'{name}' 本来就没有配对，无需处理。");
        return Ok(());
    }
    store.forget(name)?;
    println!("已移除与 '{name}' 的配对，下次连接需要重新配对。");
    Ok(())
}

fn init_logging(verbosity: u8) {
    let level = match verbosity {
        0 => crate::live::LogLevel::Normal,
        _ => crate::live::LogLevel::Verbose,
    };
    // 命令行的 -v 也要让「详细档专属」的面板提示生效，否则它们只在图形界面
    // 里改过档之后才会出现。
    crate::live::record_log_level(level);

    let directive = match verbosity {
        0 => crate::live::LogLevel::Normal.filter(),
        1 => crate::live::LogLevel::Verbose.filter(),
        _ => "trace",
    };
    crate::logbuf::init(
        tracing_subscriber::EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| directive.into()),
    );
}

/// Appends the default port when the user gave only a host.
pub fn resolve_address(input: &str) -> anyhow::Result<String> {
    if input.contains(':') && !input.ends_with(']') {
        Ok(input.to_string())
    } else {
        Ok(format!("{input}:{DEFAULT_PORT}"))
    }
}

#[cfg(windows)]
mod winconsole {
    #[link(name = "kernel32")]
    extern "system" {
        pub fn AttachConsole(dw_process_id: u32) -> i32;
    }
}

#[cfg(windows)]
fn attach_parent_console() {
    const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
    unsafe {
        winconsole::AttachConsole(ATTACH_PARENT_PROCESS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_host_gains_the_default_port() {
        assert_eq!(
            resolve_address("192.168.1.10").unwrap(),
            format!("192.168.1.10:{DEFAULT_PORT}")
        );
    }

    #[test]
    fn an_explicit_port_is_preserved() {
        assert_eq!(resolve_address("10.0.0.5:9999").unwrap(), "10.0.0.5:9999");
    }

    #[test]
    fn links_collect_only_configured_edges() {
        let args = ServerArgs {
            name: "win".into(),
            listen: SocketAddr::from(([0, 0, 0, 0], DEFAULT_PORT)),
            right: Some("mac".into()),
            left: None,
            top: None,
            bottom: Some("linux".into()),
            edge_resistance: 24,
            no_modifier_swap: false,
            pair: false,
        };
        let links = args.links();
        assert_eq!(links.len(), 2);
        assert!(links.contains(&(Edge::Right, "mac".to_string())));
        assert!(links.contains(&(Edge::Bottom, "linux".to_string())));
    }
}
