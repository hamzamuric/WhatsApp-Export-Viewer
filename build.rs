// Embeds the app icon into the Windows executable (Explorer, taskbar, title bar).
// Does nothing on other platforms.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");

    #[cfg(windows)]
    {
        winresource::WindowsResource::new()
            .set_icon("assets/icon.ico")
            .set("ProductName", "WhatsApp Export Viewer")
            .set("FileDescription", "WhatsApp Export Viewer")
            .compile()
            .expect("failed to embed assets/icon.ico");
    }
}
