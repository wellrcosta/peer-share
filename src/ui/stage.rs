//! The stage: an empty state, every open stream in the chosen layout, or one stream focused
//! with its controls.

use eframe::egui::{self, Align, CornerRadius, Layout, Margin, Rect, RichText, Stroke};

use super::theme::{self, icon};
use super::{App, StageLayout, Stream};
use crate::room::{LinkStats, ReceiveStats};

const TILE_GAP: f32 = 8.0;
const CARD_HEADER: f32 = 40.0;
const CARD_FOOTER: f32 = 34.0;
const LOCAL_FOOTER: f32 = 52.0;
/// Share of the stage height taken by the strip of small streams in the Spotlight layout.
const SPOTLIGHT_STRIP: f32 = 0.22;
/// The strip always has room for this many, so two or three small streams stay small.
const SPOTLIGHT_MIN_SLOTS: usize = 4;

impl App {
    pub(super) fn stage(&mut self, ui: &mut egui::Ui) {
        let streams = self.streams();
        if self.focused.as_ref().is_some_and(|focused| !streams.contains(focused)) {
            self.focused = None;
        }
        let shown = match (&self.focused, streams.as_slice()) {
            (Some(focused), _) => Some(focused.clone()),
            (None, [only]) => Some(only.clone()),
            _ => None,
        };
        match shown {
            Some(stream) => self.focused_card(ui, &stream, streams.len() > 1),
            None if streams.is_empty() => self.empty_state(ui),
            None => self.arranged(ui, &streams),
        }
    }

