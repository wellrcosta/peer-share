//! The window: the join screen until a room is joined, then the room (top bar, people, stage).

mod join;
mod people;
mod stage;
mod theme;
mod topbar;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use eframe::egui;

use crate::capture;
use crate::room::Room;
use crate::sender::Quality;
use crate::signaling::PeerId;
use crate::update::{self, UpdateState};

const TOAST_DURATION: Duration = Duration::from_millis(2400);

/// One video on the stage: our own share, or a peer's.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum Stream {
    Local,
    Peer(PeerId),
}

pub struct App {
    nick: String,
    room_name: String,
    password: String,
    show_password: bool,
    quality: Quality,
    room: Option<Room>,
    textures: HashMap<PeerId, egui::TextureHandle>,
    /// Stream shown alone; None shows every stream in a grid.
    focused: Option<Stream>,
    /// Render our own share on the stage (off saves GPU/CPU; the share keeps going).
    preview: bool,
    preview_texture: Option<egui::TextureHandle>,
    /// Focused remote video at native pixel size instead of fitted.
    actual_size: bool,
    /// Fullscreen with only the stage, toggled with F11 or the fullscreen button.
    theater: bool,
    /// Screens and windows offered while the user picks what to share (Windows only).
    picking: Option<Vec<capture::Source>>,
    toast: Option<(String, Instant)>,
    /// Last room status shown as a toast, so each new one shows once.
    last_status: String,
    updates: update::Updates,
}

impl App {
    pub fn new(ctx: egui::Context) -> Self {
        theme::install(&ctx);
        Self {
            nick: String::new(),
            room_name: String::new(),
            password: String::new(),
            show_password: false,
            quality: Quality::Text1080,
            room: None,
            textures: HashMap::new(),
            focused: None,
            preview: true,
            preview_texture: None,
            actual_size: false,
            theater: false,
            picking: None,
            toast: None,
            last_status: String::new(),
            updates: update::check_in_background(ctx),
        }
    }

    fn show_toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    fn join(&mut self, ctx: &egui::Context) {
        let room = Room::join(
            ctx.clone(),
            self.room_name.trim().to_owned(),
            self.password.clone(),
            self.nick.trim().to_owned(),
            self.quality,
        );
        self.room = Some(room);
    }

    fn leave(&mut self) {
        self.room = None;
        self.last_status.clear();
        self.textures.clear();
        self.preview_texture = None;
        self.focused = None;
        self.set_theater(None, false);
    }

    /// Opens our own picker where there is one; Linux goes straight to the system portal.
    fn start_sharing(&mut self) {
        let Some(room) = &mut self.room else { return };
        match capture::list_sources() {
            Some(sources) => self.picking = Some(sources),
            None => room.start_share(None),
        }
    }

    fn set_theater(&mut self, ctx: Option<&egui::Context>, on: bool) {
        self.theater = on;
        if let Some(ctx) = ctx {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        }
    }

    /// Every stream that can be shown: ours first while sharing, then peers with video.
    fn streams(&self) -> Vec<Stream> {
        let Some(room) = &self.room else { return Vec::new() };
        let sharing = room.shared.view.lock().unwrap().sharing;
        let mut peers: Vec<&PeerId> = self.textures.keys().collect();
        peers.sort();
        let local = sharing.then_some(Stream::Local);
        local.into_iter().chain(peers.into_iter().cloned().map(Stream::Peer)).collect()
    }

