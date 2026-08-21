# 生成 Windows 分发包。
#
#   在项目根目录执行：  powershell -ExecutionPolicy Bypass -File packaging\windows\build-package.ps1
#
# 产出（都放在 dist\ 下）：
#   SKM-<版本>-windows-x64.zip   便携包，解压即用
#   SKM-<版本>-windows-x64\      解压后的目录，内含 安装.ps1
#
# 只用 PowerShell 自带能力，不依赖 Inno Setup、NSIS 之类的第三方打包器 ——
# 装它们才是分发这个程序最大的障碍。

param(
    # 自动化调用时加上，跳过完成弹窗、资源管理器与等待按键。
    [switch]$Quiet
)

$ErrorActionPreference = "Stop"

$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location $root

# ---- 版本号取自根 Cargo.toml ----
#
# 各 crate 写的是 version.workspace = true，真正的版本只在工作区根部定义一处。
$match = Select-String -Path (Join-Path $root "Cargo.toml") `
    -Pattern '^\s*version\s*=\s*"([^"]+)"' | Select-Object -First 1
$version = if ($match) { $match.Matches[0].Groups[1].Value } else { "0.1.0" }

# 带上构建时刻：同一版本会反复构建，不加时间戳的话后一次会静默覆盖前一次，
# 出问题时想退回上一个包都找不到。
$stamp   = Get-Date -Format "yyyyMMdd-HHmmss"
$name    = "SKM-$version-windows-x64-$stamp"
$dist    = Join-Path $root "dist"
$stage   = Join-Path $dist $name

Write-Host "==> 构建发布版 (v$version)" -ForegroundColor Cyan
cargo build --release -p skm-app
if ($LASTEXITCODE -ne 0) { throw "cargo build 失败" }

$exe = Join-Path $root "target\release\skm-app.exe"
if (-not (Test-Path $exe)) { throw "找不到 $exe" }

Write-Host "==> 准备打包目录" -ForegroundColor Cyan
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Path $stage -Force | Out-Null

Copy-Item $exe (Join-Path $stage "SKM.exe")
foreach ($doc in @("README.md", "GUIDE.md")) {
    if (Test-Path (Join-Path $root $doc)) { Copy-Item (Join-Path $root $doc) $stage }
}

# ---- 随包附一个安装脚本 ----
#
# 便携包解压即用，但装进 Program Files 才能有开始菜单项，也不会因为误删下载
# 目录而丢失。安装脚本本身要求管理员权限，因为要写入 Program Files。
$installer = @'
# 把 SKM 安装到本机。右键本文件 -> 使用 PowerShell 运行。
$ErrorActionPreference = "Stop"

$id = [Security.Principal.WindowsIdentity]::GetCurrent()
if (-not (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Write-Host "需要管理员权限，正在重新启动..." -ForegroundColor Yellow
    Start-Process powershell "-ExecutionPolicy Bypass -File `"$PSCommandPath`"" -Verb RunAs
    exit
}

$target = "$env:ProgramFiles\SKM"
$source = $PSScriptRoot

Write-Host "==> 安装到 $target"
New-Item -ItemType Directory -Path $target -Force | Out-Null

# 旧版本可能正在运行，占着文件删不掉
Get-Process -Name "SKM","skm-app" -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500

Copy-Item (Join-Path $source "SKM.exe") $target -Force
foreach ($doc in @("README.md", "GUIDE.md")) {
    $p = Join-Path $source $doc
    if (Test-Path $p) { Copy-Item $p $target -Force }
}

$ws = New-Object -ComObject WScript.Shell
foreach ($dir in @([Environment]::GetFolderPath("Desktop"),
                   "$env:ProgramData\Microsoft\Windows\Start Menu\Programs")) {
    $lnk = $ws.CreateShortcut((Join-Path $dir "SKM 共享键鼠.lnk"))
    $lnk.TargetPath       = Join-Path $target "SKM.exe"
    $lnk.WorkingDirectory = $target
    $lnk.Description      = "跨机器共享键盘鼠标与剪贴板"
    $lnk.Save()
}

Write-Host ""
Write-Host "安装完成。桌面和开始菜单已创建快捷方式。" -ForegroundColor Green
Write-Host "首次启动会弹出 UAC —— 捕获全局键鼠需要管理员权限。" -ForegroundColor Gray
Write-Host ""
Read-Host "按回车关闭"
'@
# 必须带 BOM：Windows PowerShell 5.1 读不到 BOM 时会按系统 ANSI 码页解析脚本，
# 中文全部碎掉、语法直接报错。而 PowerShell 7 的 -Encoding UTF8 默认*不*写 BOM，
# 所以这里不能依赖参数的默认行为，显式指定编码。
[System.IO.File]::WriteAllText(
    (Join-Path $stage "安装.ps1"),
    $installer,
    (New-Object System.Text.UTF8Encoding($true)))

# ---- 压缩 ----
Write-Host "==> 压缩" -ForegroundColor Cyan
$zip = Join-Path $dist "$name.zip"
if (Test-Path $zip) { Remove-Item $zip -Force }
Compress-Archive -Path "$stage\*" -DestinationPath $zip -CompressionLevel Optimal

$size = [math]::Round((Get-Item $zip).Length / 1MB, 1)

Write-Host ""
Write-Host "========================================" -ForegroundColor Green
Write-Host "  打包完成" -ForegroundColor Green
Write-Host "========================================" -ForegroundColor Green
Write-Host ""
Write-Host "  安装包：" -NoNewline; Write-Host " $zip" -ForegroundColor White
Write-Host "  大小：  $size MB"
Write-Host "  版本：  v$version"
Write-Host ""
Write-Host "分发这个 zip 即可。对方解压后双击 SKM.exe 直接用，或运行「安装.ps1」装到系统。" -ForegroundColor Gray
Write-Host "同名目录是压缩前的暂存内容，可直接双击其中的 SKM.exe 验证这次构建。" -ForegroundColor Gray
Write-Host ""

if (-not $Quiet) {
    # 双击 .ps1 运行时，窗口会在脚本结束的瞬间关闭，上面这些一个字都看不到。
    # 所以除了控制台输出，还要有一个不依赖控制台的提示。
    Start-Process explorer.exe -ArgumentList "/select,`"$zip`""

    $shell = New-Object -ComObject WScript.Shell
    $shell.Popup(
        "打包完成`n`n$name.zip`n$size MB`n`n已在资源管理器中选中该文件。",
        0, "SKM 打包完成", 64) | Out-Null

    Write-Host "按回车关闭..." -ForegroundColor DarkGray
    [void][System.Console]::ReadLine()
}
