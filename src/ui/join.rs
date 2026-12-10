//! The join card: nickname, room (with a random one on a click) and an optional password.

use std::hash::{BuildHasher, RandomState};

use eframe::egui::{self, Align, CornerRadius, Margin, RichText, Stroke};

use super::theme::{self, icon};
use super::{App, update_notice};

const CARD_WIDTH: f32 = 360.0;
const FIELD_HEIGHT: f32 = 36.0;
/// Room for the icon drawn inside the left edge of a field.
const ICON_INSET: i8 = 32;

impl App {
    pub(super) fn join_screen(&mut self, ui: &mut egui::Ui) {
        // Centered vertically using the card height measured on the previous frame.
        let height_id = egui::Id::unique("join_card_height");
        let content_height: f32 = ui.data(|data| data.get_temp(height_id)).unwrap_or(500.0);
        egui::ScrollArea::vertical().auto_shrink(false).show(ui, |ui| ui.vertical_centered(|ui| {
            ui.add_space(((ui.available_height() - content_height) / 2.0).max(16.0));
            let top = ui.cursor().top();
            egui::Frame::new()
                .fill(theme::SURFACE)
                .stroke(Stroke::new(1.0, theme::BORDER))
                .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
                .inner_margin(Margin::same(24))
                .shadow(egui::Shadow {
                    offset: [0, 12],
                    blur: 32,
                    spread: 0,
                    color: egui::Color32::from_black_alpha(110),
                })
                .show(ui, |ui| {
                    ui.set_width(CARD_WIDTH - 48.0);
                    self.join_card(ui);
                });
            if !self.saved_rooms.is_empty() {
                ui.add_space(12.0);
                self.saved_rooms_card(ui);
            }
            ui.add_space(12.0);
            update_notice(ui, &self.updates);
            ui.data_mut(|data| data.insert_temp(height_id, ui.cursor().top() - top));
        }));
    }

    /// Rooms kept from earlier joins: click to join again, ✕ to forget.
    fn saved_rooms_card(&mut self, ui: &mut egui::Ui) {
        let mut chosen = None;
        let mut forgotten = None;
        egui::Frame::new()
            .fill(theme::SURFACE)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
            .inner_margin(Margin::symmetric(12, 12))
            .show(ui, |ui| {
                ui.set_width(CARD_WIDTH - 24.0);
                ui.with_layout(egui::Layout::top_down(Align::Min), |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(4.0);
                        ui.label(theme::strong("SAVED ROOMS", 10.5).color(theme::TEXT_FAINT));
                    });
                    ui.spacing_mut().item_spacing.y = 2.0;
                    for (index, room) in self.saved_rooms.iter().enumerate() {
                        match saved_room_row(ui, room) {
                            Some(RowAction::Join) => chosen = Some(index),
                            Some(RowAction::Forget) => forgotten = Some(index),
                            None => {}
                        }
                    }
                });
            });
        if let Some(index) = forgotten {
            self.saved_rooms.remove(index);
        } else if let Some(index) = chosen {
            let room = self.saved_rooms[index].clone();
            self.room_name = room.name;
            self.password = room.password;
            self.save_room = true;
            if self.nick.trim().is_empty() {
                self.show_toast("Enter a nickname first");
            } else {
                self.join(ui.ctx());
            }
        }
    }

    fn join_card(&mut self, ui: &mut egui::Ui) {
        card_header(ui);
        ui.add_space(20.0);
        ui.with_layout(egui::Layout::top_down(Align::Min), |ui| self.join_form(ui));
    }

    fn join_form(&mut self, ui: &mut egui::Ui) {
        let room_id = ui.make_persistent_id("room_input");
        if ui.memory(|memory| memory.has_focus(room_id)) {
            ui.input_mut(|input| {
                input.events.retain(|event| {
                    if let egui::Event::Paste(text) = event
                        && let Some((room, password)) = parse_invite(text)
                    {
                        self.room_name = room;
                        self.password = password;
                        self.show_password = false;
                        self.save_room = false;
                        return false;
                    }
                    true
                });
            });
        }
        field_label(ui, "Nickname", None);
        let nick_field = Field { icon: Some(icon::USER), ..Field::default() };
        let nick = text_field(ui, &mut self.nick, "Your nickname", 24, &nick_field);

        ui.add_space(14.0);
        field_label(ui, "Room", Some("(or paste an invite)"));
        let mut room = None;
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let dice_width = FIELD_HEIGHT;
            let room_field = Field {
                id: Some(room_id),
                icon: Some("#"),
                monospace: true,
                reserve_right: dice_width + 6.0,
                ..Field::default()
            };
            room = Some(text_field(ui, &mut self.room_name, "e.g. room-8492", 64, &room_field));
            let dice = ui
                .add(egui::Button::new(RichText::new(icon::DICE_FIVE).size(16.0)).min_size(egui::vec2(dice_width, FIELD_HEIGHT)))
                .on_hover_text("Generate a random room");
            if dice.clicked() {
                self.room_name = random_room();
            }
        });

        ui.add_space(14.0);
        field_label(ui, "Password", Some("(Optional)"));
        let password_field = Field {
            icon: Some(icon::LOCK_SIMPLE),
            hidden: Some(!self.show_password),
            ..Field::default()
        };
        let password = text_field(ui, &mut self.password, "••••••••", 128, &password_field);
        self.password_eye(ui, password.rect);
        ui.add_space(4.0);
        ui.label(RichText::new("Leave blank for an open room").size(11.0).color(theme::TEXT_FAINT));
        ui.add_space(8.0);
        let save_label = if self.password.is_empty() { "Save this room" } else { "Save this room and password" };
        theme::checkbox(ui, &mut self.save_room, save_label)
            .on_hover_text("Kept in PeerShare's data folder on this computer. The password is stored unencrypted.");

        ui.add_space(18.0);
        let ready = !self.nick.trim().is_empty() && !self.room_name.trim().is_empty();
        let pressed_enter = [Some(&nick), room.as_ref(), Some(&password)]
            .into_iter()
            .flatten()
            .any(|field| field.lost_focus())
            && ui.input(|input| input.key_pressed(egui::Key::Enter));
        let join_text = RichText::new(format!("Join  {}", icon::ARROW_RIGHT)).size(13.0).color(egui::Color32::WHITE);
        let clicked = ui
            .add_enabled_ui(ready, |ui| {
                // Justified: full width with the label centered.
                ui.with_layout(egui::Layout::top_down_justified(Align::Center), |ui| {
                    theme::button(ui, join_text, &theme::PRIMARY, 38.0)
                })
                .inner
            })
            .inner
            .clicked();
        if ready && (clicked || pressed_enter) {
            self.join(ui.ctx());
        }

        ui.add_space(18.0);
        card_footer(ui);
    }

    /// Show/hide toggle drawn over the right end of the password field.
    fn password_eye(&mut self, ui: &mut egui::Ui, field: egui::Rect) {
        let rect = egui::Rect::from_center_size(egui::pos2(field.right() - 18.0, field.center().y), egui::vec2(24.0, 24.0));
        let eye = if self.show_password { icon::EYE_SLASH } else { icon::EYE };
        let response = ui
            .put(rect, egui::Button::new(RichText::new(eye).size(15.0).color(theme::TEXT_MUTED)).frame(false))
            .on_hover_text("Show / hide password");
        if response.clicked() {
            self.show_password = !self.show_password;
        }
    }
}