    fn empty_state(&mut self, ui: &mut egui::Ui) {
        let area = ui.available_rect_before_wrap();
        let card = Rect::from_center_size(area.center(), egui::vec2(area.width().min(448.0), 240.0));
        let painter = ui.painter();
        painter.rect_filled(card, CornerRadius::same(12), theme::SURFACE.gamma_multiply(0.4));
        theme::dashed_rect(painter, card.shrink(0.5), 12.0, theme::BORDER);

        let content = card.shrink2(egui::vec2(32.0, 30.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(content).layout(Layout::top_down(Align::Center)), |ui| {
            let (circle, _) = ui.allocate_exact_size(egui::vec2(48.0, 48.0), egui::Sense::hover());
            ui.painter().circle(circle.center(), 23.5, theme::CONTROL, Stroke::new(1.0, theme::BORDER));
            ui.painter().text(circle.center(), egui::Align2::CENTER_CENTER, icon::MONITOR, egui::FontId::proportional(22.0), theme::TEXT_MUTED);
            ui.add_space(8.0);
            let own_hidden = self.hide_own_stream && self.sharing();
            let (title, detail) = if own_hidden {
                ("Your stream is hidden here.", "It is still going out live to the room.")
            } else if self.textures.is_empty() {
                ("Nobody is sharing yet.", "Waiting for a stream in this room…")
            } else {
                ("No streams open.", "Select Watch next to a live participant to reopen their stream.")
            };
            ui.label(theme::strong(title, 13.5).color(theme::TEXT));
            ui.add_space(2.0);
            ui.label(RichText::new(detail).size(11.0).color(theme::TEXT_MUTED));
            ui.add_space(14.0);
            if own_hidden {
                if theme::button(ui, theme::with_icon(icon::EYE, "Show my stream"), &theme::PRIMARY, 30.0).clicked() {
                    self.watch_stream(&Stream::Local);
                }
                return;
            }
            let action = if cfg!(windows) {
                "Choose what to share"
            } else if self.room.as_ref().is_some_and(|room| room.share_audio()) {
                "Choose screen (with all app audio)"
            } else {
                "Choose screen (video only)"
            };
            let label = theme::with_icon(icon::SCREENCAST, action);
            if theme::button(ui, label, &theme::PRIMARY, 30.0).clicked() {
                self.start_sharing();
            }
            ui.add_space(6.0);
            super::topbar::camera_button(ui, &mut self.room);
        });
    }

    /// Every open stream as a tile. A click focuses it; in Spotlight a small one becomes the large one.
    fn arranged(&mut self, ui: &mut egui::Ui, streams: &[Stream]) {
        let mut ordered = streams.to_vec();
        let spotlit = self.spotlight.as_ref().and_then(|stream| ordered.iter().position(|other| other == stream));
        if self.layout == StageLayout::Spotlight
            && let Some(index) = spotlit
        {
            let large = ordered.remove(index);
            ordered.insert(0, large);
        }
        let rects = tile_rects(self.layout, ui.available_rect_before_wrap(), ordered.len());
        for (index, (stream, rect)) in ordered.iter().zip(rects).enumerate() {
            let response = ui
                .interact(rect, egui::Id::unique(("tile", stream)), egui::Sense::click())
                .on_hover_cursor(egui::CursorIcon::PointingHand);
            self.tile(ui, rect, stream, response.hovered());
            let tip = if *stream == Stream::Local { "Hide your stream here (it stays live)" } else { "Close stream" };
            let closed = ui.scope_builder(
                egui::UiBuilder::new().max_rect(rect.shrink(8.0)).layout(Layout::right_to_left(Align::Min)),
                |ui| theme::icon_button(ui, icon::X, tip).clicked(),
            ).inner;
            if closed {
                self.close_stream(ui.ctx(), stream);
                continue;
            }
            if !response.clicked() {
                continue;
            }
            if self.layout == StageLayout::Spotlight && index > 0 {
                self.spotlight = Some(stream.clone());
            } else {
                self.focused = Some(stream.clone());
            }
        }
    }

    fn tile(&self, ui: &mut egui::Ui, rect: Rect, stream: &Stream, hovered: bool) {
        let painter = ui.painter_at(rect);
        let local = *stream == Stream::Local;
        painter.rect_filled(rect, CornerRadius::same(theme::CARD_RADIUS), theme::VIDEO_BG);
        if let Some(texture) = self.texture(stream) {
            egui::Image::new(texture)
                .corner_radius(CornerRadius::same(theme::CARD_RADIUS))
                .paint_at(ui, fit_rect(texture.resolution_vec2(), rect.shrink(1.0)));
        } else {
            painter.text(rect.center(), egui::Align2::CENTER_CENTER, preview_placeholder(self.preview), egui::FontId::proportional(12.0), theme::TEXT_MUTED);
        }
        let border = match (local, hovered) {
            (_, true) => Stroke::new(2.0, theme::ACCENT),
            (true, false) => Stroke::new(2.0, theme::DANGER.gamma_multiply(0.6)),
            (false, false) => Stroke::new(1.0, theme::BORDER),
        };
        painter.rect_stroke(rect, CornerRadius::same(theme::CARD_RADIUS), border, egui::StrokeKind::Inside);

        // Name tag in the top-left corner.
        let tag = Rect::from_min_size(rect.min + egui::vec2(10.0, 10.0), egui::vec2(rect.width() - 20.0, 22.0));
        ui.scope_builder(egui::UiBuilder::new().max_rect(tag).layout(Layout::left_to_right(Align::Center)), |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            theme::live_badge(ui, 9.0);
            let name = theme::Badge {
                fill: theme::TOAST_BG.gamma_multiply(0.85),
                stroke: egui::Color32::TRANSPARENT,
                text: theme::TEXT,
                dot: None,
                radius: 4,
            };
            theme::badge(ui, &self.stream_name(stream), egui::FontId::proportional(12.0), &name, 22.0);
        });
    }

