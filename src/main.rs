// Release builds on Windows open no console window next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adaptive;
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
    // TLS to the signaling server: pick rustls' crypto once, before any connection.
    let _ = rustls::crypto::ring::default_provider().install_default();
    let restarted = crash::restarted();
    if restarted.is_some() {
        // A driver that just reset may need a moment before it hands out a GPU again.
        std::thread::sleep(std::time::Duration::from_secs(2));
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PeerShare")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 560.0])
            // Matches the .desktop file name, so Linux desktops show the right icon.
            .with_app_id("peer-share")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).expect("bundled icon is a valid PNG")),
        #[cfg(windows)]
        wgpu_options: windows_wgpu_options(),
        ..Default::default()
    };
    let result = eframe::run_native(
        "PeerShare",
        options,
        Box::new(|cc| {
            if let Some(render_state) = &cc.wgpu_render_state {
                let gpu = render_state.adapter.get_info();
                crash::set_gpu(format!("{} via {:?}, driver {} {}", gpu.name, gpu.backend, gpu.driver, gpu.driver_info));
            }
            Ok(Box::new(ui::App::new(cc.egui_ctx.clone(), cc.storage, crash_notice, restarted)))
        }),
    );
    // Windows release builds have no console, so a window/GPU error would otherwise vanish.
    if let Err(error) = &result {
        crash::log(&format!("[window] {error}"));
    } else {
        crash::clean_exit();
    }
    result
}

/// DX12 is Windows' own graphics path and the most stable one on AMD cards; Vulkan drivers lose
/// the GPU more easily. `WGPU_BACKEND` still overrides it, for testing.
#[cfg(windows)]
fn windows_wgpu_options() -> eframe::WgpuConfiguration {
    use eframe::egui_wgpu::{WgpuSetup, WgpuSetupCreateNew};
    use eframe::wgpu::Backends;

    let mut setup = WgpuSetupCreateNew::without_display_handle();
    setup.instance_descriptor.backends = Backends::from_env().unwrap_or(Backends::DX12);
    eframe::WgpuConfiguration { wgpu_setup: WgpuSetup::CreateNew(setup), ..Default::default() }
}
