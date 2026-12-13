//! The window: the join screen until a room is joined, then the room (top bar, people, stage).

mod join;
mod people;
mod stage;
mod theme;
mod topbar;

use std::collections::HashMap;
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::capture;
use crate::room::Room;
use crate::sender::Quality;
use crate::signaling::PeerId;
use crate::update::{self, UpdateState};

const TOAST_DURATION: Duration = Duration::from_millis(2400);
/// Key of the saved settings in eframe's storage file.
const SETTINGS_KEY: &str = "settings";
/// Most recent saved rooms kept.
const MAX_SAVED_ROOMS: usize = 8;

/// A room the user chose to keep, most recent first.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedRoom {
    pub name: String,
    /// Stored as typed (not encrypted); empty for an open room.
    pub password: String,
}

/// What survives a restart, in eframe's storage file next to the window size.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    nick: String,
    last_room: String,
    quality: Option<Quality>,
    rooms: Vec<SavedRoom>,
    layout: StageLayout,
    hide_own_stream: bool,
}

/// How the stage arranges several open streams.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
pub enum StageLayout {
    #[default]
    Grid,
    SideBySide,
    Stacked,
    /// One large stream with the others in a strip below.
    Spotlight,
}

impl StageLayout {
    pub const ALL: [Self; 4] = [Self::Grid, Self::SideBySide, Self::Stacked, Self::Spotlight];

    pub fn label(self) -> &'static str {
        match self {
            Self::Grid => "Grid",
            Self::SideBySide => "Side by side",
            Self::Stacked => "Stacked",
            Self::Spotlight => "Spotlight",
        }
    }
}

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
    /// Add the room (and its password) to the saved rooms on join.
    save_room: bool,
    saved_rooms: Vec<SavedRoom>,
    quality: Quality,
    room: Option<Room>,
    textures: HashMap<PeerId, egui::TextureHandle>,
    /// Stream shown alone; None shows every stream in the chosen layout.
    focused: Option<Stream>,
    layout: StageLayout,
    /// The large stream in the Spotlight layout; None picks the first one.
    spotlight: Option<Stream>,
    /// Our own share is left off the stage (it keeps going out to the room).
    hide_own_stream: bool,
    /// Render our own share on the stage (off saves GPU/CPU; the share keeps going).
    preview: bool,
    preview_texture: Option<egui::TextureHandle>,
    /// Focused remote video at native pixel size instead of fitted.
    actual_size: bool,
    /// Fullscreen with only the stage, toggled with F11 or the fullscreen button.
    theater: bool,
    /// Screens and windows offered while the user picks what to share (Windows only).
    picking: Option<Vec<capture::Source>>,
    selected_source: Option<usize>,
    picker_audio: bool,
    toast: Option<(String, Instant)>,
    updates: update::Updates,
    /// Shown once at startup when the previous run died.
    crash_notice: Option<String>,
}

impl App {
    pub fn new(
        ctx: egui::Context,
        storage: Option<&dyn eframe::Storage>,
        crash_notice: Option<String>,
        restarted: Option<Option<crate::crash::Rejoin>>,
    ) -> Self {
        theme::install(&ctx);
        #[cfg(windows)]
        crate::firewall::watch(ctx.clone());
        let settings: Settings = storage.and_then(|storage| eframe::get_value(storage, SETTINGS_KEY)).unwrap_or_default();
        let last = settings.rooms.iter().find(|room| room.name == settings.last_room);
        let mut app = Self {
            nick: settings.nick,
            password: last.map(|room| room.password.clone()).unwrap_or_default(),
            save_room: last.is_some(),
            room_name: settings.last_room,
            saved_rooms: settings.rooms,
            show_password: false,
            quality: settings.quality.unwrap_or(Quality::Text1080),
            room: None,
            textures: HashMap::new(),
            focused: None,
            layout: settings.layout,
            spotlight: None,
            hide_own_stream: settings.hide_own_stream,
            preview: false,
            preview_texture: None,
            actual_size: false,
            theater: false,
            picking: None,
            toast: None,
            selected_source: None,
            picker_audio: false,
            updates: update::check_in_background(ctx.clone()),
            crash_notice,
        };
        if let Some(rejoin) = restarted {
            app.resume_after_restart(&ctx, rejoin);
        }
        app
    }

