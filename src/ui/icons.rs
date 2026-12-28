//! Genuine vector SVG icon engine for ShadowRS.
//!
//! Parses standard 24x24 Lucide / Fluent SVG markup (`<path d="...">`, `<circle>`, `<rect>`,
//! `<line>`, `<polyline>`, `<polygon>`, including cubic/quadratic Beziers and W3C elliptical arcs)
//! and rasterizes each icon lazily once into a crisp, analytically anti-aliased 64x64 premultiplied
//! white-alpha GPU texture cached inside `egui::Context` so it tints cleanly to any color at any DPI.

use std::collections::HashMap;
use std::f32::consts::{PI, TAU};
use std::sync::Mutex;

use egui::{Color32, ColorImage, Context, Image, Rect, TextureHandle, TextureOptions, Ui, Vec2};

const VIEWBOX_SIZE: f32 = 24.0;
const DEFAULT_STROKE_WIDTH: f32 = 1.85;

/// Complete SVG icon set used across the overlay, mini-gallery, player, and settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Icon {
    Logo,
    Replay,
    Save,
    Record,
    Stop,
    Screenshot,
    Mic,
    MicMuted,
    Gallery,
    Settings,
    Close,
    Check,
    ChevronLeft,
    ChevronRight,
    Play,
    Pause,
    StepBack,
    StepForward,
    Trim,
    Folder,
    Edit,
    Trash,
    Volume,
    VolumeMuted,
    Refresh,
    Export,
    Alert,
    Fullscreen,
    ExitFullscreen,
    Search,
    Video,
    Audio,
    Keyboard,
    Log,
    Power,
    MarkerIn,
    MarkerOut,
    Sliders,
    MoreHorizontal,
}

impl Icon {
    pub const ALL: [Self; 39] = [
        Self::Logo,
        Self::Replay,
        Self::Save,
        Self::Record,
        Self::Stop,
        Self::Screenshot,
        Self::Mic,
        Self::MicMuted,
        Self::Gallery,
        Self::Settings,
        Self::Close,
        Self::Check,
        Self::ChevronLeft,
        Self::ChevronRight,
        Self::Play,
        Self::Pause,
        Self::StepBack,
        Self::StepForward,
        Self::Trim,
        Self::Folder,
        Self::Edit,
        Self::Trash,
        Self::Volume,
        Self::VolumeMuted,
        Self::Refresh,
        Self::Export,
        Self::Alert,
        Self::Fullscreen,
        Self::ExitFullscreen,
        Self::Search,
        Self::Video,
        Self::Audio,
        Self::Keyboard,
        Self::Log,
        Self::Power,
        Self::MarkerIn,
        Self::MarkerOut,
        Self::Sliders,
        Self::MoreHorizontal,
    ];

