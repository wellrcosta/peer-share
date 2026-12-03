//! Look of the app: colors, fonts, icons and the few styled widgets every screen shares.

use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{
    self, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, RichText, Stroke, TextStyle,
};

pub const CANVAS: Color32 = Color32::from_rgb(0x11, 0x13, 0x17);
pub const SURFACE: Color32 = Color32::from_rgb(0x19, 0x1C, 0x22);
pub const CONTROL: Color32 = Color32::from_rgb(0x22, 0x26, 0x2F);
pub const CONTROL_HOVER: Color32 = Color32::from_rgb(0x2B, 0x30, 0x3B);
pub const BORDER: Color32 = Color32::from_rgb(0x2A, 0x2F, 0x3A);
/// Behind video, darker than the canvas so frames stand out.
pub const VIDEO_BG: Color32 = Color32::from_rgb(0x0B, 0x0D, 0x10);
pub const TOAST_BG: Color32 = Color32::from_rgb(0x0D, 0x0F, 0x12);
pub const ACCENT: Color32 = Color32::from_rgb(0x3B, 0x82, 0xF6);
pub const ACCENT_HOVER: Color32 = Color32::from_rgb(0x25, 0x63, 0xEB);
pub const OK: Color32 = Color32::from_rgb(0x22, 0xC5, 0x5E);
pub const WARN: Color32 = Color32::from_rgb(0xF5, 0x9E, 0x0B);
pub const DANGER: Color32 = Color32::from_rgb(0xEF, 0x44, 0x44);
pub const TEXT: Color32 = Color32::from_rgb(0xF1, 0xF5, 0xF9);
pub const TEXT_SOFT: Color32 = Color32::from_rgb(0xCB, 0xD5, 0xE1);
pub const TEXT_MUTED: Color32 = Color32::from_rgb(0x94, 0xA3, 0xB8);
pub const TEXT_FAINT: Color32 = Color32::from_rgb(0x64, 0x74, 0x8B);

pub const RADIUS: u8 = 6;
pub const CARD_RADIUS: u8 = 8;
/// Height of buttons and inputs in toolbars.
pub const CONTROL_HEIGHT: f32 = 28.0;

/// Phosphor icons. Each one must also be in the `Phosphor.ttf` subset (see assets/fonts/README.md).
pub mod icon {
    pub const APP_WINDOW: &str = "\u{E5DA}";
    pub const ARROW_RIGHT: &str = "\u{E06C}";
    pub const CHECK: &str = "\u{E182}";
    pub const COPY: &str = "\u{E1CA}";
    pub const CORNERS_IN: &str = "\u{E1CE}";
    pub const CORNERS_OUT: &str = "\u{E1D0}";
    pub const DICE_FIVE: &str = "\u{E1EE}";
    pub const DOWNLOAD_SIMPLE: &str = "\u{E20C}";
    pub const EYE: &str = "\u{E220}";
    pub const EYE_SLASH: &str = "\u{E224}";
    pub const LIGHTNING: &str = "\u{E2DE}";
    pub const LOCK_SIMPLE: &str = "\u{E308}";
    pub const MAGNIFYING_GLASS_PLUS: &str = "\u{E310}";
    pub const MONITOR: &str = "\u{E32E}";
    pub const SCREENCAST: &str = "\u{E404}";
    pub const SIGN_OUT: &str = "\u{E42A}";
    pub const SPEAKER_HIGH: &str = "\u{E44A}";
    pub const SPEAKER_SLASH: &str = "\u{E45A}";
    pub const SQUARES_FOUR: &str = "\u{E464}";
    pub const USER: &str = "\u{E4C2}";
    pub const X: &str = "\u{E4F6}";
    pub const WARNING: &str = "\u{E4E0}";
}

/// Inter SemiBold, for headings and badges (egui has no font weights).
pub fn semibold() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn install(ctx: &egui::Context) {
    ctx.set_fonts(fonts());
    ctx.set_visuals(visuals());
    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(11.0)),
            (TextStyle::Body, FontId::proportional(13.0)),
            (TextStyle::Button, FontId::proportional(12.5)),
            (TextStyle::Heading, FontId::new(18.0, semibold())),
            (TextStyle::Monospace, FontId::monospace(12.0)),
        ]
        .into();
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(10.0, 4.0);
        style.spacing.interact_size.y = CONTROL_HEIGHT;
    });
}

