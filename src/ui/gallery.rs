//! Clip gallery UI tailored for the unified single-panel ShadowRS overlay:
//! - Compact top mini-video carousel (`mini_strip_ui`) on the Home screen
//! - Clean single-panel clip library (`ui`) with 1 or 2 columns of crisp 16:9 cards depending
//!   on panel width, duration badge, game/date metadata, search, inline rename, Explorer reveal,
//!   Recycle Bin delete, and fast `←` / `Esc` back navigation
//! - Background COM STA thumbnail worker (`IShellItemImageFactory`) + bounded 64-texture VRAM LRU

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};

use chrono::{DateTime, Local, TimeZone};
use crossbeam_channel::{bounded, Receiver, Sender};
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind,
    TextureId, Ui, Vec2,
};

use crate::clips::{move_to_recycle_bin, sanitize_windows_component, scan_clips, ClipEntry};
use crate::logging::Subsystem;
use crate::platform::com::ComGuard;
use crate::platform::win32::{extract_file_thumbnail_rgba, open_folder_and_select_file, RgbaImage};
use crate::ui::d3d11_egui::{D3D11EguiRenderer, LruCache};
use crate::ui::style::{
    font_regular, font_semibold, hairline_divider, nv_button, nv_icon_button,
    nv_screen_header, paint_svg_icon, secondary_text, Icon, ACCENT_NV, ACCENT_REC, ACCENT_WARN,
    BG_ACTIVE, BG_BASE, BG_HOVER, BG_SURFACE, BG_WELL, BORDER_HOVER, BORDER_SUBTLE, CARD_RADIUS,
    SMALL_RADIUS, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::ui::toast::ToastKind;

/// Maximum number of thumbnail textures kept alive in D3D11 VRAM simultaneously.
pub const THUMBNAIL_LRU_CAPACITY: usize = 64;
/// Maximum thumbnails uploaded to D3D11 per UI frame to avoid frame spikes.
const MAX_UPLOADS_PER_FRAME: usize = 4;
/// Thumbnail decode edge length in pixels.
const THUMBNAIL_EDGE_PX: u32 = 384;
/// Number of mini video cards shown simultaneously in the top carousel of the Home screen.
pub const MINI_STRIP_VISIBLE_CARDS: usize = 3;

struct ThumbnailRequest {
    path: PathBuf,
    edge_px: u32,
}

struct ThumbnailResult {
    path: PathBuf,
    image: Result<RgbaImage, String>,
}

/// Dedicated background COM STA worker extracting clip thumbnails via `IShellItemImageFactory`.
struct ThumbnailWorker {
    req_tx: Option<Sender<ThumbnailRequest>>,
    res_rx: Receiver<ThumbnailResult>,
    handle: Option<JoinHandle<()>>,
}

impl ThumbnailWorker {
    fn start() -> Self {
        let (req_tx, req_rx) = bounded::<ThumbnailRequest>(128);
        let (res_tx, res_rx) = bounded::<ThumbnailResult>(64);

        let handle = thread::Builder::new()
            .name("shadowrs-thumbnails-sta".into())
            .spawn(move || {
                let _com = match ComGuard::sta() {
                    Ok(g) => g,
                    Err(err) => {
                        crate::log_error!(
                            Subsystem::Ui,
                            "Thumbnail worker STA COM init failed: {err}"
                        );
                        return;
                    }
                };

                while let Ok(req) = req_rx.recv() {
                    let image = extract_file_thumbnail_rgba(&req.path, req.edge_px)
                        .map_err(|e| e.to_string());
                    if res_tx
                        .send(ThumbnailResult {
                            path: req.path,
                            image,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .ok();

        Self {
            req_tx: Some(req_tx),
            res_rx,
            handle,
        }
    }

    fn request(&self, path: PathBuf) -> bool {
        let Some(ref tx) = self.req_tx else {
            return false;
        };
        tx.try_send(ThumbnailRequest {
            path,
            edge_px: THUMBNAIL_EDGE_PX,
        })
        .is_ok()
    }
}

impl Drop for ThumbnailWorker {
    fn drop(&mut self) {
        self.req_tx = None;
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct CachedThumbnail {
    texture_id: TextureId,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone)]
pub struct GalleryNotification {
    pub title: String,
    pub subtitle: String,
    pub kind: ToastKind,
}

#[derive(Debug, Default)]
pub struct GalleryUiOutcome {
    pub notifications: Vec<GalleryNotification>,
    pub open_clip: Option<PathBuf>,
    pub go_back: bool,
}

#[derive(Debug, Default)]
pub struct MiniGalleryOutcome {
    pub open_clip: Option<PathBuf>,
    pub open_full_gallery: bool,
    pub open_clips_folder: bool,
}

/// Computes the next clamped scroll offset for a horizontal mini-card carousel.
pub fn step_carousel_offset(
    current: usize,
    total_items: usize,
    visible_cards: usize,
    delta: isize,
) -> usize {
    let max_offset = total_items.saturating_sub(visible_cards.max(1));
    let next = (current as isize).saturating_add(delta);
    next.clamp(0, max_offset as isize) as usize
}

/// Interactive clip gallery state with mini-carousel, search, game filter, inline rename,
/// Explorer reveal, Recycle Bin delete, and a 64-texture VRAM LRU cache.
pub struct GalleryState {
    output_dir: PathBuf,
    clips: Vec<ClipEntry>,
    strip_offset: usize,
    search_query: String,
    selected_game: Option<String>,
    worker: ThumbnailWorker,
    lru: LruCache<PathBuf, CachedThumbnail>,
    in_flight: HashSet<PathBuf>,
    failed: HashSet<PathBuf>,
    rename_target: Option<PathBuf>,
    rename_buffer: String,
    status_note: Option<String>,
}

impl GalleryState {
    pub fn new(output_dir: PathBuf) -> Self {
        let clips = scan_clips(&output_dir);
        Self {
            output_dir,
            clips,
            strip_offset: 0,
            search_query: String::new(),
            selected_game: None,
            worker: ThumbnailWorker::start(),
            lru: LruCache::new(THUMBNAIL_LRU_CAPACITY),
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            rename_target: None,
            rename_buffer: String::new(),
            status_note: None,
        }
    }

    pub fn is_renaming(&self) -> bool {
        self.rename_target.is_some()
    }

    pub fn set_output_dir(&mut self, dir: PathBuf, renderer: &mut D3D11EguiRenderer) {
        if self.output_dir != dir {
            self.output_dir = dir;
            self.evict_all_textures(renderer);
            self.refresh();
        }
    }

    pub fn refresh(&mut self) {
        self.clips = scan_clips(&self.output_dir);
        self.strip_offset = step_carousel_offset(
            self.strip_offset,
            self.clips.len(),
            MINI_STRIP_VISIBLE_CARDS,
            0,
        );
        self.failed.clear();
        self.status_note = None;
    }

    pub fn clip_count(&self) -> usize {
        self.clips.len()
    }

    /// Returns the cached GPU thumbnail `TextureId` for `path`, if already decoded in VRAM.
    pub fn cached_thumbnail_id(&mut self, path: &Path) -> Option<TextureId> {
        self.lru.get(&path.to_path_buf()).map(|c| c.texture_id)
    }

    pub fn cached_vram_textures(&self) -> usize {
        self.lru.len()
    }

    /// Uploads up to `MAX_UPLOADS_PER_FRAME` decoded RGBA thumbnails from the STA worker into
    /// D3D11, evicting LRU textures whenever the 64-texture cap is exceeded.
    pub fn poll_thumbnails(&mut self, renderer: &mut D3D11EguiRenderer) -> bool {
        let mut uploaded_any = false;

        for _ in 0..MAX_UPLOADS_PER_FRAME {
            let Ok(res) = self.worker.res_rx.try_recv() else {
                break;
            };
            self.in_flight.remove(&res.path);

            match res.image {
                Ok(rgba) => {
                    match renderer.upload_rgba_user_texture(&rgba.pixels, rgba.width, rgba.height) {
                        Ok(tex_id) => {
                            let entry = CachedThumbnail {
                                texture_id: tex_id,
                                width: rgba.width,
                                height: rgba.height,
                            };
                            if let Some((_evicted_path, evicted)) = self.lru.insert(res.path, entry)
                            {
                                renderer.unregister_user_texture(evicted.texture_id);
                            }
                            uploaded_any = true;
                        }
                        Err(err) => {
                            crate::log_warn!(
                                Subsystem::Ui,
                                "D3D11 thumbnail upload failed for '{}': {err}",
                                res.path.display()
                            );
                            self.failed.insert(res.path);
                        }
                    }
                }
                Err(_) => {
                    self.failed.insert(res.path);
                }
            }
        }

        uploaded_any
    }

    /// Releases every cached thumbnail texture from D3D11 VRAM.
    pub fn evict_all_textures(&mut self, renderer: &mut D3D11EguiRenderer) {
        for (_path, thumb) in self.lru.drain_all() {
            renderer.unregister_user_texture(thumb.texture_id);
        }
        self.in_flight.clear();
    }

    fn request_thumb_if_needed(&mut self, path: &Path) -> Option<CachedThumbnail> {
        if let Some(cached) = self.lru.get(&path.to_path_buf()) {
            return Some(*cached);
        }
        if !self.in_flight.contains(path)
            && !self.failed.contains(path)
            && self.worker.request(path.to_path_buf())
        {
            self.in_flight.insert(path.to_path_buf());
        }
        None
    }

    /// Renders the NVIDIA App-style mini-gallery at the top of the Home screen:
    /// - Full-width clickable header row (`[Gallery] Галерея` on left, `>` chevron on right)
    /// - Horizontal thumbnail strip with `<` / `>` navigation arrows centered vertically on
    ///   the left and right sides of the thumbnails, and clean `00:19` duration badge in top-left.
    pub fn mini_strip_ui(&mut self, ui: &mut Ui) -> MiniGalleryOutcome {
        let mut outcome = MiniGalleryOutcome::default();
        let total = self.clips.len();
        self.strip_offset =
            step_carousel_offset(self.strip_offset, total, MINI_STRIP_VISIBLE_CARDS, 0);

        let can_prev = self.strip_offset > 0;
        let can_next = self.strip_offset + MINI_STRIP_VISIBLE_CARDS < total;

        // 1. Full-width clickable header row: [Gallery icon] Галерея    >
        let (hdr_rect, hdr_resp) =
            ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::click());
        let hdr_fill = if hdr_resp.is_pointer_button_down_on() {
            BG_ACTIVE
        } else if hdr_resp.hovered() {
            BG_HOVER
        } else {
            BG_SURFACE
        };
        let hdr_border = if hdr_resp.hovered() {
            BORDER_HOVER
        } else {
            BORDER_SUBTLE
        };
        ui.painter().rect_filled(hdr_rect, CARD_RADIUS, hdr_fill);
        ui.painter().rect_stroke(
            hdr_rect,
            CARD_RADIUS,
            Stroke::new(1.0, hdr_border),
            StrokeKind::Inside,
        );
        paint_svg_icon(
            ui,
            pos2(hdr_rect.min.x + 22.0, hdr_rect.center().y),
            18.5,
            Icon::Gallery,
            if hdr_resp.hovered() {
                ACCENT_NV
            } else {
                TEXT_SECONDARY
            },
        );
        ui.painter().text(
            pos2(hdr_rect.min.x + 44.0, hdr_rect.center().y),
            Align2::LEFT_CENTER,
            "Галерея",
            font_semibold(15.0),
            TEXT_PRIMARY,
        );
        paint_svg_icon(
            ui,
            pos2(hdr_rect.max.x - 18.0, hdr_rect.center().y),
            15.5,
            Icon::ChevronRight,
            if hdr_resp.hovered() {
                TEXT_PRIMARY
            } else {
                TEXT_SECONDARY
            },
        );
        if hdr_resp
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Открыть все клипы")
            .clicked()
        {
            outcome.open_full_gallery = true;
        }

        ui.add_space(10.0);

        if total == 0 {
            egui::Frame::new()
                .fill(BG_SURFACE)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                .inner_margin(egui::Margin::symmetric(14, 14))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (ic_r, _) = ui.allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                        paint_svg_icon(ui, ic_r.center(), 18.0, Icon::Gallery, TEXT_MUTED);
                        ui.add_space(4.0);
                        ui.label(secondary_text("Сохранённых клипов пока нет"));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if nv_icon_button(ui, Icon::Folder, TEXT_SECONDARY, "Открыть папку")
                                .clicked()
                            {
                                outcome.open_clips_folder = true;
                            }
                        });
                    });
                });
            return outcome;
        }

        let visible_end = (self.strip_offset + MINI_STRIP_VISIBLE_CARDS).min(total);
        let prefetch_end = (visible_end + 2).min(total);
        let prefetch_paths: Vec<PathBuf> = self.clips[self.strip_offset..prefetch_end]
            .iter()
            .map(|c| c.path.clone())
            .collect();
        for p in &prefetch_paths {
            let _ = self.request_thumb_if_needed(p);
        }

        let visible_clips: Vec<ClipEntry> = self.clips[self.strip_offset..visible_end].to_vec();

        // 2. Carousel row: [<]  [thumb 1] [thumb 2] [thumb 3]  [>]  (arrows aligned with thumbnails!)
        let arrow_w = 26.0_f32;
        let side_gap = 6.0_f32;
        let card_gap = 10.0_f32;
        let visible_slots = MINI_STRIP_VISIBLE_CARDS as f32;
        let avail_w = ui.available_width().max(320.0);
        let inner_w = (avail_w - arrow_w * 2.0 - side_gap * 2.0).max(240.0);
        let card_w = ((inner_w - card_gap * (visible_slots - 1.0)) / visible_slots).floor();
        let thumb_h = (card_w * 9.0 / 16.0).round().clamp(84.0, 114.0);
        let card_size = vec2(card_w, thumb_h);

        let strip_resp = ui
            .horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;

                // Left `<` navigation arrow centered vertically at thumbnail height.
                if draw_strip_side_arrow(ui, vec2(arrow_w, thumb_h), Icon::ChevronLeft, can_prev) {
                    self.strip_offset = step_carousel_offset(
                        self.strip_offset,
                        total,
                        MINI_STRIP_VISIBLE_CARDS,
                        -1,
                    );
                }
                ui.add_space(side_gap);

                // Fixed-width inner slot so right `>` arrow always stays pinned on the right edge
                // even when only 1 clip is currently visible.
                ui.allocate_ui_with_layout(
                    vec2(inner_w, thumb_h),
                    egui::Layout::left_to_right(egui::Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = card_gap;
                        for clip in &visible_clips {
                            let thumb_opt = self.lru.get(&clip.path).copied();
                            let (thumb_rect, resp) =
                                ui.allocate_exact_size(card_size, Sense::click());
                            let hovered = resp.hovered();

                            ui.painter().rect_filled(thumb_rect, CARD_RADIUS, BG_WELL);

                            if let Some(thumb) = thumb_opt {
                                let _ = (thumb.width, thumb.height);
                                egui::Image::new(egui::load::SizedTexture::new(
                                    thumb.texture_id,
                                    thumb_rect.size(),
                                ))
                                .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                                .paint_at(ui, thumb_rect);
                            } else {
                                paint_svg_icon(
                                    ui,
                                    thumb_rect.center(),
                                    20.0,
                                    Icon::Gallery,
                                    TEXT_MUTED,
                                );
                            }

                            if let Some(secs) = clip.duration_secs {
                                paint_duration_tag_top_left(ui, thumb_rect, secs);
                            }

                            if hovered {
                                let c = thumb_rect.center();
                                ui.painter().circle_filled(
                                    c,
                                    17.0,
                                    Color32::from_rgba_unmultiplied(16, 16, 16, 232),
                                );
                                ui.painter()
                                    .circle_stroke(c, 17.0, Stroke::new(1.5, ACCENT_NV));
                                paint_svg_icon(
                                    ui,
                                    pos2(c.x + 1.0, c.y),
                                    14.5,
                                    Icon::Play,
                                    TEXT_PRIMARY,
                                );
                            }

                            let border_col = if hovered { ACCENT_NV } else { BORDER_SUBTLE };
                            ui.painter().rect_stroke(
                                thumb_rect,
                                CARD_RADIUS,
                                Stroke::new(1.0, border_col),
                                StrokeKind::Inside,
                            );

                            let (tip_title, tip_sub) = format_clip_card_labels(clip);
                            if resp
                                .on_hover_cursor(egui::CursorIcon::PointingHand)
                                .on_hover_text(format!("{tip_title}\n{tip_sub}"))
                                .clicked()
                            {
                                outcome.open_clip = Some(clip.path.clone());
                            }
                        }
                    },
                );

                ui.add_space(side_gap);

                // Right `>` navigation arrow centered vertically at thumbnail height.
                if draw_strip_side_arrow(ui, vec2(arrow_w, thumb_h), Icon::ChevronRight, can_next) {
                    self.strip_offset = step_carousel_offset(
                        self.strip_offset,
                        total,
                        MINI_STRIP_VISIBLE_CARDS,
                        1,
                    );
                }
            })
            .response;

        if total > MINI_STRIP_VISIBLE_CARDS && ui.rect_contains_pointer(strip_resp.rect) {
            let wheel_y = ui.input(|i| i.smooth_scroll_delta.y);
            if wheel_y < -4.0 {
                self.strip_offset =
                    step_carousel_offset(self.strip_offset, total, MINI_STRIP_VISIBLE_CARDS, 1);
            } else if wheel_y > 4.0 {
                self.strip_offset =
                    step_carousel_offset(self.strip_offset, total, MINI_STRIP_VISIBLE_CARDS, -1);
            }
        }

        outcome
    }

    /// Renders the clean full clip gallery inside the unified single panel (1 or 2 columns of
    /// 16:9 cards depending on panel width, with fast `←` / `Esc` back navigation).
    pub fn ui(&mut self, ui: &mut Ui, renderer: &mut D3D11EguiRenderer) -> GalleryUiOutcome {
        let mut outcome = GalleryUiOutcome::default();

        let count_str = if self.clips.is_empty() {
            None
        } else {
            Some(format!("({})", self.clips.len()))
        };
        if nv_screen_header(ui, "Галерея", count_str.as_deref()) {
            outcome.go_back = true;
        }

        ui.add_space(10.0);
        hairline_divider(ui);
        ui.add_space(12.0);

        // Clean full-width search bar.
        if !self.clips.is_empty() {
            egui::Frame::new()
                .fill(BG_WELL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(SMALL_RADIUS as u8))
                .inner_margin(egui::Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let (ic_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                        paint_svg_icon(ui, ic_r.center(), 13.5, Icon::Search, TEXT_MUTED);
                        let edit_w = (ui.available_width() - 34.0).max(120.0);
                        ui.add(
                            egui::TextEdit::singleline(&mut self.search_query)
                                .frame(egui::Frame::NONE)
                                .hint_text(RichText::new("Поиск клипов...").color(TEXT_MUTED))
                                .desired_width(edit_w),
                        );
                        if !self.search_query.is_empty()
                            && nv_icon_button(ui, Icon::Close, TEXT_MUTED, "Очистить").clicked()
                        {
                            self.search_query.clear();
                        }
                    });
                });

            // Show game filter row only when there are 2+ distinct games.
            let games: Vec<String> = self
                .clips
                .iter()
                .map(|c| c.game_name.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            if games.len() > 1 {
                ui.add_space(8.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                    let all_selected = self.selected_game.is_none();
                    if nv_button(ui, "Все", None, false, all_selected).clicked() {
                        self.selected_game = None;
                    }
                    for game in &games {
                        let selected = self.selected_game.as_deref() == Some(game.as_str());
                        if nv_button(ui, display_game_name(game), None, false, selected).clicked() {
                            self.selected_game = Some(game.clone());
                        }
                    }
                });
            }
            ui.add_space(12.0);
        }

        if let Some(ref note) = self.status_note {
            ui.horizontal(|ui| {
                let (ic_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                paint_svg_icon(ui, ic_r.center(), 13.0, Icon::Alert, ACCENT_WARN);
                ui.label(RichText::new(note).size(12.0).color(ACCENT_WARN));
            });
            ui.add_space(8.0);
        }

        let filtered: Vec<ClipEntry> = filter_clips(
            &self.clips,
            &self.search_query,
            self.selected_game.as_deref(),
        )
        .into_iter()
        .cloned()
        .collect();

        if filtered.is_empty() {
            ui.vertical_centered(|ui| {
                ui.add_space(72.0);
                let (ic_r, _) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::hover());
                paint_svg_icon(ui, ic_r.center(), 30.0, Icon::Gallery, TEXT_MUTED);
                ui.add_space(10.0);
                ui.label(secondary_text(if self.clips.is_empty() {
                    "Сохранённых клипов пока нет"
                } else {
                    "Клипы не найдены"
                }));
            });
            return outcome;
        }

        let mut pending_open: Option<PathBuf> = None;
        let mut pending_reveal: Option<PathBuf> = None;
        let mut pending_delete: Option<PathBuf> = None;
        let mut pending_rename_commit: Option<(PathBuf, String)> = None;

        // 1, 2, or 3 crisp 16:9 columns depending on panel width.
        let gap = 12.0_f32;
        let avail_w = (ui.available_width() - 8.0).max(240.0);
        let cols = if avail_w >= 540.0 {
            3
        } else if avail_w >= 360.0 {
            2
        } else {
            1
        };
        let card_w = ((avail_w - gap * (cols as f32 - 1.0)) / cols as f32).floor();
        let thumb_h = (card_w * 9.0 / 16.0).round();
        let footer_h = 46.0_f32;
        let card_size = Vec2::new(card_w, thumb_h + footer_h);

        egui::ScrollArea::vertical()
            .id_salt("single_panel_gallery_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for row_chunk in filtered.chunks(cols) {
                    ui.horizontal_top(|ui| {
                        ui.spacing_mut().item_spacing.x = gap;
                        for clip in row_chunk {
                            let is_renaming = self.rename_target.as_ref() == Some(&clip.path);
                            let thumb_opt = self.request_thumb_if_needed(&clip.path);

                            let (card_rect, card_resp) =
                                ui.allocate_exact_size(card_size, Sense::click());
                            let card_hovered = ui.rect_contains_pointer(card_rect);

                            ui.painter()
                                .rect_filled(card_rect, CARD_RADIUS, BG_SURFACE);

                            let thumb_rect =
                                Rect::from_min_size(card_rect.min, vec2(card_w, thumb_h));
                            ui.painter().rect_filled(
                                thumb_rect,
                                CornerRadius {
                                    nw: CARD_RADIUS as u8,
                                    ne: CARD_RADIUS as u8,
                                    sw: 0,
                                    se: 0,
                                },
                                BG_WELL,
                            );

                            if let Some(thumb) = thumb_opt {
                                let _ = (thumb.width, thumb.height);
                                egui::Image::new(egui::load::SizedTexture::new(
                                    thumb.texture_id,
                                    thumb_rect.size(),
                                ))
                                .corner_radius(CornerRadius {
                                    nw: CARD_RADIUS as u8,
                                    ne: CARD_RADIUS as u8,
                                    sw: 0,
                                    se: 0,
                                })
                                .paint_at(ui, thumb_rect);
                            } else {
                                paint_svg_icon(
                                    ui,
                                    thumb_rect.center(),
                                    22.0,
                                    Icon::Gallery,
                                    TEXT_MUTED,
                                );
                            }

                            if let Some(secs) = clip.duration_secs {
                                paint_duration_tag(ui, thumb_rect, secs);
                            }

                            if card_hovered && !is_renaming {
                                let c = thumb_rect.center();
                                ui.painter().circle_filled(
                                    c,
                                    19.0,
                                    Color32::from_rgba_unmultiplied(16, 16, 16, 232),
                                );
                                ui.painter()
                                    .circle_stroke(c, 19.0, Stroke::new(1.5, ACCENT_NV));
                                paint_svg_icon(
                                    ui,
                                    pos2(c.x + 1.5, c.y),
                                    16.0,
                                    Icon::Play,
                                    TEXT_PRIMARY,
                                );
                            }

                            // Bottom caption OR inline rename input.
                            let mut action_consumed = false;
                            if is_renaming {
                                action_consumed = true;
                                let bar_rect = Rect::from_min_max(
                                    pos2(card_rect.min.x + 6.0, thumb_rect.max.y + 7.0),
                                    pos2(card_rect.max.x - 6.0, card_rect.max.y - 7.0),
                                );
                                ui.painter().rect_filled(bar_rect, SMALL_RADIUS, BG_WELL);
                                ui.painter().rect_stroke(
                                    bar_rect,
                                    SMALL_RADIUS,
                                    Stroke::new(1.0, ACCENT_NV),
                                    StrokeKind::Inside,
                                );
                                let mut child_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(bar_rect.shrink2(vec2(6.0, 2.0))),
                                );
                                child_ui.horizontal_centered(|ui| {
                                    ui.spacing_mut().item_spacing.x = 4.0;
                                    let edit_w = (bar_rect.width() - 68.0).max(52.0);
                                    let resp = ui.add(
                                        egui::TextEdit::singleline(&mut self.rename_buffer)
                                            .frame(egui::Frame::NONE)
                                            .desired_width(edit_w),
                                    );
                                    let enter = resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                    let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
                                    if esc {
                                        self.rename_target = None;
                                    } else if enter
                                        || draw_card_icon_btn(
                                            ui,
                                            Icon::Check,
                                            ACCENT_NV,
                                            "Сохранить",
                                        )
                                    {
                                        pending_rename_commit = Some((
                                            clip.path.clone(),
                                            self.rename_buffer.clone(),
                                        ));
                                    }
                                    if draw_card_icon_btn(ui, Icon::Close, TEXT_MUTED, "Отмена") {
                                        self.rename_target = None;
                                    }
                                });
                            } else {
                                let max_chars = match cols {
                                    1 => 44,
                                    2 => 26,
                                    _ => 21,
                                };
                                let (raw_title, raw_meta) = format_clip_card_labels(clip);
                                let title_str = truncate_text_chars(&raw_title, max_chars);
                                let meta_str = truncate_text_chars(&raw_meta, max_chars + 6);
                                let clipped = ui.painter().with_clip_rect(card_rect.shrink(6.0));
                                clipped.text(
                                    pos2(card_rect.min.x + 10.0, thumb_rect.max.y + 15.0),
                                    Align2::LEFT_CENTER,
                                    title_str,
                                    font_semibold(12.5),
                                    TEXT_PRIMARY,
                                );
                                clipped.text(
                                    pos2(card_rect.min.x + 10.0, thumb_rect.max.y + 32.0),
                                    Align2::LEFT_CENTER,
                                    meta_str,
                                    font_regular(11.0),
                                    TEXT_MUTED,
                                );
                            }

                            // Hover-only minimal action capsule in top-right corner of thumbnail.
                            let capsule_rect = Rect::from_min_size(
                                pos2(thumb_rect.max.x - 88.0, thumb_rect.min.y + 7.0),
                                vec2(81.0, 26.0),
                            );
                            if card_hovered && !is_renaming {
                                ui.painter().rect_filled(capsule_rect, SMALL_RADIUS, BG_BASE);
                                ui.painter().rect_stroke(
                                    capsule_rect,
                                    SMALL_RADIUS,
                                    Stroke::new(1.0, BORDER_HOVER),
                                    StrokeKind::Inside,
                                );

                                let mut bar_ui = ui.new_child(
                                    egui::UiBuilder::new()
                                        .max_rect(capsule_rect.shrink2(vec2(3.0, 1.0))),
                                );
                                bar_ui.horizontal_centered(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    if draw_card_icon_btn(
                                        ui,
                                        Icon::Folder,
                                        TEXT_PRIMARY,
                                        "Показать в проводнике",
                                    ) {
                                        pending_reveal = Some(clip.path.clone());
                                        action_consumed = true;
                                    }
                                    if draw_card_icon_btn(
                                        ui,
                                        Icon::Edit,
                                        TEXT_PRIMARY,
                                        "Переименовать",
                                    ) {
                                        let stem = clip
                                            .path
                                            .file_stem()
                                            .and_then(|s| s.to_str())
                                            .unwrap_or(&clip.file_name)
                                            .to_string();
                                        self.rename_target = Some(clip.path.clone());
                                        self.rename_buffer = stem;
                                        action_consumed = true;
                                    }
                                    if draw_card_icon_btn(
                                        ui,
                                        Icon::Trash,
                                        ACCENT_REC,
                                        "Удалить в корзину",
                                    ) {
                                        pending_delete = Some(clip.path.clone());
                                        action_consumed = true;
                                    }
                                });
                            }

                            let border_col = if card_hovered { ACCENT_NV } else { BORDER_SUBTLE };
                            ui.painter().rect_stroke(
                                card_rect,
                                CARD_RADIUS,
                                Stroke::new(1.0, border_col),
                                StrokeKind::Inside,
                            );

                            let pointer_on_capsule = card_hovered
                                && !is_renaming
                                && card_resp
                                    .interact_pointer_pos()
                                    .map(|p| capsule_rect.contains(p))
                                    .unwrap_or(false);

                            if !action_consumed
                                && !pointer_on_capsule
                                && card_resp
                                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                                    .on_hover_text(&clip.file_name)
                                    .clicked()
                            {
                                pending_open = Some(clip.path.clone());
                            }
                        }
                    });
                    ui.add_space(gap);
                }
            });

        outcome.open_clip = pending_open;

        if let Some(path) = pending_reveal {
            if let Err(err) = open_folder_and_select_file(&path) {
                self.status_note = Some(format!("Не удалось открыть папку: {err}"));
                outcome.notifications.push(GalleryNotification {
                    title: "Ошибка проводника".into(),
                    subtitle: err.to_string(),
                    kind: ToastKind::Error,
                });
            }
        }

        if let Some((old_path, new_stem)) = pending_rename_commit {
            match build_renamed_clip_path(&old_path, &new_stem) {
                Ok(new_path) => match fs::rename(&old_path, &new_path) {
                    Ok(()) => {
                        if let Some(cached) = self.lru.remove(&old_path) {
                            let _ = self.lru.insert(new_path.clone(), cached);
                        }
                        self.rename_target = None;
                        self.refresh();
                        let fname = new_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("клип")
                            .to_string();
                        outcome.notifications.push(GalleryNotification {
                            title: "Клип переименован".into(),
                            subtitle: fname,
                            kind: ToastKind::Success,
                        });
                    }
                    Err(err) => {
                        self.status_note = Some(format!("Ошибка переименования: {err}"));
                        outcome.notifications.push(GalleryNotification {
                            title: "Ошибка переименования".into(),
                            subtitle: err.to_string(),
                            kind: ToastKind::Error,
                        });
                    }
                },
                Err(reason) => {
                    self.status_note = Some(reason.clone());
                    outcome.notifications.push(GalleryNotification {
                        title: "Некорректное имя".into(),
                        subtitle: reason,
                        kind: ToastKind::Warning,
                    });
                }
            }
        }

        if let Some(path) = pending_delete {
            let fname = path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("клип")
                .to_string();
            match move_to_recycle_bin(&path) {
                Ok(()) => {
                    if let Some(cached) = self.lru.remove(&path) {
                        renderer.unregister_user_texture(cached.texture_id);
                    }
                    if self.rename_target.as_ref() == Some(&path) {
                        self.rename_target = None;
                    }
                    self.clips.retain(|c| c.path != path);
                    self.strip_offset = step_carousel_offset(
                        self.strip_offset,
                        self.clips.len(),
                        MINI_STRIP_VISIBLE_CARDS,
                        0,
                    );
                    outcome.notifications.push(GalleryNotification {
                        title: "Удалено в корзину".into(),
                        subtitle: fname,
                        kind: ToastKind::Info,
                    });
                }
                Err(err) => {
                    self.status_note = Some(format!("Не удалось удалить в корзину: {err}"));
                    outcome.notifications.push(GalleryNotification {
                        title: "Ошибка удаления".into(),
                        subtitle: err.to_string(),
                        kind: ToastKind::Error,
                    });
                }
            }
        }

        outcome
    }
}

