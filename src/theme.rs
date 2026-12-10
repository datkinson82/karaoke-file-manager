//! SingWS 2's look (its theme.rs, list sizes and search box), so the two apps
//! match: egui's dark theme, near black, with one white for all text.
use eframe::egui::{self, Color32, Stroke};

/// Panels and windows.
const BACKGROUND: Color32 = Color32::from_gray(0x17);
/// Every other row of a list.
const STRIPE: Color32 = Color32::from_gray(0x1F);
/// Inside text boxes: a step darker than the background.
const TEXT_BOX: Color32 = Color32::from_gray(0x0F);
/// Separators, window edges and the outlines of text boxes.
pub const LINE: Color32 = Color32::from_gray(0x36);
const BUTTON: Color32 = Color32::from_gray(0x2C);
const BUTTON_HOVERED: Color32 = Color32::from_gray(0x3C);
const BUTTON_PRESSED: Color32 = Color32::from_gray(0x4A);
const BUTTON_OPEN: Color32 = Color32::from_gray(0x34);
/// All text and button symbols.
const TEXT: Color32 = Color32::from_gray(240);

/// List rows, as SingWS's Normal list text size.
pub const ROW_HEIGHT: f32 = 26.0;
pub const LIST_FONT: f32 = 14.0;
/// Disc IDs, types and paths: a little smaller, as SingWS's details are.
pub const DETAIL_FONT: f32 = 13.0;
/// The grey ARTIST / TITLE header over a list.
pub const HEADER_FONT: f32 = 11.0;
pub const HEADER_HEIGHT: f32 = 20.0;
const SEARCH_BOX_HEIGHT: f32 = 30.0;

pub fn apply(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BACKGROUND;
    visuals.window_fill = BACKGROUND;
    visuals.window_stroke = Stroke::new(1.0, LINE);
    visuals.faint_bg_color = STRIPE;
    visuals.extreme_bg_color = TEXT_BOX;
    visuals.text_edit_bg_color = Some(TEXT_BOX);
    let widgets = &mut visuals.widgets;
    widgets.noninteractive.bg_fill = BACKGROUND;
    widgets.noninteractive.weak_bg_fill = BACKGROUND;
    widgets.noninteractive.bg_stroke = Stroke::new(1.0, LINE);
    for (state, fill) in [(&mut widgets.inactive, BUTTON), (&mut widgets.hovered, BUTTON_HOVERED),
                          (&mut widgets.active, BUTTON_PRESSED), (&mut widgets.open, BUTTON_OPEN)] {
        state.bg_fill = fill;
        state.weak_bg_fill = fill;
    }
    for state in [&mut widgets.noninteractive, &mut widgets.inactive, &mut widgets.hovered, &mut widgets.active, &mut widgets.open] {
        state.fg_stroke.color = TEXT;
    }
    ctx.set_visuals(visuals);
}

/// SingWS's text and spacing for windows and dialogs: egui's own sizes are
/// smaller than the lists beside them.
pub fn window_style(ui: &mut egui::Ui) {
    let style = ui.style_mut();
    for (text, size) in [(egui::TextStyle::Body, 15.0), (egui::TextStyle::Button, 15.0), (egui::TextStyle::Heading, 21.0),
        (egui::TextStyle::Small, 12.5), (egui::TextStyle::Monospace, 14.0)] {
        if let Some(font) = style.text_styles.get_mut(&text) { font.size = size; }
    }
    let scale = 15.0 / 13.0;
    style.spacing.button_padding *= scale;
    style.spacing.interact_size *= scale;
    style.spacing.item_spacing *= scale;
}

/// Hide a table's column dividers until the pointer is over one (SingWS's
/// lists have none); they still resize when dragged.
pub fn hide_column_lines(ui: &mut egui::Ui) {
    ui.visuals_mut().widgets.noninteractive.bg_stroke = Stroke::NONE;
}

/// A line across the top of a list cell, between duplicate groups.
pub fn group_line(ui: &egui::Ui) {
    let rect = ui.max_rect();
    let (left, right) = (rect.left() - ui.spacing().item_spacing.x, rect.right() + ui.spacing().item_spacing.x);
    ui.painter().with_clip_rect(rect.expand(2.0)).hline(left..=right, rect.top() - 1.0, Stroke::new(1.0, LINE));
}

/// SingWS's search box: full width, 30 points tall, with a clear button (✕)
/// inside its right end while there's text. Returns true when the text changed.
pub fn search_box(ui: &mut egui::Ui, text: &mut String, hint: &str, width: f32) -> bool {
    const CLEAR_ROOM: i8 = 26;
    let edit = egui::TextEdit::singleline(text).hint_text(hint).desired_width(width)
        .min_size(egui::vec2(0.0, SEARCH_BOX_HEIGHT)).vertical_align(egui::Align::Center)
        .margin(egui::Margin { left: 4, right: CLEAR_ROOM, top: 2, bottom: 2 });
    let response = ui.add(edit);
    let mut changed = response.changed();
    if text.is_empty() { return changed; }
    let field = response.rect;
    let center = egui::pos2(field.right() - CLEAR_ROOM as f32 / 2.0, field.center().y);
    let clear = ui.interact(egui::Rect::from_center_size(center, egui::vec2(20.0, 20.0)), response.id.with("clear"), egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand).on_hover_text("Clear");
    let visuals = ui.visuals();
    let painter = ui.painter();
    if clear.hovered() { painter.circle_filled(center, 9.0, visuals.widgets.hovered.bg_fill); }
    let color = if clear.hovered() { visuals.strong_text_color() } else { visuals.weak_text_color() };
    let arm = 3.5;
    let stroke = Stroke::new(1.5, color);
    painter.line_segment([center + egui::vec2(-arm, -arm), center + egui::vec2(arm, arm)], stroke);
    painter.line_segment([center + egui::vec2(-arm, arm), center + egui::vec2(arm, -arm)], stroke);
    if clear.clicked() {
        text.clear();
        changed = true;
        response.request_focus();
    }
    changed
}