    fn focused_card(&mut self, ui: &mut egui::Ui, stream: &Stream, can_go_back: bool) {
        let local = *stream == Stream::Local;
        let border = if local { Stroke::new(2.0, theme::DANGER.gamma_multiply(0.6)) } else { Stroke::new(1.0, theme::BORDER) };
        let radius = if self.theater { 0 } else { theme::CARD_RADIUS };
        let rect = ui.available_rect_before_wrap();
        ui.painter().rect_filled(rect, CornerRadius::same(radius), theme::VIDEO_BG);

        let header = Rect::from_min_size(rect.min, egui::vec2(rect.width(), CARD_HEADER));
        let footer_height = if local { LOCAL_FOOTER } else { CARD_FOOTER };
        let footer = Rect::from_min_max(egui::pos2(rect.left(), rect.bottom() - footer_height), rect.right_bottom());
        let body = Rect::from_min_max(header.left_bottom(), footer.right_top());
        let painter = ui.painter();
        painter.rect_filled(header, CornerRadius { nw: radius, ne: radius, sw: 0, se: 0 }, theme::SURFACE.gamma_multiply(0.95));
        painter.hline(header.x_range(), header.bottom(), Stroke::new(1.0, theme::BORDER));
        painter.rect_filled(footer, CornerRadius { nw: 0, ne: 0, sw: radius, se: radius }, theme::SURFACE);
        painter.hline(footer.x_range(), footer.top(), Stroke::new(1.0, theme::BORDER));

        let bar = |rect: Rect| egui::UiBuilder::new().max_rect(rect.shrink2(egui::vec2(12.0, 0.0))).layout(Layout::left_to_right(Align::Center));
        match stream {
            Stream::Local => {
                ui.scope_builder(bar(header), |ui| self.local_header(ui, can_go_back));
                self.local_body(ui, body);
                let metrics = egui::UiBuilder::new()
                    .max_rect(footer.shrink2(egui::vec2(12.0, 5.0)))
                    .layout(Layout::top_down(Align::Min));
                ui.scope_builder(metrics, |ui| self.local_footer(ui));
            }
            Stream::Peer(id) => {
                let (link, receive) = self.peer_stats(id);
                ui.scope_builder(bar(header), |ui| self.peer_header(ui, stream, receive, can_go_back));
                self.peer_body(ui, stream, body);
                ui.scope_builder(bar(footer), |ui| peer_footer(ui, link, can_go_back));
            }
        }
        ui.painter().rect_stroke(rect, CornerRadius::same(radius), border, egui::StrokeKind::Inside);
    }

