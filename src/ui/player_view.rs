//! Built-in minimalist zero-copy hardware video player & multi-track clip editor (`player_view.rs`).
//!
//! Features:
//! - Instant non-blocking open (shows cached thumbnail immediately while NVDEC decodes frame 0)
//! - Clean default cinema UI: only timeline, Play/Pause, timecode, volume, `⋯` menu, and Fullscreen
//! - Edge-to-edge fullscreen with hover-only auto-hiding top & bottom overlay bars
//! - `⋯` options popup hosting Trim mode, single «Сжать [10 МБ] [25 МБ]» control, Per-App Audio
//!   Mixer, Rename, Reveal in Explorer, and Move to Recycle Bin
//! - Floating unclipped hover timecode bubble above the timeline track.

use std::fs;
use std::path::{Path, PathBuf};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use crossbeam_channel::{bounded, Receiver};
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, Pos2, Rect, RichText, Sense, Stroke, StrokeKind,
    TextureId, Ui, Vec2,
};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::PostMessageW;

use crate::capture::SharedD3D11Context;
use crate::clips::move_to_recycle_bin;
use crate::clock::TICKS_PER_SECOND;
use crate::encode::mp4_trim::{
    export_for_discord_with_tracks, lossless_trim_mp4_with_excluded_tracks,
    unique_derived_mp4_path, DiscordPreset,
};
use crate::logging::Subsystem;
use crate::platform::win32::{open_folder_and_select_file, WM_HOTKEY_WAKE};
use crate::player::audio_out::MAX_MIXER_TRACKS;
use crate::player::{PendingPlayerOpen, PlayerSession, PlayerSnapshot};
use crate::ui::d3d11_egui::D3D11EguiRenderer;
use crate::ui::gallery::{build_renamed_clip_path, format_file_size, GalleryNotification};
use crate::ui::style::{
    font_regular, font_semibold, hairline_divider, muted_text, nv_button, nv_icon_button,
    nv_slider, paint_svg_icon, secondary_text, Icon, ACCENT_NV, ACCENT_NV_HOVER, ACCENT_REC,
    ACCENT_REC_SURFACE, ACCENT_WARN, BG_ACTIVE, BG_BASE, BG_HOVER, BG_PANE, BG_SURFACE, BG_TRACK,
    BG_WELL, BORDER_HOVER, BORDER_SUBTLE, CARD_RADIUS, SMALL_RADIUS, TEXT_MUTED, TEXT_PRIMARY,
    TEXT_SECONDARY,
};
use crate::ui::toast::ToastKind;

const PLAYER_TOP_BAR_HEIGHT: f32 = 46.0;
const PLAYER_BASE_DOCK_HEIGHT: f32 = 90.0;
const FS_HUD_FADE_IN_MS: f32 = 130.0;
const FS_HUD_FADE_OUT_MS: f32 = 180.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TimelineDragTarget {
    None,
    Playhead,
    MarkerIn,
    MarkerOut,
}

#[derive(Debug, Clone)]
pub enum PlayerAction {
    BackToCaller,
    ToggleFullscreen,
    Notify(GalleryNotification),
    RefreshGallery,
}

struct ExportJobResult {
    notification: GalleryNotification,
    refresh_gallery: bool,
}

pub struct PlayerViewState {
    clip_path: Option<PathBuf>,
    session: Option<PlayerSession>,
    pending_open: Option<PendingPlayerOpen>,
    preview_tex_id: Option<TextureId>,
    video_tex_id: Option<TextureId>,
    bound_srv_version: u64,
    open_error: Option<String>,
    in_100ns: i64,
    out_100ns: i64,
    initialized_bounds: bool,
    drag_target: TimelineDragTarget,
    track_vols: [f32; MAX_MIXER_TRACKS],
    track_muted: [bool; MAX_MIXER_TRACKS],
    master_vol: f32,
    muted: bool,
    trim_mode: bool,
    menu_open: bool,
    mixer_open: bool,
    hdr_tonemap_enabled: bool,
    fs_hud_alpha: f32,
    fs_hud_last_tick: Instant,
    renaming: bool,
    rename_buf: String,
    export_busy_label: Option<String>,
    export_rx: Option<Receiver<ExportJobResult>>,
    export_handle: Option<JoinHandle<()>>,
}

impl Default for PlayerViewState {
    fn default() -> Self {
        Self::new()
    }
}

impl PlayerViewState {
    pub fn new() -> Self {
        Self {
            clip_path: None,
            session: None,
            pending_open: None,
            preview_tex_id: None,
            video_tex_id: None,
            bound_srv_version: 0,
            open_error: None,
            in_100ns: 0,
            out_100ns: 0,
            initialized_bounds: false,
            drag_target: TimelineDragTarget::None,
            track_vols: [1.0; MAX_MIXER_TRACKS],
            track_muted: [false; MAX_MIXER_TRACKS],
            master_vol: 1.0,
            muted: false,
            trim_mode: false,
            menu_open: false,
            mixer_open: false,
            hdr_tonemap_enabled: false,
            fs_hud_alpha: 0.0,
            fs_hud_last_tick: Instant::now(),
            renaming: false,
            rename_buf: String::new(),
            export_busy_label: None,
            export_rx: None,
            export_handle: None,
        }
    }

    pub fn active_clip_path(&self) -> Option<&Path> {
        self.clip_path.as_deref()
    }

    pub fn is_open(&self) -> bool {
        self.clip_path.is_some()
    }

    pub fn is_playing(&self) -> bool {
        self.session
            .as_ref()
            .map(|s| s.snapshot().playing)
            .unwrap_or(false)
    }

    pub fn blocks_escape_back(&self) -> bool {
        self.renaming || self.menu_open
    }

    /// Starts opening `path` asynchronously so the UI transitions to the player window in <16 ms,
    /// displaying `preview_tex_id` (if cached in Gallery VRAM) until live NVDEC frame 0 arrives.
    pub fn open_clip_async(
        &mut self,
        path: PathBuf,
        preview_tex_id: Option<TextureId>,
        d3d: &SharedD3D11Context,
        renderer: &mut D3D11EguiRenderer,
        wake_hwnd: Option<HWND>,
    ) {
        self.close_session(renderer);
        self.clip_path = Some(path.clone());
        self.preview_tex_id = preview_tex_id;
        self.open_error = None;
        self.in_100ns = 0;
        self.out_100ns = 0;
        self.initialized_bounds = false;
        self.drag_target = TimelineDragTarget::None;
        self.renaming = false;
        self.trim_mode = false;
        self.menu_open = false;
        self.mixer_open = false;
        self.fs_hud_alpha = 0.0;
        self.fs_hud_last_tick = Instant::now();
        self.track_vols = [1.0; MAX_MIXER_TRACKS];
        self.track_muted = [false; MAX_MIXER_TRACKS];

        match PendingPlayerOpen::start(path.clone(), &d3d.device, &d3d.context, wake_hwnd, false) {
            Ok(pending) => {
                self.pending_open = Some(pending);
            }
            Err(err) => {
                crate::log_error!(
                    Subsystem::Ui,
                    "Failed to start player open for '{}': {err}",
                    path.display()
                );
                self.open_error = Some(err);
            }
        }
    }