    /// Authentic 24x24 SVG markup for each icon (Lucide / Fluent geometry).
    pub const fn svg_source(self) -> &'static str {
        match self {
            // Signature ShadowRS angular hexagonal replay-shutter emblem.
            Self::Logo => r#"<svg viewBox="0 0 24 24"><polygon points="12,2 21,7 21,17 12,22 3,17 3,7"/><path d="M7.5 12a4.5 4.5 0 1 0 4.5-4.5 4.6 4.6 0 0 0-3.2 1.3"/><polyline points="7,6.5 7,9.5 10,9.5"/><polygon fill="1" points="11,10 15,12 11,14"/></svg>"#,
            // Counter-clockwise replay loop arrow.
            Self::Replay => r#"<svg viewBox="0 0 24 24"><path d="M3 12a9 9 0 1 0 9-9 9.75 9.75 0 0 0-6.74 2.74L3 8"/><path d="M3 3v5h5"/></svg>"#,
            // Save / download to disk tray.
            Self::Save => r#"<svg viewBox="0 0 24 24"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="7,10 12,15 17,10"/><line x1="12" y1="15" x2="12" y2="3"/></svg>"#,
            // Recording ring + solid core.
            Self::Record => r#"<svg viewBox="0 0 24 24"><circle cx="12" cy="12" r="9"/><circle fill="1" cx="12" cy="12" r="4.2"/></svg>"#,
            // Solid rounded stop square.
            Self::Stop => r#"<svg viewBox="0 0 24 24"><rect fill="1" x="6" y="6" width="12" height="12" rx="2.2"/></svg>"#,
            // Camera icon for screenshots.
            Self::Screenshot => r#"<svg viewBox="0 0 24 24"><path d="M14.5 4h-5L7 7H4a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h16a2 2 0 0 0 2-2V9a2 2 0 0 0-2-2h-3l-2.5-3z"/><circle cx="12" cy="13" r="3.2"/></svg>"#,
            // Studio condenser microphone.
            Self::Mic => r#"<svg viewBox="0 0 24 24"><rect x="9" y="2" width="6" height="11" rx="3"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="22"/><line x1="8" y1="22" x2="16" y2="22"/></svg>"#,
            // Muted microphone with slash.
            Self::MicMuted => r#"<svg viewBox="0 0 24 24"><path d="M9 5a3 3 0 0 1 6 0v5"/><path d="M9 9v1a3 3 0 0 0 5.12 2.12"/><path d="M19 10v2a7 7 0 0 1-1.42 4.24"/><path d="M5 10v2a7 7 0 0 0 10.6 6"/><line x1="12" y1="19" x2="12" y2="22"/><line x1="8" y1="22" x2="16" y2="22"/><line x1="2" y1="2" x2="22" y2="22"/></svg>"#,
            // Video gallery / film frame.
            Self::Gallery => r#"<svg viewBox="0 0 24 24"><rect x="2" y="3" width="20" height="18" rx="2.2"/><line x1="7" y1="3" x2="7" y2="21"/><line x1="17" y1="3" x2="17" y2="21"/><line x1="2" y1="12" x2="22" y2="12"/><line x1="2" y1="7.5" x2="7" y2="7.5"/><line x1="2" y1="16.5" x2="7" y2="16.5"/><line x1="17" y1="7.5" x2="22" y2="7.5"/><line x1="17" y1="16.5" x2="22" y2="16.5"/></svg>"#,
            // Genuine Lucide settings gear.
            Self::Settings => r#"<svg viewBox="0 0 24 24"><path d="M12.22 2h-.44a2 2 0 0 0-2 2v.18a2 2 0 0 1-1 1.73l-.43.25a2 2 0 0 1-2 0l-.15-.08a2 2 0 0 0-2.73.73l-.22.38a2 2 0 0 0 .73 2.73l.15.1a2 2 0 0 1 1 1.72v.51a2 2 0 0 1-1 1.74l-.15.09a2 2 0 0 0-.73 2.73l.22.38a2 2 0 0 0 2.73.73l.15-.08a2 2 0 0 1 2 0l.43.25a2 2 0 0 1 1 1.73V20a2 2 0 0 0 2 2h.44a2 2 0 0 0 2-2v-.18a2 2 0 0 1 1-1.73l.43-.25a2 2 0 0 1 2 0l.15.08a2 2 0 0 0 2.73-.73l.22-.39a2 2 0 0 0-.73-2.73l-.15-.08a2 2 0 0 1-1-1.74v-.5a2 2 0 0 1 1-1.74l.15-.09a2 2 0 0 0 .73-2.73l-.22-.38a2 2 0 0 0-2.73-.73l-.15.08a2 2 0 0 1-2 0l-.43-.25a2 2 0 0 1-1-1.73V4a2 2 0 0 0-2-2z"/><circle cx="12" cy="12" r="3"/></svg>"#,
            // Crisp close X.
            Self::Close => r#"<svg viewBox="0 0 24 24"><line x1="18" y1="6" x2="6" y2="18"/><line x1="6" y1="6" x2="18" y2="18"/></svg>"#,
            // Checkmark.
            Self::Check => r#"<svg viewBox="0 0 24 24"><polyline points="20,6 9,17 4,12"/></svg>"#,
            // Left chevron arrow.
            Self::ChevronLeft => r#"<svg viewBox="0 0 24 24"><polyline points="15,18 9,12 15,6"/></svg>"#,
            // Right chevron arrow.
            Self::ChevronRight => r#"<svg viewBox="0 0 24 24"><polyline points="9,18 15,12 9,6"/></svg>"#,
            // Solid play triangle.
            Self::Play => r#"<svg viewBox="0 0 24 24"><polygon fill="1" points="6,4 20,12 6,20"/></svg>"#,
            // Solid pause bars.
            Self::Pause => r#"<svg viewBox="0 0 24 24"><rect fill="1" x="6" y="4" width="4.2" height="16" rx="1"/><rect fill="1" x="13.8" y="4" width="4.2" height="16" rx="1"/></svg>"#,
            // Previous frame.
            Self::StepBack => r#"<svg viewBox="0 0 24 24"><line x1="5" y1="5" x2="5" y2="19"/><polygon fill="1" points="19,5 9,12 19,19"/></svg>"#,
            // Next frame.
            Self::StepForward => r#"<svg viewBox="0 0 24 24"><line x1="19" y1="5" x2="19" y2="19"/><polygon fill="1" points="5,5 15,12 5,19"/></svg>"#,
            // Scissors for lossless trim.
            Self::Trim => r#"<svg viewBox="0 0 24 24"><circle cx="6" cy="6" r="3"/><circle cx="6" cy="18" r="3"/><line x1="8.12" y1="8.12" x2="12" y2="12"/><line x1="20" y1="4" x2="8.12" y2="15.88"/><line x1="14.8" y1="14.8" x2="20" y2="20"/></svg>"#,
            // Folder.
            Self::Folder => r#"<svg viewBox="0 0 24 24"><path d="M20 20a2 2 0 0 0 2-2V8a2 2 0 0 0-2-2h-7.9a2 2 0 0 1-1.69-.9L9.6 3.9A2 2 0 0 0 7.93 3H4a2 2 0 0 0-2 2v13a2 2 0 0 0 2 2Z"/></svg>"#,
            // Pencil for rename.
            Self::Edit => r#"<svg viewBox="0 0 24 24"><path d="M17 3a2.83 2.83 0 1 1 4 4L7.5 20.5 2 22l1.5-5.5Z"/><line x1="15" y1="5" x2="19" y2="9"/></svg>"#,
            // Trash bin.
            Self::Trash => r#"<svg viewBox="0 0 24 24"><line x1="3" y1="6" x2="21" y2="6"/><path d="M19 6v14a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2V6"/><path d="M8 6V4a2 2 0 0 1 2-2h4a2 2 0 0 1 2 2v2"/><line x1="10" y1="11" x2="10" y2="17"/><line x1="14" y1="11" x2="14" y2="17"/></svg>"#,
            // Speaker volume with sound waves.
            Self::Volume => r#"<svg viewBox="0 0 24 24"><polygon points="11,5 6,9 2,9 2,15 6,15 11,19"/><path d="M15.54 8.46a5 5 0 0 1 0 7.07"/><path d="M19.07 4.93a10 10 0 0 1 0 14.14"/></svg>"#,
            // Muted speaker.
            Self::VolumeMuted => r#"<svg viewBox="0 0 24 24"><polygon points="11,5 6,9 2,9 2,15 6,15 11,19"/><line x1="22" y1="9" x2="16" y2="15"/><line x1="16" y1="9" x2="22" y2="15"/></svg>"#,
            // Refresh arrows.
            Self::Refresh => r#"<svg viewBox="0 0 24 24"><path d="M3 12a9 9 0 0 1 9-9 9.75 9.75 0 0 1 6.74 2.74L21 8"/><polyline points="21,3 21,8 16,8"/><path d="M21 12a9 9 0 0 1-9 9 9.75 9.75 0 0 1-6.74-2.74L3 16"/><polyline points="8,16 3,16 3,21"/></svg>"#,
            // Share / export arrow.
            Self::Export => r#"<svg viewBox="0 0 24 24"><path d="M21 15v4a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2v-4"/><polyline points="17,8 12,3 7,8"/><line x1="12" y1="3" x2="12" y2="15"/></svg>"#,
            // Warning triangle.
            Self::Alert => r#"<svg viewBox="0 0 24 24"><path d="M10.29 3.86L1.82 18a2 2 0 0 0 1.71 3h16.94a2 2 0 0 0 1.71-3L13.71 3.86a2 2 0 0 0-3.42 0Z"/><line x1="12" y1="9" x2="12" y2="13"/><circle fill="1" cx="12" cy="17" r="1"/></svg>"#,
            // Enter fullscreen (4 outward corners).
            Self::Fullscreen => r#"<svg viewBox="0 0 24 24"><polyline points="15,3 21,3 21,9"/><polyline points="9,21 3,21 3,15"/><line x1="21" y1="3" x2="14" y2="10"/><line x1="3" y1="21" x2="10" y2="14"/></svg>"#,
            // Exit fullscreen (4 inward corners).
            Self::ExitFullscreen => r#"<svg viewBox="0 0 24 24"><polyline points="4,14 10,14 10,20"/><polyline points="20,10 14,10 14,4"/><line x1="14" y1="10" x2="21" y2="3"/><line x1="3" y1="21" x2="10" y2="14"/></svg>"#,
            // Search magnifying glass.
            Self::Search => r#"<svg viewBox="0 0 24 24"><circle cx="11" cy="11" r="7.5"/><line x1="21" y1="21" x2="16.65" y2="16.65"/></svg>"#,
            // Display / video settings.
            Self::Video => r#"<svg viewBox="0 0 24 24"><rect x="2" y="3" width="20" height="14" rx="2"/><line x1="8" y1="21" x2="16" y2="21"/><line x1="12" y1="17" x2="12" y2="21"/></svg>"#,
            // Headphones for audio settings.
            Self::Audio => r#"<svg viewBox="0 0 24 24"><path d="M3 18v-6a9 9 0 0 1 18 0v6"/><path d="M21 19a2 2 0 0 1-2 2h-1a2 2 0 0 1-2-2v-3a2 2 0 0 1 2-2h3v5Z"/><path d="M3 19a2 2 0 0 0 2 2h1a2 2 0 0 0 2-2v-3a2 2 0 0 0-2-2H3v5Z"/></svg>"#,
            // Keyboard for hotkeys settings.
            Self::Keyboard => r#"<svg viewBox="0 0 24 24"><rect x="2" y="4" width="20" height="16" rx="2"/><circle fill="1" cx="6.5" cy="9" r="0.9"/><circle fill="1" cx="10.2" cy="9" r="0.9"/><circle fill="1" cx="13.8" cy="9" r="0.9"/><circle fill="1" cx="17.5" cy="9" r="0.9"/><circle fill="1" cx="8.3" cy="12.5" r="0.9"/><circle fill="1" cx="12" cy="12.5" r="0.9"/><circle fill="1" cx="15.7" cy="12.5" r="0.9"/><line x1="7" y1="16" x2="17" y2="16"/></svg>"#,
            // Log / document icon.
            Self::Log => r#"<svg viewBox="0 0 24 24"><path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8Z"/><polyline points="14,2 14,8 20,8"/><line x1="8" y1="13" x2="16" y2="13"/><line x1="8" y1="17" x2="16" y2="17"/></svg>"#,
            // Power on/off.
            Self::Power => r#"<svg viewBox="0 0 24 24"><path d="M18.36 6.64a9 9 0 1 1-12.73 0"/><line x1="12" y1="2" x2="12" y2="12"/></svg>"#,
            // Bracket-start for trim In marker.
            Self::MarkerIn => r#"<svg viewBox="0 0 24 24"><path d="M15 4H9a2 2 0 0 0-2 2v12a2 2 0 0 0 2 2h6"/><line x1="12" y1="12" x2="20" y2="12"/><polyline points="16,8 20,12 16,16"/></svg>"#,
            // Bracket-end for trim Out marker.
            Self::MarkerOut => r#"<svg viewBox="0 0 24 24"><path d="M9 4h6a2 2 0 0 1 2 2v12a2 2 0 0 1-2 2H9"/><line x1="12" y1="12" x2="4" y2="12"/><polyline points="8,8 4,12 8,16"/></svg>"#,
            // Audio mixer sliders.
            Self::Sliders => r#"<svg viewBox="0 0 24 24"><line x1="4" y1="21" x2="4" y2="14"/><line x1="4" y1="10" x2="4" y2="3"/><line x1="12" y1="21" x2="12" y2="12"/><line x1="12" y1="8" x2="12" y2="3"/><line x1="20" y1="21" x2="20" y2="16"/><line x1="20" y1="12" x2="20" y2="3"/><line x1="1" y1="14" x2="7" y2="14"/><line x1="9" y1="8" x2="15" y2="8"/><line x1="17" y1="16" x2="23" y2="16"/></svg>"#,
            // Three horizontal dots (overflow / options menu).
            Self::MoreHorizontal => r#"<svg viewBox="0 0 24 24"><circle fill="1" cx="5" cy="12" r="1.8"/><circle fill="1" cx="12" cy="12" r="1.8"/><circle fill="1" cx="19" cy="12" r="1.8"/></svg>"#,
        }
    }
}