fn paint_duration_tag(ui: &Ui, thumb_rect: Rect, secs: u32) {
    let label = format!("{:02}:{:02}", secs / 60, secs % 60);
    let galley = ui
        .painter()
        .layout_no_wrap(label.clone(), font_semibold(10.5), TEXT_PRIMARY);
    let pill_w = galley.size().x + 10.0;
    let pill_h = 18.0;
    let rect = Rect::from_min_size(
        pos2(thumb_rect.max.x - pill_w - 6.0, thumb_rect.max.y - pill_h - 6.0),
        vec2(pill_w, pill_h),
    );
    ui.painter().rect_filled(
        rect,
        4.0,
        Color32::from_rgba_unmultiplied(12, 12, 14, 218),
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_semibold(10.5),
        TEXT_PRIMARY,
    );
}

fn paint_duration_tag_top_left(ui: &Ui, thumb_rect: Rect, secs: u32) {
    let label = format!("{:02}:{:02}", secs / 60, secs % 60);
    let galley = ui
        .painter()
        .layout_no_wrap(label.clone(), font_semibold(12.0), TEXT_PRIMARY);
    let pill_w = galley.size().x + 10.0;
    let pill_h = 20.0;
    let rect = Rect::from_min_size(
        pos2(thumb_rect.min.x + 5.0, thumb_rect.min.y + 5.0),
        vec2(pill_w, pill_h),
    );
    ui.painter().rect_filled(
        rect,
        4.0,
        Color32::from_rgba_unmultiplied(12, 12, 14, 200),
    );
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        label,
        font_semibold(12.0),
        TEXT_PRIMARY,
    );
}

