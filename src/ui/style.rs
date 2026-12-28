//! Authentic NVIDIA App (`Alt+Z`) solid matte-obsidian design system for ShadowRS.
//!
//! Zero glassmorphism / zero translucent backgrounds / zero AI blue-slate SaaS styling:
//! - Solid neutral charcoal-obsidian surfaces (`#141414`, `#1F1F1F`, `#2A2A2A`)
//! - Signature NVIDIA Green (`#76B900`) active accents and crisp hairline borders (`#2E2E2E`)
//! - Native Windows 11 `SegUIVar.ttf` + `seguisb.ttf` typography
//! - Genuine vector SVG icons (`crate::ui::icons`) everywhere

use std::ops::RangeInclusive;
use std::path::Path;

use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Rect, Response, RichText, Sense, Stroke, StrokeKind, Ui,
};

pub use crate::ui::icons::{paint_svg_icon, Icon};

// Solid matte-obsidian NVIDIA App palette (100% opaque — zero blue tint, zero transparency).
pub const BG_BASE: Color32 = Color32::from_rgb(20, 20, 20); // #141414
pub const BG_PANE: Color32 = Color32::from_rgb(24, 24, 24); // #181818
pub const BG_SURFACE: Color32 = Color32::from_rgb(31, 31, 31); // #1F1F1F
pub const BG_HOVER: Color32 = Color32::from_rgb(42, 42, 42); // #2A2A2A
pub const BG_ACTIVE: Color32 = Color32::from_rgb(52, 52, 52); // #343434
pub const BG_WELL: Color32 = Color32::from_rgb(14, 14, 14); // #0E0E0E
pub const BG_TRACK: Color32 = Color32::from_rgb(50, 50, 50); // #323232

pub const BORDER_SUBTLE: Color32 = Color32::from_rgb(44, 44, 44); // #2C2C2C
pub const BORDER_HOVER: Color32 = Color32::from_rgb(66, 66, 66); // #424242
pub const BORDER_ACTIVE: Color32 = Color32::from_rgb(96, 96, 96); // #606060

pub const TEXT_PRIMARY: Color32 = Color32::from_rgb(245, 245, 245); // #F5F5F5
pub const TEXT_SECONDARY: Color32 = Color32::from_rgb(168, 168, 168); // #A8A8A8
pub const TEXT_MUTED: Color32 = Color32::from_rgb(122, 122, 122); // #7A7A7A

// Signature NVIDIA App accents (solid & high-contrast, never muddy).
pub const ACCENT_NV: Color32 = Color32::from_rgb(118, 185, 0); // #76B900
pub const ACCENT_NV_HOVER: Color32 = Color32::from_rgb(134, 206, 0); // #86CE00
pub const ACCENT_NV_SURFACE: Color32 = Color32::from_rgb(31, 42, 16); // Opaque dark green tint
pub const ACCENT_NV_BORDER: Color32 = Color32::from_rgb(88, 138, 0);
pub const ACCENT_REC: Color32 = Color32::from_rgb(229, 57, 53); // #E53935
pub const ACCENT_REC_SURFACE: Color32 = Color32::from_rgb(48, 22, 22);
pub const ACCENT_WARN: Color32 = Color32::from_rgb(245, 166, 35); // #F5A623
pub const ACCENT_WARN_SURFACE: Color32 = Color32::from_rgb(46, 36, 16);

pub const CARD_RADIUS: f32 = 8.0;
pub const SMALL_RADIUS: f32 = 5.0;

pub fn semibold_family() -> FontFamily {
    FontFamily::Name("semibold".into())
}

pub fn font_semibold(size: f32) -> FontId {
    FontId::new(size, semibold_family())
}

pub fn font_regular(size: f32) -> FontId {
    FontId::proportional(size)
}

pub fn heading_text(text: impl Into<String>) -> RichText {
    RichText::new(text)
        .font(font_semibold(17.5))
        .color(TEXT_PRIMARY)
}

pub fn section_text(text: impl Into<String>) -> RichText {
    RichText::new(text)
        .font(font_semibold(14.0))
        .color(TEXT_PRIMARY)
}