    fn poll_pending_open(&mut self, renderer: &mut D3D11EguiRenderer) {
        let Some(ref mut pending) = self.pending_open else {
            return;
        };
        let Some(result) = pending.try_complete() else {
            return;
        };
        self.pending_open = None;

        match result {
            Ok(session) => {
                let snap = session.snapshot();
                let controls = session.audio_controls();
                for i in 0..MAX_MIXER_TRACKS {
                    controls.set_track_volume(i, self.track_vols[i]);
                    controls.set_track_muted(i, self.track_muted[i]);
                }
                controls.set_master_volume(self.master_vol);
                controls.set_muted(self.muted);

                let (ver, srv) = session.latest_video_srv();
                let tex_id = renderer.register_user_srv(srv);
                renderer.set_user_texture_opaque_video(tex_id, true);
                self.hdr_tonemap_enabled = snap.is_hdr10;
                renderer.set_user_texture_hdr_tonemap(tex_id, self.hdr_tonemap_enabled);
                self.video_tex_id = Some(tex_id);
                self.bound_srv_version = ver;
                self.preview_tex_id = None;

                if snap.duration_100ns > 0 {
                    self.in_100ns = 0;
                    self.out_100ns = snap.duration_100ns;
                    self.initialized_bounds = true;
                }
                let display_path = session.path().display().to_string();
                self.session = Some(session);
                crate::log_info!(
                    Subsystem::Ui,
                    "Opened player for '{}' ({}x{} @ {:.1}fps, {} audio track(s): {:?}, hw={})",
                    display_path,
                    snap.width,
                    snap.height,
                    snap.fps,
                    snap.audio_track_count,
                    snap.audio_track_names,
                    snap.hardware_accel
                );
            }
            Err(err) => {
                let p = self
                    .clip_path
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default();
                crate::log_error!(Subsystem::Ui, "Failed to open clip '{p}' in player: {err}");
                self.open_error = Some(err);
            }
        }
    }

    /// Synchronously closes any active or pending `PlayerSession` and releases its GPU SRV texture.
    pub fn close_session(&mut self, renderer: &mut D3D11EguiRenderer) {
        if let Some(pending) = self.pending_open.take() {
            pending.cancel();
        }
        if let Some(session) = self.session.take() {
            session.close();
        }
        if let Some(tex_id) = self.video_tex_id.take() {
            renderer.unregister_user_texture(tex_id);
        }
        self.preview_tex_id = None;
        self.bound_srv_version = 0;
    }

    /// Closes the session and forgets the active clip.
    pub fn close_and_clear(&mut self, renderer: &mut D3D11EguiRenderer) {
        self.close_session(renderer);
        self.clip_path = None;
        self.open_error = None;
        self.renaming = false;
        self.trim_mode = false;
        self.menu_open = false;
        self.mixer_open = false;
        self.fs_hud_alpha = 0.0;
    }

    /// Polls background Lossless Trim / Discord export jobs.
    pub fn poll_background_jobs(&mut self) -> Vec<PlayerAction> {
        let mut actions = Vec::new();
        if let Some(ref rx) = self.export_rx {
            if let Ok(res) = rx.try_recv() {
                self.export_busy_label = None;
                self.export_rx = None;
                if let Some(h) = self.export_handle.take() {
                    let _ = h.join();
                }
                if res.refresh_gallery {
                    actions.push(PlayerAction::RefreshGallery);
                }
                actions.push(PlayerAction::Notify(res.notification));
            }
        }
        actions
    }