#[derive(Default)]
struct IconTextureCache {
    textures: HashMap<(Icon, usize), TextureHandle>,
}

/// Paints a crisp GPU-cached SVG icon centered at `center` with logical `size x size` and `color`.
/// Rasterizes at exact 1:1 physical screen pixels (with 4x4 supersampling) and snaps to the
/// pixel grid so thin 1.85 px SVG strokes never shimmer or pixelate at any DPI.
pub fn paint_svg_icon(ui: &Ui, center: egui::Pos2, size: f32, icon: Icon, color: Color32) {
    let ppp = ui.ctx().pixels_per_point().max(0.5);
    let phys_px = (size * ppp).round().clamp(12.0, 128.0);
    let snapped_size = phys_px / ppp;
    let snapped_min_x = ((center.x - snapped_size * 0.5) * ppp).round() / ppp;
    let snapped_min_y = ((center.y - snapped_size * 0.5) * ppp).round() / ppp;
    let rect = Rect::from_min_size(
        egui::pos2(snapped_min_x, snapped_min_y),
        Vec2::splat(snapped_size),
    );
    paint_svg_icon_in_rect(ui, rect, icon, color);
}

/// Paints a crisp GPU-cached SVG icon into `rect` tinted with `color`.
pub fn paint_svg_icon_in_rect(ui: &Ui, rect: Rect, icon: Icon, color: Color32) {
    let ppp = ui.ctx().pixels_per_point().max(0.5);
    let target_px = (rect.width().max(rect.height()) * ppp)
        .round()
        .clamp(12.0, 128.0) as usize;
    let handle = get_or_upload_icon_texture(ui.ctx(), icon, target_px);
    Image::new((handle.id(), rect.size()))
        .tint(color)
        .paint_at(ui, rect);
}

