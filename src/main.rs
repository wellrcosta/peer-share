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
mod update;

use std::collections::HashMap;

use eframe::egui;

use room::{DecodedFrame, Room};
use sender::Quality;
use signaling::PeerId;
use update::UpdateState;

const WARNING_COLOR: egui::Color32 = egui::Color32::from_rgb(245, 165, 36);
const TILE_GAP: f32 = 6.0;
const SHARING_COLOR: egui::Color32 = egui::Color32::from_rgb(230, 60, 60);
const PREVIEW_WIDTH: f32 = 320.0;
const PEOPLE_PANEL_WIDTH: f32 = 220.0;
/// How long a peer may stay "connecting" before we suggest checking the firewall.
const SLOW_CONNECT: std::time::Duration = std::time::Duration::from_secs(15);

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PeerShare")
            .with_inner_size([1280.0, 800.0])
            // Matches the .desktop file name, so Linux desktops show the right icon.
            .with_app_id("peer-share")
            .with_icon(eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).expect("bundled icon is a valid PNG")),
        ..Default::default()
    };
    eframe::run_native("PeerShare", options, Box::new(|cc| Ok(Box::new(App::new(cc.egui_ctx.clone())))))
}

struct App {
    nick: String,
    room_name: String,
    quality: Quality,
    room: Option<Room>,
    textures: HashMap<PeerId, egui::TextureHandle>,
    /// Share shown alone, picked by clicking its tile.
    focused: Option<PeerId>,
    /// Show a small copy of our own share, to check what others see.
    preview: bool,
    preview_texture: Option<egui::TextureHandle>,
    updates: update::Updates,
}

impl App {
    fn new(ctx: egui::Context) -> Self {
        Self {
            nick: String::new(),
            room_name: String::new(),
            quality: Quality::Text1080,
            room: None,
            textures: HashMap::new(),
            focused: None,
            preview: false,
            preview_texture: None,
            updates: update::check_in_background(ctx),
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if self.room.is_none() {
            egui::CentralPanel::default().show(ui, |ui| self.join_form(ui));
            return;
        }
        self.upload_frames(ui.ctx());
        if ui.input(|input| input.key_pressed(egui::Key::F11)) {
            let fullscreen = ui.ctx().input(|input| input.viewport().fullscreen.unwrap_or(false));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Fullscreen(!fullscreen));
        }
        egui::Panel::top("toolbar").show(ui, |ui| self.toolbar(ui));
        egui::Panel::right("people")
            .default_size(PEOPLE_PANEL_WIDTH)
            .show(ui, |ui| self.people_panel(ui));
        if let Some(stuck) = self.stuck_peers() {
            egui::Panel::bottom("connection_hint").show(ui, |ui| connection_hint(ui, &stuck));
        }
        egui::CentralPanel::default().show(ui, |ui| {
            self.stage(ui);
            self.preview_overlay(ui);
        });
    }
}