    /// Renders the player window:
    /// - Windowed (`!is_fullscreen`): fixed top header + minimalist bottom dock + aspect-locked stage.
    /// - Fullscreen (`is_fullscreen`): 100% edge-to-edge video with hover-only auto-hiding top/bottom bars.
    pub fn ui(
        &mut self,
        ui: &mut Ui,
        is_fullscreen: bool,
        d3d: &SharedD3D11Context,
        renderer: &mut D3D11EguiRenderer,
        wake_hwnd: Option<HWND>,
    ) -> Vec<PlayerAction> {
        self.poll_pending_open(renderer);
        let mut actions = self.poll_background_jobs();
        let Some(clip_path) = self.clip_path.clone() else {
            actions.push(PlayerAction::BackToCaller);
            return actions;
        };

        // Rebind GPU texture seamlessly if NVDEC switched BGRA8 <-> BGRX8 after open.
        if let Some(ref session) = self.session {
            let (ver, srv) = session.latest_video_srv();
            if ver != self.bound_srv_version {
                if let Some(old_id) = self.video_tex_id.take() {
                    renderer.unregister_user_texture(old_id);
                }
                let new_id = renderer.register_user_srv(srv);
                renderer.set_user_texture_opaque_video(new_id, true);
                renderer.set_user_texture_hdr_tonemap(new_id, self.hdr_tonemap_enabled);
                self.video_tex_id = Some(new_id);
                self.bound_srv_version = ver;
            }
        }

        let file_name = clip_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("клип.mp4")
            .to_string();

        let snap_opt = self.session.as_ref().map(PlayerSession::snapshot);
        if let Some(ref snap) = snap_opt {
            if !self.initialized_bounds && snap.duration_100ns > 0 {
                self.in_100ns = 0;
                self.out_100ns = snap.duration_100ns;
                self.initialized_bounds = true;
            }
        }

        let mut want_back = false;
        let mut want_toggle_fullscreen = false;
        let mut want_reveal = false;
        let mut want_delete = false;
        let mut want_rename_commit: Option<String> = None;
        let mut want_trim = false;
        let mut want_discord: Option<DiscordPreset> = None;

        if self.menu_open && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.menu_open = false;
        }
        if self.renaming && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.renaming = false;
        }

        // Keyboard shortcuts when not editing a filename.
        if !self.renaming {
            if let Some(ref session) = self.session {
                let (space, left, right, shift, key_i, key_o, key_f) = ui.input(|i| {
                    (
                        i.key_pressed(egui::Key::Space),
                        i.key_pressed(egui::Key::ArrowLeft),
                        i.key_pressed(egui::Key::ArrowRight),
                        i.modifiers.shift,
                        i.key_pressed(egui::Key::I),
                        i.key_pressed(egui::Key::O),
                        i.key_pressed(egui::Key::F),
                    )
                });
                if space {
                    session.toggle_play();
                }
                if key_f {
                    want_toggle_fullscreen = true;
                }
                if left {
                    if shift {
                        let pos = snap_opt.as_ref().map(|s| s.position_100ns).unwrap_or(0);
                        session.seek((pos - 5 * TICKS_PER_SECOND).max(0));
                    } else {
                        session.step_frames(-1);
                    }
                }
                if right {
                    if shift {
                        let pos = snap_opt.as_ref().map(|s| s.position_100ns).unwrap_or(0);
                        session.seek(pos + 5 * TICKS_PER_SECOND);
                    } else {
                        session.step_frames(1);
                    }
                }
                if let Some(ref snap) = snap_opt {
                    if key_i {
                        self.trim_mode = true;
                        let (new_in, new_out) = clamp_in_out_markers(
                            snap.position_100ns,
                            self.out_100ns,
                            snap.duration_100ns,
                            true,
                        );
                        self.in_100ns = new_in;
                        self.out_100ns = new_out;
                    }
                    if key_o {
                        self.trim_mode = true;
                        let (new_in, new_out) = clamp_in_out_markers(
                            self.in_100ns,
                            snap.position_100ns,
                            snap.duration_100ns,
                            false,
                        );
                        self.in_100ns = new_in;
                        self.out_100ns = new_out;
                    }
                }
            }
        }

        let dock_h = snap_opt
            .as_ref()
            .map(|s| self.compute_dock_height(s))
            .unwrap_or(PLAYER_BASE_DOCK_HEIGHT);

        let mut menu_anchor_rect: Option<Rect> = None;

        if is_fullscreen {
            // FULLSCREEN CINEMA MODE:
            // 1. Video fills 100% edge-to-edge of the entire screen.
            self.render_video_stage(ui, true, &snap_opt, &mut want_toggle_fullscreen);

            // 2. Top & bottom bars stay hidden until the pointer hovers top/bottom edges
            //    (or while an interactive control like `⋯` menu / trim / mixer / drag is active).
            let screen_rect = ui.ctx().viewport_rect();
            let pointer_pos = ui.input(|i| i.pointer.hover_pos());
            let hover_edge = pointer_pos.is_some_and(|p| {
                p.y <= screen_rect.min.y + PLAYER_TOP_BAR_HEIGHT + 26.0
                    || p.y >= screen_rect.max.y - (dock_h + 30.0)
            });
            let pinned_open = self.menu_open
                || self.trim_mode
                || self.mixer_open
                || self.renaming
                || self.drag_target != TimelineDragTarget::None
                || self.export_busy_label.is_some();
            let want_hud = hover_edge || pinned_open;

            let now = Instant::now();
            let dt_ms = now
                .saturating_duration_since(self.fs_hud_last_tick)
                .as_secs_f32()
                * 1000.0;
            self.fs_hud_last_tick = now;
            if want_hud {
                self.fs_hud_alpha = (self.fs_hud_alpha + dt_ms / FS_HUD_FADE_IN_MS).min(1.0);
            } else {
                self.fs_hud_alpha = (self.fs_hud_alpha - dt_ms / FS_HUD_FADE_OUT_MS).max(0.0);
            }

            if self.fs_hud_alpha > 0.01 {
                let alpha = self.fs_hud_alpha;
                let top_bg = Color32::from_rgba_unmultiplied(16, 16, 16, (230.0 * alpha) as u8);
                let bot_bg = Color32::from_rgba_unmultiplied(18, 18, 18, (236.0 * alpha) as u8);
                let stroke_col = Color32::from_rgba_unmultiplied(44, 44, 44, (220.0 * alpha) as u8);

                // Floating Top Bar overlay.
                egui::Area::new(egui::Id::unique("shadowrs_player_fs_top"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(screen_rect.min)
                    .show(ui.ctx(), |ui| {
                        ui.multiply_opacity(alpha);
                        egui::Frame::new()
                            .fill(top_bg)
                            .stroke(Stroke::new(1.0, stroke_col))
                            .inner_margin(egui::Margin::symmetric(14, 8))
                            .show(ui, |ui| {
                                ui.set_min_size(vec2(
                                    (screen_rect.width() - 28.0).max(100.0),
                                    PLAYER_TOP_BAR_HEIGHT - 16.0,
                                ));
                                ui.set_max_width((screen_rect.width() - 28.0).max(100.0));
                                self.render_top_bar_contents(
                                    ui,
                                    &file_name,
                                    &snap_opt,
                                    renderer,
                                    &mut want_back,
                                    &mut want_rename_commit,
                                );
                            });
                    });

                // Floating Bottom Dock overlay.
                if let Some(ref snap) = snap_opt {
                    let bot_y = (screen_rect.max.y - dock_h).max(screen_rect.min.y + PLAYER_TOP_BAR_HEIGHT);
                    egui::Area::new(egui::Id::unique("shadowrs_player_fs_bottom"))
                        .order(egui::Order::Foreground)
                        .fixed_pos(pos2(screen_rect.min.x, bot_y))
                        .show(ui.ctx(), |ui| {
                            ui.multiply_opacity(alpha);
                            egui::Frame::new()
                                .fill(bot_bg)
                                .stroke(Stroke::new(1.0, stroke_col))
                                .inner_margin(egui::Margin::symmetric(16, 10))
                                .show(ui, |ui| {
                                    ui.set_min_size(vec2(
                                        (screen_rect.width() - 32.0).max(100.0),
                                        (dock_h - 20.0).max(56.0),
                                    ));
                                    ui.set_max_width((screen_rect.width() - 32.0).max(100.0));
                                    self.render_bottom_dock_contents(
                                        ui,
                                        snap,
                                        true,
                                        &mut want_toggle_fullscreen,
                                        &mut want_trim,
                                        &mut menu_anchor_rect,
                                    );
                                });
                        });
                }
            }
        } else {
            self.fs_hud_alpha = 0.0;
            self.fs_hud_last_tick = Instant::now();

            // WINDOWED MODE: Fixed top header + minimalist bottom dock + aspect-fit video stage.
            egui::Panel::top("shadowrs_player_top")
                .exact_size(PLAYER_TOP_BAR_HEIGHT)
                .resizable(false)
                .frame(
                    egui::Frame::new()
                        .fill(BG_BASE)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .inner_margin(egui::Margin::symmetric(14, 8)),
                )
                .show(ui, |ui| {
                    self.render_top_bar_contents(
                        ui,
                        &file_name,
                        &snap_opt,
                        renderer,
                        &mut want_back,
                        &mut want_rename_commit,
                    );
                });

            if let Some(ref snap) = snap_opt {
                egui::Panel::bottom("shadowrs_player_bottom")
                    .min_size(dock_h)
                    .resizable(false)
                    .frame(
                        egui::Frame::new()
                            .fill(BG_PANE)
                            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                            .inner_margin(egui::Margin::symmetric(16, 10)),
                    )
                    .show(ui, |ui| {
                        self.render_bottom_dock_contents(
                            ui,
                            snap,
                            false,
                            &mut want_toggle_fullscreen,
                            &mut want_trim,
                            &mut menu_anchor_rect,
                        );
                    });
            }

            self.render_video_stage(ui, false, &snap_opt, &mut want_toggle_fullscreen);
        }

        // Floating `⋯` options popup anchored right above the three-dots button.
        if self.menu_open {
            if let (Some(ref snap), Some(anchor)) = (&snap_opt, menu_anchor_rect) {
                self.render_more_menu_popup(
                    ui,
                    snap,
                    &clip_path,
                    &file_name,
                    anchor,
                    &mut want_discord,
                    &mut want_reveal,
                    &mut want_delete,
                );
            }
        }

        // Execute deferred file / navigation / export actions outside UI layout.
        if want_toggle_fullscreen {
            actions.push(PlayerAction::ToggleFullscreen);
        }

        if want_reveal {
            if let Err(err) = open_folder_and_select_file(&clip_path) {
                actions.push(PlayerAction::Notify(GalleryNotification {
                    title: "Ошибка проводника".into(),
                    subtitle: err.to_string(),
                    kind: ToastKind::Error,
                }));
            }
        }

        if let Some(new_stem) = want_rename_commit {
            match build_renamed_clip_path(&clip_path, &new_stem) {
                Ok(new_path) => {
                    self.close_session(renderer);
                    match fs::rename(&clip_path, &new_path) {
                        Ok(()) => {
                            self.renaming = false;
                            actions.push(PlayerAction::RefreshGallery);
                            actions.push(PlayerAction::Notify(GalleryNotification {
                                title: "Клип переименован".into(),
                                subtitle: new_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("клип.mp4")
                                    .to_string(),
                                kind: ToastKind::Success,
                            }));
                            self.open_clip_async(new_path, None, d3d, renderer, wake_hwnd);
                        }
                        Err(err) => {
                            actions.push(PlayerAction::Notify(GalleryNotification {
                                title: "Ошибка переименования".into(),
                                subtitle: err.to_string(),
                                kind: ToastKind::Error,
                            }));
                            self.open_clip_async(clip_path.clone(), None, d3d, renderer, wake_hwnd);
                        }
                    }
                }
                Err(reason) => {
                    actions.push(PlayerAction::Notify(GalleryNotification {
                        title: "Некорректное имя".into(),
                        subtitle: reason,
                        kind: ToastKind::Warning,
                    }));
                }
            }
        }

        if want_delete {
            self.close_and_clear(renderer);
            match move_to_recycle_bin(&clip_path) {
                Ok(()) => {
                    actions.push(PlayerAction::RefreshGallery);
                    actions.push(PlayerAction::Notify(GalleryNotification {
                        title: "Удалено в корзину".into(),
                        subtitle: file_name,
                        kind: ToastKind::Info,
                    }));
                    actions.push(PlayerAction::BackToCaller);
                }
                Err(err) => {
                    actions.push(PlayerAction::Notify(GalleryNotification {
                        title: "Ошибка удаления".into(),
                        subtitle: err.to_string(),
                        kind: ToastKind::Error,
                    }));
                    self.open_clip_async(clip_path.clone(), None, d3d, renderer, wake_hwnd);
                }
            }
        } else if want_back {
            self.close_and_clear(renderer);
            actions.push(PlayerAction::BackToCaller);
        }

        if want_trim {
            let track_count = snap_opt
                .as_ref()
                .map(|s| s.audio_track_count.min(MAX_MIXER_TRACKS))
                .unwrap_or(0);
            let excluded: Vec<usize> = (0..track_count)
                .filter(|&i| self.track_muted[i] || self.muted)
                .collect();
            self.start_lossless_trim_job(clip_path.clone(), excluded, wake_hwnd);
        }
        if let Some(preset) = want_discord {
            let track_count = snap_opt
                .as_ref()
                .map(|s| s.audio_track_count.min(MAX_MIXER_TRACKS))
                .unwrap_or(2);
            self.start_discord_export_job(clip_path, preset, track_count, wake_hwnd);
        }

        actions
    }

    fn compute_dock_height(&self, snap: &PlayerSnapshot) -> f32 {
        let track_count = snap.audio_track_count.min(MAX_MIXER_TRACKS);
        let mixer_extra_h = if self.mixer_open && track_count > 0 {
            let rows = track_count.div_ceil(2).min(4) as f32;
            52.0 + rows * 38.0
        } else {
            0.0
        };
        let trim_extra_h = if self.trim_mode { 46.0 } else { 0.0 };
        PLAYER_BASE_DOCK_HEIGHT + mixer_extra_h + trim_extra_h
    }

    fn render_top_bar_contents(
        &mut self,
        ui: &mut Ui,
        file_name: &str,
        snap_opt: &Option<PlayerSnapshot>,
        renderer: &mut D3D11EguiRenderer,
        want_back: &mut bool,
        want_rename_commit: &mut Option<String>,
    ) {
        ui.horizontal_centered(|ui| {
            if nv_button(ui, "Назад", Some(Icon::ChevronLeft), false, false)
                .on_hover_text("Вернуться назад (Esc)")
                .clicked()
            {
                *want_back = true;
            }
            ui.add_space(8.0);

            if self.renaming {
                egui::Frame::new()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0, ACCENT_NV))
                    .corner_radius(CornerRadius::same(SMALL_RADIUS as u8))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.rename_buf)
                                .frame(egui::Frame::NONE)
                                .desired_width(280.0),
                        );
                        if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            *want_rename_commit = Some(self.rename_buf.clone());
                        }
                    });
                if nv_icon_button(ui, Icon::Check, ACCENT_NV, "Сохранить имя").clicked() {
                    *want_rename_commit = Some(self.rename_buf.clone());
                }
                if nv_icon_button(ui, Icon::Close, TEXT_MUTED, "Отмена").clicked() {
                    self.renaming = false;
                }
            } else {
                ui.label(
                    RichText::new(file_name)
                        .font(font_semibold(14.0))
                        .color(TEXT_PRIMARY),
                );
                if let Some(ref snap) = snap_opt {
                    if snap.is_hdr10 {
                        ui.add_space(6.0);
                        if nv_button(ui, "HDR→SDR", None, false, self.hdr_tonemap_enabled)
                            .on_hover_text("Тонмаппинг HDR10 в SDR на видеокарте")
                            .clicked()
                        {
                            self.hdr_tonemap_enabled = !self.hdr_tonemap_enabled;
                            if let Some(tid) = self.video_tex_id {
                                renderer
                                    .set_user_texture_hdr_tonemap(tid, self.hdr_tonemap_enabled);
                            }
                        }
                    }
                }
            }
        });
    }

    fn render_bottom_dock_contents(
        &mut self,
        ui: &mut Ui,
        snap: &PlayerSnapshot,
        is_fullscreen: bool,
        want_toggle_fullscreen: &mut bool,
        want_trim: &mut bool,
        menu_anchor_rect: &mut Option<Rect>,
    ) {
        let dur = snap.duration_100ns.max(1);
        let pos = snap.position_100ns.clamp(0, dur);
        let track_count = snap.audio_track_count.min(MAX_MIXER_TRACKS);
        let muted_tracks_count = (0..track_count).filter(|&i| self.track_muted[i]).count();

        ui.spacing_mut().item_spacing.y = 6.0;

        // 1. Clean Timeline (shows green draggable trim handles ONLY in trim mode).
        self.render_interactive_timeline(ui, pos, dur);

        // 2. Optional Per-App Audio Mixer (opened from `⋯` menu).
        if self.mixer_open && track_count > 0 {
            self.render_per_app_mixer(ui, &snap.audio_track_names, track_count);
        }

        // 3. Minimalist Transport Row: Play/Pause + Timecode ... Volume + `⋯` + Fullscreen.
        ui.horizontal(|ui| {
            if let Some(ref session) = self.session {
                if draw_primary_play_button(ui, snap.playing).clicked() {
                    session.toggle_play();
                }

                ui.add_space(8.0);
                ui.label(
                    RichText::new(format_timecode_short(pos))
                        .monospace()
                        .font(font_semibold(12.5))
                        .color(TEXT_PRIMARY),
                );
                ui.label(
                    RichText::new(format!("/ {}", format_timecode_short(dur)))
                        .monospace()
                        .size(12.0)
                        .color(TEXT_MUTED),
                );

                if let Some(ref label) = self.export_busy_label {
                    ui.add_space(10.0);
                    ui.spinner();
                    ui.label(secondary_text(label));
                } else if let Some(ref err) = snap.last_error {
                    ui.add_space(10.0);
                    let (ic_r, _) = ui.allocate_exact_size(vec2(14.0, 14.0), Sense::hover());
                    paint_svg_icon(ui, ic_r.center(), 13.0, Icon::Alert, ACCENT_WARN);
                    ui.label(RichText::new(err).size(11.5).color(ACCENT_WARN));
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let fs_ic = if is_fullscreen {
                        Icon::ExitFullscreen
                    } else {
                        Icon::Fullscreen
                    };
                    let fs_tip = if is_fullscreen {
                        "Выйти из полноэкранного режима (F)"
                    } else {
                        "На весь экран (F)"
                    };
                    if nv_icon_button(ui, fs_ic, TEXT_PRIMARY, fs_tip).clicked() {
                        *want_toggle_fullscreen = true;
                    }

                    // Overflow `⋯` menu button hosting Trim, Compress, Audio Tracks & file actions.
                    let more_col = if self.menu_open || self.trim_mode || self.mixer_open {
                        ACCENT_NV
                    } else {
                        TEXT_PRIMARY
                    };
                    let more_resp = nv_icon_button(
                        ui,
                        Icon::MoreHorizontal,
                        more_col,
                        "Обрезка, сжатие, дорожки и действия",
                    );
                    *menu_anchor_rect = Some(more_resp.rect);
                    if more_resp.clicked() {
                        self.menu_open = !self.menu_open;
                    }

                    ui.add_space(6.0);
                    ui.label(muted_text(format!("{:.0}%", self.master_vol * 100.0)));
                    if nv_slider(ui, &mut self.master_vol, 0.0..=1.0, 76.0).changed() {
                        session.audio_controls().set_master_volume(self.master_vol);
                    }
                    let vol_ic = if self.muted {
                        Icon::VolumeMuted
                    } else {
                        Icon::Volume
                    };
                    let vol_col = if self.muted {
                        ACCENT_REC
                    } else {
                        TEXT_SECONDARY
                    };
                    if nv_icon_button(ui, vol_ic, vol_col, "Общий звук (вкл/выкл)").clicked() {
                        self.muted = !self.muted;
                        session.audio_controls().set_muted(self.muted);
                    }
                });
            }
        });

        // 4. Compact Trim Bar (ONLY visible when user enabled "Обрезать клип" in `⋯`).
        if self.trim_mode {
            hairline_divider(ui);
            ui.horizontal(|ui| {
                let sel_dur = (self.out_100ns - self.in_100ns).max(0);
                ui.label(
                    RichText::new(format!(
                        "{} — {} ({})",
                        format_timecode_mm_ss_ms(self.in_100ns),
                        format_timecode_mm_ss_ms(self.out_100ns),
                        format_timecode_mm_ss_ms(sel_dur)
                    ))
                    .monospace()
                    .size(11.5)
                    .color(ACCENT_NV),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let busy = self.export_busy_label.is_some();
                    let valid_range = self.out_100ns > self.in_100ns + 1_000_000;
                    if nv_button(ui, "Отмена", None, false, false).clicked() {
                        self.trim_mode = false;
                        self.in_100ns = 0;
                        self.out_100ns = dur;
                    }
                    ui.add_enabled_ui(!busy && valid_range, |ui| {
                        let trim_label = if muted_tracks_count > 0 {
                            format!("Сохранить обрезку (без {muted_tracks_count} выкл.)")
                        } else {
                            "Сохранить обрезку".to_string()
                        };
                        if nv_button(ui, &trim_label, Some(Icon::Trim), true, false).clicked() {
                            *want_trim = true;
                        }
                    });
                });
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn render_more_menu_popup(
        &mut self,
        ui: &Ui,
        snap: &PlayerSnapshot,
        clip_path: &Path,
        file_name: &str,
        anchor: Rect,
        want_discord: &mut Option<DiscordPreset>,
        want_reveal: &mut bool,
        want_delete: &mut bool,
    ) {
        let track_count = snap.audio_track_count.min(MAX_MIXER_TRACKS);
        let muted_tracks_count = (0..track_count).filter(|&i| self.track_muted[i]).count();
        let busy = self.export_busy_label.is_some();
        let valid_range = self.out_100ns > self.in_100ns + 1_000_000;
        let menu_w = 248.0_f32;
        let items_h = if track_count > 0 { 234.0 } else { 198.0 };
        let popup_pos = pos2(
            (anchor.max.x - menu_w).max(12.0),
            (anchor.min.y - items_h - 10.0).max(PLAYER_TOP_BAR_HEIGHT + 8.0),
        );

        let area_resp = egui::Area::new(egui::Id::unique("shadowrs_player_more_menu"))
            .order(egui::Order::Tooltip)
            .fixed_pos(popup_pos)
            .show(ui.ctx(), |ui| {
                egui::Frame::new()
                    .fill(BG_SURFACE)
                    .stroke(Stroke::new(1.0, BORDER_HOVER))
                    .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                    .inner_margin(egui::Margin::same(6))
                    .show(ui, |ui| {
                        ui.set_width(menu_w - 12.0);
                        ui.spacing_mut().item_spacing.y = 2.0;

                        let trim_title = if self.trim_mode {
                            "Скрыть обрезку"
                        } else {
                            "Обрезать клип"
                        };
                        if draw_menu_item(
                            ui,
                            Icon::Trim,
                            trim_title,
                            if self.trim_mode {
                                ACCENT_NV
                            } else {
                                TEXT_PRIMARY
                            },
                            true,
                        ) {
                            self.trim_mode = !self.trim_mode;
                            self.menu_open = false;
                        }

                        // Single unified «Сжать» row with compact 10 МБ / 25 МБ inline pills.
                        if let Some(preset) = draw_compress_menu_row(ui, !busy && valid_range) {
                            *want_discord = Some(preset);
                            self.menu_open = false;
                        }

                        if track_count > 0 {
                            let mix_title = if muted_tracks_count > 0 {
                                format!("Дорожки звука ({track_count} · {muted_tracks_count} выкл)")
                            } else {
                                format!("Дорожки звука ({track_count})")
                            };
                            if draw_menu_item(
                                ui,
                                Icon::Sliders,
                                &mix_title,
                                if self.mixer_open {
                                    ACCENT_NV
                                } else {
                                    TEXT_PRIMARY
                                },
                                true,
                            ) {
                                self.mixer_open = !self.mixer_open;
                                self.menu_open = false;
                            }
                        }

                        ui.add_space(4.0);
                        hairline_divider(ui);
                        ui.add_space(4.0);

                        if draw_menu_item(
                            ui,
                            Icon::Edit,
                            "Переименовать",
                            TEXT_PRIMARY,
                            !busy && !self.renaming,
                        ) {
                            self.rename_buf = clip_path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or(file_name)
                                .to_string();
                            self.renaming = true;
                            self.menu_open = false;
                        }

                        if draw_menu_item(
                            ui,
                            Icon::Folder,
                            "Показать в проводнике",
                            TEXT_PRIMARY,
                            true,
                        ) {
                            *want_reveal = true;
                            self.menu_open = false;
                        }

                        if draw_menu_item(
                            ui,
                            Icon::Trash,
                            "Удалить в корзину",
                            ACCENT_REC,
                            !busy,
                        ) {
                            *want_delete = true;
                            self.menu_open = false;
                        }
                    });
            })
            .response;

        let clicked_outside = ui.input(|i| {
            i.pointer.any_pressed()
                && i.pointer
                    .interact_pos()
                    .is_some_and(|p| !area_resp.rect.contains(p) && !anchor.contains(p))
        });
        if clicked_outside {
            self.menu_open = false;
        }
    }

    fn render_video_stage(
        &mut self,
        ui: &mut Ui,
        is_fullscreen: bool,
        snap_opt: &Option<PlayerSnapshot>,
        want_toggle_fullscreen: &mut bool,
    ) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(Color32::from_rgb(9, 9, 9))
                    .inner_margin(if is_fullscreen { 0.0 } else { 12.0 }),
            )
            .show(ui, |ui| {
                let avail = ui.available_size();
                let (box_rect, box_resp) = ui.allocate_exact_size(avail, Sense::click());
                ui.painter()
                    .rect_filled(box_rect, 0.0, Color32::from_rgb(9, 9, 9));

                if let Some(ref err) = self.open_error {
                    ui.painter().text(
                        box_rect.center(),
                        Align2::CENTER_CENTER,
                        format!("Не удалось открыть видео:\n{err}"),
                        egui::FontId::proportional(14.0),
                        ACCENT_REC,
                    );
                } else if let (Some(tex_id), Some(ref snap)) = (self.video_tex_id, snap_opt) {
                    let vid_aspect = if snap.width > 0 && snap.height > 0 {
                        (snap.width as f32) / (snap.height as f32)
                    } else {
                        16.0 / 9.0
                    };
                    let fitted = fit_aspect_rect(box_rect, vid_aspect);
                    ui.painter().image(
                        tex_id,
                        fitted,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    if !is_fullscreen {
                        ui.painter().rect_stroke(
                            fitted,
                            2.0,
                            Stroke::new(1.0, Color32::from_rgb(36, 36, 36)),
                            StrokeKind::Outside,
                        );
                    }

                    // Clean pause badge in the center of the video.
                    if !snap.playing {
                        let badge_r = 32.0;
                        ui.painter().circle_filled(
                            fitted.center(),
                            badge_r,
                            Color32::from_rgba_unmultiplied(16, 16, 16, 226),
                        );
                        ui.painter().circle_stroke(
                            fitted.center(),
                            badge_r,
                            Stroke::new(1.8, ACCENT_NV),
                        );
                        paint_svg_icon(
                            ui,
                            pos2(fitted.center().x + 2.5, fitted.center().y),
                            24.0,
                            Icon::Play,
                            TEXT_PRIMARY,
                        );
                    }

                    let interactive = box_resp.on_hover_cursor(egui::CursorIcon::PointingHand);
                    if interactive.double_clicked() {
                        if let Some(ref s) = self.session {
                            s.toggle_play();
                        }
                        *want_toggle_fullscreen = true;
                    } else if interactive.clicked() {
                        if let Some(ref s) = self.session {
                            s.toggle_play();
                        }
                    }
                } else {
                    // Instant opening preview: show cached gallery thumbnail immediately while NVDEC
                    // opens the file and decodes frame 0 in the background.
                    if let Some(prev_id) = self.preview_tex_id {
                        let fitted = fit_aspect_rect(box_rect, 16.0 / 9.0);
                        ui.painter().image(
                            prev_id,
                            fitted,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::from_rgb(200, 200, 200),
                        );
                    }
                    let c = box_rect.center();
                    ui.painter().circle_filled(
                        c,
                        24.0,
                        Color32::from_rgba_unmultiplied(16, 16, 16, 215),
                    );
                    let spin_rect = Rect::from_center_size(c, vec2(22.0, 22.0));
                    ui.put(spin_rect, egui::Spinner::new().color(ACCENT_NV));
                }
            });
    }

    fn render_interactive_timeline(&mut self, ui: &mut Ui, pos: i64, dur: i64) {
        let (tl_rect, tl_resp) = ui.allocate_exact_size(
            Vec2::new(ui.available_width(), 28.0),
            Sense::click_and_drag(),
        );
        let painter = ui.painter();
        let cy = tl_rect.center().y;
        let track_rect = Rect::from_min_max(
            pos2(tl_rect.min.x + 8.0, cy - 3.0),
            pos2(tl_rect.max.x - 8.0, cy + 3.0),
        );

        let frac = |t: i64| -> f32 { ((t.clamp(0, dur) as f64) / (dur as f64)) as f32 };
        let x_to_time = |x: f32| -> i64 {
            let norm = ((x - track_rect.min.x) / track_rect.width().max(1.0)).clamp(0.0, 1.0);
            ((norm as f64) * (dur as f64)).round() as i64
        };

        let in_x = track_rect.min.x + track_rect.width() * frac(self.in_100ns);
        let out_x = track_rect.min.x + track_rect.width() * frac(self.out_100ns);

        // Determine hover / drag target (trim handles only interactive in trim mode).
        let pointer_pos = tl_resp.interact_pointer_pos().or_else(|| tl_resp.hover_pos());
        let near_in = self.trim_mode && pointer_pos.is_some_and(|p| (p.x - in_x).abs() <= 9.0);
        let near_out = self.trim_mode && pointer_pos.is_some_and(|p| (p.x - out_x).abs() <= 9.0);

        if tl_resp.drag_started() || tl_resp.clicked() {
            if let Some(p) = tl_resp.interact_pointer_pos() {
                let d_in = (p.x - in_x).abs();
                let d_out = (p.x - out_x).abs();
                if self.trim_mode && d_in <= 10.0 && d_in <= d_out {
                    self.drag_target = TimelineDragTarget::MarkerIn;
                } else if self.trim_mode && d_out <= 10.0 {
                    self.drag_target = TimelineDragTarget::MarkerOut;
                } else {
                    self.drag_target = TimelineDragTarget::Playhead;
                }
            }
        }
        if !tl_resp.dragged() && !tl_resp.clicked() {
            self.drag_target = TimelineDragTarget::None;
        }

        if tl_resp.clicked() || tl_resp.dragged() {
            if let Some(p) = tl_resp.interact_pointer_pos() {
                let target_t = x_to_time(p.x);
                match self.drag_target {
                    TimelineDragTarget::MarkerIn => {
                        let (ni, no) = clamp_in_out_markers(target_t, self.out_100ns, dur, true);
                        self.in_100ns = ni;
                        self.out_100ns = no;
                    }
                    TimelineDragTarget::MarkerOut => {
                        let (ni, no) = clamp_in_out_markers(self.in_100ns, target_t, dur, false);
                        self.in_100ns = ni;
                        self.out_100ns = no;
                    }
                    TimelineDragTarget::Playhead | TimelineDragTarget::None => {
                        if let Some(ref session) = self.session {
                            session.seek(target_t);
                        }
                    }
                }
            }
        }

        // Recompute positions after potential drag update.
        let in_x = track_rect.min.x + track_rect.width() * frac(self.in_100ns);
        let out_x = track_rect.min.x + track_rect.width() * frac(self.out_100ns);
        let pos_x = track_rect.min.x + track_rect.width() * frac(pos);

        // Background track.
        painter.rect_filled(track_rect, 3.0, BG_TRACK);

        if self.trim_mode {
            let sel_rect = Rect::from_min_max(
                pos2(in_x, track_rect.min.y),
                pos2(out_x.max(in_x + 2.0), track_rect.max.y),
            );
            painter.rect_filled(sel_rect, 3.0, ACCENT_NV);

            let played_rect = Rect::from_min_max(
                track_rect.min,
                pos2(pos_x.max(track_rect.min.x), track_rect.max.y),
            );
            painter.rect_filled(played_rect, 3.0, TEXT_PRIMARY);

            let in_hot = near_in || self.drag_target == TimelineDragTarget::MarkerIn;
            let out_hot = near_out || self.drag_target == TimelineDragTarget::MarkerOut;
            let in_handle = Rect::from_center_size(
                pos2(in_x, cy),
                vec2(if in_hot { 7.0 } else { 5.0 }, 18.0),
            );
            let out_handle = Rect::from_center_size(
                pos2(out_x, cy),
                vec2(if out_hot { 7.0 } else { 5.0 }, 18.0),
            );
            painter.rect_filled(
                in_handle,
                2.5,
                if in_hot { ACCENT_NV_HOVER } else { ACCENT_NV },
            );
            painter.rect_filled(
                out_handle,
                2.5,
                if out_hot { Color32::WHITE } else { TEXT_PRIMARY },
            );
        } else {
            let played_rect = Rect::from_min_max(
                track_rect.min,
                pos2(pos_x.max(track_rect.min.x), track_rect.max.y),
            );
            painter.rect_filled(played_rect, 3.0, ACCENT_NV);
        }

        // Subtle vertical hover indicator tick on the track + clean unclipped tooltip ABOVE the bar.
        if let Some(hp) = tl_resp.hover_pos() {
            let hx = hp.x.clamp(track_rect.min.x, track_rect.max.x);
            painter.line_segment(
                [pos2(hx, track_rect.min.y - 3.0), pos2(hx, track_rect.max.y + 3.0)],
                Stroke::new(1.5, Color32::from_rgba_unmultiplied(245, 245, 245, 180)),
            );

            let hover_t = x_to_time(hx);
            let label = format_timecode_short(hover_t);
            let tip_painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Tooltip,
                egui::Id::unique("shadowrs_player_tl_hover"),
            ));
            let galley = tip_painter.layout_no_wrap(label, font_semibold(11.5), TEXT_PRIMARY);
            let pill_w = galley.size().x + 14.0;
            let pill_h = 22.0;
            let pill_x = hx.clamp(
                track_rect.min.x + pill_w * 0.5,
                track_rect.max.x - pill_w * 0.5,
            );
            let pill = Rect::from_center_size(
                pos2(pill_x, track_rect.min.y - pill_h * 0.5 - 10.0),
                vec2(pill_w, pill_h),
            );
            tip_painter.rect_filled(pill, 5.0, Color32::from_rgba_unmultiplied(18, 18, 18, 242));
            tip_painter.rect_stroke(pill, 5.0, Stroke::new(1.0, BORDER_HOVER), StrokeKind::Inside);
            tip_painter.galley(
                pos2(
                    pill.center().x - galley.size().x * 0.5,
                    pill.center().y - galley.size().y * 0.5,
                ),
                galley,
                TEXT_PRIMARY,
            );
        }

        // Playhead knob.
        let knob_r = if self.drag_target == TimelineDragTarget::Playhead || tl_resp.hovered() {
            7.2
        } else {
            6.0
        };
        painter.circle_filled(pos2(pos_x, cy), knob_r, TEXT_PRIMARY);
        painter.circle_stroke(pos2(pos_x, cy), knob_r, Stroke::new(1.8, BG_BASE));

        let on_trim_handle = near_in
            || near_out
            || matches!(
                self.drag_target,
                TimelineDragTarget::MarkerIn | TimelineDragTarget::MarkerOut
            );
        let cursor = if on_trim_handle {
            egui::CursorIcon::ResizeHorizontal
        } else {
            egui::CursorIcon::PointingHand
        };
        let _ = tl_resp.on_hover_cursor(cursor);
    }

    fn render_per_app_mixer(&mut self, ui: &mut Ui, track_names: &[String], track_count: usize) {
        let Some(ref session) = self.session else {
            return;
        };
        let controls = session.audio_controls();

        egui::Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
            .inner_margin(egui::Margin::symmetric(12, 8))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("Микшер дорожек приложений")
                            .font(font_semibold(12.5))
                            .color(TEXT_PRIMARY),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(muted_text(
                            "Отключайте или приглушайте любое приложение отдельно — применяется при просмотре и экспорте",
                        ));
                    });
                });
                ui.add_space(6.0);

                let avail_w = ui.available_width();
                let cols = if track_count >= 2 && avail_w >= 560.0 {
                    2
                } else {
                    1
                };
                let col_w = ((avail_w - 12.0 * (cols as f32 - 1.0)) / cols as f32).max(220.0);

                egui::ScrollArea::vertical()
                    .id_salt("player_per_app_mixer_scroll")
                    .max_height(140.0)
                    .show(ui, |ui| {
                        for chunk_start in (0..track_count).step_by(cols) {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 12.0;
                                for i in chunk_start..(chunk_start + cols).min(track_count) {
                                    let name = track_names
                                        .get(i)
                                        .cloned()
                                        .unwrap_or_else(|| format!("Дорожка {}", i + 1));
                                    let is_muted = self.track_muted[i];

                                    egui::Frame::new()
                                        .fill(if is_muted { ACCENT_REC_SURFACE } else { BG_WELL })
                                        .stroke(Stroke::new(
                                            1.0,
                                            if is_muted { ACCENT_REC } else { BORDER_SUBTLE },
                                        ))
                                        .corner_radius(CornerRadius::same(SMALL_RADIUS as u8))
                                        .inner_margin(egui::Margin::symmetric(8, 3))
                                        .show(ui, |ui| {
                                            ui.set_width(col_w - 18.0);
                                            ui.horizontal(|ui| {
                                                let ic = if is_muted {
                                                    Icon::VolumeMuted
                                                } else {
                                                    Icon::Volume
                                                };
                                                let col = if is_muted {
                                                    ACCENT_REC
                                                } else {
                                                    ACCENT_NV
                                                };
                                                if nv_icon_button(
                                                    ui,
                                                    ic,
                                                    col,
                                                    if is_muted {
                                                        "Включить дорожку"
                                                    } else {
                                                        "Отключить дорожку"
                                                    },
                                                )
                                                .clicked()
                                                {
                                                    self.track_muted[i] = !self.track_muted[i];
                                                    controls
                                                        .set_track_muted(i, self.track_muted[i]);
                                                }

                                                let mut name_rt = RichText::new(&name)
                                                    .size(12.0)
                                                    .color(if is_muted {
                                                        TEXT_MUTED
                                                    } else {
                                                        TEXT_PRIMARY
                                                    });
                                                if is_muted {
                                                    name_rt = name_rt.strikethrough();
                                                }
                                                ui.add_sized(
                                                    vec2(108.0, 20.0),
                                                    egui::Label::new(name_rt).truncate(),
                                                );

                                                let slider_w =
                                                    (ui.available_width() - 44.0).max(56.0);
                                                if nv_slider(
                                                    ui,
                                                    &mut self.track_vols[i],
                                                    0.0..=1.5,
                                                    slider_w,
                                                )
                                                .changed()
                                                {
                                                    controls
                                                        .set_track_volume(i, self.track_vols[i]);
                                                    if self.track_muted[i]
                                                        && self.track_vols[i] > 0.01
                                                    {
                                                        self.track_muted[i] = false;
                                                        controls.set_track_muted(i, false);
                                                    }
                                                }

                                                ui.label(muted_text(if is_muted {
                                                    "Выкл".to_string()
                                                } else {
                                                    format!("{:.0}%", self.track_vols[i] * 100.0)
                                                }));
                                            });
                                        });
                                }
                            });
                            ui.add_space(4.0);
                        }
                    });
            });
    }

    fn start_lossless_trim_job(
        &mut self,
        src_path: PathBuf,
        excluded_audio_slots: Vec<usize>,
        wake_hwnd: Option<HWND>,
    ) {
        let in_100ns = self.in_100ns;
        let out_100ns = self.out_100ns;
        let wake_raw = wake_hwnd.map(|h| h.0 as isize).unwrap_or(0);
        let (tx, rx) = bounded(1);
        self.export_busy_label = Some("Выполняется обрезка...".to_string());
        self.export_rx = Some(rx);

        self.export_handle = thread::Builder::new()
            .name("shadowrs-trim".into())
            .spawn(move || {
                let t0 = Instant::now();
                let out_path = unique_derived_mp4_path(&src_path, "trim");
                let res = lossless_trim_mp4_with_excluded_tracks(
                    &src_path,
                    &out_path,
                    in_100ns,
                    out_100ns,
                    &excluded_audio_slots,
                );
                let elapsed_ms = t0.elapsed().as_millis();
                let outcome = match res {
                    Ok(trim) => {
                        let fname = trim
                            .output_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("trim.mp4")
                            .to_string();
                        ExportJobResult {
                            notification: GalleryNotification {
                                title: format!("Обрезано за {elapsed_ms} мс"),
                                subtitle: format!(
                                    "{fname} · {:.1} с · {}",
                                    trim.duration_ms as f64 / 1000.0,
                                    format_file_size(trim.total_bytes),
                                ),
                                kind: ToastKind::Success,
                            },
                            refresh_gallery: true,
                        }
                    }
                    Err(err) => ExportJobResult {
                        notification: GalleryNotification {
                            title: "Ошибка обрезки".into(),
                            subtitle: err,
                            kind: ToastKind::Error,
                        },
                        refresh_gallery: false,
                    },
                };
                let _ = tx.send(outcome);
                if wake_raw != 0 {
                    let hwnd = HWND(wake_raw as *mut core::ffi::c_void);
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_HOTKEY_WAKE, WPARAM(0), LPARAM(0));
                    }
                }
            })
            .ok();
    }

    fn start_discord_export_job(
        &mut self,
        src_path: PathBuf,
        preset: DiscordPreset,
        track_count: usize,
        wake_hwnd: Option<HWND>,
    ) {
        let in_100ns = self.in_100ns;
        let out_100ns = self.out_100ns;
        let track_volumes: Vec<f32> = (0..track_count.max(2))
            .map(|i| {
                if self.muted || self.track_muted.get(i).copied().unwrap_or(false) {
                    0.0
                } else {
                    self.track_vols.get(i).copied().unwrap_or(1.0) * self.master_vol
                }
            })
            .collect();
        let wake_raw = wake_hwnd.map(|h| h.0 as isize).unwrap_or(0);
        let (tx, rx) = bounded(1);
        let label = match preset {
            DiscordPreset::Limit10Mb => "Сжатие до 10 МБ...",
            DiscordPreset::Limit25Mb => "Сжатие до 25 МБ...",
        };
        self.export_busy_label = Some(label.to_string());
        self.export_rx = Some(rx);

        self.export_handle = thread::Builder::new()
            .name("shadowrs-discord-export".into())
            .spawn(move || {
                let t0 = Instant::now();
                let out_path = unique_derived_mp4_path(&src_path, preset.suffix());
                let res = export_for_discord_with_tracks(
                    &src_path,
                    &out_path,
                    in_100ns,
                    out_100ns,
                    preset,
                    &track_volumes,
                );
                let elapsed_s = t0.elapsed().as_secs_f64();
                let outcome = match res {
                    Ok(exp) => {
                        let fname = exp
                            .output_path
                            .file_name()
                            .and_then(|s| s.to_str())
                            .unwrap_or("discord.mp4")
                            .to_string();
                        ExportJobResult {
                            notification: GalleryNotification {
                                title: format!("Клип сжат за {elapsed_s:.1} с"),
                                subtitle: format!(
                                    "{fname} · {} · {} кбит/с",
                                    format_file_size(exp.total_bytes),
                                    exp.video_bitrate_kbps
                                ),
                                kind: ToastKind::Success,
                            },
                            refresh_gallery: true,
                        }
                    }
                    Err(err) => ExportJobResult {
                        notification: GalleryNotification {
                            title: "Ошибка сжатия".into(),
                            subtitle: err,
                            kind: ToastKind::Error,
                        },
                        refresh_gallery: false,
                    },
                };
                let _ = tx.send(outcome);
                if wake_raw != 0 {
                    let hwnd = HWND(wake_raw as *mut core::ffi::c_void);
                    unsafe {
                        let _ = PostMessageW(Some(hwnd), WM_HOTKEY_WAKE, WPARAM(0), LPARAM(0));
                    }
                }
            })
            .ok();
    }
}

