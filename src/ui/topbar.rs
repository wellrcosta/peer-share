//! The room's top bar (room and invite | share controls | quality, network, leave) and the
//! picker of what to share.

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, RichText, Stroke};

use super::theme::{self, icon};
use super::{App, StageLayout, update_notice};
use crate::room::{NetworkStatus, Reach};
use crate::sender::Quality;

impl App {
    pub(super) fn topbar(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        let (sharing, network) = {
            let view = room.shared.view.lock().unwrap();
            (view.sharing, view.network)
        };
        ui.horizontal_centered(|ui| {
            self.share_controls(ui, sharing);
            theme::divider(ui);
            self.room_identity(ui);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                self.room_actions(ui, network);
            });
        });
    }

    fn room_identity(&mut self, ui: &mut egui::Ui) {
        let Some(room) = &self.room else { return };
        let (name, password) = (room.name.clone(), room.password.clone());
        ui.allocate_ui_with_layout(egui::vec2(120.0, theme::CONTROL_HEIGHT), Layout::left_to_right(Align::Center), |ui| {
            ui.spacing_mut().item_spacing.x = 5.0;
            if !password.is_empty() {
                ui.label(RichText::new(icon::LOCK_SIMPLE).size(13.0).color(theme::WARN))
                    .on_hover_text("Password protected room");
            }
            let text = theme::mono(format!("# {name}"), 12.0).color(theme::TEXT);
            ui.add(egui::Label::new(text).truncate()).on_hover_text(&name);
        });
        let (label, hint, confirmation) = if password.is_empty() {
            ("Copy invite", "Copy an invite to this open room", "Open-room invite copied")
        } else {
            ("Copy invite + password", "Anyone with this invite can join the room. Share it only with your guests.", "Invite copied with password")
        };
        let copy = theme::button(ui, theme::with_icon(icon::COPY, label), &theme::SECONDARY, theme::CONTROL_HEIGHT)
            .on_hover_text(hint);
        if copy.clicked() {
            ui.ctx().copy_text(super::join::format_invite(&name, &password));
            self.show_toast(confirmation);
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
                ui.spacing_mut().item_spacing.x = 12.0;
                if sharing {
                    if stop_button(ui)
                        && let Some(room) = &mut self.room
                    {
                        room.stop_share();
                    }
                } else {
                    if theme::button(ui, theme::with_icon(icon::MONITOR, "Choose what to share"), &theme::PRIMARY, 26.0).clicked() {
                        self.start_sharing();
                    }
                    camera_button(ui, &mut self.room);
                }
                let Some(room) = &mut self.room else { return };
                let mut share_audio = room.share_audio();
                let label = if cfg!(windows) { "Share audio" } else { "Share all app audio" };
                if theme::checkbox(ui, &mut share_audio, label).on_hover_text(audio_hint()).changed() {
                    room.set_share_audio(share_audio);
                }
                ui.add_space(4.0);
            }));
    }

    /// Right side, laid out right to left: leave, divider, network diagnostics, quality, update.
    fn room_actions(&mut self, ui: &mut egui::Ui, network: Option<NetworkStatus>) {
        let leave = theme::button(ui, theme::with_icon(icon::SIGN_OUT, "Leave"), &theme::danger_ghost(), theme::CONTROL_HEIGHT);
        if leave.clicked() {
            self.leave();
            return;
        }
        theme::divider(ui);
        if let Some(network) = network {
            ui.menu_button("Network", |ui| {
                let (ipv6_color, ipv6_detail) = if network.ipv6 { (theme::OK, "yes (direct, no NAT)") } else { (theme::TEXT_FAINT, "not available") };
                ui.horizontal(|ui| {
                    network_badge(ui, "IPv6", ipv6_color, ipv6_detail);
                    ui.label(ipv6_detail);
                });
                let ipv4_color = match network.ipv4 {
                    Reach::Good => theme::OK,
                    Reach::Limited => theme::WARN,
                    Reach::LanOnly => theme::DANGER,
                };
                ui.horizontal(|ui| {
                    network_badge(ui, "IPv4", ipv4_color, network.ipv4_detail);
                    ui.label(network.ipv4_detail);
                });
            });
        }
        self.quality_picker(ui);
        self.layout_picker(ui);
        let has_update_notice = !matches!(*self.updates.lock().unwrap(), crate::update::UpdateState::UpToDate);
        if has_update_notice {
            ui.menu_button("Update", |ui| update_notice(ui, &self.updates));
        }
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

    fn layout_picker(&mut self, ui: &mut egui::Ui) {
        egui::ComboBox::from_id_salt("layout")
            .selected_text(RichText::new(theme::with_icon(icon::SQUARES_FOUR, self.layout.label())).size(12.0))
            .show_ui(ui, |ui| {
                for layout in StageLayout::ALL {
                    ui.selectable_value(&mut self.layout, layout, layout.label());
                }
                ui.separator();
                let mut show_own = !self.hide_own_stream;
                ui.checkbox(&mut show_own, "Show my stream").on_hover_text("Hiding it here keeps it going out live");
                self.hide_own_stream = !show_own;
            })
            .response
            .on_hover_text("How open streams are arranged");
    }

    /// Confirm the screen or window and audio scope before starting a Windows share.
    pub(super) fn source_picker(&mut self, ctx: &egui::Context) {
        let Some(sources) = &self.picking else { return };
        let mut selected = self.selected_source;
        let mut share_audio = self.picker_audio;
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
                ui.label(theme::strong("Choose what to share", 15.0).color(theme::TEXT));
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
                            let label = theme::with_icon(icon, &source.label);
                            let row = egui::Button::selectable(selected == Some(index), label)
                                .min_size(egui::vec2(ui.available_width(), 30.0))
                                .truncate();
                            if ui.add(row).on_hover_text(&source.label).clicked() {
                                selected = Some(index);
                            }
                        }
                        ui.add_space(8.0);
                    }
                });
                ui.add_space(6.0);
                if let Some(index) = selected {
                    let source = &sources[index];
                    let name = egui::Label::new(RichText::new(&source.label).strong()).truncate();
                    ui.add(name).on_hover_text(&source.label);
                    let scope = if source.process_id.is_some() { "Share this app's audio" } else { "Share all app audio" };
                    theme::checkbox(ui, &mut share_audio, scope);
                }
                let mut confirmed = false;
                let mut cancelled = false;
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    confirmed = ui.add_enabled_ui(selected.is_some(), |ui| {
                        theme::button(ui, "Start sharing", &theme::PRIMARY, theme::CONTROL_HEIGHT).clicked()
                    }).inner;
                    cancelled = theme::button(ui, "Cancel", &theme::SECONDARY, theme::CONTROL_HEIGHT).clicked();
                });
                (confirmed, cancelled)
            });
        self.selected_source = selected;
        self.picker_audio = share_audio;
        if let Some(index) = selected.filter(|_| modal.inner.0) {
            let source = self.picking.take().expect("picker is open").swap_remove(index);
            if let Some(room) = &mut self.room {
                room.set_share_audio(share_audio);
                room.start_share(Some(source));
            }
        } else if modal.inner.1 || modal.should_close() {
            self.picking = None;
        }
    }
}

/// Shares the camera instead of a screen; only one of them goes out at a time for now.
pub(super) fn camera_button(ui: &mut egui::Ui, room: &mut Option<crate::room::Room>) {
    let clicked = theme::button(ui, theme::with_icon(icon::USER, "Camera"), &theme::SECONDARY, 26.0)
        .on_hover_text("Share your camera instead of your screen")
        .clicked();
    if clicked && let Some(room) = room {
        room.start_camera();
    }
}

pub(super) fn stop_button(ui: &mut egui::Ui) -> bool {
    let text = RichText::new("●  Stop sharing").color(theme::DANGER);
    theme::button(ui, text, &theme::danger_soft(), 26.0).clicked()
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