fn get_or_upload_icon_texture(ctx: &Context, icon: Icon, target_px: usize) -> TextureHandle {
    let cache_id = egui::Id::unique("shadowrs_svg_icon_cache");
    let cache = ctx.data_mut(|d| {
        d.get_temp_mut_or_insert_with(cache_id, || {
            std::sync::Arc::new(Mutex::new(IconTextureCache::default()))
        })
        .clone()
    });

    let key = (icon, target_px);
    if let Some(existing) = cache.lock().unwrap().textures.get(&key).cloned() {
        return existing;
    }

    let img = rasterize_svg_icon(icon.svg_source(), target_px);
    let handle = ctx.load_texture(
        format!("svg_icon_{icon:?}_{target_px}"),
        img,
        TextureOptions::LINEAR,
    );
    cache.lock().unwrap().textures.insert(key, handle.clone());
    handle
}

// ============================================================================
// Minimal, spec-accurate SVG subset parser & anti-aliased rasterizer
// ============================================================================

#[derive(Debug, Clone)]
struct SvgSubpath {
    points: Vec<[f32; 2]>,
    closed: bool,
}

#[derive(Debug, Clone)]
struct SvgShape {
    subpaths: Vec<SvgSubpath>,
    filled: bool,
    stroke_width: f32,
}