impl Drop for PlayerViewState {
    fn drop(&mut self) {
        if let Some(pending) = self.pending_open.take() {
            pending.cancel();
        }
        if let Some(session) = self.session.take() {
            session.close();
        }
        if let Some(handle) = self.export_handle.take() {
            let _ = handle.join();
        }
    }
}

/// Unified single «Сжать» row in the `⋯` menu with inline `10 МБ` / `25 МБ` pills.
fn draw_compress_menu_row(ui: &mut Ui, enabled: bool) -> Option<DiscordPreset> {
    let (row_rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
    let fg = if enabled { TEXT_PRIMARY } else { TEXT_MUTED };
    paint_svg_icon(
        ui,
        pos2(row_rect.min.x + 18.0, row_rect.center().y),
        15.0,
        Icon::Export,
        fg,
    );
    ui.painter().text(
        pos2(row_rect.min.x + 36.0, row_rect.center().y),
        Align2::LEFT_CENTER,
        "Сжать",
        font_regular(13.0),
        fg,
    );

    let pill_w = 50.0_f32;
    let pill_h = 24.0_f32;
    let gap = 5.0_f32;
    let p25_rect = Rect::from_min_size(
        pos2(row_rect.max.x - pill_w - 6.0, row_rect.center().y - pill_h * 0.5),
        vec2(pill_w, pill_h),
    );
    let p10_rect = Rect::from_min_size(
        pos2(p25_rect.min.x - pill_w - gap, p25_rect.min.y),
        vec2(pill_w, pill_h),
    );

    let mut chosen = None;
    for (rect, label, preset) in [
        (p10_rect, "10 МБ", DiscordPreset::Limit10Mb),
        (p25_rect, "25 МБ", DiscordPreset::Limit25Mb),
    ] {
        let sense = if enabled { Sense::click() } else { Sense::hover() };
        let resp = ui.interact(rect, ui.scope_id().with(("compress_pill", label)), sense);
        let (fill, border, text_col) = if !enabled {
            (BG_WELL, BORDER_SUBTLE, TEXT_MUTED)
        } else if resp.is_pointer_button_down_on() {
            (ACCENT_NV, ACCENT_NV, Color32::from_rgb(14, 14, 14))
        } else if resp.hovered() {
            (BG_HOVER, ACCENT_NV, TEXT_PRIMARY)
        } else {
            (BG_WELL, BORDER_SUBTLE, TEXT_SECONDARY)
        };
        ui.painter().rect_filled(rect, 4.0, fill);
        ui.painter()
            .rect_stroke(rect, 4.0, Stroke::new(1.0, border), StrokeKind::Inside);
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            label,
            font_semibold(11.0),
            text_col,
        );
        if enabled
            && resp
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text(format!("Сжать видео аппаратно H.264 до {label}"))
                .clicked()
        {
            chosen = Some(preset);
        }
    }
    chosen
}