fn display_game_name(raw: &str) -> &str {
    if raw.eq_ignore_ascii_case("Desktop") || raw.eq_ignore_ascii_case("shadowrs") {
        "Рабочий стол"
    } else {
        raw
    }
}

/// Builds clean `(title, subtitle)` for a clip card:
/// - Line 1: always the clip's own filename (without extension), so every clip is identifiable.
/// - Line 2: game/folder name + size (plus date for custom names that don't already contain a timestamp).
fn format_clip_card_labels(clip: &ClipEntry) -> (String, String) {
    let stem = clip
        .path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(&clip.file_name);
    let stem_lower = stem.to_ascii_lowercase();
    let has_timestamp_prefix = stem_lower.starts_with("replay_")
        || stem_lower.starts_with("replay ")
        || stem_lower.starts_with("recording_")
        || stem_lower.starts_with("desktop ");

    let game_label = display_game_name(&clip.game_name);
    let size_str = format_file_size(clip.size_bytes);

    if has_timestamp_prefix {
        (stem.to_string(), format!("{game_label} · {size_str}"))
    } else {
        let date_str = format_epoch_short(clip.modified_epoch_secs);
        (
            stem.to_string(),
            format!("{game_label} · {date_str} · {size_str}"),
        )
    }
}

fn draw_strip_side_arrow(ui: &mut Ui, size: Vec2, icon: Icon, enabled: bool) -> bool {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    if enabled && (resp.hovered() || resp.is_pointer_button_down_on()) {
        let fill = if resp.is_pointer_button_down_on() {
            BG_ACTIVE
        } else {
            BG_HOVER
        };
        ui.painter().rect_filled(rect, SMALL_RADIUS, fill);
    }
    let fg = if !enabled {
        Color32::from_rgb(66, 66, 66)
    } else if resp.hovered() {
        TEXT_PRIMARY
    } else {
        TEXT_SECONDARY
    };
    paint_svg_icon(ui, rect.center(), 17.0, icon, fg);
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    } else {
        false
    }
}