fn fonts() -> FontDefinitions {
    let mut fonts = FontDefinitions::default();
    let mut add = |name: &str, bytes: &'static [u8]| {
        fonts.font_data.insert(name.into(), Arc::new(FontData::from_static(bytes)));
    };
    add("inter", include_bytes!("../../assets/fonts/Inter-Regular.ttf"));
    add("inter-semibold", include_bytes!("../../assets/fonts/Inter-SemiBold.ttf"));
    add("jetbrains-mono", include_bytes!("../../assets/fonts/JetBrainsMono-Regular.ttf"));
    add("phosphor", include_bytes!("../../assets/fonts/Phosphor.ttf"));

    // egui's own fonts stay as fallbacks for characters our subsets leave out.
    let defaults = |family: FontFamily| fonts.families.get(&family).cloned().unwrap_or_default();
    let proportional = defaults(FontFamily::Proportional);
    let monospace = defaults(FontFamily::Monospace);
    let with = |first: &str, rest: &[String]| {
        let mut list = vec![first.to_owned(), "phosphor".to_owned()];
        list.extend_from_slice(rest);
        list
    };
    fonts.families.insert(FontFamily::Proportional, with("inter", &proportional));
    fonts.families.insert(FontFamily::Monospace, with("jetbrains-mono", &monospace));
    fonts.families.insert(semibold(), with("inter-semibold", &proportional));
    fonts
}

fn visuals() -> egui::Visuals {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = CANVAS;
    visuals.window_fill = SURFACE;
    visuals.window_stroke = Stroke::new(1.0, BORDER);
    visuals.window_corner_radius = CornerRadius::same(CARD_RADIUS);
    visuals.extreme_bg_color = CONTROL; // text inputs
    visuals.faint_bg_color = SURFACE;
    visuals.override_text_color = None;
    visuals.hyperlink_color = ACCENT;
    visuals.selection.bg_fill = ACCENT.gamma_multiply(0.45);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    visuals.text_cursor.stroke = Stroke::new(1.5, ACCENT);

    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER); // panel separators
    widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_SOFT);
    widgets.noninteractive.bg_fill = SURFACE;
    for (state, fill) in [
        (&mut widgets.inactive, CONTROL),
        (&mut widgets.hovered, CONTROL_HOVER),
        (&mut widgets.active, CONTROL_HOVER),
        (&mut widgets.open, CONTROL_HOVER),
    ] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
        state.bg_stroke = Stroke::new(1.0, BORDER);
        state.corner_radius = CornerRadius::same(RADIUS);
        state.expansion = 0.0;
    }
    widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_SOFT);
    widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT);
    widgets.active.fg_stroke = Stroke::new(1.0, TEXT);
    widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(0x3B, 0x42, 0x52));
    visuals
}

/// Text with an icon in front, spaced like the prototype.
pub fn with_icon(icon: &str, text: &str) -> String {
    if text.is_empty() { icon.to_owned() } else { format!("{icon}  {text}") }
}

pub fn mono(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).family(FontFamily::Monospace).size(size)
}

pub fn strong(text: impl Into<String>, size: f32) -> RichText {
    RichText::new(text).family(semibold()).size(size)
}

/// Colors of a button in its normal and hovered state.
pub struct ButtonStyle {
    pub fill: Color32,
    pub hover: Color32,
    pub stroke: Color32,
    pub text: Color32,
}

pub const PRIMARY: ButtonStyle = ButtonStyle {
    fill: ACCENT,
    hover: ACCENT_HOVER,
    stroke: Color32::TRANSPARENT,
    text: Color32::WHITE,
};

pub const SECONDARY: ButtonStyle = ButtonStyle {
    fill: CONTROL,
    hover: CONTROL_HOVER,
    stroke: BORDER,
    text: TEXT_SOFT,
};

/// Soft red, for "Stop sharing".
pub fn danger_soft() -> ButtonStyle {
    ButtonStyle {
        fill: DANGER.gamma_multiply(0.2),
        hover: DANGER.gamma_multiply(0.3),
        stroke: DANGER.gamma_multiply(0.5),
        text: DANGER,
    }
}

/// Red text only, red tint on hover, for "Leave".
pub fn danger_ghost() -> ButtonStyle {
    ButtonStyle {
        fill: Color32::TRANSPARENT,
        hover: DANGER.gamma_multiply(0.15),
        stroke: Color32::TRANSPARENT,
        text: DANGER,
    }
}

pub fn button(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>, style: &ButtonStyle, height: f32) -> egui::Response {
    sized_button(ui, text, style, egui::vec2(0.0, height))
}