    fn local_header(&mut self, ui: &mut egui::Ui, can_go_back: bool) {
        let opacity = theme::pulse(ui);
        let (stats, viewers) = self.room.as_ref().map(|room| {
            let view = room.shared.view.lock().unwrap();
            (view.send_stats.clone(), view.receiving_peers)
        }).unwrap_or_default();
        let status = match (stats.width > 0, viewers) {
            (false, _) => "Starting share…".to_owned(),
            (true, 0) => "Live · No viewers".to_owned(),
            (true, 1) => "Live · 1 viewer".to_owned(),
            (true, count) => format!("Live · {count} viewers"),
        };
        let color = if stats.width > 0 { theme::DANGER } else { theme::WARN };
        theme::pill(ui, &status, egui::FontId::monospace(11.0), color, Some(opacity))
            .on_hover_text("Viewers are peers that confirmed receiving your video.");
        let detail = self.room.as_ref().and_then(|room| room.share_label.clone()).unwrap_or_else(|| {
            if stats.width > 0 { format!("{}×{}", stats.width, stats.height) } else { String::new() }
        });
        ui.add(egui::Label::new(RichText::new(detail).size(12.0).color(theme::TEXT_MUTED)).truncate());
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let hide = theme::button(ui, theme::with_icon(icon::X, "Hide"), &theme::SECONDARY, theme::CONTROL_HEIGHT);
            if hide.on_hover_text("Take your stream off your stage; it keeps going out live").clicked() {
                self.close_stream(ui.ctx(), &Stream::Local);
                return;
            }
            self.theater_button(ui);
            if can_go_back {
                self.grid_button(ui);
            }
            let (eye, label) = if self.preview { (icon::EYE_SLASH, "Hide preview") } else { (icon::EYE, "Show preview") };
            let text = RichText::new(theme::with_icon(eye, label)).size(12.0);
            if theme::button(ui, text, &theme::SECONDARY, theme::CONTROL_HEIGHT)
                .on_hover_text("Your stream keeps going out to the room; hiding only saves GPU/CPU here")
                .clicked()
            {
                self.preview = !self.preview;
            }
        });
    }

    fn local_body(&mut self, ui: &mut egui::Ui, body: Rect) {
        let inner = body.shrink(16.0);
        if !self.preview {
            self.preview_paused(ui, inner);
            return;
        }
        match &self.preview_texture {
            Some(texture) => {
                let image_rect = fit_rect(texture.resolution_vec2(), inner);
                egui::Image::new(texture).corner_radius(CornerRadius::same(theme::RADIUS)).paint_at(ui, image_rect);
                ui.painter().rect_stroke(image_rect, CornerRadius::same(theme::RADIUS), Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Outside);
            }
            None => {
                ui.painter().text(inner.center(), egui::Align2::CENTER_CENTER, "Starting capture…", egui::FontId::proportional(13.0), theme::TEXT_MUTED);
            }
        }
    }

    fn preview_paused(&mut self, ui: &mut egui::Ui, area: Rect) {
        let card = Rect::from_center_size(area.center(), egui::vec2(area.width().min(360.0), 170.0));
        ui.painter().rect(card, CornerRadius::same(theme::CARD_RADIUS), theme::SURFACE.gamma_multiply(0.6), Stroke::new(1.0, theme::BORDER), egui::StrokeKind::Inside);
        ui.scope_builder(egui::UiBuilder::new().max_rect(card.shrink(18.0)).layout(Layout::top_down(Align::Center)), |ui| {
            let (circle, _) = ui.allocate_exact_size(egui::vec2(40.0, 40.0), egui::Sense::hover());
            ui.painter().circle(circle.center(), 19.5, theme::OK.gamma_multiply(0.15), Stroke::new(1.0, theme::OK.gamma_multiply(0.3)));
            ui.painter().text(circle.center(), egui::Align2::CENTER_CENTER, icon::LIGHTNING, egui::FontId::proportional(18.0), theme::OK);
            ui.add_space(6.0);
            ui.label(theme::strong("Local preview paused", 12.5).color(theme::TEXT));
            ui.label(RichText::new("Your stream is still going out live. Hiding it here only saves GPU/CPU.").size(11.0).color(theme::TEXT_MUTED));
            ui.add_space(6.0);
            if theme::button(ui, RichText::new("Resume local preview").size(12.0), &theme::SECONDARY, theme::CONTROL_HEIGHT).clicked() {
                self.preview = true;
            }
        });
    }

    fn local_footer(&self, ui: &mut egui::Ui) {
        let stats = self.send_stats();
        let (quality, lowered) = self.quality_in_use();
        let processing_ms = stats.prepare_ms + stats.encode_ms;
        let frame_budget_ms = 1000.0 / quality.fps() as f32;
        let (health, color) = if stats.fps <= 0.0 {
            ("Waiting for frames", theme::WARN)
        } else if processing_ms > frame_budget_ms {
            ("Over frame budget", theme::DANGER)
        } else if processing_ms > frame_budget_ms * 0.75 {
            ("Near frame budget", theme::WARN)
        } else {
            ("Encoder healthy", theme::OK)
        };

        ui.spacing_mut().item_spacing.y = 4.0;
        // Rows of text only: without this each row is CONTROL_HEIGHT tall and the second one
        // spills out of the footer.
        ui.spacing_mut().interact_size.y = 0.0;
        ui.horizontal(|ui| {
            theme::dot(ui, color, 3.0);
            ui.label(theme::mono(health, 11.0).color(color));
            if let Some(reason) = lowered {
                let text = format!("{} · lowered ({})", quality.label(), reason.label());
                let hint = format!("Automatically lowered from {} for everyone watching; it goes back up once things stay stable.", self.quality.label());
                ui.label(theme::mono(&text, 11.0).color(theme::WARN)).on_hover_text(hint);
            } else {
                ui.label(theme::mono(quality.label(), 11.0).color(theme::TEXT_SOFT));
            }
            if stats.fps > 0.0 {
                let encoder = if stats.hardware { "GPU encoder" } else { "CPU encoder" };
                ui.label(theme::mono(encoder, 11.0).color(theme::TEXT_SOFT));
            }
        });

        if stats.fps > 0.0 {
            ui.horizontal(|ui| {
                let sent = format!("Sent: {}×{} · {:.0} fps", stats.width, stats.height, stats.fps);
                ui.label(theme::mono(sent, 11.0).color(theme::TEXT_SOFT));
                let bitrate = format!("Bitrate: {}", format_bitrate(stats.kbps));
                ui.label(theme::mono(bitrate, 11.0).color(theme::TEXT_SOFT));
                let encode = format!("Encode: {processing_ms:.1} ms");
                ui.label(theme::mono(encode, 11.0).color(color))
                    .on_hover_text(format!("Preparation and encoding per frame. Budget: {frame_budget_ms:.1} ms."));
            });
        }
    }

    fn peer_header(&mut self, ui: &mut egui::Ui, stream: &Stream, receive: ReceiveStats, can_go_back: bool) {
        let Stream::Peer(id) = stream else { return };
        theme::live_badge(ui, 10.0);
        ui.label(RichText::new(format!("{}'s screen", self.stream_name(stream))).size(12.5).color(theme::TEXT));
        if let Some(texture) = self.textures.get(id) {
            let [width, height] = texture.resolution();
            let spec = format!("{width}×{height} • {:.0} fps • {} • H.264", receive.fps, format_bitrate(receive.kbps));
            theme::neutral_badge(ui, &spec, None, 4);
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let close = theme::button(ui, theme::with_icon(icon::X, "Close stream"), &theme::SECONDARY, theme::CONTROL_HEIGHT);
            if close.on_hover_text("Stop watching and stay in the room").clicked() {
                self.close_stream(ui.ctx(), stream);
                return;
            }
            self.theater_button(ui);
            if can_go_back {
                self.grid_button(ui);
            }
            let (zoom_label, zoom_tip) = if self.actual_size { ("100%", "Fit to the window") } else { ("Fit", "Show at actual size (1:1 pixels)") };
            let zoom = theme::button(ui, theme::mono(theme::with_icon(icon::MAGNIFYING_GLASS_PLUS, zoom_label), 11.5), &theme::SECONDARY, theme::CONTROL_HEIGHT);
            if zoom.on_hover_text(zoom_tip).clicked() {
                self.actual_size = !self.actual_size;
            }
            if let Some(room) = &self.room {
                volume_control(ui, &room.mixer, id);
            }
        });
    }

    fn peer_body(&mut self, ui: &mut egui::Ui, stream: &Stream, body: Rect) {
        let Some(texture) = self.texture(stream) else { return };
        if !self.actual_size {
            egui::Image::new(texture).paint_at(ui, fit_rect(texture.resolution_vec2(), body.shrink(if self.theater { 0.0 } else { 12.0 })));
            return;
        }
        // Native pixels: one texture pixel per screen pixel, scrollable when bigger than the stage.
        let size = texture.resolution_vec2() / ui.ctx().pixels_per_point();
        ui.scope_builder(egui::UiBuilder::new().max_rect(body), |ui| {
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                let free = (ui.available_size() - size).max(egui::Vec2::ZERO) / 2.0;
                ui.add_space(free.y);
                ui.horizontal(|ui| {
                    ui.add_space(free.x);
                    ui.add(egui::Image::new(texture).fit_to_exact_size(size));
                });
            });
        });
    }

    fn grid_button(&mut self, ui: &mut egui::Ui) {
        if theme::icon_button(ui, icon::SQUARES_FOUR, "Show every stream").clicked() {
            self.focused = None;
        }
    }

    fn theater_button(&mut self, ui: &mut egui::Ui) {
        let (icon, tip) = if self.theater { (icon::CORNERS_IN, "Exit fullscreen (Esc)") } else { (icon::CORNERS_OUT, "Fullscreen (F11)") };
        if theme::icon_button(ui, icon, tip).clicked() {
            let on = !self.theater;
            self.set_theater(Some(ui.ctx()), on);
        }
    }

    fn texture(&self, stream: &Stream) -> Option<&egui::TextureHandle> {
        match stream {
            Stream::Local => self.preview_texture.as_ref().filter(|_| self.preview),
            Stream::Peer(id) => self.textures.get(id),
        }
    }

    fn stream_name(&self, stream: &Stream) -> String {
        match stream {
            Stream::Local => "You".into(),
            Stream::Peer(id) => self
                .room
                .as_ref()
                .and_then(|room| room.shared.view.lock().unwrap().peers.get(id).map(|peer| peer.nick.clone()))
                .unwrap_or_default(),
        }
    }

    fn peer_stats(&self, id: &crate::signaling::PeerId) -> (LinkStats, ReceiveStats) {
        let Some(room) = &self.room else { return Default::default() };
        let view = room.shared.view.lock().unwrap();
        view.peers.get(id).map(|peer| (peer.link, peer.receive)).unwrap_or_default()
    }

    /// The quality the encoder really uses, and why it is below the user's pick, if it is.
    fn quality_in_use(&self) -> (crate::sender::Quality, Option<crate::adaptive::Reason>) {
        let Some(room) = &self.room else { return (self.quality, None) };
        match room.shared.adapter.lock().unwrap().lowered() {
            Some((quality, reason)) => (quality, Some(reason)),
            None => (self.quality, None),
        }
    }

    fn send_stats(&self) -> crate::sender::SendStats {
        self.room.as_ref().map(|room| room.shared.view.lock().unwrap().send_stats.clone()).unwrap_or_default()
    }
}

