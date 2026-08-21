fn main() {
    // 把图标编入可执行文件，这样资源管理器、任务栏与 Alt+Tab 都能显示它。
    // 窗口内部的图标另由 eframe 在运行时设置，两者需要分别提供。
    #[cfg(windows)]
    {
        println!("cargo:rerun-if-changed=../../assets/icon.ico");
        let mut res = winresource::WindowsResource::new();
        res.set_icon("../../assets/icon.ico");
        res.set("ProductName", "SKM");
        res.set("FileDescription", "跨机器共享键盘鼠标与剪贴板");
        if let Err(e) = res.compile() {
            // 缺少 Windows SDK 时不应让整个构建失败，只是没有图标而已。
            println!("cargo:warning=图标嵌入失败: {e}");
        }
    }
}