fn draw_card_icon_btn(ui: &mut Ui, icon: Icon, color: Color32, tooltip: &str) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(23.0, 23.0), Sense::click());
    if resp.hovered() || resp.is_pointer_button_down_on() {
        let fill = if resp.is_pointer_button_down_on() {
            BG_ACTIVE
        } else {
            BG_HOVER
        };
        ui.painter().rect_filled(rect, 4.0, fill);
    }
    paint_svg_icon(ui, rect.center(), 13.5, icon, color);
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(tooltip)
        .clicked()
}

fn truncate_text_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Pure case-insensitive clip filtering by search substring and optional game folder name.
pub fn filter_clips<'a>(
    clips: &'a [ClipEntry],
    query: &str,
    game_filter: Option<&str>,
) -> Vec<&'a ClipEntry> {
    let q = query.trim().to_lowercase();
    clips
        .iter()
        .filter(|clip| {
            if let Some(game) = game_filter {
                if clip.game_name != game {
                    return false;
                }
            }
            if q.is_empty() {
                return true;
            }
            clip.file_name.to_lowercase().contains(&q)
                || clip.game_name.to_lowercase().contains(&q)
                || display_game_name(&clip.game_name).to_lowercase().contains(&q)
        })
        .collect()
}

/// Computes a safe renamed path in the same directory, preserving the original file extension,
/// sanitizing forbidden/reserved Windows names, and rejecting collisions with existing files.
pub fn build_renamed_clip_path(old_path: &Path, desired_stem: &str) -> Result<PathBuf, String> {
    let trimmed = desired_stem.trim();
    if trimmed.is_empty() {
        return Err("Имя клипа не может быть пустым".into());
    }
    let parent = old_path
        .parent()
        .ok_or_else(|| "Не удалось определить папку клипа".to_string())?;
    let ext = old_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("mp4");

    let without_ext = trimmed
        .strip_suffix(&format!(".{ext}"))
        .unwrap_or(trimmed);
    let safe_stem = sanitize_windows_component(without_ext, "Clip");
    let new_path = parent.join(format!("{safe_stem}.{ext}"));

    if new_path == old_path {
        return Err("Новое имя совпадает с текущим".into());
    }
    if new_path.exists() {
        return Err(format!(
            "Файл '{}' уже существует",
            new_path.file_name().and_then(|s| s.to_str()).unwrap_or("")
        ));
    }

    Ok(new_path)
}

