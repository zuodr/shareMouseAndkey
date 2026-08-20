# skm 部署与使用手册

Windows 与 macOS 共享一套键鼠，指针推到屏幕边缘即穿梭，剪贴板与文件双向同步。

---

## 0. 角色划分

| 角色 | 说明 | 本文示例 |
|---|---|---|
| **server** | 键盘鼠标物理连接的那台，输入从这里发出 | Windows，屏幕名 `win` |
| **client** | 接收输入的那台 | macOS，屏幕名 `mac` |

剪贴板同步是双向对等的，与角色无关。

---

## 1. Windows 端准备

### 环境
已装好，无需重复：Rust 1.97、MSVC Build Tools 14.44、Windows SDK。

### 编译
```powershell
cd f:\projectData\shareMouseAndkey
cargo build --release
```
产物：`target\release\skm-app.exe`

### 查本机 IP
```powershell
ipconfig
```
找「以太网适配器」或「无线局域网适配器」下的 IPv4 地址，Mac 要用它连接。
本机当前为 **192.168.110.94**。

---

## 2. macOS 端准备

### 传输源码
Windows 桌面上的 `skm-src.tar.gz` 传到 Mac，然后：
```bash
tar -xzf skm-src.tar.gz && cd shareMouseAndkey
```

### 安装工具链
```bash
xcode-select --install                                          # Xcode 命令行工具
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh  # Rust
source "$HOME/.cargo/env"
```

### 编译
```bash
cargo build --release
```
产物：`target/release/skm-app`

### 授权（必做，否则无法运行）

> **授权对象是「终端」，不是 skm-app。**
> 命令行程序继承终端进程的权限，把 skm-app 加进列表不起作用。

**系统设置 → 隐私与安全性**，以下两项都要添加 `终端`（或 iTerm）：

- **辅助功能**（Accessibility）
- **输入监控**（Input Monitoring）

改完 **Cmd+Q 完全退出终端**再重新打开，权限才生效（关窗口不算）。

未授权时程序会带提示直接退出，不会静默失效。

---

## 3. 首次配对

**两端都必须前台运行**（需要键盘确认），**Windows 先启动**。

### ① Windows
```powershell
cd f:\projectData\shareMouseAndkey
.\target\release\skm-app.exe server --name win --right mac --pair -v
```
出现 `server ready` 表示就绪。

### ② macOS
```bash
./target/release/skm-app client --name mac --connect 192.168.110.94 --pair -v
```

### ③ 核对配对码

1. **Windows 终端**先显示配对码（形如 `428-193`），停在等待输入处
2. Windows 敲 `y` 回车
3. **Mac 终端**随后显示配对码
4. **比对两边数字完全一致** → Mac 敲 `y` 回车

> ⚠️ 两边数字不一致，说明连接被第三方中转，必须敲 `n` 中止。
> 该码由双方证书共同推导，中间人无法使两端显示相同数值。

成功后两端打印 `paired and remembered`，配对记录落盘，以后无需重复。

---

## 4. 日常启动

去掉 `--pair` 即可。未配对的机器一律被拒绝。

```powershell
# Windows
.\target\release\skm-app.exe server --name win --right mac
```
```bash
# macOS
./target/release/skm-app client --name mac --connect 192.168.110.94
```

---

## 5. 屏幕方位配置

`--right mac` 的含义是「mac 这块屏幕在我右边」。按实际摆放选择：

| 参数 | Mac 的物理位置 |
|---|---|
| `--right mac` | 在 Windows 右边 |
| `--left mac` | 在 Windows 左边 |
| `--top mac` | 在 Windows 上方 |
| `--bottom mac` | 在 Windows 下方 |

**名字必须对应**，写错会连不上：

```
Windows:  --name win   --right mac
                              └────┐ 两处必须一致
macOS:                 --name mac
```

---

## 6. 常用参数

