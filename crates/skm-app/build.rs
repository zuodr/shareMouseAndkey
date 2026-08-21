fn main() {
    #[cfg(windows)]
    embed_windows_resources();
}

/// 公共清单片段：DPI 感知与系统版本声明，两种构建都需要。
///
/// 在清单里声明 DPI 比运行时调用 API 更早生效，能避免窗口先以错误缩放创建再被
/// 纠正的闪烁；运行时那次调用作为旧系统的兜底保留。若不声明 supportedOS，系统
/// 会按 Windows Vista 的兼容性行为对待本程序，部分较新的 API 会返回过时结果。
#[cfg(windows)]
const MANIFEST_COMMON: &str = r#"
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">permonitorv2</dpiAwareness>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}" />
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}" />
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}" />
      <supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}" />
    </application>
  </compatibility>
"#;

#[cfg(windows)]
fn embed_windows_resources() {
    println!("cargo:rerun-if-changed=../../assets/icon.ico");
    println!("cargo:rerun-if-env-changed=PROFILE");

    // 发布产物请求管理员权限。
    //
    // 不是为了写系统目录，而是因为 Windows 的 UIPI：低完整性级别的进程，其低级
    // 键鼠钩子收不到发往更高级别进程的输入。只要前台是一个以管理员身份运行的
    // 程序（Cursor、提权的编辑器或终端），普通权限的本程序就一个鼠标事件都拿不
    // 到，指针推到边缘毫无反应 —— 换个普通窗口又立刻正常，用户极难自行定位。
    // 共享键鼠要对所有窗口生效，权限就必须与最高的那个平级。
    //
    // 调试构建不提权：清单会一并作用于 `cargo test` 生成的测试二进制，而测试是
    // 从普通权限的 shell 启动的，提权的可执行文件根本无法作为子进程启动，整个
    // 测试套件都会跑不起来。运行时的权限检测与「以管理员身份重启」按钮在两种
    // 构建下都照常工作，所以调试时依然能验证这条路径。
    let elevate = std::env::var("PROFILE").as_deref() == Ok("release");
    let level = if elevate {
        "requireAdministrator"
    } else {
        "asInvoker"
    };

    let manifest = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3">
    <security>
      <requestedPrivileges>
        <requestedExecutionLevel level="{level}" uiAccess="false" />
      </requestedPrivileges>
    </security>
  </trustInfo>{MANIFEST_COMMON}</assembly>
"#
    );

    let mut res = winresource::WindowsResource::new();
    res.set_icon("../../assets/icon.ico");
    res.set("ProductName", "SKM");
    res.set("FileDescription", "跨机器共享键盘鼠标与剪贴板");
    res.set_manifest(&manifest);

    if let Err(e) = res.compile() {
        // 缺少 Windows SDK 时不应让整个构建失败，只是没有图标和清单而已。
        println!("cargo:warning=资源嵌入失败: {e}");
    }
}
