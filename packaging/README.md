# 打包

各自在对应系统上执行，产物统一放进项目根的 `dist/`。
不能交叉打包：两边的可执行文件格式不同，都得在本机编译。

## Windows

```powershell
powershell -ExecutionPolicy Bypass -File packaging\windows\build-package.ps1
```

产出：

| 文件 | 用途 |
|---|---|
| `dist\SKM-<版本>-windows-x64.zip` | 分发用。解压即可运行 |
| `dist\SKM-<版本>-windows-x64\` | 解压后的内容，含「安装.ps1」 |

对方拿到 zip 后有两种用法：直接双击 `SKM.exe`；或运行「安装.ps1」装进 Program Files 并创建桌面与开始菜单快捷方式。

不依赖 Inno Setup、NSIS 等第三方打包器，只用 PowerShell 自带能力。

## macOS

```bash
bash packaging/macos/build-dmg.sh
```

产出：

| 文件 | 用途 |
|---|---|
| `dist/SKM-<版本>-macos.dmg` | 分发用。打开后把 SKM 拖进「应用程序」 |
| `dist/SKM.app` | 应用本体，也可直接双击 |

只用系统自带的 `hdiutil`、`sips`、`iconutil`、`codesign`，无需安装 `create-dmg` 之类的工具。

### 两道安置引导

映像里带一个「应用程序」替身，拖过去即完成安装。万一用户直接从映像里运行了，程序首次启动还会用系统对话框再问一次是否搬进「应用程序」——两条路互为兜底。

搬进去有实际意义：macOS 的权限记录跟着路径走，程序位置一变，「辅助功能」和「输入监控」的授权就得重来。

## 关于签名

两边目前都是**未签名**（macOS 用的是 ad-hoc 签名，只保证本机权限记录稳定，不等于可对外分发）。

自用没问题。要正式对外发布还需要：

| 平台 | 需要 |
|---|---|
| macOS | Apple Developer Program（$99/年），签名 + 公证，否则对方双击提示「已损坏」 |
| Windows | 代码签名证书，否则 SmartScreen 会拦截；EV 证书可立即通过 |

## 版本号

两个脚本都从 `crates/skm-app/Cargo.toml` 读取版本，改那一处即可，不会和程序里显示的版本对不上。
