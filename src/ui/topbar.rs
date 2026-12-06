//! The room's top bar (room and invite | share controls | quality, network, leave) and the
//! picker of what to share.

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, RichText, Stroke};

use super::theme::{self, icon};
use super::{App, update_notice};
use crate::room::{NetworkStatus, Reach};
use crate::sender::Quality;

impl App {
    pub(super) fn topbar(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        let (sharing, network) = {
            let view = room.shared.view.lock().unwrap();
            (view.sharing, view.network)
        };
        let bar = ui.max_rect();
        let mut left_end = bar.left();
        ui.horizontal_centered(|ui| {
            self.room_identity(ui);
            left_end = ui.min_rect().right();
        });

        let mut right_start = bar.right();
        ui.scope_builder(egui::UiBuilder::new().max_rect(bar).layout(Layout::right_to_left(Align::Center)), |ui| {
            self.room_actions(ui, network);
            right_start = ui.min_rect().left();
        });

        // Share controls sit midway between the two sides, using their width from last frame.
        let width_id = egui::Id::unique("share_controls_width");
        let width: f32 = ui.data(|data| data.get_temp(width_id)).unwrap_or(220.0);
        let center_x = (left_end + right_start) / 2.0;
        let rect = egui::Rect::from_center_size(egui::pos2(center_x, bar.center().y), egui::vec2(width, bar.height()));
        if rect.left() > left_end && rect.right() < right_start {
            let used = ui
                .scope_builder(egui::UiBuilder::new().max_rect(rect).layout(Layout::left_to_right(Align::Center)), |ui| {
                    self.share_controls(ui, sharing);
                })
                .response
                .rect;
            ui.data_mut(|data| data.insert_temp(width_id, used.width()));
        }
    }

