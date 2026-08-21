# skm — 跨机器共享键鼠与剪贴板

一套键鼠控制多台机器，指针推到屏幕边缘即穿梭。剪贴板双向自动同步，含文本 / HTML / RTF / 图片 / 文件。
链路为 TLS 双向认证 + 证书指纹固定。支持 Windows 与 macOS。

## 启动

双击 `skm-app`（Windows 上也可双击项目里的 `SKM.exe`）。窗口里选主机或客户端，点「开始共享」。

- Windows 默认当主机，窗口会显示本机局域网 IP。
- Mac 默认当客户端，填入 Windows 的 IP。
- 首次连接两端勾选「允许新设备配对」，核对窗口里的配对码后点确认。以后打开再点开始即可。

不带子命令时打开图形界面；`server` / `client` / `peers` / `unpair` 仍可用。

## 构建

```bash
cargo build --release          # 产物 target/release/skm-app
```

macOS 需先装 Xcode 命令行工具：`xcode-select --install`

## macOS 权限

打包成 `SKM.app` 后，授权对象是 **SKM** 本身，不是终端。只开「辅助功能」即可。

打开开关后必须在窗口里点「我已打开开关，重启」。只点 Dock 图标会唤起旧进程，权限不会生效。

若反复提示授权：把「辅助功能」列表里旧的 SKM 删掉，重新拖入现在这份 `SKM.app`。每次重编后请用 `bash make-macos-app.sh` 打包，不要直接双击 `target/release/skm-app`。

## 已知边界

- UAC 提权窗口、锁屏界面、Ctrl+Alt+Del 无法注入 —— 系统安全边界，任何同类软件都一样
- Windows 上要控制管理员权限的窗口，需以管理员身份运行
- 文件在收到剪贴板通知后即后台拉取，大文件夹需等待传输完成才能粘贴

## 配置文件位置

- Windows：`%APPDATA%\skm\`
- macOS：`~/Library/Application Support/skm/`

内含窗口设置（`settings.toml`）、机器证书（`machine-cert.der` / `machine-key.der`）与配对记录（`peers.toml`）。
私钥泄露等同于机器身份被冒用，勿外传。