    /// After an automatic restart, says why the window blinked and goes back into the room.
    fn resume_after_restart(&mut self, ctx: &egui::Context, rejoin: Option<crate::crash::Rejoin>) {
        self.show_toast("PeerShare restarted after a graphics driver reset");
        let Some(rejoin) = rejoin else { return };
        self.save_room = self.saved_rooms.iter().any(|room| room.name == rejoin.room);
        self.room_name = rejoin.room;
        self.password = rejoin.password;
        self.nick = rejoin.nick;
        self.quality = rejoin.quality;
        self.join(ctx);
        let Some(room) = &mut self.room else { return };
        room.set_share_audio(rejoin.share_audio);
        let Some(shared) = rejoin.sharing else { return };
        if shared.camera {
            room.start_camera();
            return;
        }
        match capture::list_sources() {
            // The system picker (Linux) never says what was chosen: ask again.
            None => room.start_share(None),
            Some(mut sources) => match find_same_source(&sources, &shared) {
                Some(index) => room.start_share(Some(sources.swap_remove(index))),
                None => self.show_toast("PeerShare restarted; pick what to share again"),
            },
        }
    }

    fn crash_notice_modal(&mut self, ctx: &egui::Context) {
        let Some(message) = &self.crash_notice else { return };
        let response = egui::Modal::new(egui::Id::unique("crash_notice")).show(ctx, |ui| {
            ui.set_max_width(420.0);
            ui.label(theme::strong("Something went wrong", 14.0).color(theme::TEXT));
            ui.add_space(6.0);
            ui.add(egui::Label::new(egui::RichText::new(message).size(12.0).color(theme::TEXT_MUTED)).selectable(true));
            ui.add_space(10.0);
            theme::button(ui, egui::RichText::new("OK").size(12.0), &theme::SECONDARY, theme::CONTROL_HEIGHT).clicked()
        });
        if response.inner || response.should_close() {
            self.crash_notice = None;
        }
    }

    fn show_toast(&mut self, message: impl Into<String>) {
        self.toast = Some((message.into(), Instant::now()));
    }

    /// Puts the room on top of the saved list (or takes it off when unticked), password included.
    fn remember_room(&mut self) {
        let name = self.room_name.trim().to_owned();
        self.saved_rooms.retain(|room| room.name != name);
        if self.save_room {
            self.saved_rooms.insert(0, SavedRoom { name, password: self.password.clone() });
            self.saved_rooms.truncate(MAX_SAVED_ROOMS);
        }
    }

    fn join(&mut self, ctx: &egui::Context) {
        self.remember_room();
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
        self.picking = None;
        self.textures.clear();
        self.preview_texture = None;
        self.focused = None;
        self.set_theater(None, false);
    }

    /// Opens our own picker where there is one; Linux goes straight to the system portal.
    fn start_sharing(&mut self) {
        let Some(room) = &mut self.room else { return };
        match capture::list_sources() {
            Some(sources) => {
                self.selected_source = None;
                self.picker_audio = room.share_audio();
                self.picking = Some(sources);
            }
            None => room.start_share(None),
        }
    }

    fn set_theater(&mut self, ctx: Option<&egui::Context>, on: bool) {
        self.theater = on;
        if let Some(ctx) = ctx {
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        }
    }

    fn sharing(&self) -> bool {
        self.room.as_ref().is_some_and(|room| room.shared.view.lock().unwrap().sharing)
    }

    /// Every stream that can be shown: ours first while sharing, then peers with video.
    fn streams(&self) -> Vec<Stream> {
        let Some(room) = &self.room else { return Vec::new() };
        let mut peers: Vec<&PeerId> = self.textures.keys().filter(|id| !room.mixer.stream_hidden(id)).collect();
        peers.sort();
        let local = (self.sharing() && !self.hide_own_stream).then_some(Stream::Local);
        local.into_iter().chain(peers.into_iter().cloned().map(Stream::Peer)).collect()
    }

    /// The stream was taken off the stage with its close (or hide) button.
    fn stream_hidden(&self, stream: &Stream) -> bool {
        match (stream, &self.room) {
            (Stream::Local, _) => self.hide_own_stream,
            (Stream::Peer(id), Some(room)) => room.mixer.stream_hidden(id),
            (Stream::Peer(_), None) => false,
        }
    }

    fn close_stream(&mut self, ctx: &egui::Context, stream: &Stream) {
        match (stream, &self.room) {
            (Stream::Local, _) => self.hide_own_stream = true,
            (Stream::Peer(id), Some(room)) => room.mixer.set_stream_hidden(id, true),
            (Stream::Peer(_), None) => {}
        }
        self.focused = None;
        if self.theater {
            self.set_theater(Some(ctx), false);
        }
    }

