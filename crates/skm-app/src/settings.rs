//! Last-used GUI options, persisted next to the pairing store.

use crate::config::{config_dir, PeerStore};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Host,
    Client,
}

impl Default for Role {
    fn default() -> Self {
        if cfg!(target_os = "macos") {
            Role::Client
        } else {
            Role::Host
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OtherEdge {
    Right,
    Left,
    Top,
    Bottom,
}

impl OtherEdge {
    pub fn label(self) -> &'static str {
        match self {
            Self::Right => "右边缘",
            Self::Left => "左边缘",
            Self::Top => "上边缘",
            Self::Bottom => "下边缘",
        }
    }
}

impl Default for OtherEdge {
    fn default() -> Self {
        Self::Right
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemePref {
    System,
    Light,
    Dark,
}

impl Default for ThemePref {
    fn default() -> Self {
        Self::System
    }
}

impl ThemePref {
    pub fn label(self) -> &'static str {
        match self {
            Self::System => "跟随系统",
            Self::Light => "浅色",
            Self::Dark => "深色",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogPref {
    Quiet,
    Normal,
    Verbose,
}

impl Default for LogPref {
    fn default() -> Self {
        Self::Normal
    }
}

impl From<LogPref> for crate::live::LogLevel {
    fn from(value: LogPref) -> Self {
        match value {
            LogPref::Quiet => crate::live::LogLevel::Quiet,
            LogPref::Normal => crate::live::LogLevel::Normal,
            LogPref::Verbose => crate::live::LogLevel::Verbose,
        }
    }
}

impl From<crate::live::LogLevel> for LogPref {
    fn from(value: crate::live::LogLevel) -> Self {
        match value {
            crate::live::LogLevel::Quiet => LogPref::Quiet,
            crate::live::LogLevel::Normal => LogPref::Normal,
            crate::live::LogLevel::Verbose => LogPref::Verbose,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub role: Role,
    pub name: String,
    pub other_name: String,
    pub other_edge: OtherEdge,
    pub host_ip: String,
    pub port: u16,
    pub allow_pair: bool,
    pub auto_start: bool,
    /// When false, copy/paste still syncs text and images, but files stay on this machine.
    /// Can be flipped while sharing is already running.
    #[serde(default)]
    pub share_files: bool,
    #[serde(default)]
    pub theme: ThemePref,
    #[serde(default)]
    pub log_level: LogPref,
}

impl Default for Settings {
    fn default() -> Self {
        let role = Role::default();
        let (name, other_name) = match role {
            Role::Host => ("win".into(), "mac".into()),
            Role::Client => ("mac".into(), "win".into()),
        };
        Self {
            role,
            name,
            other_name,
            other_edge: OtherEdge::Right,
            host_ip: String::new(),
            port: crate::DEFAULT_PORT,
            allow_pair: true,
            auto_start: false,
            share_files: false,
            theme: ThemePref::System,
            log_level: LogPref::Normal,
        }
    }
}

fn path() -> PathBuf {
    config_dir().join("settings.toml")
}

fn has_any_peer() -> bool {
    PeerStore::load(&config_dir())
        .map(|s| s.names().next().is_some())
        .unwrap_or(false)
}

impl Settings {
    pub fn load() -> Self {
        let p = path();
        if !p.exists() {
            let mut s = Self::default();
            s.allow_pair = !has_any_peer();
            return s;
        }
        let Ok(text) = std::fs::read_to_string(&p) else {
            return Self::default();
        };
        let mut s: Self = toml::from_str(&text).unwrap_or_default();
        s.normalize_stock_identity();
        s
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(config_dir());
        if let Ok(text) = toml::to_string_pretty(self) {
            let _ = std::fs::write(path(), text);
        }
    }

    pub fn apply_role_defaults(&mut self, role: Role) {
        self.role = role;
        // Role is who holds the keyboard, not who this computer is. Switching
        // Host↔Client must not rename Windows to "mac" or Mac to "win", or the
        // pairing store (keyed by those names) will no longer match.
        self.normalize_stock_identity();
        self.ensure_distinct_identity();
    }

    /// 两台机器同名时，把「对面」改掉。
    ///
    /// 屏幕名就是通行证上的名字：主机按对面名字找屏幕、按名字核对证书，两端同名
    /// 时对面会被当成自己。两台都是 Mac 时默认名同为 `mac`，刚装好谁都没改过，
    /// 正好撞上 —— 表现是连也连不上，或者连上了鼠标怎么推都过不去。改名本身是
    /// 安全的：证书在首次运行时就按当时的名字签好，以后改名不会再动。
    fn ensure_distinct_identity(&mut self) {
        if self.name != self.other_name {
            return;
        }
        self.other_name = if self.name == "mac" {
            "mac-b".into()
        } else {
            format!("{}-peer", self.name)
        };
    }

    fn is_stock_names(&self) -> bool {
        matches!(
            (self.name.as_str(), self.other_name.as_str()),
            ("win", "mac") | ("mac", "win")
        )
    }

    /// Keep the default `win`/`mac` labels tied to the physical machine.
    fn normalize_stock_identity(&mut self) {
        if !self.is_stock_names() {
            return;
        }
        if cfg!(target_os = "macos") {
            self.name = "mac".into();
            self.other_name = "win".into();
        } else {
            self.name = "win".into();
            self.other_name = "mac".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_role_does_not_swap_stock_machine_names() {
        let mut s = Settings {
            role: Role::Host,
            name: "win".into(),
            other_name: "mac".into(),
            ..Settings::default()
        };
        s.apply_role_defaults(Role::Client);
        if cfg!(target_os = "macos") {
            assert_eq!(s.name, "mac");
            assert_eq!(s.other_name, "win");
        } else {
            assert_eq!(s.name, "win");
            assert_eq!(s.other_name, "mac");
        }
        assert_eq!(s.role, Role::Client);
    }

    #[test]
    fn custom_names_are_left_alone() {
        let mut s = Settings {
            role: Role::Host,
            name: "desk".into(),
            other_name: "laptop".into(),
            ..Settings::default()
        };
        s.apply_role_defaults(Role::Client);
        assert_eq!(s.name, "desk");
        assert_eq!(s.other_name, "laptop");
    }

    #[test]
    fn two_mac_defaults_are_split_apart() {
        let mut s = Settings {
            role: Role::Host,
            name: "mac".into(),
            other_name: "mac".into(),
            ..Settings::default()
        };
        s.apply_role_defaults(Role::Host);
        assert_eq!(s.name, "mac");
        assert_ne!(s.other_name, s.name);
    }

    #[test]
    fn distinct_names_are_not_renamed() {
        let mut s = Settings {
            role: Role::Client,
            name: "mac".into(),
            other_name: "win".into(),
            ..Settings::default()
        };
        s.apply_role_defaults(Role::Client);
        assert_eq!(s.other_name, "win");
    }
}