pub fn body_text(text: impl Into<String>) -> RichText {
    RichText::new(text).size(13.0).color(TEXT_PRIMARY)
}

pub fn secondary_text(text: impl Into<String>) -> RichText {
    RichText::new(text).size(12.5).color(TEXT_SECONDARY)
}

pub fn muted_text(text: impl Into<String>) -> RichText {
    RichText::new(text).size(11.5).color(TEXT_MUTED)
}

/// Configures native Windows 11 Segoe UI typography and solid matte-obsidian NVIDIA App visuals.
pub fn configure_nvidia_theme_and_fonts(ctx: &egui::Context) {
    let mut fonts = FontDefinitions::default();

    // Prefer static desktop `segoeui.ttf` over variable `SegUIVar.ttf`: egui's `ab_glyph`
    // rasterizer does not evaluate variable font optical-size/weight axes, making `SegUIVar.ttf`
    // look thin/uneven at 11-14 px UI sizes compared to static `segoeui.ttf` + `seguisb.ttf`.
    let regular_candidates = [
        Path::new(r"C:\Windows\Fonts\segoeui.ttf"),
        Path::new(r"C:\Windows\Fonts\SegUIVar.ttf"),
        Path::new(r"C:\Windows\Fonts\arial.ttf"),
    ];
    let mut loaded_regular = false;
    for path in regular_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_regular".to_owned(), FontData::from_owned(bytes).into());
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Proportional) {
                fam.insert(0, "win_regular".to_owned());
            }
            if let Some(fam) = fonts.families.get_mut(&FontFamily::Monospace) {
                fam.push("win_regular".to_owned());
            }
            loaded_regular = true;
            break;
        }
    }

    let semibold_candidates = [
        Path::new(r"C:\Windows\Fonts\seguisb.ttf"),
        Path::new(r"C:\Windows\Fonts\segoeuib.ttf"),
    ];
    let mut semibold_list = Vec::new();
    for path in semibold_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("win_semibold".to_owned(), FontData::from_owned(bytes).into());
            semibold_list.push("win_semibold".to_owned());
            break;
        }
    }
    if loaded_regular {
        semibold_list.push("win_regular".to_owned());
    }
    if let Some(prop) = fonts.families.get(&FontFamily::Proportional) {
        for fallback in prop {
            if !semibold_list.contains(fallback) {
                semibold_list.push(fallback.clone());
            }
        }
    }
    fonts.families.insert(semibold_family(), semibold_list);
    ctx.set_fonts(fonts);

    let mut style = (*ctx.global_style()).clone();
    style.spacing.item_spacing = vec2(8.0, 8.0);
    style.spacing.button_padding = vec2(12.0, 6.0);
    style.spacing.scroll.bar_width = 6.0;
    style.spacing.scroll.handle_min_length = 32.0;

    let mut v = egui::Visuals::dark();
    v.override_text_color = Some(TEXT_PRIMARY);
    v.window_fill = BG_BASE;
    v.panel_fill = BG_BASE;
    v.faint_bg_color = BG_SURFACE;
    v.extreme_bg_color = BG_WELL;

    v.selection.bg_fill = ACCENT_NV_SURFACE;
    v.selection.stroke = Stroke::new(1.0, ACCENT_NV);

    v.widgets.noninteractive.bg_fill = BG_BASE;
    v.widgets.noninteractive.weak_bg_fill = BG_SURFACE;
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    v.widgets.noninteractive.corner_radius = CornerRadius::same(SMALL_RADIUS as u8);

    v.widgets.inactive.bg_fill = BG_SURFACE;
    v.widgets.inactive.weak_bg_fill = BG_SURFACE;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER_SUBTLE);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    v.widgets.inactive.corner_radius = CornerRadius::same(SMALL_RADIUS as u8);

    v.widgets.hovered.bg_fill = BG_HOVER;
    v.widgets.hovered.weak_bg_fill = BG_HOVER;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, BORDER_HOVER);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    v.widgets.hovered.corner_radius = CornerRadius::same(SMALL_RADIUS as u8);
    v.widgets.hovered.expansion = 0.0;

    v.widgets.active.bg_fill = BG_ACTIVE;
    v.widgets.active.weak_bg_fill = BG_ACTIVE;
    v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT_NV);
    v.widgets.active.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    v.widgets.active.corner_radius = CornerRadius::same(SMALL_RADIUS as u8);
    v.widgets.active.expansion = 0.0;

    v.widgets.open.bg_fill = BG_HOVER;
    v.widgets.open.weak_bg_fill = BG_HOVER;
    v.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT_NV);
    v.widgets.open.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    v.widgets.open.corner_radius = CornerRadius::same(SMALL_RADIUS as u8);

    v.popup_shadow = egui::epaint::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: Color32::from_black_alpha(170),
    };

    style.visuals = v;
    ctx.set_global_style(style);
}

