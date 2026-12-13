//! The People sidebar: everyone in the room; clicking someone who is live focuses their stream.

use std::time::Duration;

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, RichText, Stroke};

use super::theme::{self, icon};
use super::{App, Stream};
use crate::signaling::PeerId;

/// How long a peer may stay "connecting" before we suggest checking the firewall.
const SLOW_CONNECT: Duration = Duration::from_secs(15);

/// One row of the list, copied out of the room view.
struct Person {
    stream: Stream,
    nick: String,
    connected: bool,
    live: bool,
}

impl App {
    pub(super) fn people_panel(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        let (people, stuck) = {
            let view = room.shared.view.lock().unwrap();
            let me = Person {
                stream: Stream::Local,
                nick: self.nick.trim().to_owned(),
                connected: true,
                live: view.sharing,
            };
            let others = view.peers.iter().map(|(id, peer)| Person {
                stream: Stream::Peer(id.clone()),
                nick: if peer.nick.is_empty() { "…".into() } else { peer.nick.clone() },
                connected: peer.connected,
                live: peer.sharing && peer.connected,
            });
            let stuck: Vec<String> = view
                .peers
                .values()
                .filter(|peer| !peer.connected && peer.connecting_since.elapsed() > SLOW_CONNECT)
                .map(|peer| peer.nick.clone())
                .collect();
            (std::iter::once(me).chain(others).collect::<Vec<_>>(), stuck)
        };

        let show_hint = !stuck.is_empty() || firewall_blocked();
        panel_header(ui, &people);
        egui::ScrollArea::vertical().auto_shrink(false).max_height(ui.available_height() - if show_hint { 120.0 } else { 0.0 }).show(ui, |ui| {
            egui::Frame::new().inner_margin(Margin::same(8)).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                for person in &people {
                    let focusable = match &person.stream {
                        Stream::Local => person.live,
                        Stream::Peer(id) => person.live && self.textures.contains_key(id),
                    };
                    let selected = focusable && self.focused.as_ref() == Some(&person.stream);
                    if self.person_row(ui, person, selected, focusable).clicked() && focusable {
                        self.watch_stream(&person.stream);
                    }
                }
            });
        });
        if show_hint {
            connection_hint(ui, &stuck.join(", "));
        }
    }

    fn person_row(&mut self, ui: &mut egui::Ui, person: &Person, selected: bool, focusable: bool) -> egui::Response {
        let is_me = person.stream == Stream::Local;
        let (fill, stroke) = if selected {
            (theme::ACCENT.gamma_multiply(0.15), theme::ACCENT.gamma_multiply(0.4))
        } else if is_me {
            (theme::CONTROL.gamma_multiply(0.6), egui::Color32::TRANSPARENT)
        } else {
            (egui::Color32::TRANSPARENT, egui::Color32::TRANSPARENT)
        };
        // The row senses clicks first, so widgets inside it (the mute toggle) still get theirs.
        let row = ui.scope_builder(egui::UiBuilder::new().sense(egui::Sense::click()), |ui| {
            let hovered = focusable && ui.response().hovered();
            let fill = if hovered && !selected { theme::CONTROL.gamma_multiply(0.5) } else { fill };
            egui::Frame::new()
            .fill(fill)
            .stroke(Stroke::new(1.0, stroke))
            .corner_radius(CornerRadius::same(theme::RADIUS))
            .inner_margin(Margin::symmetric(10, 7))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    theme::avatar(ui, &person.nick, is_me);
                    ui.add_space(2.0);
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let nick = RichText::new(&person.nick).size(12.5).color(theme::TEXT);
                    ui.add(egui::Label::new(nick).truncate());
                    if is_me {
                        ui.label(RichText::new("(you)").size(11.0).color(theme::TEXT_MUTED));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| self.row_status(ui, person));
                });
            });
        });
        let response = row.response;
        if focusable {
            let tooltip = if is_me { "Show your stream".to_owned() } else { format!("Watch {}'s stream", person.nick) };
            return response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text(tooltip);
        }
        response
    }

    /// Right end of a row: connecting note, or LIVE and a mute toggle for peers who share.
    fn row_status(&mut self, ui: &mut egui::Ui, person: &Person) {
        if !person.connected {
            ui.label(RichText::new("connecting…").size(11.0).color(theme::TEXT_FAINT));
            return;
        }
        if person.live && self.stream_hidden(&person.stream) {
            let label = if person.stream == Stream::Local { "Show" } else { "Watch" };
            if theme::button(ui, label, &theme::SECONDARY, 22.0).clicked() {
                self.watch_stream(&person.stream);
            }
            return;
        }
        if let (Stream::Peer(id), true, Some(room)) = (&person.stream, person.live, &self.room) {
            mute_toggle(ui, &room.mixer, id);
        }
        if person.live {
            theme::live_badge(ui, 9.0);
        }
    }
}