fn peer_footer(ui: &mut egui::Ui, link: LinkStats, can_go_back: bool) {
    ui.spacing_mut().item_spacing.x = 8.0;
    let family = match link.ipv6 {
        Some(true) => " · IPv6",
        Some(false) => " · IPv4",
        None => "",
    };
    ui.label(theme::mono(format!("Direct P2P · UDP{family}"), 11.0).color(theme::TEXT_MUTED));
    if let Some(rtt) = link.rtt {
        let ms = rtt.as_secs_f32() * 1000.0;
        let color = if ms < 80.0 { theme::OK } else if ms < 200.0 { theme::WARN } else { theme::DANGER };
        ui.label(theme::mono("•", 11.0).color(theme::TEXT_FAINT));
        ui.label(theme::mono("RTT:", 11.0).color(theme::TEXT_MUTED));
        ui.label(theme::mono(format!("{ms:.0} ms"), 11.0).color(color));
    }
    if let Some(jitter) = link.jitter_ms {
        ui.label(theme::mono(format!("• Jitter: {jitter:.1} ms"), 11.0).color(theme::TEXT_MUTED));
    }
    if let Some(loss) = link.loss {
        let color = if loss < 0.01 { theme::TEXT_MUTED } else { theme::WARN };
        ui.label(theme::mono(format!("• Loss: {:.1}%", loss * 100.0), 11.0).color(color));
    }
    if can_go_back {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new("Click someone in People to switch stream").size(11.0).color(theme::TEXT_FAINT));
        });
    }
}