/// Crisp NVIDIA App toggle switch (`#76B900` when active, neutral dark gray when off).
pub fn nv_toggle(ui: &mut Ui, on: &mut bool) -> Response {
    let desired_size = vec2(40.0, 20.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }

    let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
    let radius = rect.height() * 0.5;
    let track_fill = if *on {
        if response.hovered() { ACCENT_NV_HOVER } else { ACCENT_NV }
    } else if response.hovered() {
        Color32::from_rgb(66, 66, 66)
    } else {
        BG_TRACK
    };

    ui.painter().rect_filled(rect, radius, track_fill);
    if !*on {
        ui.painter()
            .rect_stroke(rect, radius, Stroke::new(1.0, BORDER_HOVER), StrokeKind::Inside);
    }

    let knob_r = (rect.height() - 6.0) * 0.5;
    let knob_x = egui::lerp((rect.min.x + radius)..=(rect.max.x - radius), how_on);
    let knob_col = if *on {
        Color32::from_rgb(16, 16, 16)
    } else {
        Color32::from_rgb(212, 212, 212)
    };
    ui.painter()
        .circle_filled(pos2(knob_x, rect.center().y), knob_r, knob_col);

    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Crisp NVIDIA-style 4px track slider with `#76B900` active fill and solid circular handle.
pub fn nv_slider(
    ui: &mut Ui,
    value: &mut f32,
    range: RangeInclusive<f32>,
    width: f32,
) -> Response {
    let min = *range.start();
    let max = *range.end();
    let span = (max - min).max(1e-6);

    let (rect, mut resp) =
        ui.allocate_exact_size(vec2(width.max(48.0), 22.0), Sense::click_and_drag());
    let pad = 7.0;
    let track_left = rect.min.x + pad;
    let track_right = (rect.max.x - pad).max(track_left + 1.0);
    let track_w = track_right - track_left;

    if resp.clicked() || resp.dragged() {
        if let Some(pointer) = resp.interact_pointer_pos() {
            let norm = ((pointer.x - track_left) / track_w).clamp(0.0, 1.0);
            let next = min + norm * span;
            if (next - *value).abs() > 1e-5 {
                *value = next;
                resp.mark_changed();
            }
        }
    }

    let norm = ((*value - min) / span).clamp(0.0, 1.0);
    let cy = rect.center().y;
    let handle_x = track_left + track_w * norm;

    let bg_track = Rect::from_min_max(pos2(track_left, cy - 2.0), pos2(track_right, cy + 2.0));
    ui.painter().rect_filled(bg_track, 2.0, BG_TRACK);

    let active_track = Rect::from_min_max(pos2(track_left, cy - 2.0), pos2(handle_x, cy + 2.0));
    ui.painter().rect_filled(active_track, 2.0, ACCENT_NV);

    let knob_r = if resp.dragged() || resp.hovered() { 6.5 } else { 5.5 };
    ui.painter().circle_filled(pos2(handle_x, cy), knob_r, TEXT_PRIMARY);
    ui.painter().circle_stroke(
        pos2(handle_x, cy),
        knob_r,
        Stroke::new(1.5, BG_BASE),
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Integer NVIDIA-style slider with optional step rounding.
pub fn nv_slider_u32(
    ui: &mut Ui,
    value: &mut u32,
    range: RangeInclusive<u32>,
    step: u32,
    width: f32,
) -> Response {
    let mut fval = *value as f32;
    let mut resp = nv_slider(
        ui,
        &mut fval,
        (*range.start() as f32)..=(*range.end() as f32),
        width,
    );
    if resp.changed() {
        let s = step.max(1) as f32;
        let snapped = ((fval / s).round() * s).clamp(*range.start() as f32, *range.end() as f32) as u32;
        if snapped != *value {
            *value = snapped;
        } else {
            resp.mark_changed();
        }
    }
    resp
}

/// Square SVG icon button (`28x28`, solid hover surface `#2A2A2A`).
pub fn nv_icon_button(ui: &mut Ui, icon: Icon, color: Color32, tooltip: &str) -> Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(28.0, 28.0), Sense::click());
    if resp.hovered() || resp.is_pointer_button_down_on() {
        let fill = if resp.is_pointer_button_down_on() {
            BG_ACTIVE
        } else {
            BG_HOVER
        };
        ui.painter().rect_filled(rect, SMALL_RADIUS, fill);
    }
    paint_svg_icon(ui, rect.center(), 16.0, icon, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
}

/// Compact solid-bordered button with optional SVG icon.
pub fn nv_button(
    ui: &mut Ui,
    label: &str,
    icon: Option<Icon>,
    primary_green: bool,
    selected: bool,
) -> Response {
    let text_galley = ui.painter().layout_no_wrap(
        label.to_string(),
        if primary_green || selected {
            font_semibold(12.5)
        } else {
            font_regular(12.5)
        },
        TEXT_PRIMARY,
    );
    let icon_space = if icon.is_some() { 20.0 } else { 0.0 };
    let desired = vec2(text_galley.size().x + icon_space + 22.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());

    let (fill, border, fg) = if primary_green {
        let bg = if resp.is_pointer_button_down_on() {
            Color32::from_rgb(98, 155, 0)
        } else if resp.hovered() {
            ACCENT_NV_HOVER
        } else {
            ACCENT_NV
        };
        (bg, bg, Color32::from_rgb(14, 14, 14))
    } else if selected {
        (ACCENT_NV_SURFACE, ACCENT_NV, TEXT_PRIMARY)
    } else if resp.is_pointer_button_down_on() {
        (BG_ACTIVE, BORDER_ACTIVE, TEXT_PRIMARY)
    } else if resp.hovered() {
        (BG_HOVER, BORDER_HOVER, TEXT_PRIMARY)
    } else {
        (BG_SURFACE, BORDER_SUBTLE, TEXT_PRIMARY)
    };

    ui.painter().rect_filled(rect, SMALL_RADIUS, fill);
    ui.painter()
        .rect_stroke(rect, SMALL_RADIUS, Stroke::new(1.0, border), StrokeKind::Inside);

    let mut text_x = rect.min.x + 11.0;
    if let Some(ic) = icon {
        paint_svg_icon(ui, pos2(rect.min.x + 17.0, rect.center().y), 14.5, ic, fg);
        text_x += 18.0;
    }
    ui.painter().text(
        pos2(text_x, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        if primary_green || selected {
            font_semibold(12.5)
        } else {
            font_regular(12.5)
        },
        fg,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Compact danger-tinted button (e.g. Stop recording or Delete).
pub fn nv_danger_button(ui: &mut Ui, label: &str, icon: Option<Icon>) -> Response {
    let text_galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font_semibold(12.5), TEXT_PRIMARY);
    let icon_space = if icon.is_some() { 20.0 } else { 0.0 };
    let desired = vec2(text_galley.size().x + icon_space + 22.0, 30.0);
    let (rect, resp) = ui.allocate_exact_size(desired, Sense::click());

    let fill = if resp.is_pointer_button_down_on() {
        Color32::from_rgb(185, 42, 40)
    } else if resp.hovered() {
        Color32::from_rgb(240, 72, 68)
    } else {
        ACCENT_REC
    };
    ui.painter().rect_filled(rect, SMALL_RADIUS, fill);

    let fg = Color32::WHITE;
    let mut text_x = rect.min.x + 11.0;
    if let Some(ic) = icon {
        paint_svg_icon(ui, pos2(rect.min.x + 17.0, rect.center().y), 14.5, ic, fg);
        text_x += 18.0;
    }
    ui.painter().text(
        pos2(text_x, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font_semibold(12.5),
        fg,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// Crisp NVIDIA-style segmented selector with solid `#76B900` active pill.
/// Works identically inside both `left_to_right` and `right_to_left` parent layouts.
pub fn nv_segmented<T: Copy + PartialEq>(
    ui: &mut Ui,
    current: &mut T,
    options: &[(T, &str)],
) -> bool {
    let mut changed = false;
    let pad = 2.0_f32;
    let gap = 2.0_f32;
    let h = 30.0_f32;
    let item_widths: Vec<f32> = options
        .iter()
        .map(|&(val, label)| {
            let selected = *current == val;
            let galley = ui.painter().layout_no_wrap(
                label.to_string(),
                if selected { font_semibold(12.0) } else { font_regular(12.0) },
                TEXT_PRIMARY,
            );
            galley.size().x + 20.0
        })
        .collect();
    let total_w = item_widths.iter().sum::<f32>()
        + gap * (options.len().saturating_sub(1) as f32)
        + pad * 2.0;

    let (outer_rect, _) = ui.allocate_exact_size(vec2(total_w, h), Sense::hover());
    ui.painter().rect_filled(outer_rect, SMALL_RADIUS, BG_WELL);
    ui.painter().rect_stroke(
        outer_rect,
        SMALL_RADIUS,
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );

    let mut x = outer_rect.min.x + pad;
    let inner_h = h - pad * 2.0;
    for (&(val, label), &w) in options.iter().zip(item_widths.iter()) {
        let selected = *current == val;
        let rect = Rect::from_min_size(pos2(x, outer_rect.min.y + pad), vec2(w, inner_h));
        let resp = ui.interact(
            rect,
            ui.scope_id().with(("nv_seg", label, rect.min.x as i32)),
            Sense::click(),
        );
        let (fill, fg) = if selected {
            (ACCENT_NV, Color32::from_rgb(14, 14, 14))
        } else if resp.hovered() {
            (BG_HOVER, TEXT_PRIMARY)
        } else {
            (Color32::TRANSPARENT, TEXT_SECONDARY)
        };
        if fill != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, 3.0, fill);
        }
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            if selected { font_semibold(12.0) } else { font_regular(12.0) },
            fg,
        );
        if resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() && !selected {
            *current = val;
            changed = true;
        }
        x += w + gap;
    }

    changed
}

/// Compact preset chip button (e.g. `60`, `120`, `2 мин`) for quick settings selection.
pub fn nv_chip(ui: &mut Ui, label: &str, selected: bool) -> bool {
    let galley = ui.painter().layout_no_wrap(
        label.to_string(),
        if selected { font_semibold(11.5) } else { font_regular(11.5) },
        TEXT_PRIMARY,
    );
    let (rect, resp) = ui.allocate_exact_size(vec2(galley.size().x + 16.0, 24.0), Sense::click());
    let (fill, border, fg) = if selected {
        (ACCENT_NV_SURFACE, ACCENT_NV, ACCENT_NV)
    } else if resp.hovered() {
        (BG_HOVER, BORDER_HOVER, TEXT_PRIMARY)
    } else {
        (BG_WELL, BORDER_SUBTLE, TEXT_SECONDARY)
    };
    ui.painter().rect_filled(rect, 3.0, fill);
    ui.painter()
        .rect_stroke(rect, 3.0, Stroke::new(1.0, border), StrokeKind::Inside);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        if selected { font_semibold(11.5) } else { font_regular(11.5) },
        fg,
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// Crisp 1px horizontal divider (`#2C2C2C`).
pub fn hairline_divider(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 1.0), Sense::hover());
    ui.painter().rect_filled(rect, 0.0, BORDER_SUBTLE);
}

/// Crisp NVIDIA App-style `< value >` stepper control.
/// Returns `-1` when left `<` is clicked, `+1` when right `>` is clicked, `0` otherwise.
/// Always draws strictly `[<] [value] [>]` left-to-right and aligns cleanly inside RTL rows.
pub fn nv_stepper(
    ui: &mut Ui,
    value_text: &str,
    can_dec: bool,
    can_inc: bool,
    min_value_w: f32,
) -> i8 {
    let mut delta = 0i8;
    let galley = ui
        .painter()
        .layout_no_wrap(value_text.to_string(), font_semibold(13.0), TEXT_PRIMARY);
    let val_w = galley.size().x.max(min_value_w) + 18.0;
    let btn_w = 30.0_f32;
    let pad = 2.0_f32;
    let h = 32.0_f32;
    let inner_h = h - pad * 2.0;
    let total_w = btn_w + val_w + btn_w + pad * 2.0;

    let (outer_rect, _) = ui.allocate_exact_size(vec2(total_w, h), Sense::hover());
    ui.painter().rect_filled(outer_rect, SMALL_RADIUS, BG_WELL);
    ui.painter().rect_stroke(
        outer_rect,
        SMALL_RADIUS,
        Stroke::new(1.0, BORDER_SUBTLE),
        StrokeKind::Inside,
    );

    let y = outer_rect.min.y + pad;
    let dec_r = Rect::from_min_size(pos2(outer_rect.min.x + pad, y), vec2(btn_w, inner_h));
    let val_r = Rect::from_min_size(pos2(dec_r.max.x, y), vec2(val_w, inner_h));
    let inc_r = Rect::from_min_size(pos2(val_r.max.x, y), vec2(btn_w, inner_h));

    // Left `<` button (decreases value)
    let dec_sense = if can_dec { Sense::click() } else { Sense::hover() };
    let dec_resp = ui.interact(
        dec_r,
        ui.scope_id().with(("nv_step_dec", outer_rect.min.y as i32)),
        dec_sense,
    );
    if can_dec && (dec_resp.hovered() || dec_resp.is_pointer_button_down_on()) {
        let fill = if dec_resp.is_pointer_button_down_on() {
            BG_ACTIVE
        } else {
            BG_HOVER
        };
        ui.painter().rect_filled(dec_r, 3.0, fill);
    }
    let dec_col = if !can_dec {
        Color32::from_rgb(66, 66, 66)
    } else if dec_resp.hovered() {
        ACCENT_NV
    } else {
        TEXT_SECONDARY
    };
    paint_svg_icon(ui, dec_r.center(), 14.5, Icon::ChevronLeft, dec_col);
    if can_dec && dec_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        delta = -1;
    }

    // Centered value text
    ui.painter().text(
        val_r.center(),
        Align2::CENTER_CENTER,
        value_text,
        font_semibold(13.0),
        TEXT_PRIMARY,
    );

    // Right `>` button (increases value)
    let inc_sense = if can_inc { Sense::click() } else { Sense::hover() };
    let inc_resp = ui.interact(
        inc_r,
        ui.scope_id().with(("nv_step_inc", outer_rect.min.y as i32)),
        inc_sense,
    );
    if can_inc && (inc_resp.hovered() || inc_resp.is_pointer_button_down_on()) {
        let fill = if inc_resp.is_pointer_button_down_on() {
            BG_ACTIVE
        } else {
            BG_HOVER
        };
        ui.painter().rect_filled(inc_r, 3.0, fill);
    }
    let inc_col = if !can_inc {
        Color32::from_rgb(66, 66, 66)
    } else if inc_resp.hovered() {
        ACCENT_NV
    } else {
        TEXT_SECONDARY
    };
    paint_svg_icon(ui, inc_r.center(), 14.5, Icon::ChevronRight, inc_col);
    if can_inc && inc_resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
        delta = 1;
    }

    delta
}

/// Top navigation header for any nested screen inside the unified single panel:
/// crisp `←` Back icon button + large semibold title. Returns `true` when Back is clicked.
pub fn nv_screen_header(ui: &mut Ui, title: &str, count_suffix: Option<&str>) -> bool {
    let mut back_clicked = false;
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let (btn_r, btn_resp) = ui.allocate_exact_size(vec2(32.0, 32.0), Sense::click());
        if btn_resp.hovered() || btn_resp.is_pointer_button_down_on() {
            let fill = if btn_resp.is_pointer_button_down_on() {
                BG_ACTIVE
            } else {
                BG_HOVER
            };
            ui.painter().rect_filled(btn_r, SMALL_RADIUS, fill);
        }
        paint_svg_icon(
            ui,
            btn_r.center(),
            17.0,
            Icon::ChevronLeft,
            if btn_resp.hovered() { TEXT_PRIMARY } else { TEXT_SECONDARY },
        );
        if btn_resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Назад (Esc)")
            .clicked()
        {
            back_clicked = true;
        }

        ui.label(heading_text(title));
        if let Some(cnt) = count_suffix {
            ui.label(muted_text(cnt));
        }
    });
    back_clicked
}