    /// Moves newly decoded frames into GPU textures and drops textures of peers no longer sharing.
    fn upload_frames(&mut self, ctx: &egui::Context) {
        let Some(room) = &self.room else { return };
        let mut fresh = Vec::new();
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
            // A hidden preview leaves its newest thumbnail waiting, so showing it again is instant.
            if self.preview { view.self_preview.take() } else { None }
        };
        if let Some(frame) = preview_frame {
            let image = egui::ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
            match &mut self.preview_texture {
                Some(texture) => texture.set(image, egui::TextureOptions::LINEAR),
                None => self.preview_texture = Some(ctx.load_texture("self-preview", image, egui::TextureOptions::LINEAR)),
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

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let (f11, escape) = ctx.input(|input| (input.key_pressed(egui::Key::F11), input.key_pressed(egui::Key::Escape)));
        if f11 {
            self.set_theater(Some(ctx), !self.theater);
        } else if escape && self.theater {
            self.set_theater(Some(ctx), false);
        }
        // Leaving fullscreen through the window manager also leaves theater mode.
        let fullscreen = ctx.input(|input| input.viewport().fullscreen.unwrap_or(false));
        if self.theater && !fullscreen && ctx.cumulative_pass_nr() > 2 {
            self.theater = false;
        }
    }

    /// Room status messages (connecting, errors) appear as toasts when they change.
    fn status_toast(&mut self) {
        let Some(room) = &self.room else { return };
        let status = room.shared.view.lock().unwrap().status.clone();
        if status != self.last_status {
            self.last_status = status.clone();
            if !status.is_empty() {
                self.show_toast(status);
            }
        }
    }

    fn toast_overlay(&mut self, ctx: &egui::Context) {
        let Some((message, since)) = &self.toast else { return };
        let age = since.elapsed();
        if age > TOAST_DURATION {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(Duration::from_millis(50));
        let fade = ((TOAST_DURATION - age).as_secs_f32() / 0.2).min(1.0);
        egui::Area::new(egui::Id::unique("toast"))
            .anchor(egui::Align2::CENTER_BOTTOM, egui::vec2(0.0, -16.0))
            .order(egui::Order::Foreground)
            .interactable(false)
            .show(ctx, |ui| {
                ui.set_opacity(fade);
                egui::Frame::new()
                    .fill(theme::TOAST_BG)
                    .stroke(egui::Stroke::new(1.0, theme::BORDER))
                    .corner_radius(egui::CornerRadius::same(theme::RADIUS))
                    .inner_margin(egui::Margin::symmetric(14, 8))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            theme::dot(ui, theme::OK, 4.0);
                            ui.label(egui::RichText::new(message.as_str()).size(12.0).color(theme::TEXT));
                        });
                    });
            });
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self.room.is_none() {
            egui::CentralPanel::default().show(ui, |ui| self.join_screen(ui));
            self.toast_overlay(&ctx);
            return;
        }
        self.upload_frames(&ctx);
        self.handle_keys(&ctx);
        self.status_toast();
        if let Some(room) = &mut self.room {
            room.sync_system_audio();
        }
        if !self.theater {
            egui::Panel::top("topbar")
                .exact_size(48.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(theme::SURFACE).inner_margin(egui::Margin::symmetric(12, 0)))
                .show(ui, |ui| self.topbar(ui));
            egui::Panel::right("people")
                .exact_size(235.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(theme::SURFACE))
                .show(ui, |ui| self.people_panel(ui));
        }
        let stage_margin = if self.theater { 0 } else { 16 };
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::CANVAS).inner_margin(stage_margin))
            .show(ui, |ui| self.stage(ui));
        self.source_picker(&ctx);
        self.toast_overlay(&ctx);
    }
}

/// Shows the update state where there is room for it; nothing when up to date.
fn update_notice(ui: &mut egui::Ui, updates: &update::Updates) {
    let state = updates.lock().unwrap().clone();
    match state {
        UpdateState::UpToDate => {}
        UpdateState::Available(release) if update::can_self_install(&release) => {
            let label = theme::with_icon(theme::icon::DOWNLOAD_SIMPLE, &format!("Update to {}", release.version));
            if theme::button(ui, egui::RichText::new(label).color(theme::ACCENT), &theme::SECONDARY, theme::CONTROL_HEIGHT)
                .clicked()
            {
                update::install(release, updates.clone(), ui.ctx().clone());
            }
        }
        UpdateState::Available(release) => {
            ui.hyperlink_to(format!("Version {} available", release.version), &release.page_url);
        }
        UpdateState::Installing => {
            ui.spinner();
            ui.label(egui::RichText::new("Downloading update…").size(12.0).color(theme::TEXT_MUTED));
        }
        UpdateState::Failed(error) => {
            ui.label(egui::RichText::new(format!("Update failed: {error}")).size(12.0).color(theme::WARN));
        }
    }
}