/// Parses our 24x24 SVG markup into polylines/filled shapes and rasterizes it into a
/// premultiplied white-alpha `ColorImage` of `px x px` pixels.
pub fn rasterize_svg_icon(svg: &str, px: usize) -> ColorImage {
    let shapes = parse_svg_shapes(svg);
    let mut pixels = vec![Color32::TRANSPARENT; px * px];
    let scale = (px as f32) / VIEWBOX_SIZE;

    // Pre-scale all subpaths into pixel coordinates once.
    let scaled_shapes: Vec<SvgShape> = shapes
        .into_iter()
        .map(|s| SvgShape {
            subpaths: s
                .subpaths
                .into_iter()
                .map(|sp| SvgSubpath {
                    points: sp
                        .points
                        .into_iter()
                        .map(|[x, y]| [x * scale, y * scale])
                        .collect(),
                    closed: sp.closed,
                })
                .collect(),
            filled: s.filled,
            stroke_width: s.stroke_width * scale,
        })
        .collect();

    // Precompute tight bounding boxes in pixel space to make rasterization blazing fast.
    struct PreparedShape {
        shape: SvgShape,
        min_x: f32,
        min_y: f32,
        max_x: f32,
        max_y: f32,
    }
    let prepared: Vec<PreparedShape> = scaled_shapes
        .into_iter()
        .map(|shape| {
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            let pad = if shape.filled { 1.5 } else { shape.stroke_width * 0.5 + 1.5 };
            for sp in &shape.subpaths {
                for &[x, y] in &sp.points {
                    min_x = min_x.min(x - pad);
                    min_y = min_y.min(y - pad);
                    max_x = max_x.max(x + pad);
                    max_y = max_y.max(y + pad);
                }
            }
            PreparedShape {
                shape,
                min_x,
                min_y,
                max_x,
                max_y,
            }
        })
        .collect();

    const SS_OFFSETS: [f32; 4] = [0.125, 0.375, 0.625, 0.875];

    for y in 0..px {
        let py = y as f32 + 0.5;
        for x in 0..px {
            let px_f = x as f32 + 0.5;
            let mut cov = 0.0f32;

            for item in &prepared {
                if px_f < item.min_x
                    || px_f > item.max_x
                    || py < item.min_y
                    || py > item.max_y
                {
                    continue;
                }

                let shape_cov = if item.shape.filled {
                    // 4x4 supersampled even-odd fill (handles holes cleanly, e.g. aperture ring).
                    let mut hits = 0u32;
                    for &oy in &SS_OFFSETS {
                        let sy = y as f32 + oy;
                        for &ox in &SS_OFFSETS {
                            let sx = x as f32 + ox;
                            if point_in_subpaths_evenodd(sx, sy, &item.shape.subpaths) {
                                hits += 1;
                            }
                        }
                    }
                    (hits as f32) / 16.0
                } else {
                    // 4x4 supersampled exact analytical SDF for razor-sharp thin strokes at 14-24px.
                    let half_w = (item.shape.stroke_width * 0.5).max(0.55);
                    let mut hits = 0u32;
                    for &oy in &SS_OFFSETS {
                        let sy = y as f32 + oy;
                        for &ox in &SS_OFFSETS {
                            let sx = x as f32 + ox;
                            if min_distance_to_subpaths(sx, sy, &item.shape.subpaths) <= half_w {
                                hits += 1;
                            }
                        }
                    }
                    (hits as f32) / 16.0
                };

                // Porter-Duff screen union for overlapping strokes of the same icon.
                cov = cov + shape_cov - cov * shape_cov;
                if cov >= 0.999 {
                    cov = 1.0;
                    break;
                }
            }

            if cov > 0.002 {
                let a = (cov * 255.0).round().clamp(0.0, 255.0) as u8;
                pixels[y * px + x] = Color32::from_rgba_premultiplied(a, a, a, a);
            }
        }
    }

    ColorImage::new([px, px], pixels)
}

fn min_distance_to_subpaths(px: f32, py: f32, subpaths: &[SvgSubpath]) -> f32 {
    let mut best_sq = f32::INFINITY;
    for sp in subpaths {
        let n = sp.points.len();
        if n == 0 {
            continue;
        }
        if n == 1 {
            let dx = px - sp.points[0][0];
            let dy = py - sp.points[0][1];
            best_sq = best_sq.min(dx * dx + dy * dy);
            continue;
        }
        for i in 0..(n - 1) {
            best_sq = best_sq.min(dist_sq_point_segment(px, py, sp.points[i], sp.points[i + 1]));
        }
        if sp.closed {
            best_sq = best_sq.min(dist_sq_point_segment(px, py, sp.points[n - 1], sp.points[0]));
        }
    }
    best_sq.sqrt()
}

#[inline]
fn dist_sq_point_segment(px: f32, py: f32, a: [f32; 2], b: [f32; 2]) -> f32 {
    let abx = b[0] - a[0];
    let aby = b[1] - a[1];
    let apx = px - a[0];
    let apy = py - a[1];
    let denom = abx * abx + aby * aby;
    if denom <= 1e-8 {
        return apx * apx + apy * apy;
    }
    let t = ((apx * abx + apy * aby) / denom).clamp(0.0, 1.0);
    let dx = apx - abx * t;
    let dy = apy - aby * t;
    dx * dx + dy * dy
}

fn point_in_subpaths_evenodd(px: f32, py: f32, subpaths: &[SvgSubpath]) -> bool {
    let mut inside = false;
    for sp in subpaths {
        let n = sp.points.len();
        if n < 3 {
            continue;
        }
        let mut j = n - 1;
        for i in 0..n {
            let [xi, yi] = sp.points[i];
            let [xj, yj] = sp.points[j];
            if ((yi > py) != (yj > py)) && (px < (xj - xi) * (py - yi) / (yj - yi) + xi) {
                inside = !inside;
            }
            j = i;
        }
    }
    inside
}