/// A button at least `min_size` big (width 0 = fit the text).
pub fn sized_button(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>, style: &ButtonStyle, min_size: egui::Vec2) -> egui::Response {
    ui.scope(|ui| {
        // Prototype buttons use 12 px text; a RichText with its own size still wins.
        ui.style_mut().override_font_id = Some(FontId::proportional(12.0));
        let widgets = &mut ui.visuals_mut().widgets;
        for (state, fill) in [
            (&mut widgets.inactive, style.fill),
            (&mut widgets.hovered, style.hover),
            (&mut widgets.active, style.hover),
        ] {
            state.weak_bg_fill = fill;
            state.bg_stroke = Stroke::new(1.0, style.stroke);
            state.fg_stroke = Stroke::new(1.0, style.text);
        }
        ui.add(egui::Button::new(text).min_size(min_size))
    })
    .inner
}

/// Icon-only square button.
pub fn icon_button(ui: &mut egui::Ui, icon: &str, tooltip: &str) -> egui::Response {
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = egui::vec2(6.0, 4.0);
        ui.add(egui::Button::new(RichText::new(icon).size(14.0)).min_size(egui::vec2(CONTROL_HEIGHT, CONTROL_HEIGHT)))
    })
    .inner
    .on_hover_text(tooltip)
}

/// 0.35..=1.0, pulsing every 1.6 s, for "live" dots. Keeps the UI repainting while shown.
pub fn pulse(ui: &egui::Ui) -> f32 {
    ui.ctx().request_repaint_after(Duration::from_millis(66));
    let phase = (ui.input(|input| input.time) / 1.6 * std::f64::consts::TAU).cos() as f32;
    0.35 + 0.65 * (0.5 + 0.5 * phase)
}

/// A small dot, sitting on the text baseline area.
pub fn dot(ui: &mut egui::Ui, color: Color32, radius: f32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(radius * 2.0, radius * 2.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), radius, color);
}

/// Colors and shape of a badge.
pub struct Badge {
    pub fill: Color32,
    pub stroke: Color32,
    pub text: Color32,
    pub dot: Option<Color32>,
    pub radius: u8,
}

/// Text in a rounded box with an optional leading dot. Painted at its exact size, so it
/// neither stretches to the row height nor ignores centered layouts like a Frame would.
pub fn badge(ui: &mut egui::Ui, text: &str, font: FontId, badge: &Badge, height: f32) -> egui::Response {
    const PADDING: f32 = 8.0;
    const DOT_SPACE: f32 = 11.0;
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, badge.text);
    let dot_space = if badge.dot.is_some() { DOT_SPACE } else { 0.0 };
    let size = egui::vec2(galley.size().x + dot_space + 2.0 * PADDING, height);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::hover());
    let painter = ui.painter();
    painter.rect(rect, CornerRadius::same(badge.radius), badge.fill, Stroke::new(1.0, badge.stroke), egui::StrokeKind::Inside);
    if let Some(color) = badge.dot {
        painter.circle_filled(egui::pos2(rect.left() + PADDING + 3.0, rect.center().y), 3.0, color);
    }
    let text_pos = egui::pos2(rect.left() + PADDING + dot_space, rect.center().y - galley.size().y / 2.0);
    painter.galley(text_pos, galley, badge.text);
    response
}

/// Rounded tinted status pill in `color`, with a dot at `dot_opacity` if given.
pub fn pill(ui: &mut egui::Ui, text: &str, font: FontId, color: Color32, dot_opacity: Option<f32>) -> egui::Response {
    let style = Badge {
        fill: color.gamma_multiply(0.12),
        stroke: color.gamma_multiply(0.35),
        text: color,
        dot: dot_opacity.map(|opacity| color.gamma_multiply(opacity)),
        radius: 255,
    };
    badge(ui, text, font, &style, 22.0)
}

/// Neutral pill on the control color, for network badges and stream specs.
pub fn neutral_badge(ui: &mut egui::Ui, text: &str, dot: Option<Color32>, radius: u8) -> egui::Response {
    let style = Badge {
        fill: CONTROL,
        stroke: BORDER,
        text: TEXT_SOFT,
        dot,
        radius,
    };
    badge(ui, text, FontId::monospace(11.0), &style, 22.0)
}

/// Solid red "LIVE" badge with a pulsing white dot.
pub fn live_badge(ui: &mut egui::Ui, size: f32) {
    let opacity = pulse(ui);
    let style = Badge {
        fill: DANGER,
        stroke: Color32::TRANSPARENT,
        text: Color32::WHITE,
        dot: Some(Color32::WHITE.gamma_multiply(opacity)),
        radius: 4,
    };
    badge(ui, "LIVE", FontId::monospace(size), &style, size + 8.0);
}