fn panel_header(ui: &mut egui::Ui, people: &[Person]) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 40.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, theme::BORDER));
    let title = format!("PEOPLE ({})", people.len());
    painter.text(
        egui::pos2(rect.left() + 14.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        title,
        egui::FontId::new(11.0, theme::semibold()),
        theme::TEXT_MUTED,
    );
    let others = &people[1..];
    let status = if others.is_empty() {
        None
    } else if others.iter().all(|person| person.connected) {
        Some(("P2P OK", theme::OK))
    } else {
        Some(("CONNECTING", theme::WARN))
    };
    if let Some((text, color)) = status {
        painter.text(
            egui::pos2(rect.right() - 14.0, rect.center().y),
            egui::Align2::RIGHT_CENTER,
            text,
            egui::FontId::monospace(11.0),
            color,
        );
    }
}

/// Speaker icon that mutes what we hear from one person.
fn mute_toggle(ui: &mut egui::Ui, mixer: &crate::audio::Mixer, peer: &PeerId) {
    let mut settings = mixer.settings(peer);
    let (icon, color, tooltip) = if settings.muted {
        (icon::SPEAKER_SLASH, theme::DANGER, "Unmute their sound")
    } else {
        (icon::SPEAKER_HIGH, theme::TEXT_MUTED, "Mute their sound")
    };
    let button = egui::Button::new(RichText::new(icon).size(14.0).color(color)).frame(false);
    if ui.add(button).on_hover_text(tooltip).clicked() {
        settings.muted = !settings.muted;
        mixer.set_settings(peer, settings);
    }
}

/// Amber card at the bottom of the sidebar while someone cannot be reached.
fn connection_hint(ui: &mut egui::Ui, stuck: &str) {
    ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
        egui::Frame::new()
            .fill(theme::WARN.gamma_multiply(0.08))
            .stroke(Stroke::new(1.0, theme::WARN.gamma_multiply(0.3)))
            .corner_radius(CornerRadius::same(theme::RADIUS))
            .outer_margin(Margin::same(8))
            .inner_margin(Margin::same(10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let (title, detail) = if firewall_blocked() {
                    ("Windows Firewall is blocking PeerShare.".to_owned(), "Others can't connect to you until you allow it.")
                } else {
                    (format!("Can't reach {stuck} yet."), "Everyone on Windows must allow PeerShare through the firewall.")
                };
                ui.label(RichText::new(format!("{}  {title}", icon::WARNING)).size(12.0).color(theme::WARN));
                ui.label(
                    RichText::new(detail)
                        .size(11.0)
                        .color(theme::TEXT_MUTED),
                );
                #[cfg(windows)]
                if theme::button(ui, "Allow through firewall", &theme::SECONDARY, 26.0).clicked() {
                    crate::firewall::allow_this_app(ui.ctx().clone());
                }
            });
    });
}

fn firewall_blocked() -> bool {
    #[cfg(windows)]
    return crate::firewall::is_blocked();
    #[cfg(not(windows))]
    false
}
