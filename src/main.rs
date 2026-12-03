// Release builds on Windows open no console window next to the app.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod audio;
mod capture;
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

use std::io::Write;

use eframe::egui;

fn main() -> eframe::Result {
    log_panics_to_file();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PeerShare")
            .with_inner_size([1280.0, 800.0])
            .with_min_inner_size([900.0, 560.0])
            // Matches the .desktop file name, so Linux desktops show the right icon.
            .with_app_id("peer-share")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).expect("bundled icon is a valid PNG")),
        ..Default::default()
    };
    eframe::run_native("PeerShare", options, Box::new(|cc| Ok(Box::new(ui::App::new(cc.egui_ctx.clone(), cc.storage)))))
}

/// Release builds on Windows have no console, so panics also go to a file people can send us.
fn log_panics_to_file() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let path = std::env::temp_dir().join("peer-share-crash.log");
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let thread = std::thread::current().name().unwrap_or("unnamed").to_owned();
            let _ = writeln!(file, "[{thread}] {info}");
        }
        default_hook(info);
    }));
}