fn parse_svg_shapes(svg: &str) -> Vec<SvgShape> {
    let mut shapes = Vec::new();
    let mut rest = svg;

    while let Some(lt) = rest.find('<') {
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else {
            break;
        };
        let tag_content = &rest[..gt];
        rest = &rest[gt + 1..];

        let trimmed = tag_content.trim();
        if trimmed.starts_with('/') || trimmed.starts_with("svg") {
            continue;
        }

        let tag_name = trimmed
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or("");
        let filled = get_attr(trimmed, "fill").is_some_and(|v| v != "none" && v != "0");
        let stroke_width = get_attr(trimmed, "stroke-width")
            .and_then(|v| v.parse::<f32>().ok())
            .unwrap_or(DEFAULT_STROKE_WIDTH);

        match tag_name {
            "path" => {
                if let Some(d) = get_attr(trimmed, "d") {
                    let subpaths = parse_path_d(d);
                    if !subpaths.is_empty() {
                        shapes.push(SvgShape {
                            subpaths,
                            filled,
                            stroke_width,
                        });
                    }
                }
            }
            "line" => {
                let x1 = attr_f32(trimmed, "x1", 0.0);
                let y1 = attr_f32(trimmed, "y1", 0.0);
                let x2 = attr_f32(trimmed, "x2", 0.0);
                let y2 = attr_f32(trimmed, "y2", 0.0);
                shapes.push(SvgShape {
                    subpaths: vec![SvgSubpath {
                        points: vec![[x1, y1], [x2, y2]],
                        closed: false,
                    }],
                    filled: false,
                    stroke_width,
                });
            }
            "circle" => {
                let cx = attr_f32(trimmed, "cx", 0.0);
                let cy = attr_f32(trimmed, "cy", 0.0);
                let r = attr_f32(trimmed, "r", 0.0);
                if r > 0.0 {
                    let steps = 40;
                    let mut pts = Vec::with_capacity(steps);
                    for i in 0..steps {
                        let a = TAU * (i as f32) / (steps as f32);
                        pts.push([cx + r * a.cos(), cy + r * a.sin()]);
                    }
                    shapes.push(SvgShape {
                        subpaths: vec![SvgSubpath {
                            points: pts,
                            closed: true,
                        }],
                        filled,
                        stroke_width,
                    });
                }
            }
            "rect" => {
                let x = attr_f32(trimmed, "x", 0.0);
                let y = attr_f32(trimmed, "y", 0.0);
                let w = attr_f32(trimmed, "width", 0.0);
                let h = attr_f32(trimmed, "height", 0.0);
                let rx = attr_f32(trimmed, "rx", 0.0).min(w * 0.5).min(h * 0.5).max(0.0);
                if w > 0.0 && h > 0.0 {
                    let pts = build_rounded_rect_points(x, y, w, h, rx);
                    shapes.push(SvgShape {
                        subpaths: vec![SvgSubpath {
                            points: pts,
                            closed: true,
                        }],
                        filled,
                        stroke_width,
                    });
                }
            }
            "polyline" | "polygon" => {
                if let Some(pts_str) = get_attr(trimmed, "points") {
                    let nums = parse_number_list(pts_str);
                    let mut pts = Vec::with_capacity(nums.len() / 2);
                    for &[x, y] in nums.as_chunks::<2>().0 {
                        pts.push([x, y]);
                    }
                    if !pts.is_empty() {
                        shapes.push(SvgShape {
                            subpaths: vec![SvgSubpath {
                                points: pts,
                                closed: tag_name == "polygon",
                            }],
                            filled: filled && tag_name == "polygon",
                            stroke_width,
                        });
                    }
                }
            }
            _ => {}
        }
    }

    shapes
}

fn build_rounded_rect_points(x: f32, y: f32, w: f32, h: f32, r: f32) -> Vec<[f32; 2]> {
    if r <= 0.01 {
        return vec![[x, y], [x + w, y], [x + w, y + h], [x, y + h]];
    }
    let mut pts = Vec::with_capacity(36);
    let corners = [
        (x + w - r, y + r, -PI * 0.5, 0.0),
        (x + w - r, y + h - r, 0.0, PI * 0.5),
        (x + r, y + h - r, PI * 0.5, PI),
        (x + r, y + r, PI, PI * 1.5),
    ];
    for (cx, cy, a0, a1) in corners {
        let steps = 8;
        for i in 0..=steps {
            let a = a0 + (a1 - a0) * (i as f32 / steps as f32);
            pts.push([cx + r * a.cos(), cy + r * a.sin()]);
        }
    }
    pts
}

fn get_attr<'a>(tag: &'a str, name: &str) -> Option<&'a str> {
    let needle = format!("{name}=\"");
    let mut search = tag;
    while let Some(pos) = search.find(&needle) {
        let preceded_ok = pos == 0
            || search.as_bytes()[pos - 1].is_ascii_whitespace()
            || search.as_bytes()[pos - 1] == b'"';
        let after = &search[pos + needle.len()..];
        if preceded_ok {
            let end = after.find('"')?;
            return Some(&after[..end]);
        }
        search = after;
    }
    None
}

fn attr_f32(tag: &str, name: &str, default: f32) -> f32 {
    get_attr(tag, name)
        .and_then(|s| s.parse::<f32>().ok())
        .unwrap_or(default)
}

fn parse_number_list(s: &str) -> Vec<f32> {
    let mut p = PathLexer::new(s);
    let mut out = Vec::new();
    while let Some(v) = p.next_number() {
        out.push(v);
    }
    out
}

struct PathLexer<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> PathLexer<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn skip_sep(&mut self) {
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_whitespace() || b == b',' {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek_cmd(&mut self) -> Option<u8> {
        self.skip_sep();
        let b = *self.bytes.get(self.pos)?;
        if b.is_ascii_alphabetic() {
            Some(b)
        } else {
            None
        }
    }

    fn next_cmd(&mut self) -> Option<u8> {
        let c = self.peek_cmd()?;
        self.pos += 1;
        Some(c)
    }

    fn has_more_numbers(&mut self) -> bool {
        self.skip_sep();
        self.bytes
            .get(self.pos)
            .is_some_and(|&b| b.is_ascii_digit() || b == b'-' || b == b'+' || b == b'.')
    }

    fn next_flag(&mut self) -> Option<bool> {
        self.skip_sep();
        let b = *self.bytes.get(self.pos)?;
        if b == b'0' || b == b'1' {
            self.pos += 1;
            Some(b == b'1')
        } else {
            None
        }
    }

    fn next_number(&mut self) -> Option<f32> {
        self.skip_sep();
        let start = self.pos;
        if start >= self.bytes.len() {
            return None;
        }
        if matches!(self.bytes[self.pos], b'+' | b'-') {
            self.pos += 1;
        }
        let mut saw_dot = false;
        let mut saw_digit = false;
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b.is_ascii_digit() {
                saw_digit = true;
                self.pos += 1;
            } else if b == b'.' && !saw_dot {
                saw_dot = true;
                self.pos += 1;
            } else {
                break;
            }
        }
        if !saw_digit {
            self.pos = start;
            return None;
        }
        let slice = std::str::from_utf8(&self.bytes[start..self.pos]).ok()?;
        slice.parse::<f32>().ok()
    }
}