fn draw_menu_item(ui: &mut Ui, icon: Icon, label: &str, color: Color32, enabled: bool) -> bool {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), sense);
    if enabled && (resp.hovered() || resp.is_pointer_button_down_on()) {
        let fill = if resp.is_pointer_button_down_on() {
            BG_ACTIVE
        } else {
            BG_HOVER
        };
        ui.painter().rect_filled(rect, SMALL_RADIUS, fill);
    }
    let fg = if enabled { color } else { TEXT_MUTED };
    paint_svg_icon(ui, pos2(rect.min.x + 18.0, rect.center().y), 15.0, icon, fg);
    ui.painter().text(
        pos2(rect.min.x + 36.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font_regular(13.0),
        fg,
    );
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
    } else {
        false
    }
}

fn format_timecode_short(ticks_100ns: i64) -> String {
    let clamped = ticks_100ns.max(0) as u64;
    let total_secs = clamped / 10_000_000;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}")
    } else {
        format!("{mins:02}:{secs:02}")
    }
}

fn draw_primary_play_button(ui: &mut Ui, playing: bool) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), Sense::click());
    let fill = if resp.is_pointer_button_down_on() {
        Color32::from_rgb(98, 155, 0)
    } else if resp.hovered() {
        ACCENT_NV_HOVER
    } else {
        ACCENT_NV
    };
    ui.painter().rect_filled(rect, 17.0, fill);
    let center = if playing {
        rect.center()
    } else {
        pos2(rect.center().x + 1.0, rect.center().y)
    };
    paint_svg_icon(
        ui,
        center,
        15.0,
        if playing { Icon::Pause } else { Icon::Play },
        Color32::from_rgb(14, 14, 14),
    );
    resp.on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(if playing {
            "Пауза (Пробел)"
        } else {
            "Воспроизвести (Пробел)"
        })
}