    /// "# room 🔒" chip and the invite button.
    fn room_identity(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        let (name, password) = (room.name.clone(), room.password.clone());
        theme::fixed_row(ui, theme::CONTROL_HEIGHT, |ui| egui::Frame::new()
            .fill(theme::CONTROL)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(CornerRadius::same(theme::RADIUS))
            .inner_margin(Margin::symmetric(10, 4))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 5.0;
                ui.label(theme::mono("#", 12.0).color(theme::TEXT_MUTED));
                let text = theme::mono(&name, 12.0).color(theme::TEXT);
                ui.add(egui::Label::new(text).truncate()).on_hover_text(&name);
                if !password.is_empty() {
                    ui.label(RichText::new(icon::LOCK_SIMPLE).size(13.0).color(theme::WARN))
                        .on_hover_text("Password protected room");
                }
            }));
        let copy = theme::button(ui, theme::with_icon(icon::COPY, "Copy invite"), &theme::SECONDARY, theme::CONTROL_HEIGHT)
            .on_hover_text("Copy the room name and password");
        if copy.clicked() {
            let invite = if password.is_empty() {
                format!("PeerShare | Room: {name} (open)")
            } else {
                format!("PeerShare | Room: {name} | Password: {password}")
            };
            ui.ctx().copy_text(invite);
            self.show_toast("Invite copied to clipboard");
        }
    }

    /// Share / stop button joined with the "Share audio" checkbox.
    fn share_controls(&mut self, ui: &mut egui::Ui, sharing: bool) {
        theme::fixed_row(ui, 32.0, |ui| egui::Frame::new()
            .fill(theme::CONTROL)
            .stroke(Stroke::new(1.0, theme::BORDER))
            .corner_radius(CornerRadius::same(theme::RADIUS))
            .inner_margin(Margin::same(2))
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let clicked = if sharing {
                    let opacity = theme::pulse(ui);
                    let text = RichText::new(format!("●  Stop sharing")).color(theme::DANGER.gamma_multiply(opacity.max(0.8)));
                    theme::button(ui, text, &theme::danger_soft(), 26.0).clicked()
                } else {
                    theme::button(ui, theme::with_icon(icon::MONITOR, "Share screen"), &theme::PRIMARY, 26.0).clicked()
                };
                if clicked {
                    if sharing {
                        if let Some(room) = &mut self.room {
                            room.stop_share();
                        }
                    } else {
                        self.start_sharing();
                    }
                }
                let Some(room) = &mut self.room else { return };
                let mut share_audio = room.share_audio();
                if theme::checkbox(ui, &mut share_audio, "Share audio").on_hover_text(audio_hint()).changed() {
                    room.set_share_audio(share_audio);
                }
                ui.add_space(4.0);
            }));
    }

    /// Right side, laid out right to left: leave, divider, network badges, quality, update.
    fn room_actions(&mut self, ui: &mut egui::Ui, network: Option<NetworkStatus>) {
        let leave = theme::button(ui, theme::with_icon(icon::SIGN_OUT, "Leave"), &theme::danger_ghost(), theme::CONTROL_HEIGHT);
        if leave.clicked() {
            self.leave();
            return;
        }
        theme::divider(ui);
        if let Some(network) = network {
            let (ipv6_color, ipv6_detail) = if network.ipv6 { (theme::OK, "yes (direct, no NAT)") } else { (theme::TEXT_FAINT, "not available") };
            network_badge(ui, "IPv6", ipv6_color, &format!("IPv6: {ipv6_detail}"));
            let ipv4_color = match network.ipv4 {
                Reach::Good => theme::OK,
                Reach::Limited => theme::WARN,
                Reach::LanOnly => theme::DANGER,
            };
            network_badge(ui, "IPv4", ipv4_color, &format!("IPv4: {}", network.ipv4_detail));
        }
        if let Some(warning) = crate::update::clock_warning() {
            theme::neutral_badge(ui, "Clock", Some(theme::WARN), 255).on_hover_text(warning);
        }
        self.quality_picker(ui);
        update_notice(ui, &self.updates.clone());
    }

    fn quality_picker(&mut self, ui: &mut egui::Ui) {
        let before = self.quality;
        ui.scope(|ui| {
            let widgets = &mut ui.visuals_mut().widgets;
            for state in [&mut widgets.inactive, &mut widgets.hovered, &mut widgets.active, &mut widgets.open] {
                state.corner_radius = CornerRadius::same(255);
            }
            egui::ComboBox::from_id_salt("quality")
                .selected_text(RichText::new(self.quality.label()).size(12.0))
                .show_ui(ui, |ui| {
                    for quality in Quality::ALL {
                        ui.selectable_value(&mut self.quality, quality, quality.label());
                    }
                });
        });
        if self.quality != before
            && let Some(room) = &self.room
        {
            room.set_quality(self.quality);
        }
    }

    /// Modal list of screens and windows (Windows); picking one starts the share.
    pub(super) fn source_picker(&mut self, ctx: &egui::Context) {
        let Some(sources) = &self.picking else { return };
        let mut picked = None;
        let modal = egui::Modal::new(egui::Id::unique("source_picker"))
            .frame(
                egui::Frame::new()
                    .fill(theme::SURFACE)
                    .stroke(Stroke::new(1.0, theme::BORDER))
                    .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
                    .inner_margin(Margin::same(20)),
            )
            .show(ctx, |ui| {
                ui.set_width(420.0);
                ui.label(theme::strong("Share your screen", 15.0).color(theme::TEXT));
                ui.label(RichText::new(audio_hint()).size(11.5).color(theme::TEXT_MUTED));
                ui.add_space(10.0);
                egui::ScrollArea::vertical().max_height(380.0).show(ui, |ui| {
                    let screens = sources.iter().enumerate().filter(|(_, source)| source.process_id.is_none());
                    let windows = sources.iter().enumerate().filter(|(_, source)| source.process_id.is_some());
                    for (title, icon, group) in [
                        ("SCREENS", icon::MONITOR, screens.collect::<Vec<_>>()),
                        ("WINDOWS", icon::APP_WINDOW, windows.collect()),
                    ] {
                        if group.is_empty() {
                            continue;
                        }
                        ui.label(theme::strong(title, 10.5).color(theme::TEXT_FAINT));
                        for (index, source) in group {
                            if source_row(ui, icon, &source.label).clicked() {
                                picked = Some(index);
                            }
                        }
                        ui.add_space(8.0);
                    }
                });
                ui.add_space(6.0);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    theme::button(ui, "Cancel", &theme::SECONDARY, theme::CONTROL_HEIGHT).clicked()
                })
                .inner
            });
        if let Some(index) = picked {
            let source = self.picking.take().expect("checked above").swap_remove(index);
            if let Some(room) = &mut self.room {
                room.start_share(Some(source));
            }
        } else if modal.inner || modal.should_close() {
            self.picking = None;
        }
    }
}

fn audio_hint() -> &'static str {
    if cfg!(windows) {
        "A window shares only that app's sound; a screen shares every app's sound."
    } else {
        "Shares the sound of every app on this computer."
    }
}

fn network_badge(ui: &mut egui::Ui, label: &str, color: egui::Color32, tooltip: &str) {
    theme::neutral_badge(ui, label, Some(color), 255).on_hover_text(tooltip);
}

/// One pickable screen or window: icon and title, highlighted on hover.
fn source_row(ui: &mut egui::Ui, icon: &str, label: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 34.0), egui::Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::same(theme::RADIUS), theme::CONTROL_HOVER);
    }
    let painter = ui.painter();
    let icon_pos = egui::pos2(rect.left() + 18.0, rect.center().y);
    painter.text(icon_pos, egui::Align2::CENTER_CENTER, icon, egui::FontId::proportional(16.0), theme::TEXT_MUTED);
    let text_rect = egui::Rect::from_min_max(egui::pos2(rect.left() + 36.0, rect.top()), rect.right_bottom() - egui::vec2(8.0, 0.0));
    let text = egui::Label::new(RichText::new(label).size(13.0).color(theme::TEXT)).truncate().selectable(false);
    ui.scope_builder(egui::UiBuilder::new().max_rect(text_rect).layout(Layout::left_to_right(Align::Center)), |ui| ui.add(text));
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}