| 参数 | 作用 | 默认 |
|---|---|---|
| `--edge-resistance <像素>` | 穿梭所需的持续推动量，调大更防误触 | 24 |
| `--no-modifier-swap` | 关闭 Ctrl ↔ Command 自动换位 | 默认开启换位 |
| `--download-dir <路径>` | 接收文件的存放目录 | 系统临时目录 |
| `--listen <地址:端口>` | 服务端监听地址 | `0.0.0.0:24810` |
| `-v` / `-vv` | 提高日志详细度 | 静默 |

配对管理：
```bash
skm-app peers            # 列出已配对机器及其指纹
skm-app unpair mac       # 移除配对，下次需重新配对
```

---

## 7. 功能验证

| 验证项 | 操作 |
|---|---|
| 指针穿梭 | 鼠标推到边缘并**持续顶住**（默认 24 像素），指针跳到对面 |
| 键盘跟随 | 穿梭后直接打字，输入落在对面机器 |
| 文本剪贴板 | Mac 上 `Cmd+C`，Windows 上 `Ctrl+V` |
| 修饰键换位 | 上一条能成功即说明换位生效 |
| 图片剪贴板 | 截图后到对面粘贴 |
| 文件传输 | 复制文件/文件夹，到对面粘贴（大文件需等后台传完） |

---

## 8. 故障排查

| 现象 | 原因与处理 |
|---|---|
| Mac 报权限错误退出 | 终端未授权，或授权后未 Cmd+Q 重启终端 |
| 连不上服务端 | 两机不在同一局域网；IP 写错；Windows 防火墙拦截（本机防火墙当前为关闭状态） |
| 提示未配对 | 两端都加 `--pair` 重新配对一次 |
| 提示证书不匹配 | 对方重装过或换了机器。执行 `skm-app unpair <名字>` 后重新配对 |
| 指针推到边缘不过去 | 对面未连接（此时边缘为实心，属正常保护）；或推动距离不足 |
| 配对时敲 y 无反应 | 程序在后台运行，读不到键盘输入。必须前台运行 |
| 粘贴不出文件 | 大文件仍在后台传输，等日志出现 `clipboard files ready to paste` |

---

## 9. 已知边界

以下为操作系统安全边界，任何同类软件都无法绕过：

- UAC 提权弹窗、锁屏界面、Ctrl+Alt+Del 安全桌面 —— 无法注入输入
- Windows 上控制管理员权限窗口，需以管理员身份运行 server
- macOS 每次系统大版本升级后，隐私授权可能被重置，需重新授权

其他限制：

- 文件在收到剪贴板通知后即开始后台拉取，大文件夹需等传输完成才能粘贴
- 服务发现需手动填写 IP，暂无自动发现

---

## 10. 数据与安全

配置目录：

- Windows：`%APPDATA%\skm\`
- macOS：`~/Library/Application Support/skm/`

| 文件 | 内容 |
|---|---|
| `machine-cert.der` | 本机证书，即机器身份 |
| `machine-key.der` | 私钥，**泄露等同身份被冒用，切勿外传** |
| `peers.toml` | 已配对机器的指纹记录 |

链路安全模型：

- 传输全程 TLS 加密，双向证书认证
- 首次配对固定对方证书指纹，之后只认这一张证书
- 配对码由双方证书共同推导，可抵御中间人
- 证书指纹变化会拒绝连接并告警，不会静默信任

---

## 11. 商业化前置事项

| 事项 | 说明 |
|---|---|
| Apple Developer Program | $99/年，macOS 分发必须签名 + 公证，否则用户无法打开 |
| Windows 代码签名证书 | OV 约 ¥1500~3000/年；EV 约 ¥5000~8000/年（EV 可立即绕过 SmartScreen） |
| 软件著作权登记 | 国内商业销售与应用商店上架所需 |
| 商标注册 | 第 9 类计算机软件 |
| 依赖许可 | 现全部为 MIT / Apache-2.0 / ISC，可商用。**严禁引入 Deskflow、Input Leap、Barrier 等 GPL 代码** |