/// Formats a 100-ns timestamp as `MM:SS.mmm` (or `HH:MM:SS.mmm` if >= 1 hour).
pub fn format_timecode_mm_ss_ms(ticks_100ns: i64) -> String {
    let clamped = ticks_100ns.max(0) as u64;
    let total_ms = clamped / 10_000;
    let ms = total_ms % 1000;
    let total_secs = total_ms / 1000;
    let secs = total_secs % 60;
    let total_mins = total_secs / 60;
    let mins = total_mins % 60;
    let hours = total_mins / 60;
    if hours > 0 {
        format!("{hours:02}:{mins:02}:{secs:02}.{ms:03}")
    } else {
        format!("{mins:02}:{secs:02}.{ms:03}")
    }
}

/// Clamps `In`/`Out` markers cleanly within `[0, duration_100ns]` keeping `out >= in + min_gap`.
pub fn clamp_in_out_markers(
    in_100ns: i64,
    out_100ns: i64,
    duration_100ns: i64,
    moved_in: bool,
) -> (i64, i64) {
    let dur = duration_100ns.max(0);
    let min_gap = 1_000_000_i64.min(dur);
    let mut a = in_100ns.clamp(0, dur);
    let mut b = out_100ns.clamp(0, dur);
    if moved_in {
        if a + min_gap > b {
            b = (a + min_gap).min(dur);
            a = (b - min_gap).max(0);
        }
    } else if b < a + min_gap {
        a = (b - min_gap).max(0);
        b = (a + min_gap).min(dur);
    }
    (a, b)
}