fn card_header(ui: &mut egui::Ui) {
    ui.vertical_centered(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(44.0, 44.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect(
            rect,
            CornerRadius::same(theme::CARD_RADIUS),
            theme::ACCENT.gamma_multiply(0.1),
            Stroke::new(1.0, theme::ACCENT.gamma_multiply(0.25)),
            egui::StrokeKind::Inside,
        );
        painter.text(rect.center(), egui::Align2::CENTER_CENTER, icon::SCREENCAST, egui::FontId::proportional(22.0), theme::ACCENT);
        ui.add_space(8.0);
        ui.label(theme::strong("PeerShare", 18.0).color(theme::TEXT));
        ui.label(RichText::new("Lightweight P2P screen sharing").size(12.0).color(theme::TEXT_MUTED));
    });
}

fn field_label(ui: &mut egui::Ui, label: &str, note: Option<&str>) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.label(RichText::new(label).size(12.0).color(theme::TEXT_SOFT));
        if let Some(note) = note {
            ui.label(RichText::new(note).size(12.0).color(theme::TEXT_FAINT));
        }
    });
    ui.add_space(2.0);
}

/// How a text field looks beyond its text.
#[derive(Default)]
struct Field<'a> {
    id: Option<egui::Id>,
    /// Drawn inside the left edge: an icon, or "#" for the room.
    icon: Option<&'a str>,
    monospace: bool,
    /// Some for a password field: whether its text is hidden right now.
    hidden: Option<bool>,
    /// Width left free on the right, for a button next to the field.
    reserve_right: f32,
}

/// Full-width single-line input.
fn text_field(ui: &mut egui::Ui, text: &mut String, hint: &str, max_chars: usize, field: &Field) -> egui::Response {
    let left = if field.icon.is_some() { ICON_INSET } else { 12 };
    let right = if field.hidden.is_some() { ICON_INSET } else { 12 };
    let width = ui.available_width() - field.reserve_right;
    let mut edit = egui::TextEdit::singleline(text)
        .hint_text(RichText::new(hint).color(theme::TEXT_FAINT))
        .char_limit(max_chars)
        .password(field.hidden.unwrap_or(false))
        .margin(Margin { left, right, top: 0, bottom: 0 })
        .align(egui::Align2::LEFT_CENTER)
        .min_size(egui::vec2(width, FIELD_HEIGHT))
        .desired_width(width);
    if field.monospace {
        edit = edit.font(egui::TextStyle::Monospace);
    }
    if let Some(id) = field.id {
        edit = edit.id(id);
    }
    let response = ui.add(edit);
    if let Some(icon) = field.icon {
        let font = if field.monospace { egui::FontId::monospace(12.0) } else { egui::FontId::proportional(15.0) };
        let position = egui::pos2(response.rect.left() + 16.0, response.rect.center().y);
        ui.painter().text(position, egui::Align2::CENTER_CENTER, icon, font, theme::TEXT_FAINT);
    }
    response
}

