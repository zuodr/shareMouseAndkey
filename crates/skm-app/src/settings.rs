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
        toml::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = std::fs::create_dir_all(config_dir());
        if let Ok(text) = toml::to_string_pretty(self) {
            let _ = std::fs::write(path(), text);
        }
    }

    pub fn apply_role_defaults(&mut self, role: Role) {
        let is_stock = matches!(
            (self.name.as_str(), self.other_name.as_str()),
            ("win", "mac") | ("mac", "win")
        );
        self.role = role;
        if is_stock {
            match role {
                Role::Host => {
                    self.name = "win".into();
                    self.other_name = "mac".into();
                }
                Role::Client => {
                    self.name = "mac".into();
                    self.other_name = "win".into();
                }
            }
        }
    }
}