/// Lays `add` out in a row exactly `height` tall, so a Frame inside it does not stretch to
/// the height of the bar around it.
pub fn fixed_row<R>(ui: &mut egui::Ui, height: f32, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    let layout = if ui.layout().prefer_right_to_left() {
        egui::Layout::right_to_left(egui::Align::Center)
    } else {
        egui::Layout::left_to_right(egui::Align::Center)
    };
    ui.allocate_ui_with_layout(egui::vec2(ui.available_width(), height), layout, add).inner
}

/// Round avatar with the first letter of the nick, colored per person.
pub fn avatar(ui: &mut egui::Ui, nick: &str, highlight: bool) {
    const COLORS: [Color32; 6] = [
        ACCENT,
        Color32::from_rgb(0x10, 0xB9, 0x81),
        Color32::from_rgb(0x8B, 0x5C, 0xF6),
        WARN,
        Color32::from_rgb(0xEC, 0x48, 0x99),
        Color32::from_rgb(0x06, 0xB6, 0xD4),
    ];
    let color = if highlight {
        ACCENT
    } else {
        let hash = nick.bytes().fold(0usize, |hash, byte| hash.wrapping_mul(31).wrapping_add(byte as usize));
        COLORS[hash % COLORS.len()]
    };
    let initial = nick.chars().next().map_or('?', |c| c.to_ascii_uppercase());
    let (rect, _) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
    let painter = ui.painter();
    painter.circle(rect.center(), 13.5, color.gamma_multiply(0.2), Stroke::new(1.0, color.gamma_multiply(0.5)));
    painter.text(rect.center(), egui::Align2::CENTER_CENTER, initial, FontId::new(12.0, semibold()), color);
}

/// Rounded dashed outline (egui has no dashed rect): a path around quarter-circle corners.
pub fn dashed_rect(painter: &egui::Painter, rect: egui::Rect, radius: f32, color: Color32) {
    const STEPS: usize = 6;
    let corners = [
        (rect.right_top() + egui::vec2(-radius, radius), -90.0_f32),
        (rect.right_bottom() + egui::vec2(-radius, -radius), 0.0),
        (rect.left_bottom() + egui::vec2(radius, -radius), 90.0),
        (rect.left_top() + egui::vec2(radius, radius), 180.0),
    ];
    let mut path: Vec<egui::Pos2> = corners
        .iter()
        .flat_map(|&(center, start)| {
            (0..=STEPS).map(move |step| {
                let angle = (start + 90.0 * step as f32 / STEPS as f32).to_radians();
                center + radius * egui::vec2(angle.cos(), angle.sin())
            })
        })
        .collect();
    path.push(path[0]);
    painter.extend(egui::Shape::dashed_line(&path, Stroke::new(1.0, color), 6.0, 4.0));
}

/// Checkbox drawn like the prototype's: an accent box with a white check when on.
pub fn checkbox(ui: &mut egui::Ui, checked: &mut bool, label: &str) -> egui::Response {
    let galley = ui.painter().layout_no_wrap(label.to_owned(), FontId::proportional(12.0), TEXT_SOFT);
    let size = egui::vec2(14.0 + 6.0 + galley.size().x, CONTROL_HEIGHT - 2.0);
    let (rect, mut response) = ui.allocate_exact_size(size, egui::Sense::click());
    if response.clicked() {
        *checked = !*checked;
        response.mark_changed();
    }
    let boxed = egui::Rect::from_center_size(egui::pos2(rect.left() + 7.0, rect.center().y), egui::vec2(14.0, 14.0));
    let painter = ui.painter();
    if *checked {
        painter.rect_filled(boxed, CornerRadius::same(3), ACCENT);
        painter.text(boxed.center(), egui::Align2::CENTER_CENTER, icon::CHECK, FontId::proportional(11.0), Color32::WHITE);
    } else {
        painter.rect(boxed, CornerRadius::same(3), CANVAS, Stroke::new(1.0, BORDER), egui::StrokeKind::Inside);
    }
    let text_color = if response.hovered() { TEXT } else { TEXT_SOFT };
    let text_pos = egui::pos2(boxed.right() + 6.0, rect.center().y - galley.size().y / 2.0);
    painter.galley(text_pos, galley, text_color);
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Thin vertical divider for toolbars.
pub fn divider(ui: &mut egui::Ui) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(1.0, 16.0), egui::Sense::hover());
    ui.painter().rect_filled(rect, 0.0, BORDER);
}
