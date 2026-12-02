// Embeds the app icon into the Windows executable, so Explorer and the taskbar show it.
fn main() {
    println!("cargo:rerun-if-changed=assets/icon.ico");
    #[cfg(windows)]
    {
        let mut resource = winresource::WindowsResource::new();
        resource.set_icon("assets/icon.ico");
        resource.compile().expect("failed to embed the Windows icon");
    }
}