fn fit_aspect_rect(bounds: Rect, aspect: f32) -> Rect {
    let bw = bounds.width().max(1.0);
    let bh = bounds.height().max(1.0);
    let a = if aspect.is_finite() && aspect > 0.1 {
        aspect
    } else {
        16.0 / 9.0
    };
    let (w, h) = if bw / bh > a {
        (bh * a, bh)
    } else {
        (bw, bw / a)
    };
    Rect::from_center_size(bounds.center(), Vec2::new(w, h))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timecode_formatter_formats_sub_hour_and_multi_hour() {
        assert_eq!(format_timecode_mm_ss_ms(0), "00:00.000");
        assert_eq!(format_timecode_mm_ss_ms(12_345 * 10_000), "00:12.345");
        assert_eq!(format_timecode_mm_ss_ms(125_500 * 10_000), "02:05.500");
        assert_eq!(
            format_timecode_mm_ss_ms((3600 * 1000 + 61_250) * 10_000),
            "01:01:01.250"
        );
    }

    #[test]
    fn in_out_marker_clamping_enforces_order_and_bounds() {
        let dur = 30 * TICKS_PER_SECOND;
        let (a, b) = clamp_in_out_markers(25 * TICKS_PER_SECOND, 10 * TICKS_PER_SECOND, dur, true);
        assert!(a < b);
        assert!(b <= dur);
        assert_eq!(a, 25 * TICKS_PER_SECOND);

        let (a2, b2) =
            clamp_in_out_markers(20 * TICKS_PER_SECOND, 5 * TICKS_PER_SECOND, dur, false);
        assert!(a2 < b2);
        assert!(a2 >= 0);
        assert_eq!(b2, 5 * TICKS_PER_SECOND);
    }
}
