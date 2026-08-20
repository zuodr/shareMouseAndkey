# skm — 跨机器共享键鼠与剪贴板

一套键鼠控制多台机器，指针推到屏幕边缘即穿梭。剪贴板双向自动同步，含文本 / HTML / RTF / 图片 / 文件。
链路为 TLS 双向认证 + 证书指纹固定。支持 Windows 与 macOS。

## 构建

```bash
cargo build --release          # 产物 target/release/skm-app
```

macOS 需先装 Xcode 命令行工具：`xcode-select --install`

## 首次配对

两端都加 `--pair`，各自会显示同一个 6 位配对码，核对一致后输入 `y`。
配对码由双方证书共同推导，不一致即说明链路被第三方中转，必须拒绝。

```bash
# A 机（键鼠所在，mac 是 B 机的屏幕名，位于右侧）
skm-app server --name win --right mac --pair

# B 机
skm-app client --name mac --connect 192.168.1.10 --pair
```

## 日常使用

配对后去掉 `--pair` 即可，未配对的机器一律拒绝连接。

```bash
skm-app server --name win --right mac
skm-app client --name mac --connect 192.168.1.10
```

常用参数：

| 参数 | 说明 |
|---|---|
| `--left/--right/--top/--bottom` | 该边缘通向哪块屏幕 |
| `--edge-resistance` | 穿梭所需的持续推动像素，默认 24 |
| `--no-modifier-swap` | 关闭 Ctrl ↔ Command 自动换位 |
| `--download-dir` | 接收文件的存放目录 |
| `-v` / `-vv` | 提高日志详细度 |

配对管理：`skm-app peers` 查看已配对机器，`skm-app unpair <name>` 移除。

## macOS 权限

首次运行前需在「系统设置 → 隐私与安全性」中授权，**两项都要**，改完需重启程序：

- 辅助功能（Accessibility）
- 输入监控（Input Monitoring）

未授权时程序会直接报错退出，不会静默失效。

## 已知边界

- UAC 提权窗口、锁屏界面、Ctrl+Alt+Del 无法注入 —— 系统安全边界，任何同类软件都一样
- Windows 上要控制管理员权限的窗口，需以管理员身份运行
- 文件在收到剪贴板通知后即后台拉取，大文件夹需等待传输完成才能粘贴

## 配置文件位置

- Windows：`%APPDATA%\skm\`
- macOS：`~/Library/Application Support/skm/`

内含机器证书（`machine-cert.der` / `machine-key.der`）与配对记录（`peers.toml`）。
私钥泄露等同于机器身份被冒用，勿外传。