fn card_footer(ui: &mut egui::Ui) {
    let (line, _) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 1.0), egui::Sense::hover());
    ui.painter().rect_filled(line, 0.0, theme::BORDER);
    ui.add_space(10.0);
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        theme::dot(ui, theme::OK, 3.0);
        ui.label(RichText::new("WebRTC · Direct P2P").size(11.0).color(theme::TEXT_FAINT));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            ui.label(theme::mono(concat!("v", env!("CARGO_PKG_VERSION")), 11.0).color(theme::TEXT_FAINT));
        });
    });
}

fn random_room() -> String {
    let number = RandomState::new().hash_one(std::time::Instant::now()) % 9000 + 1000;
    format!("room-{number}")
}

enum RowAction {
    Join,
    Forget,
}

/// "# room 🔒 … ✕": joins on click; the ✕ forgets it.
fn saved_room_row(ui: &mut egui::Ui, room: &super::SavedRoom) -> Option<RowAction> {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 32.0), egui::Sense::click());
    let response = response.on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Join this room");
    if response.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(theme::RADIUS), theme::CONTROL_HOVER);
    }
    let painter = ui.painter();
    let left = egui::pos2(rect.left() + 10.0, rect.center().y);
    painter.text(left, egui::Align2::LEFT_CENTER, "#", egui::FontId::monospace(12.0), theme::TEXT_FAINT);
    let name = painter.text(left + egui::vec2(14.0, 0.0), egui::Align2::LEFT_CENTER, &room.name, egui::FontId::monospace(12.5), theme::TEXT);
    if !room.password.is_empty() {
        let lock = egui::pos2(name.right() + 8.0, rect.center().y);
        painter.text(lock, egui::Align2::LEFT_CENTER, icon::LOCK_SIMPLE, egui::FontId::proportional(13.0), theme::WARN);
    }
    let forget_rect = egui::Rect::from_center_size(egui::pos2(rect.right() - 16.0, rect.center().y), egui::vec2(24.0, 24.0));
    let forget = ui
        .put(forget_rect, egui::Button::new(RichText::new(icon::X).size(13.0).color(theme::TEXT_FAINT)).frame(false))
        .on_hover_text("Forget this room");
    if forget.clicked() {
        Some(RowAction::Forget)
    } else if response.clicked() {
        Some(RowAction::Join)
    } else {
        None
    }
}

const INVITE_PREFIX: &str = "PeerShare | Room: ";
const PASSWORD_SEPARATOR: &str = " | Password: ";
const STRUCTURED_INVITE_PREFIX: &str = "PeerShare invite: ";

pub(super) fn format_invite(room: &str, password: &str) -> String {
    if room.contains(PASSWORD_SEPARATOR) || password.ends_with(char::is_whitespace) {
        let fields = serde_json::json!({ "room": room, "password": password });
        return format!("{STRUCTURED_INVITE_PREFIX}{fields}");
    }
    if password.is_empty() {
        format!("{INVITE_PREFIX}{room} (open)")
    } else {
        format!("{INVITE_PREFIX}{room}{PASSWORD_SEPARATOR}{password}")
    }
}

fn parse_invite(text: &str) -> Option<(String, String)> {
    let text = text.trim_end_matches(['\r', '\n']);
    let (room, password) = if let Some(fields) = text.strip_prefix(STRUCTURED_INVITE_PREFIX) {
        let fields: serde_json::Value = serde_json::from_str(fields).ok()?;
        (fields.get("room")?.as_str()?.to_owned(), fields.get("password")?.as_str()?.to_owned())
    } else {
        let fields = text.strip_prefix(INVITE_PREFIX)?;
        if let Some((room, password)) = fields.split_once(PASSWORD_SEPARATOR) {
            (room.to_owned(), password.to_owned())
        } else {
            (fields.strip_suffix(" (open)")?.to_owned(), String::new())
        }
    };

    if room.trim().is_empty() || room.chars().count() > 64 || password.chars().count() > 128
        || room.contains(['\r', '\n']) || password.contains(['\r', '\n'])
    {
        return None;
    }
    Some((room, password))
}

#[cfg(test)]
mod invite_tests {
    use super::*;

    #[test]
    fn copied_invites_round_trip() {
        for (room, password) in [
            ("movie-night", ""),
            ("movie-night (open)", ""),
            ("movie-night", "secret (open)"),
            ("movie-night | Password: room-name", ""),
            ("movie-night", "password with trailing space "),
        ] {
            assert_eq!(parse_invite(&format_invite(room, password)), Some((room.into(), password.into())));
        }
        assert_eq!(parse_invite("movie-night"), None);
        assert_eq!(parse_invite("PeerShare | Room: movie-night | Password: secret"), Some(("movie-night".into(), "secret".into())));
    }
}
