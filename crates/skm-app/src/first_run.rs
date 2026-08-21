//! 首次运行时的安置引导（仅 macOS）。
//!
//! 从下载目录或磁盘映像里直接运行的 app 有两个实际问题：一是每次系统更新或重新
//! 编译后，「辅助功能」「输入监控」的授权会因为路径变化而失效；二是用户往往把
//! 磁盘映像弹出后就找不到程序了。所以在首次运行时主动问一句，是否搬进
//! 「应用程序」文件夹 —— Chrome、VS Code 等都是这个做法。

#[cfg(target_os = "macos")]
pub use macos::offer_move_to_applications;

/// 非 macOS 平台无需安置引导。
#[cfg(not(target_os = "macos"))]
pub fn offer_move_to_applications() {}

#[cfg(target_os = "macos")]
mod macos {
    use std::path::{Path, PathBuf};
    use std::process::Command;

    const APPLICATIONS: &str = "/Applications";

    /// 记录用户已经拒绝过的标记文件名。
    ///
    /// 没有它的话，每次启动都会再问一遍，很快就从提醒变成骚扰。
    const DECLINED_MARKER: &str = "move-to-applications-declined";

    /// 若本程序不在「应用程序」文件夹中，询问是否搬过去。
    ///
    /// 必须在窗口创建之前调用：搬动的是自身所在的目录，移动完要重新启动，
    /// 界面已经起来的话会白闪一下。
    pub fn offer_move_to_applications() {
        let Some(bundle) = current_bundle() else {
            // 不是 .app 形态（例如从 cargo 直接运行的裸二进制），没什么可搬的。
            return;
        };
        if bundle.starts_with(APPLICATIONS) {
            return;
        }
        if declined_marker().exists() {
            return;
        }

        let target = PathBuf::from(APPLICATIONS).join(
            bundle
                .file_name()
                .map(|n| n.to_os_string())
                .unwrap_or_else(|| "SKM.app".into()),
        );

        // 目标已存在时不去覆盖：那多半是另一份安装，静默替换掉别人的程序是很
        // 糟糕的行为，交给用户自己处理。
        if target.exists() {
            return;
        }

        match ask(&bundle) {
            Answer::Move => match move_bundle(&bundle, &target) {
                Ok(()) => relaunch(&target),
                Err(e) => {
                    // 常见于程序被放在只读的磁盘映像里，或没有写入权限。
                    report(&format!("移动失败：{e}。可以手动把 SKM 拖进「应用程序」。"));
                }
            },
            Answer::Later => {
                let _ = std::fs::write(declined_marker(), b"1");
            }
            Answer::Dismissed => {}
        }
    }

    enum Answer {
        Move,
        Later,
        /// 对话框没能显示，或用户直接关掉了它。
        Dismissed,
    }

    /// 当前可执行文件所属的 .app 目录。
    fn current_bundle() -> Option<PathBuf> {
        let exe = std::env::current_exe().ok()?;
        let text = exe.to_string_lossy();
        // 形如 /path/SKM.app/Contents/MacOS/SKM
        let idx = text.find(".app/Contents/MacOS/")?;
        Some(PathBuf::from(&text[..idx + ".app".len()]))
    }

    fn declined_marker() -> PathBuf {
        crate::config::config_dir().join(DECLINED_MARKER)
    }

    /// 用系统原生对话框询问。
    ///
    /// 走 osascript 而不是 NSAlert：这一步发生在 NSApplication 就绪之前，此时
    /// 直接弹 NSAlert 会得到一个没有焦点、甚至根本不显示的窗口。
    fn ask(bundle: &Path) -> Answer {
        let script = format!(
            r#"display dialog "要把 SKM 移到「应用程序」文件夹吗？

放在那里可以随时从启动台打开，也能避免每次更新后重新授予「辅助功能」和「输入监控」权限。

当前位置：{}" buttons {{"以后再说", "移到应用程序"}} default button 2 with title "SKM" with icon note"#,
            bundle.display()
        );

        let output = Command::new("/usr/bin/osascript")
            .arg("-e")
            .arg(&script)
            .output();

        match output {
            Ok(out) if out.status.success() => {
                let reply = String::from_utf8_lossy(&out.stdout);
                if reply.contains("移到应用程序") {
                    Answer::Move
                } else {
                    Answer::Later
                }
            }
            // 用户按下 Esc 或点了关闭，osascript 以非零状态退出。
            _ => Answer::Dismissed,
        }
    }

    fn move_bundle(from: &Path, to: &Path) -> std::io::Result<()> {
        // 用 /bin/mv 而不是 std::fs::rename：跨卷移动（磁盘映像 → 本地硬盘）
        // rename 会失败，mv 会自动退化成复制加删除。
        let status = Command::new("/bin/mv").arg(from).arg(to).status()?;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("mv 返回 {status}")))
        }
    }

    /// 启动搬好的那一份，然后退出自己。
    fn relaunch(target: &Path) -> ! {
        let _ = Command::new("/usr/bin/open").arg(target).spawn();
        std::process::exit(0);
    }

    fn report(message: &str) {
        let script = format!(
            r#"display dialog "{}" buttons {{"知道了"}} default button 1 with title "SKM""#,
            message.replace('"', "'")
        );
        let _ = Command::new("/usr/bin/osascript").arg("-e").arg(script).status();
    }
}
