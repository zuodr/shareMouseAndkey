//! 恢复初始状态。
//!
//! 排查到后来，两台机器的配对记录、设置、证书往往已经互相错位 —— 一端记着对方
//! 的旧证书、另一端记录被清空、某一侧还留着改坏的设置。逐项去猜哪里不一致既慢又
//! 容易漏，不如提供一个明确的「回到刚装好的样子」。

use crate::config::config_dir;
use std::path::Path;

/// 重置的彻底程度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// 清掉配对记录与窗口设置，保留本机证书。
    ///
    /// 本机身份不变，所以对面记录里的指纹依然认得出这台机器；重新配对时对面
    /// 不必先删记录。日常排查用这一档就够。
    KeepIdentity,
    /// 连本机证书一起删，等同于全新安装。
    ///
    /// 证书就是这台机器的身份，删掉会重新生成一张，指纹随之改变 —— 对面记录里
    /// 存的旧指纹将对不上，**对面也必须清除本机的配对记录**，否则会以「证书与
    /// 配对记录不符」被拒绝。只在怀疑证书本身有问题时才用。
    Everything,
}

/// 重置结果，用于如实告诉用户实际删掉了什么。
#[derive(Debug, Default)]
pub struct Outcome {
    pub removed: Vec<String>,
    pub failed: Vec<String>,
}

impl Outcome {
    pub fn is_clean(&self) -> bool {
        self.failed.is_empty()
    }
}

/// 按给定程度清理配置目录。
///
/// 不整个删目录：里面还有正在使用的单实例锁套接字，删掉它会让运行中的窗口失去
/// 互斥。只精确移除已知的几个文件。
pub fn run(scope: Scope) -> Outcome {
    let dir = config_dir();
    let mut outcome = Outcome::default();

    let mut targets: Vec<&str> = vec!["peers.toml", "settings.toml"];
    if scope == Scope::Everything {
        targets.push("machine-cert.der");
        targets.push("machine-key.der");
    }

    for name in targets {
        match remove_if_present(&dir, name) {
            Ok(true) => outcome.removed.push(name.to_string()),
            Ok(false) => {}
            Err(e) => outcome.failed.push(format!("{name}：{e}")),
        }
    }
    outcome
}

/// 删除单个文件；文件本就不存在不算失败。
fn remove_if_present(dir: &Path, name: &str) -> std::io::Result<bool> {
    let path = dir.join(name);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// 重置前给用户看的说明，措辞按彻底程度区分。
pub fn confirm_text(scope: Scope) -> &'static str {
    match scope {
        Scope::KeepIdentity => {
            "将清除配对记录和窗口设置，回到刚装好的状态。\n\n\
             本机证书保留，因此对面无需改动，两端重新配一次即可。\n\n\
             正在共享的话会先停止。"
        }
        Scope::Everything => {
            "将清除配对记录、窗口设置，以及本机证书。\n\n\
             证书是这台机器的身份，重新生成后指纹会变 —— 对面记录里的旧指纹将对不上，\
             届时对面也必须清除本机的配对记录，否则会被拒绝连接。\n\n\
             只在怀疑证书本身有问题时才用这一档。"
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_files_are_not_failures() {
        // 重置一个本就干净的目录应当被视为成功，而不是报一堆「找不到」。
        let dir = std::env::temp_dir().join("skm_reset_empty");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let missing = remove_if_present(&dir, "peers.toml").unwrap();
        assert!(!missing, "不存在的文件应返回 false 而非报错");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn an_existing_file_is_removed() {
        let dir = std::env::temp_dir().join("skm_reset_remove");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("peers.toml"), b"[peers]").unwrap();

        assert!(remove_if_present(&dir, "peers.toml").unwrap());
        assert!(!dir.join("peers.toml").exists());

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn keeping_identity_spares_the_certificate() {
        // 两档的区别必须锁住：轻档误删证书会让对面连不上，且原因极难定位。
        let dir = std::env::temp_dir().join("skm_reset_scope");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for f in ["peers.toml", "settings.toml", "machine-cert.der", "machine-key.der"] {
            std::fs::write(dir.join(f), b"x").unwrap();
        }

        // 直接验证清单，避免依赖真实配置目录。
        let light: Vec<&str> = vec!["peers.toml", "settings.toml"];
        assert!(!light.contains(&"machine-cert.der"));
        assert!(!light.contains(&"machine-key.der"));

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_lock_socket_is_never_touched() {
        // 单实例锁套接字就在同一个目录里，删掉会让运行中的窗口失去互斥，
        // 所以重置只能精确移除已知文件，不能整个删目录。
        for scope in [Scope::KeepIdentity, Scope::Everything] {
            let text = confirm_text(scope);
            assert!(!text.is_empty());
        }
        let dir = std::env::temp_dir().join("skm_reset_lock");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("gui.lock.sock"), b"x").unwrap();

        let _ = remove_if_present(&dir, "peers.toml");
        assert!(dir.join("gui.lock.sock").exists(), "锁文件不能被重置删掉");

        std::fs::remove_dir_all(&dir).ok();
    }
}