/// Spacious, clean navigation row (`56 px` tall) used inside the single panel for drill-down screens.
pub fn nv_nav_row(
    ui: &mut Ui,
    icon: Icon,
    title: &str,
    subtitle: Option<&str>,
    right_detail: Option<&str>,
    show_warning_dot: bool,
) -> bool {
    let h = if subtitle.is_some() { 58.0 } else { 52.0 };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let fill = if resp.is_pointer_button_down_on() {
        BG_ACTIVE
    } else if resp.hovered() {
        BG_HOVER
    } else {
        BG_SURFACE
    };
    let border = if resp.hovered() {
        BORDER_HOVER
    } else {
        BORDER_SUBTLE
    };

    ui.painter().rect_filled(rect, CARD_RADIUS, fill);
    ui.painter()
        .rect_stroke(rect, CARD_RADIUS, Stroke::new(1.0, border), StrokeKind::Inside);

    let icon_col = if show_warning_dot {
        ACCENT_WARN
    } else if resp.hovered() {
        ACCENT_NV
    } else {
        TEXT_SECONDARY
    };
    paint_svg_icon(
        ui,
        pos2(rect.min.x + 24.0, rect.center().y),
        18.0,
        icon,
        icon_col,
    );

    let text_x = rect.min.x + 48.0;
    if let Some(sub) = subtitle {
        ui.painter().text(
            pos2(text_x, rect.center().y - 9.0),
            Align2::LEFT_CENTER,
            title,
            font_semibold(14.0),
            TEXT_PRIMARY,
        );
        ui.painter().text(
            pos2(text_x, rect.center().y + 10.0),
            Align2::LEFT_CENTER,
            sub,
            font_regular(12.0),
            TEXT_MUTED,
        );
    } else {
        ui.painter().text(
            pos2(text_x, rect.center().y),
            Align2::LEFT_CENTER,
            title,
            font_semibold(14.0),
            TEXT_PRIMARY,
        );
    }

    let chevron_x = rect.max.x - 18.0;
    paint_svg_icon(
        ui,
        pos2(chevron_x, rect.center().y),
        15.0,
        Icon::ChevronRight,
        if resp.hovered() { TEXT_PRIMARY } else { TEXT_MUTED },
    );

    let mut right_cursor = chevron_x - 16.0;
    if show_warning_dot {
        ui.painter()
            .circle_filled(pos2(right_cursor, rect.center().y), 4.0, ACCENT_WARN);
        right_cursor -= 14.0;
    }
    if let Some(detail) = right_detail {
        ui.painter().text(
            pos2(right_cursor, rect.center().y),
            Align2::RIGHT_CENTER,
            detail,
            font_regular(12.0),
            TEXT_SECONDARY,
        );
    }

    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

/// Paints the custom two-tone geometric **ShadowRS** emblem:
/// - Sharp hexagonal dark-metal housing with crisp bevel edge
/// - Open replay ring arc in `#76B900` with directional rewind tip
/// - Solid high-contrast white/silver capture play wedge at the core
pub fn paint_shadowrs_logo(ui: &Ui, center: egui::Pos2, size: f32) {
    let p = ui.painter();
    let r = size * 0.48;

    // 1. Hexagonal precision shield (pointy-top).
    let mut hex = Vec::with_capacity(6);
    for i in 0..6 {
        let angle = -std::f32::consts::FRAC_PI_2 + (i as f32) * (std::f32::consts::TAU / 6.0);
        hex.push(pos2(center.x + r * angle.cos(), center.y + r * angle.sin()));
    }
    p.add(egui::Shape::convex_polygon(
        hex.clone(),
        Color32::from_rgb(28, 30, 26),
        Stroke::new(1.35, Color32::from_rgb(70, 74, 66)),
    ));

    // Inner subtle shadow ring.
    let inner_r = r * 0.66;
    let steps = 20;
    let start_a = -std::f32::consts::FRAC_PI_2 + 0.42;
    let sweep = std::f32::consts::TAU - 1.15;
    let mut arc_pts = Vec::with_capacity(steps + 1);
    for i in 0..=steps {
        let a = start_a + sweep * (i as f32 / steps as f32);
        arc_pts.push(pos2(
            center.x + inner_r * a.cos(),
            center.y + inner_r * a.sin(),
        ));
    }
    p.add(egui::Shape::line(arc_pts, Stroke::new(2.1, ACCENT_NV)));

    // Crisp rewind arrowhead on the replay arc.
    let tip = pos2(
        center.x + inner_r * start_a.cos(),
        center.y + inner_r * start_a.sin(),
    );
    let head = vec![
        pos2(tip.x - r * 0.24, tip.y - r * 0.06),
        pos2(tip.x + r * 0.08, tip.y - r * 0.22),
        pos2(tip.x + r * 0.04, tip.y + r * 0.16),
    ];
    p.add(egui::Shape::convex_polygon(head, ACCENT_NV, Stroke::NONE));

    // 3. Sharp white play/capture wedge in the core.
    let w = r * 0.34;
    let h = r * 0.38;
    let play = vec![
        pos2(center.x - w * 0.55, center.y - h),
        pos2(center.x + w * 1.05, center.y),
        pos2(center.x - w * 0.55, center.y + h),
    ];
    p.add(egui::Shape::convex_polygon(play, TEXT_PRIMARY, Stroke::NONE));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stepper_keeps_dec_left_and_inc_right_inside_rtl_row() {
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(420.0, 80.0))),
            ..Default::default()
        };
        let mut stepper_rect = Rect::NOTHING;
        let mut out0 = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Частота кадров");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let _ = nv_stepper(ui, "60", true, true, 54.0);
                        stepper_rect = ui.min_rect();
                    });
                });
            });
        });
        out0.textures_delta.clear();
        assert!(
            stepper_rect.max.x > 350.0,
            "Stepper should stay flush-right in RTL row: {stepper_rect:?}"
        );

        // Simulate clicking the LEFT button (`<`) -> must return -1 (decrease).
        let left_click_pos = pos2(stepper_rect.min.x + 16.0, stepper_rect.center().y);
        let right_click_pos = pos2(stepper_rect.max.x - 16.0, stepper_rect.center().y);

        let mut left_delta = 0i8;
        for pressed in [true, false] {
            let mut input = raw.clone();
            input.events.push(egui::Event::PointerMoved(left_click_pos));
            input.events.push(egui::Event::PointerButton {
                pos: left_click_pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Частота кадров");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let d = nv_stepper(ui, "60", true, true, 54.0);
                            if d != 0 {
                                left_delta = d;
                            }
                        });
                    });
                });
            });
            out.textures_delta.clear();
        }
        assert_eq!(left_delta, -1, "Left `<` arrow must decrease value");

        // Simulate clicking the RIGHT button (`>`) -> must return +1 (increase).
        let mut right_delta = 0i8;
        for pressed in [true, false] {
            let mut input = raw.clone();
            input.events.push(egui::Event::PointerMoved(right_click_pos));
            input.events.push(egui::Event::PointerButton {
                pos: right_click_pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            });
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Частота кадров");
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let d = nv_stepper(ui, "60", true, true, 54.0);
                            if d != 0 {
                                right_delta = d;
                            }
                        });
                    });
                });
            });
            out.textures_delta.clear();
        }
        assert_eq!(right_delta, 1, "Right `>` arrow must increase value");
    }
}