impl App {
    fn join_form(&mut self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            ui.add_space(ui.available_height() * 0.25);
            ui.heading("PeerShare");
            ui.add_space(12.0);
            let nick = ui.add(egui::TextEdit::singleline(&mut self.nick).hint_text("Nickname").char_limit(24));
            let room = ui.add(egui::TextEdit::singleline(&mut self.room_name).hint_text("Room").char_limit(64));
            let pressed_enter = (nick.lost_focus() || room.lost_focus()) && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ready = !self.nick.trim().is_empty() && !self.room_name.trim().is_empty();
            let clicked = ui.add_enabled(ready, egui::Button::new("Join")).clicked();
            if ready && (clicked || pressed_enter) {
                let room = Room::join(
                    ui.ctx().clone(),
                    self.room_name.trim().to_owned(),
                    self.nick.trim().to_owned(),
                    self.quality,
                );
                self.room = Some(room);
            }
            ui.add_space(12.0);
            update_notice(ui, &self.updates);
        });
    }

    fn toolbar(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &mut self.room else { return };
        let updates = self.updates.clone();
        let mut leave = false;
        ui.horizontal(|ui| {
            ui.strong(&room.name);
            ui.separator();

            let (sharing, status, stats, network) = {
                let view = room.shared.view.lock().unwrap();
                (view.sharing, view.status.clone(), view.send_stats.clone(), view.network.clone())
            };

            let mut mic = room.mic_on();
            let mic_label = if mic { "Mic on" } else { "Mic off" };
            if ui.toggle_value(&mut mic, mic_label).changed() {
                room.set_mic(mic);
            }
            if ui.button(if sharing { "Stop sharing" } else { "Share screen" }).clicked() {
                if sharing { room.stop_share() } else { room.start_share() }
            }
            let mut share_audio = room.share_audio();
            if ui.checkbox(&mut share_audio, "Share audio").changed() {
                room.set_share_audio(share_audio);
            }
            room.sync_system_audio();
            if sharing {
                ui.colored_label(SHARING_COLOR, "● You are sharing your screen");
                ui.checkbox(&mut self.preview, "Preview");
            }
            room.set_preview(sharing && self.preview);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                leave = ui.button("Leave").clicked();
                update_notice(ui, &updates);
                let before = self.quality;
                egui::ComboBox::from_id_salt("quality")
                    .selected_text(self.quality.label())
                    .show_ui(ui, |ui| {
                        for quality in Quality::ALL {
                            ui.selectable_value(&mut self.quality, quality, quality.label());
                        }
                    });
                if self.quality != before {
                    room.set_quality(self.quality);
                }
                if sharing && stats.fps > 0.0 {
                    ui.label(format!(
                        "{}x{} · {:.0} fps · {:.0} kbps · encode {:.1} ms",
                        stats.width,
                        stats.height,
                        stats.fps,
                        stats.kbps,
                        stats.prepare_ms + stats.encode_ms
                    ));
                }
                if !status.is_empty() {
                    ui.colored_label(WARNING_COLOR, status);
                }
                ui.weak(network);
            });
        });
        if leave {
            self.room = None;
            self.textures.clear();
            self.preview_texture = None;
        }
    }

    /// Moves newly decoded frames into GPU textures and drops textures of peers no longer sharing.
    fn upload_frames(&mut self, ctx: &egui::Context) {
        let Some(room) = &self.room else { return };
        let mut fresh: Vec<(PeerId, DecodedFrame)> = Vec::new();
        let preview_frame = {
            let mut view = room.shared.view.lock().unwrap();
            if !view.sharing {
                self.preview_texture = None;
            }
            self.textures.retain(|id, _| view.peers.get(id).is_some_and(|peer| peer.sharing && peer.connected));
            for (id, peer) in &mut view.peers {
                if let Some(frame) = peer.frame.take() {
                    fresh.push((id.clone(), frame));
                }
            }
            view.self_preview.take()
        };
        if let Some(frame) = preview_frame.filter(|_| self.preview) {
            let image = egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
            match &mut self.preview_texture {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => {
                    self.preview_texture = Some(ctx.load_texture("self-preview", image, egui::TextureOptions::LINEAR));
                }
            }
        }
        for (id, frame) in fresh {
            let image = egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
            match self.textures.get_mut(&id) {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => {
                    let texture = ctx.load_texture(format!("peer-{id}"), image, egui::TextureOptions::LINEAR);
                    self.textures.insert(id, texture);
                }
            }
        }
    }

    /// Everyone in the room, with what we hear from each.
    fn people_panel(&self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        ui.heading("People");
        ui.label(format!("{} (you)", self.nick.trim()));
        let peers: Vec<(PeerId, String, bool, bool)> = {
            let view = room.shared.view.lock().unwrap();
            view.peers
                .iter()
                .map(|(id, peer)| (id.clone(), peer.nick.clone(), peer.connected, peer.sharing))
                .collect()
        };
        for (id, nick, connected, sharing) in peers {
            ui.separator();
            ui.horizontal(|ui| {
                ui.strong(if nick.is_empty() { "…" } else { nick.as_str() });
                if !connected {
                    ui.weak("connecting…");
                } else if sharing {
                    ui.colored_label(SHARING_COLOR, "sharing");
                }
            });
            if connected {
                peer_audio_controls(ui, &room.mixer, &id);
            }
        }
    }

    /// Our own share in the bottom-right corner, over the tiles.
    fn preview_overlay(&self, ui: &mut egui::Ui) {
        let Some(texture) = self.preview_texture.as_ref().filter(|_| self.preview) else { return };
        let size = texture.resolution_vec2() * (PREVIEW_WIDTH / texture.resolution_vec2().x);
        let area = ui.max_rect();
        let rect = egui::Rect::from_min_size(area.max - size - egui::vec2(TILE_GAP, TILE_GAP), size);
        egui::Image::new(texture).paint_at(ui, rect);
        ui.painter().rect_stroke(rect, 0.0, egui::Stroke::new(2.0, SHARING_COLOR), egui::StrokeKind::Outside);
        ui.painter().text(
            rect.min + egui::vec2(6.0, 4.0),
            egui::Align2::LEFT_TOP,
            "You",
            egui::FontId::proportional(13.0),
            egui::Color32::WHITE,
        );
    }

    /// Nicks of peers that have been trying to connect for a while, if any.
    fn stuck_peers(&self) -> Option<String> {
        let view = self.room.as_ref()?.shared.view.lock().unwrap();
        let stuck: Vec<&str> = view
            .peers
            .values()
            .filter(|peer| !peer.connected && peer.connecting_since.elapsed() > SLOW_CONNECT)
            .map(|peer| peer.nick.as_str())
            .collect();
        (!stuck.is_empty()).then(|| stuck.join(", "))
    }

    fn stage(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        if self.textures.is_empty() {
            ui.centered_and_justified(|ui| ui.label("Nobody is sharing yet."));
            return;
        }
        let nicks: HashMap<PeerId, String> = {
            let view = room.shared.view.lock().unwrap();
            view.peers.iter().map(|(id, peer)| (id.clone(), peer.nick.clone())).collect()
        };

        let mut tiles: Vec<(&PeerId, &egui::TextureHandle)> = match self.focused.as_ref() {
            Some(focused) if self.textures.contains_key(focused) => {
                self.textures.iter().filter(|(id, _)| *id == focused).collect()
            }
            _ => self.textures.iter().collect(),
        };
        tiles.sort_by_key(|(id, _)| *id);
        let mut clicked = None;
        let columns = (tiles.len() as f32).sqrt().ceil() as usize;
        let rows = tiles.len().div_ceil(columns);
        let area = ui.available_rect_before_wrap();
        let tile_size = egui::vec2(
            (area.width() - TILE_GAP * (columns - 1) as f32) / columns as f32,
            (area.height() - TILE_GAP * (rows - 1) as f32) / rows as f32,
        );

        for (index, (id, texture)) in tiles.into_iter().enumerate() {
            let cell = egui::vec2((index % columns) as f32, (index / columns) as f32);
            let min = area.min + cell * (tile_size + egui::vec2(TILE_GAP, TILE_GAP));
            let rect = egui::Rect::from_min_size(min, tile_size);
            if ui.interact(rect, ui.make_persistent_id(id), egui::Sense::click()).clicked() {
                clicked = Some(id.clone());
            }
            ui.painter().rect_filled(rect, 4.0, egui::Color32::BLACK);
            let image_rect = fit_rect(texture.resolution_vec2(), rect);
            egui::Image::new(texture).paint_at(ui, image_rect);
            let nick = nicks.get(id).map_or("…", String::as_str);
            ui.painter().text(
                rect.min + egui::vec2(8.0, 6.0),
                egui::Align2::LEFT_TOP,
                nick,
                egui::FontId::proportional(14.0),
                egui::Color32::WHITE,
            );
        }
        if let Some(id) = clicked {
            self.focused = if self.focused.is_some() { None } else { Some(id) };
        }
    }
}