fn parse_path_d(d: &str) -> Vec<SvgSubpath> {
    let mut lex = PathLexer::new(d);
    let mut subpaths: Vec<SvgSubpath> = Vec::new();
    let mut cur_pts: Vec<[f32; 2]> = Vec::new();
    let mut cur = [0.0f32, 0.0f32];
    let mut start = [0.0f32, 0.0f32];
    let mut last_ctrl: Option<[f32; 2]> = None;
    let mut active_cmd: u8 = 0;

    let flush = |subpaths: &mut Vec<SvgSubpath>, cur_pts: &mut Vec<[f32; 2]>, closed: bool| {
        if !cur_pts.is_empty() {
            subpaths.push(SvgSubpath {
                points: std::mem::take(cur_pts),
                closed,
            });
        }
    };

    loop {
        if let Some(cmd) = lex.next_cmd() {
            active_cmd = cmd;
        } else if !lex.has_more_numbers() || active_cmd == 0 {
            break;
        }

        match active_cmd {
            b'M' | b'm' => {
                let Some(x) = lex.next_number() else { break };
                let Some(y) = lex.next_number() else { break };
                flush(&mut subpaths, &mut cur_pts, false);
                cur = if active_cmd == b'm' {
                    [cur[0] + x, cur[1] + y]
                } else {
                    [x, y]
                };
                start = cur;
                cur_pts.push(cur);
                last_ctrl = None;
                // Subsequent coordinate pairs after M/m are implicit L/l.
                active_cmd = if active_cmd == b'm' { b'l' } else { b'L' };
            }
            b'L' | b'l' => {
                let Some(x) = lex.next_number() else { break };
                let Some(y) = lex.next_number() else { break };
                cur = if active_cmd == b'l' {
                    [cur[0] + x, cur[1] + y]
                } else {
                    [x, y]
                };
                cur_pts.push(cur);
                last_ctrl = None;
            }
            b'H' | b'h' => {
                let Some(x) = lex.next_number() else { break };
                cur[0] = if active_cmd == b'h' { cur[0] + x } else { x };
                cur_pts.push(cur);
                last_ctrl = None;
            }
            b'V' | b'v' => {
                let Some(y) = lex.next_number() else { break };
                cur[1] = if active_cmd == b'v' { cur[1] + y } else { y };
                cur_pts.push(cur);
                last_ctrl = None;
            }
            b'C' | b'c' => {
                let (Some(x1), Some(y1), Some(x2), Some(y2), Some(x), Some(y)) = (
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                ) else {
                    break;
                };
                let (p1, p2, p3) = if active_cmd == b'c' {
                    (
                        [cur[0] + x1, cur[1] + y1],
                        [cur[0] + x2, cur[1] + y2],
                        [cur[0] + x, cur[1] + y],
                    )
                } else {
                    ([x1, y1], [x2, y2], [x, y])
                };
                flatten_cubic(cur, p1, p2, p3, &mut cur_pts);
                cur = p3;
                last_ctrl = Some(p2);
            }
            b'S' | b's' => {
                let (Some(x2), Some(y2), Some(x), Some(y)) = (
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                ) else {
                    break;
                };
                let p1 = match last_ctrl {
                    Some(lc) => [2.0 * cur[0] - lc[0], 2.0 * cur[1] - lc[1]],
                    None => cur,
                };
                let (p2, p3) = if active_cmd == b's' {
                    ([cur[0] + x2, cur[1] + y2], [cur[0] + x, cur[1] + y])
                } else {
                    ([x2, y2], [x, y])
                };
                flatten_cubic(cur, p1, p2, p3, &mut cur_pts);
                cur = p3;
                last_ctrl = Some(p2);
            }
            b'Q' | b'q' => {
                let (Some(x1), Some(y1), Some(x), Some(y)) = (
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                ) else {
                    break;
                };
                let (p1, p2) = if active_cmd == b'q' {
                    ([cur[0] + x1, cur[1] + y1], [cur[0] + x, cur[1] + y])
                } else {
                    ([x1, y1], [x, y])
                };
                flatten_quad(cur, p1, p2, &mut cur_pts);
                cur = p2;
                last_ctrl = Some(p1);
            }
            b'A' | b'a' => {
                let (Some(rx), Some(ry), Some(rot), Some(large), Some(sweep), Some(x), Some(y)) = (
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_number(),
                    lex.next_flag(),
                    lex.next_flag(),
                    lex.next_number(),
                    lex.next_number(),
                ) else {
                    break;
                };
                let target = if active_cmd == b'a' {
                    [cur[0] + x, cur[1] + y]
                } else {
                    [x, y]
                };
                flatten_svg_arc(cur, target, rx, ry, rot, large, sweep, &mut cur_pts);
                cur = target;
                last_ctrl = None;
            }
            b'Z' | b'z' => {
                flush(&mut subpaths, &mut cur_pts, true);
                cur = start;
                last_ctrl = None;
                active_cmd = 0;
            }
            _ => {
                active_cmd = 0;
            }
        }
    }

    flush(&mut subpaths, &mut cur_pts, false);
    subpaths
}