pub fn format_file_size(bytes: u64) -> String {
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.2} ГБ", bytes as f64 / GIB)
    } else {
        format!("{:.1} МБ", bytes as f64 / MIB)
    }
}

fn format_epoch_short(epoch_secs: u64) -> String {
    let Ok(secs) = i64::try_from(epoch_secs) else {
        return String::new();
    };
    match Local.timestamp_opt(secs, 0).single() {
        Some(dt) => {
            let dt: DateTime<Local> = dt;
            dt.format("%d.%m %H:%M").to_string()
        }
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_clip(game: &str, name: &str) -> ClipEntry {
        ClipEntry {
            path: PathBuf::from(format!(r"C:\Clips\{game}\{name}")),
            file_name: name.to_string(),
            game_name: game.to_string(),
            size_bytes: 52_428_800,
            modified_epoch_secs: 1_700_000_000,
            duration_secs: Some(95),
            extension: "mp4".into(),
        }
    }

    #[test]
    fn carousel_offset_clamps_cleanly_at_bounds() {
        assert_eq!(step_carousel_offset(0, 0, 2, 1), 0);
        assert_eq!(step_carousel_offset(0, 1, 2, 1), 0);
        assert_eq!(step_carousel_offset(0, 2, 2, 1), 0);
        assert_eq!(step_carousel_offset(0, 5, 2, 1), 1);
        assert_eq!(step_carousel_offset(3, 5, 2, 1), 3);
        assert_eq!(step_carousel_offset(1, 5, 2, -5), 0);
        assert_eq!(step_carousel_offset(4, 3, 2, 0), 1);
    }

    #[test]
    fn filter_clips_matches_game_and_case_insensitive_name() {
        let clips = vec![
            sample_clip("CS2", "Clutch_Ace_2026.mp4"),
            sample_clip("Elden Ring", "Malenia_Kill.mp4"),
            sample_clip("CS2", "AWP_4k.mp4"),
        ];

        assert_eq!(filter_clips(&clips, "", None).len(), 3);
        assert_eq!(filter_clips(&clips, "clutch", None).len(), 1);
        assert_eq!(filter_clips(&clips, "", Some("CS2")).len(), 2);
        assert_eq!(filter_clips(&clips, "awp", Some("CS2")).len(), 1);
        assert_eq!(filter_clips(&clips, "awp", Some("Elden Ring")).len(), 0);
    }

    #[test]
    fn build_renamed_clip_path_sanitizes_reserved_and_blocks_collisions() {
        let dir = std::env::temp_dir().join(format!("shadowrs_rename_test_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let old = dir.join("clip1.mp4");
        let existing = dir.join("taken.mp4");
        fs::write(&old, b"a").unwrap();
        fs::write(&existing, b"b").unwrap();

        let renamed = build_renamed_clip_path(&old, "CON").unwrap();
        assert_eq!(renamed, dir.join("_CON.mp4"));

        let strip_dup_ext = build_renamed_clip_path(&old, "Highlight.mp4").unwrap();
        assert_eq!(strip_dup_ext, dir.join("Highlight.mp4"));

        assert!(build_renamed_clip_path(&old, "taken").is_err());
        assert!(build_renamed_clip_path(&old, "   ").is_err());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn gallery_vram_lru_never_exceeds_64_textures() {
        let mut lru: LruCache<PathBuf, u64> = LruCache::new(THUMBNAIL_LRU_CAPACITY);
        let mut evicted_count = 0usize;
        for i in 0..150u64 {
            let p = PathBuf::from(format!("clip_{i}.mp4"));
            if lru.insert(p, i).is_some() {
                evicted_count += 1;
            }
            assert!(lru.len() <= THUMBNAIL_LRU_CAPACITY);
        }
        assert_eq!(lru.len(), 64);
        assert_eq!(evicted_count, 150 - 64);
    }

    #[test]
    fn headless_mini_gallery_strip_fits_within_unified_panel() {
        let dir = std::env::temp_dir().join(format!("shadowrs_mini_strip_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut gallery = GalleryState::new(dir.clone());
        gallery.clips = vec![
            sample_clip("CS2", "Clutch_Ace_2026.mp4"),
            sample_clip("Desktop", "Test_Replay_2026.mp4"),
            sample_clip("CS2", "AWP_Flick_2026.mp4"),
        ];

        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(604.0, 260.0))),
            ..Default::default()
        };
        let mut used_rect = Rect::NOTHING;
        let mut frame_out = ctx.run_ui(raw, |ui| {
            used_rect = egui::CentralPanel::default()
                .show(ui, |ui| {
                    let out = gallery.mini_strip_ui(ui);
                    assert!(out.open_clip.is_none());
                    assert!(!out.open_full_gallery);
                })
                .response
                .rect;
        });
        frame_out.textures_delta.clear();
        assert!(used_rect.width() <= 605.0);
        assert!(used_rect.height() <= 261.0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clip_card_labels_prefer_custom_names_and_clean_game_names() {
        let custom = sample_clip("shadowrs", "ZapisTesta.mp4");
        let (title, sub) = format_clip_card_labels(&custom);
        assert_eq!(title, "ZapisTesta");
        assert!(sub.starts_with("Рабочий стол · "));
        assert!(sub.contains("50.0 МБ"));

        let auto_cs2 = sample_clip("Counter-Strike 2", "Replay_2026-12-28_14-49-14.mp4");
        let (title2, sub2) = format_clip_card_labels(&auto_cs2);
        assert_eq!(title2, "Replay_2026-12-28_14-49-14");
        assert_eq!(sub2, "Counter-Strike 2 · 50.0 МБ");

        let auto_captures = sample_clip("Captures", "Replay 2026-12-15 22-20-23.mp4");
        let (title3, sub3) = format_clip_card_labels(&auto_captures);
        assert_eq!(title3, "Replay 2026-12-15 22-20-23");
        assert_eq!(sub3, "Captures · 50.0 МБ");

        let auto_legacy = sample_clip("shadowrs", "Replay_2026-12-28_14-48-54.mp4");
        let (title4, sub4) = format_clip_card_labels(&auto_legacy);
        assert_eq!(title4, "Replay_2026-12-28_14-48-54");
        assert_eq!(sub4, "Рабочий стол · 50.0 МБ");
    }
}
