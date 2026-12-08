// Release builds on Windows open no console window next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
mod crash;
#[cfg(windows)]
mod firewall;
mod net;
mod receiver;
mod room;
mod sender;
mod signaling;
mod stun;
mod ui;
mod update;

use eframe::egui;

fn main() -> eframe::Result {
    #[cfg(windows)]
    if std::env::args().any(|arg| arg == firewall::ALLOW_ARG) {
        std::process::exit(firewall::run_allow_mode());
    }
    let crash_notice = crash::install();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PeerShare")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 560.0])
            // Matches the .desktop file name, so Linux desktops show the right icon.
            .with_app_id("peer-share")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).expect("bundled icon is a valid PNG")),
        // On Windows wgpu loses the GPU after idle/driver resets and egui-wgpu panics; OpenGL recovers.
        #[cfg(windows)]
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };
    let result = eframe::run_native(
        "PeerShare",
        options,
        Box::new(|cc| Ok(Box::new(ui::App::new(cc.egui_ctx.clone(), cc.storage, crash_notice)))),
    );
    // Windows release builds have no console, so a window/GPU error would otherwise vanish.
    if let Err(error) = &result {
        crash::log(&format!("[window] {error}"));
    } else {
        crash::clean_exit();
    }
    result
}