fn flatten_cubic(p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], p3: [f32; 2], out: &mut Vec<[f32; 2]>) {
    const STEPS: usize = 16;
    for i in 1..=STEPS {
        let t = (i as f32) / (STEPS as f32);
        let u = 1.0 - t;
        let x = u * u * u * p0[0]
            + 3.0 * u * u * t * p1[0]
            + 3.0 * u * t * t * p2[0]
            + t * t * t * p3[0];
        let y = u * u * u * p0[1]
            + 3.0 * u * u * t * p1[1]
            + 3.0 * u * t * t * p2[1]
            + t * t * t * p3[1];
        out.push([x, y]);
    }
}

fn flatten_quad(p0: [f32; 2], p1: [f32; 2], p2: [f32; 2], out: &mut Vec<[f32; 2]>) {
    const STEPS: usize = 12;
    for i in 1..=STEPS {
        let t = (i as f32) / (STEPS as f32);
        let u = 1.0 - t;
        let x = u * u * p0[0] + 2.0 * u * t * p1[0] + t * t * p2[0];
        let y = u * u * p0[1] + 2.0 * u * t * p1[1] + t * t * p2[1];
        out.push([x, y]);
    }
}

/// W3C SVG 1.1 Implementation Notes F.6.5: Endpoint to center arc parameterization.
#[allow(clippy::too_many_arguments)]
fn flatten_svg_arc(
    p0: [f32; 2],
    p1: [f32; 2],
    rx_in: f32,
    ry_in: f32,
    x_rot_deg: f32,
    large_arc: bool,
    sweep: bool,
    out: &mut Vec<[f32; 2]>,
) {
    let mut rx = rx_in.abs();
    let mut ry = ry_in.abs();
    if rx < 1e-5 || ry < 1e-5 || ((p0[0] - p1[0]).abs() < 1e-5 && (p0[1] - p1[1]).abs() < 1e-5) {
        out.push(p1);
        return;
    }

    let phi = x_rot_deg.to_radians();
    let cos_p = phi.cos();
    let sin_p = phi.sin();

    let dx2 = (p0[0] - p1[0]) * 0.5;
    let dy2 = (p0[1] - p1[1]) * 0.5;
    let x1p = cos_p * dx2 + sin_p * dy2;
    let y1p = -sin_p * dx2 + cos_p * dy2;

    let lambda = (x1p * x1p) / (rx * rx) + (y1p * y1p) / (ry * ry);
    if lambda > 1.0 {
        let s = lambda.sqrt();
        rx *= s;
        ry *= s;
    }

    let rx2 = rx * rx;
    let ry2 = ry * ry;
    let x1p2 = x1p * x1p;
    let y1p2 = y1p * y1p;
    let denom = rx2 * y1p2 + ry2 * x1p2;
    let num = (rx2 * ry2 - denom).max(0.0);
    let sign = if large_arc == sweep { -1.0 } else { 1.0 };
    let coef = if denom > 1e-9 {
        sign * (num / denom).sqrt()
    } else {
        0.0
    };

    let cxp = coef * (rx * y1p / ry);
    let cyp = coef * (-ry * x1p / rx);

    let cx = cos_p * cxp - sin_p * cyp + (p0[0] + p1[0]) * 0.5;
    let cy = sin_p * cxp + cos_p * cyp + (p0[1] + p1[1]) * 0.5;

    let vec_angle = |ux: f32, uy: f32, vx: f32, vy: f32| -> f32 {
        let dot = ux * vx + uy * vy;
        let len = ((ux * ux + uy * uy) * (vx * vx + vy * vy)).sqrt().max(1e-9);
        let c = (dot / len).clamp(-1.0, 1.0);
        let ang = c.acos();
        if ux * vy - uy * vx < 0.0 { -ang } else { ang }
    };

    let vx1 = (x1p - cxp) / rx;
    let vy1 = (y1p - cyp) / ry;
    let vx2 = (-x1p - cxp) / rx;
    let vy2 = (-y1p - cyp) / ry;

    let theta1 = vec_angle(1.0, 0.0, vx1, vy1);
    let mut dtheta = vec_angle(vx1, vy1, vx2, vy2);
    if !sweep && dtheta > 0.0 {
        dtheta -= TAU;
    } else if sweep && dtheta < 0.0 {
        dtheta += TAU;
    }

    let steps = ((dtheta.abs() / (PI / 16.0)).ceil() as usize).clamp(8, 48);
    for i in 1..=steps {
        let a = theta1 + dtheta * (i as f32 / steps as f32);
        let x = rx * a.cos();
        let y = ry * a.sin();
        out.push([
            cos_p * x - sin_p * y + cx,
            sin_p * x + cos_p * y + cy,
        ]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_svg_icon_parses_and_rasterizes_cleanly() {
        for icon in Icon::ALL {
            let img = rasterize_svg_icon(icon.svg_source(), 32);
            assert_eq!(img.resolution(), [32, 32]);
            let lit_pixels = img.pixels().iter().filter(|p| p.a() > 20).count();
            assert!(
                lit_pixels >= 12,
                "SVG icon {icon:?} produced too few visible pixels ({lit_pixels})"
            );
            // Verify premultiplied invariant: r == g == b == a for white alpha masks.
            for p in img.pixels() {
                assert_eq!(p.r(), p.a());
                assert_eq!(p.g(), p.a());
                assert_eq!(p.b(), p.a());
            }
        }
    }
}
