//! On-disk state: this machine's certificate and the peers it has paired with.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use skm_net::Fingerprint;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Per-user configuration directory.
///
/// Deliberately not a system-wide location: the private key belongs to one user, and a
/// shared directory would let other accounts on the machine impersonate them.
pub fn config_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("skm")
    }
    #[cfg(target_os = "macos")]
    {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
            .join("Library/Application Support/skm")
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(std::env::temp_dir)
            .join("skm")
    }
}

/// Fingerprints of machines this one has paired with, keyed by screen name.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PeerStore {
    #[serde(default)]
    peers: BTreeMap<String, String>,

    #[serde(skip)]
    path: PathBuf,
}

impl PeerStore {
    pub fn load(dir: &Path) -> Result<Self> {
        let path = dir.join("peers.toml");
        if !path.exists() {
            return Ok(Self {
                peers: BTreeMap::new(),
                path,
            });
        }

        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        let mut store: Self = toml::from_str(&text)
            .with_context(|| format!("parsing {}", path.display()))?;
        store.path = path;
        Ok(store)
    }

    /// The fingerprint paired with `name`, if any.
    pub fn get(&self, name: &str) -> Option<Fingerprint> {
        self.peers.get(name).and_then(|hex| Fingerprint::from_hex(hex))
    }

    pub fn is_paired(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// Records a pairing and writes it to disk immediately.
    ///
    /// Persisted at once rather than on shutdown: a crash between pairing and exit would
    /// otherwise force the user through the whole confirmation dance again.
    pub fn pair(&mut self, name: &str, fingerprint: &Fingerprint) -> Result<()> {
        self.peers
            .insert(name.to_string(), fingerprint.to_hex());
        self.save()
    }

    pub fn forget(&mut self, name: &str) -> Result<()> {
        self.peers.remove(name);
        self.save()
    }

    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.peers.keys().map(String::as_str)
    }

    /// Every paired fingerprint.
    ///
    /// A server needs the whole set at TLS time because the connecting machine's name is
    /// not known until the application handshake that follows.
    pub fn fingerprints(&self) -> Vec<Fingerprint> {
        self.peers
            .values()
            .filter_map(|hex| Fingerprint::from_hex(hex))
            .collect()
    }

    fn save(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self).context("serialising peer store")?;
        std::fs::write(&self.path, text)
            .with_context(|| format!("writing {}", self.path.display()))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn sample_fingerprint(seed: u8) -> Fingerprint {
        Fingerprint::from_bytes([seed; 32])
    }

    #[test]
    fn an_absent_store_starts_empty() {
        let dir = scratch("skm_peers_absent");
        let store = PeerStore::load(&dir).unwrap();
        assert!(!store.is_paired("anyone"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_pairing_survives_a_reload() {
        let dir = scratch("skm_peers_persist");
        let fp = sample_fingerprint(7);

        let mut store = PeerStore::load(&dir).unwrap();
        store.pair("mac", &fp).unwrap();

        let reloaded = PeerStore::load(&dir).unwrap();
        assert_eq!(reloaded.get("mac"), Some(fp));
        assert!(reloaded.is_paired("mac"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn forgetting_removes_the_pairing() {
        let dir = scratch("skm_peers_forget");
        let mut store = PeerStore::load(&dir).unwrap();
        store.pair("mac", &sample_fingerprint(1)).unwrap();
        store.forget("mac").unwrap();

        assert!(!PeerStore::load(&dir).unwrap().is_paired("mac"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn several_peers_coexist() {
        let dir = scratch("skm_peers_many");
        let mut store = PeerStore::load(&dir).unwrap();
        store.pair("mac", &sample_fingerprint(1)).unwrap();
        store.pair("linux", &sample_fingerprint(2)).unwrap();

        let reloaded = PeerStore::load(&dir).unwrap();
        assert_eq!(reloaded.names().count(), 2);
        assert_ne!(reloaded.get("mac"), reloaded.get("linux"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn a_corrupt_fingerprint_is_reported_as_unpaired() {
        let dir = scratch("skm_peers_corrupt");
        std::fs::write(
            dir.join("peers.toml"),
            "[peers]\nmac = \"not-a-valid-fingerprint\"\n",
        )
        .unwrap();

        let store = PeerStore::load(&dir).unwrap();
        // Better to demand re-pairing than to trust an unparseable value.
        assert!(!store.is_paired("mac"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