/// Mute toggle, volume slider and percentage, in one control group. It sits in the header's
/// right-to-left side, so its parts are added last to first.
fn volume_control(ui: &mut egui::Ui, mixer: &crate::audio::Mixer, peer: &crate::signaling::PeerId) {
    let mut settings = mixer.settings(peer);
    let before = settings;
    let frame = egui::Frame::new()
        .fill(theme::CONTROL)
        .stroke(Stroke::new(1.0, theme::BORDER))
        .corner_radius(CornerRadius::same(theme::RADIUS))
        .inner_margin(Margin::symmetric(8, 0));
    theme::fixed_row(ui, theme::CONTROL_HEIGHT, |ui| {
        frame.show(ui, |ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            let percent = if settings.muted { 0.0 } else { settings.volume * 100.0 };
            // Fixed width, so the group does not resize as the number gains or loses digits.
            let (rect, _) = ui.allocate_exact_size(egui::vec2(32.0, 14.0), egui::Sense::hover());
            let font = egui::FontId::monospace(10.5);
            ui.painter().text(rect.right_center(), egui::Align2::RIGHT_CENTER, format!("{percent:.0}%"), font, theme::TEXT_MUTED);
            volume_slider(ui, &mut settings.volume);
            let (speaker, color) =
                if settings.muted { (icon::SPEAKER_SLASH, theme::DANGER) } else { (icon::SPEAKER_HIGH, theme::TEXT_SOFT) };
            let mute = egui::Button::new(RichText::new(speaker).size(14.0).color(color)).frame(false);
            if ui.add(mute).on_hover_text("Mute / unmute their sound").clicked() {
                settings.muted = !settings.muted;
            }
        })
    });
    if settings != before {
        mixer.set_settings(peer, settings);
    }
}