    fn watch_stream(&mut self, stream: &Stream) {
        match (stream, &self.room) {
            (Stream::Local, _) => self.hide_own_stream = false,
            (Stream::Peer(id), Some(room)) => room.mixer.set_stream_hidden(id, false),
            (Stream::Peer(_), None) => {}
        }
        self.focused = Some(stream.clone());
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

    fn room_status(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        let status = room.shared.view.lock().unwrap().status.clone();
        if status.is_empty() {
            return;
        }

        egui::Panel::top("room_status")
            .resizable(false)
            .frame(egui::Frame::new().fill(theme::SURFACE).inner_margin(egui::Margin::symmetric(12, 5)))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let retry = status.starts_with("Network error:");
                    if retry && theme::button(ui, "Retry connection", &theme::SECONDARY, theme::CONTROL_HEIGHT).clicked() {
                        self.leave();
                        self.join(ui.ctx());
                    }
                    ui.add(egui::Label::new(egui::RichText::new(&status).color(theme::TEXT_MUTED)).truncate())
                        .on_hover_text(&status);
                });
            });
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
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let settings = Settings {
            nick: self.nick.trim().to_owned(),
            last_room: self.room_name.trim().to_owned(),
            quality: Some(self.quality),
            rooms: self.saved_rooms.clone(),
            layout: self.layout,
            hide_own_stream: self.hide_own_stream,
        };
        eframe::set_value(storage, SETTINGS_KEY, &settings);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.crash_notice_modal(&ctx);
        if self.room.is_none() {
            egui::CentralPanel::default().show(ui, |ui| self.join_screen(ui));
            self.toast_overlay(&ctx);
            return;
        }
        self.upload_frames(&ctx);
        self.handle_keys(&ctx);
        if let Some(room) = &mut self.room {
            room.sync_system_audio();
        }
        if !self.theater {
            egui::Panel::top("topbar")
                .exact_size(48.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(theme::SURFACE).inner_margin(egui::Margin::symmetric(12, 0)))
                .show(ui, |ui| self.topbar(ui));
            self.room_status(ui);
            egui::Panel::right("people")
                .exact_size(235.0)
                .resizable(false)
                .frame(egui::Frame::new().fill(theme::SURFACE))
                .show(ui, |ui| self.people_panel(ui));
        } else if let Some(room) = &mut self.room {
            let sharing = room.shared.view.lock().unwrap().sharing;
            if sharing {
                egui::Panel::top("fullscreen_share")
                    .exact_size(36.0)
                    .resizable(false)
                    .show(ui, |ui| {
                        ui.horizontal_centered(|ui| {
                            if topbar::stop_button(ui) {
                                room.stop_share();
                            }
                        });
                    });
            }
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

/// Same name first; a window whose title changed is still found through its app's process id,
/// which survives our restart. Screens have no process id and match by name only.
fn find_same_source(sources: &[capture::Source], shared: &crate::crash::SharedSource) -> Option<usize> {
    let same_name = |source: &capture::Source| shared.label.as_deref() == Some(source.label.as_str());
    let same_app = |source: &capture::Source| shared.process_id.is_some() && source.process_id == shared.process_id;
    sources
        .iter()
        .position(|source| same_name(source) && source.process_id == shared.process_id)
        .or_else(|| sources.iter().position(same_app))
}

// Source carries a Windows-only capture target, so it can only be built by hand elsewhere.
#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;
    use crate::crash::SharedSource;

    fn source(label: &str, process_id: Option<u32>) -> capture::Source {
        capture::Source { label: label.into(), process_id }
    }

    #[test]
    fn finds_the_same_source_after_a_restart() {
        let sources = [source("Screen 1", None), source("Docs - Browser", Some(7)), source("Mail - Browser", Some(7))];
        let shared = |label: &str, process_id| SharedSource { label: Some(label.into()), process_id, camera: false };

        assert_eq!(find_same_source(&sources, &shared("Screen 1", None)), Some(0));
        assert_eq!(find_same_source(&sources, &shared("Mail - Browser", Some(7))), Some(2));
        // The window's title changed while we restarted: same app still matches.
        assert_eq!(find_same_source(&sources, &shared("Chat - Browser", Some(7))), Some(1));
        assert_eq!(find_same_source(&sources, &shared("Screen 2", None)), None);
    }
}