/// Largest rect with the image's aspect ratio that fits centered inside `container`.
fn fit_rect(image: egui::Vec2, container: egui::Rect) -> egui::Rect {
    let scale = f32::min(container.width() / image.x, container.height() / image.y);
    egui::Rect::from_center_size(container.center(), image * scale)
}

fn connection_hint(ui: &mut egui::Ui, stuck: &str) {
    ui.horizontal(|ui| {
        ui.colored_label(
            WARNING_COLOR,
            format!("Can't reach {stuck} yet. Everyone on Windows must allow PeerShare through the firewall."),
        );
        #[cfg(windows)]
        if ui.button("Allow through firewall").clicked()
            && let Err(error) = firewall::allow_this_app()
        {
            eprintln!("[firewall] could not ask for permission: {error}");
        }
    });
}

fn update_notice(ui: &mut egui::Ui, updates: &update::Updates) {
    let state = updates.lock().unwrap().clone();
    match state {
        UpdateState::UpToDate => {}
        UpdateState::Available(release) if update::can_self_install(&release) => {
            if ui.button(format!("Update to {}", release.version)).clicked() {
                update::install(release, updates.clone(), ui.ctx().clone());
            }
        }
        UpdateState::Available(release) => {
            ui.hyperlink_to(format!("Version {} available", release.version), &release.page_url);
        }
        UpdateState::Installing => {
            ui.spinner();
            ui.label("Downloading update…");
        }
        UpdateState::Failed(error) => {
            ui.colored_label(WARNING_COLOR, format!("Update failed: {error}"));
        }
    }
}

fn peer_audio_controls(ui: &mut egui::Ui, mixer: &audio::Mixer, peer: &PeerId) {
    let mut settings = mixer.settings(peer);
    let before = settings;
    ui.horizontal(|ui| {
        ui.toggle_value(&mut settings.voice_muted, "Mute voice");
        ui.toggle_value(&mut settings.screen_muted, "Mute sound");
    });
    ui.add(
        egui::Slider::new(&mut settings.volume, 0.0..=2.0)
            .text("Volume")
            .custom_formatter(|value, _| format!("{:.0}%", value * 100.0)),
    );
    if settings != before {
        mixer.set_settings(peer, settings);
    }
}