/// Thin dark rail filled in accent up to a round handle, like a native range input.
fn volume_slider(ui: &mut egui::Ui, volume: &mut f32) {
    ui.scope(|ui| {
        ui.spacing_mut().slider_width = 64.0;
        ui.spacing_mut().slider_rail_height = 4.0;
        ui.spacing_mut().interact_size.y = 14.0; // the handle's size follows it
        let visuals = ui.visuals_mut();
        visuals.selection.bg_fill = theme::ACCENT;
        visuals.widgets.inactive.bg_fill = theme::CANVAS; // rail
        visuals.widgets.inactive.fg_stroke = egui::Stroke::new(2.0, theme::ACCENT);
        for state in [&mut visuals.widgets.hovered, &mut visuals.widgets.active] {
            state.bg_fill = theme::ACCENT;
            state.fg_stroke = egui::Stroke::new(2.0, theme::ACCENT_HOVER);
        }
        let slider = egui::Slider::new(volume, 0.0..=2.0)
            .show_value(false)
            .trailing_fill(true)
            .handle_shape(egui::style::HandleShape::Circle);
        ui.add(slider).on_hover_text("Volume (up to 200%)");
    });
}

fn format_bitrate(kbps: f32) -> String {
    if kbps >= 1000.0 { format!("{:.1} Mbps", kbps / 1000.0) } else { format!("{kbps:.0} kbps") }
}

fn preview_placeholder(preview: bool) -> &'static str {
    if preview { "Starting capture…" } else { "Preview hidden" }
}

/// Where each of `count` tiles goes on the stage, in order; Spotlight puts the first one large.
fn tile_rects(layout: StageLayout, area: Rect, count: usize) -> Vec<Rect> {
    if count == 0 {
        return Vec::new();
    }
    let mut rects = match layout {
        StageLayout::Grid => {
            let columns = (count as f32).sqrt().ceil() as usize;
            cells(area, columns, count.div_ceil(columns))
        }
        StageLayout::SideBySide => cells(area, count, 1),
        StageLayout::Stacked => cells(area, 1, count),
        StageLayout::Spotlight => spotlight_rects(area, count),
    };
    rects.truncate(count);
    rects
}

/// Equal cells, row by row, filling `area` with TILE_GAP between them.
fn cells(area: Rect, columns: usize, rows: usize) -> Vec<Rect> {
    let size = egui::vec2(
        (area.width() - TILE_GAP * (columns - 1) as f32) / columns as f32,
        (area.height() - TILE_GAP * (rows - 1) as f32) / rows as f32,
    );
    (0..columns * rows)
        .map(|index| {
            let cell = egui::vec2((index % columns) as f32, (index / columns) as f32);
            Rect::from_min_size(area.min + cell * (size + egui::Vec2::splat(TILE_GAP)), size)
        })
        .collect()
}

fn spotlight_rects(area: Rect, count: usize) -> Vec<Rect> {
    if count == 1 {
        return vec![area];
    }
    let strip_top = area.bottom() - area.height() * SPOTLIGHT_STRIP;
    let large = Rect::from_min_max(area.min, egui::pos2(area.right(), strip_top - TILE_GAP));
    let strip = Rect::from_min_max(egui::pos2(area.left(), strip_top), area.max);
    let small = cells(strip, (count - 1).max(SPOTLIGHT_MIN_SLOTS), 1);
    std::iter::once(large).chain(small).collect()
}

/// Largest rect with the image's aspect ratio that fits centered inside `container`.
fn fit_rect(image: egui::Vec2, container: Rect) -> Rect {
    let scale = f32::min(container.width() / image.x, container.height() / image.y);
    Rect::from_center_size(container.center(), image * scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_layout_places_each_stream_inside_the_stage_without_overlap() {
        let area = Rect::from_min_size(egui::pos2(10.0, 20.0), egui::vec2(1200.0, 700.0));
        for layout in StageLayout::ALL {
            assert!(tile_rects(layout, area, 0).is_empty());
            for count in 1..=7 {
                let rects = tile_rects(layout, area, count);
                assert_eq!(rects.len(), count, "{layout:?} with {count}");
                for (index, rect) in rects.iter().enumerate() {
                    assert!(area.expand(0.01).contains_rect(*rect), "{layout:?} {count}: {rect:?} outside");
                    assert!(rect.width() > 0.0 && rect.height() > 0.0);
                    for other in &rects[index + 1..] {
                        assert!(!rect.shrink(0.01).intersects(*other), "{layout:?} {count}: overlap");
                    }
                }
            }
        }
    }

    #[test]
    fn spotlight_keeps_the_first_stream_largest() {
        let area = Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1200.0, 700.0));
        let rects = tile_rects(StageLayout::Spotlight, area, 3);
        assert!(rects[1..].iter().all(|small| small.area() < rects[0].area() / 4.0));
    }
}
