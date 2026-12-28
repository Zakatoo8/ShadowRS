//! Native Win32 + D3D11 + `egui` minimalist single-panel overlay coordinator.
//!
//! Architecture:
//! - One unified solid opaque NVIDIA-style panel (`OverlayPanelMode::Panel`) with an explicit
//!   navigation stack (`Home`, `Gallery`, `ReplaySettings`, `AudioTracks`, `Settings`,
//!   `SettingsSubpage`) and smooth ~150 ms horizontal fade/shift screen transitions.
//! - Modal centered / fullscreen hardware video player (`PlayerCentered` / `PlayerFullscreen`)
//!   that returns cleanly to whichever screen opened the clip on `Esc` / Back.
//! - Click outside menu (`WM_ACTIVATE(WA_INACTIVE)`) smoothly closes the overlay (guarded while
//!   system folder picker or hotkey capture is active).
//! - Clean scroll-free Home screen: Mini-Gallery, Instant Replay (title + Save icon + toggle +
//!   chevron), Record & Screenshot tiles, Microphone-only card, standalone Audio Tracks row,
//!   and a single Settings entry point.

pub mod d3d11_egui;
pub mod gallery;
pub mod icons;
pub mod player_view;
pub mod settings;
pub mod style;
pub mod toast;
pub mod window;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossbeam_channel::{bounded, Receiver, Sender};
use egui::{
    pos2, vec2, Align2, Color32, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui, Vec2,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, KillTimer, MsgWaitForMultipleObjects, PeekMessageW, SetTimer,
    TranslateMessage, MSG, PM_REMOVE, QS_ALLINPUT, WM_QUIT,
};

use crate::capture::app_audio::{enumerate_audio_apps, ActiveAudioApp};
use crate::capture::audio::AudioMeterMonitor;
use crate::capture::{create_shared_d3d11_device, CaptureState, SharedD3D11Context};
use crate::clock::QpcClock;
use crate::config::{Config, HotkeyBinding};
use crate::engine::{EngineEvent, ReplayEngine};
use crate::logging::Subsystem;
use crate::platform::tray::{format_tray_tooltip, TrayAction, TrayIcon, TrayStatus};
use crate::platform::win32::{
    get_default_mic_mute, is_autostart_enabled, open_folder_and_select_file, pick_folder_dialog,
    set_autostart, set_default_mic_mute, HotkeyAction, HotkeyManager, HotkeyRegistrationResult,
    Win32Error,
};
use crate::ui::d3d11_egui::{D3D11EguiRenderer, D3D11SwapChainTarget, RenderError};
use crate::ui::gallery::{GalleryState, GalleryUiOutcome, MiniGalleryOutcome};
use crate::ui::player_view::{PlayerAction, PlayerViewState};
use crate::ui::settings::{
    format_hotkey_binding, hotkey_conflict_count, SettingsAction, SettingsSection, SettingsState,
};
use crate::ui::style::{
    configure_nvidia_theme_and_fonts, font_regular, font_semibold, hairline_divider, muted_text,
    nv_icon_button, nv_nav_row, nv_toggle, paint_shadowrs_logo, paint_svg_icon, Icon, ACCENT_NV,
    ACCENT_NV_BORDER, ACCENT_NV_SURFACE, ACCENT_REC, ACCENT_REC_SURFACE, ACCENT_WARN,
    ACCENT_WARN_SURFACE, BG_ACTIVE, BG_BASE, BG_HOVER, BG_SURFACE, BG_TRACK, BORDER_HOVER,
    BORDER_SUBTLE, CARD_RADIUS, SMALL_RADIUS, TEXT_MUTED, TEXT_PRIMARY, TEXT_SECONDARY,
};
use crate::ui::toast::{ToastKind, ToastWindow};
use crate::ui::window::{
    ease_out_cubic, enable_per_monitor_v2_dpi, CapturedKeyChord, OverlayPanelMode, OverlayWindow,
    WindowEvent, AUTO_EXIT_TIMER_ID,
};

/// Duration of in-panel screen-to-screen transitions (`~150 ms`, ease-out cubic fade + 12 px slide).
const SCREEN_TRANSITION_MS: f32 = 150.0;
const SCREEN_TRANSITION_SHIFT_PX: f32 = 12.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Screen {
    Home,
    Gallery,
    ReplaySettings,
    AudioTracks,
    Settings,
    SettingsSubpage(SettingsSection),
    Player,
}

#[derive(Debug, Clone, Copy)]
struct ScreenTransition {
    started_at: Instant,
    /// `+1.0` for forward push (slides from right), `-1.0` for back pop (slides from left).
    direction: f32,
}

impl ScreenTransition {
    fn settled() -> Self {
        Self {
            started_at: Instant::now() - Duration::from_secs(1),
            direction: 1.0,
        }
    }

    fn start(direction: f32) -> Self {
        Self {
            started_at: Instant::now(),
            direction,
        }
    }

    /// Returns `(alpha_multiplier, horizontal_shift_px)` for the current frame.
    fn eval(&self) -> (f32, f32) {
        let elapsed_ms = self.started_at.elapsed().as_secs_f32() * 1000.0;
        if elapsed_ms >= SCREEN_TRANSITION_MS {
            return (1.0, 0.0);
        }
        let eased = ease_out_cubic((elapsed_ms / SCREEN_TRANSITION_MS).clamp(0.0, 1.0));
        let shift = self.direction * (1.0 - eased) * SCREEN_TRANSITION_SHIFT_PX;
        (eased.clamp(0.08, 1.0), shift)
    }
}

pub struct OverlayApp {
    config: Config,
    config_path: PathBuf,
    clock: QpcClock,
    d3d: SharedD3D11Context,
    overlay: OverlayWindow,
    swap_chain: D3D11SwapChainTarget,
    renderer: D3D11EguiRenderer,
    egui_ctx: egui::Context,
    toast: ToastWindow,
    tray: Option<TrayIcon>,
    hotkey_tx: Sender<HotkeyAction>,
    hotkey_rx: Receiver<HotkeyAction>,
    hotkeys: Option<HotkeyManager>,
    replay_engine: ReplayEngine,
    audio_meter: Option<AudioMeterMonitor>,
    active_sys_dev_id: Option<String>,
    active_mic_dev_id: Option<String>,
    gallery: GalleryState,
    player: PlayerViewState,
    settings: SettingsState,
    nav_stack: Vec<Screen>,
    transition: ScreenTransition,
    player_fullscreen: bool,
    modal_dialog_open: bool,
    last_deactivated_hide_at: Option<Instant>,
    mic_muted: bool,
    cached_audio_apps: Vec<ActiveAudioApp>,
    last_audio_apps_poll: Instant,
    pending_resize: Option<(u32, u32)>,
    running: bool,
}

impl OverlayApp {
    pub fn new(
        mut config: Config,
        config_path: PathBuf,
        clock: QpcClock,
        start_visible: bool,
    ) -> Result<Self, String> {
        enable_per_monitor_v2_dpi();

        if let Ok(os_autostart) = is_autostart_enabled() {
            config.autostart = os_autostart;
        }
        let mic_muted = match get_default_mic_mute() {
            Ok(m) => m,
            Err(err) => {
                crate::log_warn!(
                    Subsystem::AudioMic,
                    "Could not read initial default microphone mute state: {err}"
                );
                config.mic_muted
            }
        };
        config.mic_muted = mic_muted;

        let d3d = create_shared_d3d11_device(Some(0))
            .or_else(|_| create_shared_d3d11_device(None))
            .map_err(|e| format!("Не удалось создать устройство D3D11: {e}"))?;

        let overlay = OverlayWindow::create()
            .map_err(|e| format!("Не удалось создать окно оверлея: {e}"))?;
        let (init_w, init_h) = overlay.client_size();

        let swap_chain = D3D11SwapChainTarget::new(
            d3d.device.clone(),
            d3d.context.clone(),
            overlay.hwnd(),
            init_w,
            init_h,
        )
        .map_err(|e| format!("Не удалось создать SwapChain оверлея: {e}"))?;

        let renderer = D3D11EguiRenderer::new(d3d.device.clone(), d3d.context.clone())
            .map_err(|e| format!("Не удалось создать D3D11-рендерер: {e}"))?;

        let egui_ctx = egui::Context::default();
        configure_nvidia_theme_and_fonts(&egui_ctx);

        let toast = ToastWindow::create()
            .map_err(|e| format!("Не удалось создать окно уведомлений: {e}"))?;

        let (hotkey_tx, hotkey_rx) = bounded(32);
        let hotkeys = HotkeyManager::start_with_wake(
            Some(config.hotkeys.clone()),
            hotkey_tx.clone(),
            Some(overlay.hwnd()),
        )
        .map_err(|e| format!("Не удалось запустить обработчик горячих клавиш: {e}"))?;

        let conflicts = hotkey_conflict_count(hotkeys.registration_results());
        let tray_status = compute_tray_status(false, mic_muted, conflicts);
        let overlay_hk_label = format_hotkey_binding(config.hotkeys.toggle_overlay);
        let tray_tip = format_tray_tooltip(tray_status, &overlay_hk_label, conflicts);

        let tray = match TrayIcon::create(overlay.hwnd(), tray_status, tray_tip) {
            Ok(t) => Some(t),
            Err(err) => {
                crate::log_warn!(Subsystem::Platform, "Tray icon creation failed: {err}");
                None
            }
        };

        // Instant Replay always starts OFF at launch until explicitly turned on.
        let replay_engine = ReplayEngine::new(&config, clock, Some(overlay.hwnd()));

        let audio_meter = match AudioMeterMonitor::start(
            config.system_audio_device_id.clone(),
            config.mic_audio_device_id.clone(),
            clock,
        ) {
            Ok(m) => Some(m),
            Err(err) => {
                crate::log_warn!(
                    Subsystem::AudioSys,
                    "Audio meter worker failed to start: {err}"
                );
                None
            }
        };

        let gallery = GalleryState::new(config.output_dir.clone());
        let player = PlayerViewState::new();
        let settings = SettingsState::new(&config);

        let active_sys_dev_id = config.system_audio_device_id.clone();
        let active_mic_dev_id = config.mic_audio_device_id.clone();

        let mut app = Self {
            config,
            config_path,
            clock,
            d3d,
            overlay,
            swap_chain,
            renderer,
            egui_ctx,
            toast,
            tray,
            hotkey_tx,
            hotkey_rx,
            hotkeys: Some(hotkeys),
            replay_engine,
            audio_meter,
            active_sys_dev_id,
            active_mic_dev_id,
            gallery,
            player,
            settings,
            nav_stack: vec![Screen::Home],
            transition: ScreenTransition::settled(),
            player_fullscreen: false,
            modal_dialog_open: false,
            last_deactivated_hide_at: None,
            mic_muted,
            cached_audio_apps: Vec::new(),
            last_audio_apps_poll: Instant::now() - Duration::from_secs(10),
            pending_resize: None,
            running: true,
        };

        if conflicts > 0 {
            app.toast.show_toast(
                "Конфликт горячих клавиш",
                format!(
                    "Занято сочетаний: {conflicts}. Откройте «Настройки → Сочетание клавиш»."
                ),
                ToastKind::Warning,
            );
        }

        if start_visible {
            app.open_overlay();
        }

        Ok(app)
    }

    fn current_screen(&self) -> Screen {
        self.nav_stack.last().copied().unwrap_or(Screen::Home)
    }

    fn hotkey_results(&self) -> &[HotkeyRegistrationResult] {
        self.hotkeys
            .as_ref()
            .map_or(&[], HotkeyManager::registration_results)
    }

    fn current_panel_mode(&self) -> OverlayPanelMode {
        match self.current_screen() {
            Screen::Player => {
                if self.player_fullscreen {
                    OverlayPanelMode::PlayerFullscreen
                } else {
                    OverlayPanelMode::PlayerCentered
                }
            }
            _ => OverlayPanelMode::Panel,
        }
    }

    fn sync_panel_mode(&mut self) {
        let mode = self.current_panel_mode();
        if let Some((w, h)) = self.overlay.set_panel_mode(mode) {
            if self.swap_chain.resize(w, h).is_ok() {
                self.pending_resize = None;
            } else {
                self.pending_resize = Some((w, h));
            }
            let _ = self.render_overlay_frame();
        }
    }

    fn push_screen(&mut self, target: Screen) {
        if self.current_screen() == target {
            return;
        }
        self.on_enter_screen(target);
        self.nav_stack.push(target);
        self.transition = ScreenTransition::start(1.0);
        self.sync_panel_mode();
    }

    fn pop_screen(&mut self) {
        let cur = self.current_screen();
        if cur == Screen::Home || self.nav_stack.len() <= 1 {
            self.hide_overlay(true);
            return;
        }
        if cur == Screen::Player {
            self.player.close_and_clear(&mut self.renderer);
            self.player_fullscreen = false;
        }
        if self.settings.rebinding_action.take().is_some() {
            self.overlay.set_capture_hotkey_mode(false);
            self.restart_hotkeys_with_toast(false);
        }
        self.nav_stack.pop();
        let next = self.current_screen();
        self.on_enter_screen(next);
        self.transition = ScreenTransition::start(-1.0);
        self.sync_panel_mode();
    }

    fn on_enter_screen(&mut self, screen: Screen) {
        match screen {
            Screen::Home | Screen::Gallery => {
                self.gallery.refresh();
            }
            Screen::Settings
            | Screen::ReplaySettings
            | Screen::SettingsSubpage(SettingsSection::Video) => {
                self.settings.refresh_devices();
            }
            Screen::SettingsSubpage(SettingsSection::Audio) => {
                self.settings.refresh_devices();
                self.cached_audio_apps = enumerate_audio_apps();
                self.last_audio_apps_poll = Instant::now();
            }
            Screen::AudioTracks => {
                self.cached_audio_apps = enumerate_audio_apps();
                self.last_audio_apps_poll = Instant::now();
            }
            Screen::SettingsSubpage(_) | Screen::Player => {}
        }
    }

    /// Runs the native Win32 message + D3D11 render loop.
    pub fn run(&mut self, duration_ms: Option<u32>) -> Result<(), Win32Error> {
        if let Some(ms) = duration_ms {
            unsafe {
                let _ = SetTimer(Some(self.overlay.hwnd()), AUTO_EXIT_TIMER_ID, ms, None);
            }
        }

        let mut msg = MSG::default();
        while self.running {
            let overlay_active = self.overlay.is_visible_or_animating();
            let toast_active = self.toast.is_active();

            if let Some(ref meter) = self.audio_meter {
                meter.set_active(overlay_active && self.current_screen() == Screen::Home);
            }

            if !overlay_active && !toast_active {
                let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
                if ret.0 == 0 {
                    break;
                }
                if ret.0 < 0 {
                    return Err(Win32Error::from_last_error("GetMessageW(Overlay)"));
                }
                unsafe {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    if msg.message == WM_QUIT {
                        self.running = false;
                        break;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            } else {
                while unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) }.as_bool() {
                    if msg.message == WM_QUIT {
                        self.running = false;
                        break;
                    }
                    unsafe {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                }
            }

            if !self.running {
                break;
            }

            self.process_window_events();
            self.process_hotkey_events();
            self.process_engine_events();
            self.process_player_background_jobs();

            if !self.running {
                break;
            }

            self.toast.tick();
            self.overlay.tick_animation();

            if self.overlay.is_visible_or_animating() {
                if let Err(err) = self.render_overlay_frame() {
                    if matches!(err, RenderError::DeviceLost) {
                        crate::log_warn!(
                            Subsystem::Ui,
                            "D3D11 device lost during overlay render; recreating graphics context"
                        );
                        if let Err(reinit_err) = self.recreate_d3d11_stack() {
                            crate::log_error!(
                                Subsystem::Ui,
                                "D3D11 recovery failed: {reinit_err}"
                            );
                            self.hide_overlay_immediate();
                        }
                    } else {
                        crate::log_error!(Subsystem::Ui, "Overlay render error: {err}");
                    }
                }
            } else if self.toast.is_active() {
                unsafe {
                    let _ = MsgWaitForMultipleObjects(None, false, 16, QS_ALLINPUT);
                }
            }
        }

        if duration_ms.is_some() {
            unsafe {
                let _ = KillTimer(Some(self.overlay.hwnd()), AUTO_EXIT_TIMER_ID);
            }
        }
        self.player.close_and_clear(&mut self.renderer);
        self.gallery.evict_all_textures(&mut self.renderer);
        Ok(())
    }

    fn open_overlay(&mut self) {
        self.gallery.refresh();
        self.nav_stack.clear();
        self.nav_stack.push(Screen::Home);
        self.transition = ScreenTransition::settled();
        self.player_fullscreen = false;
        self.overlay.show(Some(self.toast.hwnd()));
        let (w, h) = self.overlay.client_size();
        self.pending_resize = Some((w, h));
    }

    fn open_player_for_clip(&mut self, clip_path: PathBuf) {
        // Grab already-cached gallery thumbnail (if any) so the centered player opens
        // instantaneously (<16 ms) with zero UI freeze while NVDEC decodes frame 0 in background.
        let preview_tex_id = self.gallery.cached_thumbnail_id(&clip_path);
        self.player.open_clip_async(
            clip_path,
            preview_tex_id,
            &self.d3d,
            &mut self.renderer,
            Some(self.overlay.hwnd()),
        );
        self.player_fullscreen = false;
        if self.current_screen() != Screen::Player {
            self.nav_stack.push(Screen::Player);
        }
        self.transition = ScreenTransition::settled();
        if let Some((w, h)) = self.overlay.set_panel_mode(OverlayPanelMode::PlayerCentered) {
            if self.swap_chain.resize(w, h).is_ok() {
                self.pending_resize = None;
            } else {
                self.pending_resize = Some((w, h));
            }
        }
        let _ = self.render_overlay_frame();
    }

    fn toggle_player_fullscreen(&mut self) {
        if self.current_screen() != Screen::Player {
            return;
        }
        self.player_fullscreen = !self.player_fullscreen;
        self.sync_panel_mode();
    }

    fn hide_overlay(&mut self, restore_focus: bool) {
        if self.settings.rebinding_action.take().is_some() {
            self.overlay.set_capture_hotkey_mode(false);
            self.restart_hotkeys_with_toast(false);
        }
        self.player.close_and_clear(&mut self.renderer);
        self.player_fullscreen = false;
        self.nav_stack.clear();
        self.nav_stack.push(Screen::Home);
        if restore_focus {
            self.overlay.hide();
        } else {
            self.overlay.hide_without_focus_restore();
        }
    }

    fn hide_overlay_immediate(&mut self) {
        self.player.close_and_clear(&mut self.renderer);
        self.player_fullscreen = false;
        self.nav_stack.clear();
        self.nav_stack.push(Screen::Home);
        self.overlay.hide_immediate();
    }

    fn toggle_overlay(&mut self) {
        if self.overlay.is_open_or_opening() {
            self.hide_overlay(true);
        } else {
            self.open_overlay();
        }
    }

    fn process_player_background_jobs(&mut self) {
        for act in self.player.poll_background_jobs() {
            match act {
                PlayerAction::Notify(note) => {
                    self.toast.show_toast(note.title, note.subtitle, note.kind);
                }
                PlayerAction::RefreshGallery => self.gallery.refresh(),
                PlayerAction::BackToCaller => self.pop_screen(),
                PlayerAction::ToggleFullscreen => self.toggle_player_fullscreen(),
            }
        }
    }

    fn toggle_mic_mute(&mut self) {
        let current = get_default_mic_mute().unwrap_or(self.mic_muted);
        let desired = !current;
        match set_default_mic_mute(desired) {
            Ok(verified) => {
                self.mic_muted = verified;
                self.config.mic_muted = verified;
                self.replay_engine.set_mic_muted(verified);
                self.refresh_tray_status();
                let hk = format_hotkey_binding(self.config.hotkeys.toggle_mic_mute);
                if verified {
                    self.toast
                        .show_toast("Микрофон выключен", hk, ToastKind::Warning);
                } else {
                    self.toast
                        .show_toast("Микрофон включён", hk, ToastKind::Success);
                }
                crate::log_info!(
                    Subsystem::AudioMic,
                    "Microphone mute toggled -> verified GetMute()={verified}"
                );
            }
            Err(err) => {
                crate::log_error!(Subsystem::AudioMic, "Failed to toggle mic mute: {err}");
                self.toast.show_toast(
                    "Ошибка переключения микрофона",
                    err.to_string(),
                    ToastKind::Error,
                );
            }
        }
    }

    fn process_hotkey_events(&mut self) {
        while let Ok(action) = self.hotkey_rx.try_recv() {
            match action {
                HotkeyAction::ToggleOverlay => self.toggle_overlay(),
                HotkeyAction::ToggleMicMute => self.toggle_mic_mute(),
                HotkeyAction::SaveReplay => self.trigger_instant_replay_save(),
                HotkeyAction::ToggleRecord => self.toggle_manual_recording(),
                HotkeyAction::Screenshot => self.trigger_screenshot(),
            }
        }
    }

    fn process_window_events(&mut self) {
        let events = self.overlay.drain_window_events();
        for ev in events {
            match ev {
                WindowEvent::ActivateInstance => {
                    crate::log_info!(
                        Subsystem::App,
                        "Received activation signal from a second shadowrs.exe launch"
                    );
                    self.open_overlay();
                }
                WindowEvent::TrayMessage(mouse_msg) => {
                    let hk_label = format_hotkey_binding(self.config.hotkeys.toggle_overlay);
                    let replay_on = self.replay_engine.is_replay_enabled();
                    let rec_on = self.replay_engine.is_manual_recording();
                    self.modal_dialog_open = true;
                    let action = self.tray.as_ref().and_then(|t| {
                        t.handle_callback_event(
                            mouse_msg,
                            &hk_label,
                            replay_on,
                            rec_on,
                            self.config.autostart,
                        )
                    });
                    self.modal_dialog_open = false;
                    self.overlay.clear_pending_deactivated();
                    if let Some(act) = action {
                        self.handle_tray_action(act);
                    }
                }
                WindowEvent::TaskbarCreated => {
                    if let Some(ref mut tray) = self.tray {
                        if let Err(err) = tray.re_add_after_taskbar_restart() {
                            crate::log_warn!(
                                Subsystem::Platform,
                                "Tray re-add after explorer restart failed: {err}"
                            );
                        }
                    }
                }
                WindowEvent::Deactivated => {
                    // Smoothly close menu when the user clicks outside it, unless a system
                    // folder picker or hotkey capture is currently active.
                    if self.overlay.is_open_or_opening()
                        && !self.modal_dialog_open
                        && self.settings.rebinding_action.is_none()
                        && self.overlay.elapsed_since_shown() >= Duration::from_millis(140)
                    {
                        self.last_deactivated_hide_at = Some(Instant::now());
                        self.hide_overlay(false);
                    }
                }
                WindowEvent::Resized { width, height } => {
                    if width > 0 && height > 0 {
                        self.pending_resize = Some((width, height));
                    }
                }
                WindowEvent::DpiChanged(_dpi) => {
                    let (w, h) = self.overlay.client_size();
                    self.pending_resize = Some((w, h));
                }
                WindowEvent::CapturedHotkey(chord) => {
                    self.apply_captured_hotkey(chord);
                }
                WindowEvent::CloseRequested | WindowEvent::AutoExitTimer => {
                    self.running = false;
                }
            }
        }
    }

    fn handle_tray_action(&mut self, action: TrayAction) {
        match action {
            TrayAction::ToggleOverlay => {
                // If clicking the tray icon itself just triggered WM_ACTIVATE(WA_INACTIVE) and
                // began hiding the overlay, avoid immediately re-opening it on button release.
                if let Some(ts) = self.last_deactivated_hide_at.take() {
                    if ts.elapsed() < Duration::from_millis(350) {
                        return;
                    }
                }
                self.toggle_overlay();
            }
            TrayAction::ToggleInstantReplay => self.toggle_instant_replay(),
            TrayAction::ToggleRecord => self.toggle_manual_recording(),
            TrayAction::Screenshot => self.trigger_screenshot(),
            TrayAction::OpenClipsFolder => self.open_clips_folder(),
            TrayAction::ToggleAutostart => {
                let desired = !self.config.autostart;
                self.apply_autostart(desired);
            }
            TrayAction::Exit => {
                self.running = false;
            }
        }
    }

    fn target_game_hwnd(&self) -> Option<windows::Win32::Foundation::HWND> {
        if self.overlay.is_visible_or_animating() {
            self.overlay.prev_foreground_hwnd()
        } else {
            None
        }
    }

    fn toggle_manual_recording(&mut self) {
        if self.replay_engine.is_manual_recording() {
            if let Err(err) = self.replay_engine.stop_manual_recording() {
                self.toast
                    .show_toast("Ошибка остановки записи", err, ToastKind::Error);
            }
            self.refresh_tray_status();
        } else {
            let target_hwnd = self.target_game_hwnd();
            match self
                .replay_engine
                .start_manual_recording(&self.config, None, target_hwnd)
            {
                Ok(_path) => {
                    self.refresh_tray_status();
                }
                Err(err) => {
                    self.toast
                        .show_toast("Не удалось начать запись", err, ToastKind::Error);
                }
            }
        }
    }

    fn trigger_screenshot(&mut self) {
        let target_hwnd = self.target_game_hwnd();
        if let Err(err) = self.replay_engine.trigger_screenshot(&self.config, target_hwnd) {
            self.toast
                .show_toast("Ошибка снимка экрана", err, ToastKind::Warning);
        }
    }

    fn toggle_instant_replay(&mut self) {
        if self.replay_engine.is_replay_enabled() {
            self.replay_engine.stop();
            self.toast.show_toast(
                "Мгновенный повтор выключен",
                "Фоновая запись остановлена",
                ToastKind::Info,
            );
        } else {
            self.replay_engine.start(&self.config);
            self.toast.show_toast(
                "Мгновенный повтор включён",
                format!(
                    "{} · {}",
                    crate::ui::settings::format_duration_ru(self.config.replay_duration_secs),
                    self.config.codec.display_name()
                ),
                ToastKind::Success,
            );
        }
    }

    fn trigger_instant_replay_save(&mut self) {
        if !self.replay_engine.is_replay_enabled() {
            self.toast.show_toast(
                "Мгновенный повтор выключен",
                "Включите мгновенный повтор в меню или трее",
                ToastKind::Warning,
            );
            return;
        }
        let target_hwnd = self.target_game_hwnd();
        if !self.replay_engine.trigger_save_replay(&self.config, target_hwnd) {
            self.toast.show_toast(
                "Очередь сохранения занята",
                "Дождитесь завершения записи клипа",
                ToastKind::Warning,
            );
        }
    }

    fn process_engine_events(&mut self) {
        for ev in self.replay_engine.drain_events() {
            match ev {
                EngineEvent::StateChanged(CaptureState::ProtectedContent) => {
                    self.toast.show_toast(
                        "Защищённый контент",
                        "Мгновенный повтор на паузе до выхода из DRM",
                        ToastKind::Warning,
                    );
                }
                EngineEvent::StateChanged(_) => {}
                EngineEvent::ReplaySaved {
                    path,
                    duration_ms,
                    save_elapsed_ms,
                    total_bytes,
                    codec,
                } => {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("клип.mp4")
                        .to_string();
                    let mb = (total_bytes as f64) / (1024.0 * 1024.0);
                    let secs = (duration_ms as f64) / 1000.0;
                    self.toast.show_toast(
                        format!("Повтор сохранён за {save_elapsed_ms} мс"),
                        format!("{fname} · {secs:.1} с · {mb:.1} МБ · {}", codec.display_name()),
                        ToastKind::Success,
                    );
                    self.gallery.refresh();
                }
                EngineEvent::ReplaySaveFailed(err) => {
                    self.toast
                        .show_toast("Ошибка сохранения повтора", err, ToastKind::Error);
                }
                EngineEvent::ManualRecordingStarted { path } => {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("запись.mp4")
                        .to_string();
                    self.refresh_tray_status();
                    self.toast
                        .show_toast("Запись начата", fname, ToastKind::Info);
                }
                EngineEvent::ManualRecordingSaved {
                    path,
                    duration_ms,
                    total_bytes,
                    codec,
                } => {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("запись.mp4")
                        .to_string();
                    let mb = (total_bytes as f64) / (1024.0 * 1024.0);
                    let secs = (duration_ms as f64) / 1000.0;
                    self.refresh_tray_status();
                    self.toast.show_toast(
                        "Запись сохранена",
                        format!("{fname} · {secs:.1} с · {mb:.1} МБ · {}", codec.display_name()),
                        ToastKind::Success,
                    );
                    self.gallery.refresh();
                }
                EngineEvent::ManualRecordingFailed(err) => {
                    self.refresh_tray_status();
                    self.toast
                        .show_toast("Ошибка записи", err, ToastKind::Error);
                }
                EngineEvent::ScreenshotSaved {
                    path,
                    width,
                    height,
                    total_bytes,
                    was_hdr,
                } => {
                    let fname = path
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or("снимок.png")
                        .to_string();
                    let kb = (total_bytes as f64) / 1024.0;
                    let hdr_tag = if was_hdr { " · HDR" } else { "" };
                    self.toast.show_toast(
                        "Снимок экрана сохранён",
                        format!("{fname} · {width}×{height} · {kb:.0} КБ{hdr_tag}"),
                        ToastKind::Success,
                    );
                }
                EngineEvent::ScreenshotFailed(err) => {
                    self.toast
                        .show_toast("Ошибка снимка экрана", err, ToastKind::Error);
                }
            }
        }
    }

    fn apply_captured_hotkey(&mut self, chord: CapturedKeyChord) {
        self.overlay.set_capture_hotkey_mode(false);
        let Some(action) = self.settings.rebinding_action.take() else {
            self.restart_hotkeys_with_toast(false);
            return;
        };

        // Esc cancels capture cleanly and restores previous global hotkeys.
        if chord.vk == 0x1B {
            self.restart_hotkeys_with_toast(false);
            return;
        }

        let binding = HotkeyBinding::new(chord.modifiers, chord.vk);

        for other in HotkeyAction::ALL {
            if other != action && other.binding_from(&self.config.hotkeys) == binding {
                self.toast.show_toast(
                    "Сочетание уже занято",
                    format!(
                        "{} используется для «{}»",
                        format_hotkey_binding(binding),
                        other.display_name()
                    ),
                    ToastKind::Warning,
                );
                self.restart_hotkeys_with_toast(false);
                return;
            }
        }

        match action {
            HotkeyAction::ToggleOverlay => self.config.hotkeys.toggle_overlay = binding,
            HotkeyAction::SaveReplay => self.config.hotkeys.save_replay = binding,
            HotkeyAction::ToggleRecord => self.config.hotkeys.toggle_record = binding,
            HotkeyAction::Screenshot => self.config.hotkeys.screenshot = binding,
            HotkeyAction::ToggleMicMute => self.config.hotkeys.toggle_mic_mute = binding,
        }

        self.restart_hotkeys_with_toast(true);
        self.save_config_quietly();
    }

    fn restart_hotkeys_with_toast(&mut self, show_toast: bool) {
        self.hotkeys = None;

        match HotkeyManager::start_with_wake(
            Some(self.config.hotkeys.clone()),
            self.hotkey_tx.clone(),
            Some(self.overlay.hwnd()),
        ) {
            Ok(new_mgr) => {
                self.hotkeys = Some(new_mgr);
                self.refresh_tray_status();
                if show_toast {
                    let conflicts = hotkey_conflict_count(self.hotkey_results());
                    if conflicts == 0 {
                        self.toast.show_toast(
                            "Сочетание обновлено",
                            format_hotkey_binding(self.config.hotkeys.toggle_overlay),
                            ToastKind::Success,
                        );
                    } else {
                        self.toast.show_toast(
                            "Конфликт горячих клавиш",
                            format!("Занято сочетаний: {conflicts}"),
                            ToastKind::Warning,
                        );
                    }
                }
            }
            Err(err) => {
                crate::log_error!(Subsystem::Hotkeys, "Failed to restart HotkeyManager: {err}");
                self.toast.show_toast(
                    "Ошибка горячих клавиш",
                    err.to_string(),
                    ToastKind::Error,
                );
            }
        }
    }

    fn refresh_tray_status(&mut self) {
        let conflicts = hotkey_conflict_count(self.hotkey_results());
        let recording = self.replay_engine.is_manual_recording();
        let status = compute_tray_status(recording, self.mic_muted, conflicts);
        let hk = format_hotkey_binding(self.config.hotkeys.toggle_overlay);
        let tip = format_tray_tooltip(status, &hk, conflicts);
        if let Some(ref mut tray) = self.tray {
            let _ = tray.update_status(status, tip);
        }
    }

    fn apply_autostart(&mut self, enabled: bool) {
        let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("shadowrs.exe"));
        match set_autostart(enabled, &exe) {
            Ok(()) => {
                self.config.autostart = enabled;
                self.save_config_quietly();
                self.toast.show_toast(
                    if enabled {
                        "Автозапуск включён"
                    } else {
                        "Автозапуск выключен"
                    },
                    "Запуск вместе с Windows",
                    ToastKind::Info,
                );
            }
            Err(err) => {
                crate::log_error!(Subsystem::Platform, "set_autostart({enabled}) failed: {err}");
                self.toast
                    .show_toast("Ошибка автозапуска", err.to_string(), ToastKind::Error);
            }
        }
    }

    fn open_clips_folder(&mut self) {
        let dir = &self.config.output_dir;
        let _ = std::fs::create_dir_all(dir);
        if let Err(err) = open_folder_and_select_file(dir) {
            crate::log_warn!(Subsystem::Clips, "Failed to open clips folder: {err}");
            self.toast.show_toast(
                "Не удалось открыть папку",
                err.to_string(),
                ToastKind::Error,
            );
        }
    }

    fn save_config_quietly(&mut self) {
        let _ = std::fs::create_dir_all(&self.config.output_dir);
        if let Err(err) = self.config.save_to_path(&self.config_path) {
            crate::log_error!(Subsystem::Config, "Config save failed: {err}");
            self.toast.show_toast(
                "Ошибка сохранения настроек",
                err.to_string(),
                ToastKind::Error,
            );
        } else {
            self.gallery
                .set_output_dir(self.config.output_dir.clone(), &mut self.renderer);
            self.replay_engine.apply_config(&self.config);
            if self.active_sys_dev_id != self.config.system_audio_device_id
                || self.active_mic_dev_id != self.config.mic_audio_device_id
            {
                self.active_sys_dev_id = self.config.system_audio_device_id.clone();
                self.active_mic_dev_id = self.config.mic_audio_device_id.clone();
                self.audio_meter = AudioMeterMonitor::start(
                    self.active_sys_dev_id.clone(),
                    self.active_mic_dev_id.clone(),
                    self.clock,
                )
                .ok();
            }
        }
    }

    fn recreate_d3d11_stack(&mut self) -> Result<(), RenderError> {
        self.player.close_and_clear(&mut self.renderer);
        if self.current_screen() == Screen::Player {
            self.player_fullscreen = false;
            self.nav_stack.pop();
            let _ = self.overlay.set_panel_mode(self.current_panel_mode());
        }
        self.gallery.evict_all_textures(&mut self.renderer);
        let d3d = create_shared_d3d11_device(Some(0))
            .or_else(|_| create_shared_d3d11_device(None))?;
        let (w, h) = self.overlay.client_size();
        let swap_chain = D3D11SwapChainTarget::new(
            d3d.device.clone(),
            d3d.context.clone(),
            self.overlay.hwnd(),
            w,
            h,
        )?;
        let renderer = D3D11EguiRenderer::new(d3d.device.clone(), d3d.context.clone())?;
        self.d3d = d3d;
        self.swap_chain = swap_chain;
        self.renderer = renderer;
        Ok(())
    }

    fn render_overlay_frame(&mut self) -> Result<(), RenderError> {
        if let Some((w, h)) = self.pending_resize.take() {
            self.swap_chain.resize(w, h)?;
        } else {
            let client = self.overlay.client_size();
            if client != self.swap_chain.size() && client.0 > 0 && client.1 > 0 {
                self.swap_chain.resize(client.0, client.1)?;
            }
        }
        self.egui_ctx
            .set_pixels_per_point(self.overlay.pixels_per_point());

        let _ = self.gallery.poll_thumbnails(&mut self.renderer);

        let screen = self.current_screen();
        if matches!(
            screen,
            Screen::AudioTracks | Screen::SettingsSubpage(SettingsSection::Audio)
        ) && self.last_audio_apps_poll.elapsed() >= Duration::from_millis(1000)
        {
            self.cached_audio_apps = enumerate_audio_apps();
            self.last_audio_apps_poll = Instant::now();
        }

        let raw_input = self.overlay.take_egui_input();
        let meter_snap = self
            .audio_meter
            .as_ref()
            .map(AudioMeterMonitor::snapshot)
            .unwrap_or_default();

        let mut close_clicked = false;
        let mut go_back = false;
        let mut push_next: Option<Screen> = None;
        let mut exit_fullscreen_on_esc = false;

        let mut toggle_mic_clicked = false;
        let mut toggle_replay_clicked = false;
        let mut save_replay_clicked = false;
        let mut toggle_record_clicked = false;
        let mut screenshot_clicked = false;
        let mut open_folder_clicked = false;

        let mut mini_outcome = MiniGalleryOutcome::default();
        let mut gallery_outcome = GalleryUiOutcome::default();
        let mut player_actions = Vec::new();
        let mut settings_actions = Vec::new();

        let engine_health = self.replay_engine.health();
        let replay_enabled = self.replay_engine.is_replay_enabled();
        let hotkey_results = self.hotkey_results().to_vec();
        let conflicts = hotkey_conflict_count(&hotkey_results);
        let mic_hk_label = format_hotkey_binding(self.config.hotkeys.toggle_mic_mute);
        let save_hk_label = format_hotkey_binding(self.config.hotkeys.save_replay);
        let rec_hk_label = format_hotkey_binding(self.config.hotkeys.toggle_record);
        let shot_hk_label = format_hotkey_binding(self.config.hotkeys.screenshot);
        let split_apps_count = self.config.split_audio_apps.len();
        let audio_apps_snapshot = self.cached_audio_apps.clone();
        let is_player_fs = self.player_fullscreen;
        let player_blocks_esc = self.player.blocks_escape_back();
        let gallery_is_renaming = self.gallery.is_renaming();
        let (trans_alpha, trans_shift_x) = self.transition.eval();

        let mut full_output = self.egui_ctx.run_ui(raw_input, |ui| {
            // Crisp Esc stack navigation:
            // PlayerFullscreen -> Player -> previous screen -> ... -> Home -> Hide Overlay.
            if self.settings.rebinding_action.is_none()
                && !player_blocks_esc
                && !gallery_is_renaming
                && ui.input(|i| i.key_pressed(egui::Key::Escape))
            {
                match screen {
                    Screen::Home => close_clicked = true,
                    Screen::Player if is_player_fs => exit_fullscreen_on_esc = true,
                    _ => go_back = true,
                }
            }

            if screen == Screen::Player {
                player_actions = self.player.ui(
                    ui,
                    is_player_fs,
                    &self.d3d,
                    &mut self.renderer,
                    Some(self.overlay.hwnd()),
                );
                return;
            }

            // Single unified solid opaque panel (`#141414`) with smooth screen transitions.
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(BG_BASE)
                        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                        .inner_margin(egui::Margin::same(18)),
                )
                .show(ui, |ui| {
                    let clip_rect = ui.max_rect();
                    let shifted_rect = clip_rect.translate(vec2(trans_shift_x, 0.0));
                    let mut child_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(shifted_rect)
                            .layout(egui::Layout::top_down(egui::Align::Min)),
                    );
                    child_ui.set_clip_rect(clip_rect);
                    if trans_alpha < 0.999 {
                        child_ui.multiply_opacity(trans_alpha);
                    }

                    match screen {
                        Screen::Home => {
                            // 1. Minimal Top Bar: Logo + Wordmark (+ recording timer only when active) + Close X.
                            child_ui.horizontal(|ui| {
                                let (logo_r, _) =
                                    ui.allocate_exact_size(vec2(30.0, 30.0), Sense::hover());
                                paint_shadowrs_logo(ui, logo_r.center(), 28.0);
                                ui.add_space(4.0);
                                ui.label(
                                    RichText::new("ShadowRS")
                                        .font(font_semibold(18.0))
                                        .color(TEXT_PRIMARY),
                                );

                                if engine_health.manual_recording {
                                    let secs = engine_health.manual_recording_secs as u32;
                                    ui.add_space(8.0);
                                    egui::Frame::new()
                                        .fill(ACCENT_REC_SURFACE)
                                        .stroke(Stroke::new(1.0, ACCENT_REC))
                                        .corner_radius(CornerRadius::same(4))
                                        .inner_margin(egui::Margin::symmetric(8, 3))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "● {:02}:{:02}",
                                                    secs / 60,
                                                    secs % 60
                                                ))
                                                .font(font_semibold(11.5))
                                                .color(ACCENT_REC),
                                            );
                                        });
                                }

                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        if nv_icon_button(
                                            ui,
                                            Icon::Close,
                                            TEXT_SECONDARY,
                                            "Закрыть (Esc)",
                                        )
                                        .clicked()
                                        {
                                            close_clicked = true;
                                        }
                                    },
                                );
                            });

                            child_ui.add_space(16.0);

                            // 2. Top Mini-Gallery strip.
                            mini_outcome = self.gallery.mini_strip_ui(&mut child_ui);

                            child_ui.add_space(16.0);
                            hairline_divider(&mut child_ui);
                            child_ui.add_space(16.0);

                            // 3. Clean «Мгновенный повтор» card:
                            //    Title + Save icon button + ON/OFF toggle + Settings chevron (NO MB/time counter, NO "Активен").
                            let replay_fill = if replay_enabled {
                                ACCENT_NV_SURFACE
                            } else {
                                BG_SURFACE
                            };
                            let replay_border = if replay_enabled {
                                ACCENT_NV_BORDER
                            } else {
                                BORDER_SUBTLE
                            };
                            egui::Frame::new()
                                .fill(replay_fill)
                                .stroke(Stroke::new(1.0, replay_border))
                                .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                                .inner_margin(egui::Margin::symmetric(14, 14))
                                .show(&mut child_ui, |ui| {
                                    ui.set_width(ui.available_width());
                                    ui.horizontal(|ui| {
                                        let (ic_r, _) = ui
                                            .allocate_exact_size(vec2(26.0, 26.0), Sense::hover());
                                        paint_svg_icon(
                                            ui,
                                            ic_r.center(),
                                            21.0,
                                            Icon::Replay,
                                            if replay_enabled {
                                                ACCENT_NV
                                            } else {
                                                TEXT_SECONDARY
                                            },
                                        );
                                        ui.add_space(4.0);

                                        ui.vertical(|ui| {
                                            ui.spacing_mut().item_spacing.y = 2.0;
                                            ui.label(
                                                RichText::new("Мгновенный повтор")
                                                    .font(font_semibold(14.5))
                                                    .color(TEXT_PRIMARY),
                                            );
                                            if replay_enabled {
                                                match engine_health.state {
                                                    CaptureState::ProtectedContent => {
                                                        ui.label(
                                                            RichText::new("Защита контента (DRM)")
                                                                .size(11.5)
                                                                .color(ACCENT_WARN),
                                                        );
                                                    }
                                                    CaptureState::Recovering => {
                                                        ui.label(
                                                            RichText::new("Восстановление...")
                                                                .size(11.5)
                                                                .color(ACCENT_WARN),
                                                        );
                                                    }
                                                    _ => {
                                                        ui.label(muted_text(save_hk_label.clone()));
                                                    }
                                                }
                                            } else {
                                                ui.label(muted_text(save_hk_label.clone()));
                                            }
                                        });

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                ui.spacing_mut().item_spacing.x = 8.0;

                                                // Chevron to Replay Settings screen
                                                if nv_icon_button(
                                                    ui,
                                                    Icon::ChevronRight,
                                                    TEXT_SECONDARY,
                                                    "Настройки мгновенного повтора",
                                                )
                                                .clicked()
                                                {
                                                    push_next = Some(Screen::ReplaySettings);
                                                }

                                                // Clean ON/OFF toggle
                                                let mut on = replay_enabled;
                                                if nv_toggle(ui, &mut on)
                                                    .on_hover_text(if replay_enabled {
                                                        "Выключить мгновенный повтор"
                                                    } else {
                                                        "Включить мгновенный повтор"
                                                    })
                                                    .changed()
                                                {
                                                    toggle_replay_clicked = true;
                                                }

                                                // Neat Save icon button (replaces bulky text button)
                                                if draw_save_replay_icon_btn(
                                                    ui,
                                                    replay_enabled,
                                                    &save_hk_label,
                                                ) {
                                                    save_replay_clicked = true;
                                                }
                                            },
                                        );
                                    });
                                });

                            child_ui.add_space(12.0);

                            // 4. Two spacious action tiles: Запись & Снимок экрана.
                            let grid_gap = 12.0;
                            let tile_w = ((child_ui.available_width() - grid_gap) * 0.5).max(140.0);
                            let tile_h = 92.0;

                            child_ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = grid_gap;

                                let rec_active = engine_health.manual_recording;
                                let rec_title = if rec_active { "Остановить" } else { "Запись" };
                                let rec_sub = if rec_active {
                                    let secs = engine_health.manual_recording_secs as u32;
                                    format!("{:02}:{:02} · {rec_hk_label}", secs / 60, secs % 60)
                                } else {
                                    rec_hk_label.clone()
                                };
                                if draw_action_tile(
                                    ui,
                                    vec2(tile_w, tile_h),
                                    if rec_active { Icon::Stop } else { Icon::Record },
                                    rec_title,
                                    &rec_sub,
                                    if rec_active { Some(ACCENT_REC) } else { None },
                                    rec_active,
                                ) {
                                    toggle_record_clicked = true;
                                }

                                if draw_action_tile(
                                    ui,
                                    vec2(tile_w, tile_h),
                                    Icon::Screenshot,
                                    "Снимок экрана",
                                    &shot_hk_label,
                                    None,
                                    false,
                                ) {
                                    screenshot_clicked = true;
                                }
                            });

                            child_ui.add_space(12.0);

                            // 5. Microphone-ONLY card (toggle Alt+M + clean mic level meter — NO "Игра" bar!).
                            egui::Frame::new()
                                .fill(BG_SURFACE)
                                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                                .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                                .inner_margin(egui::Margin::symmetric(14, 14))
                                .show(&mut child_ui, |ui| {
                                    ui.set_width(ui.available_width());

                                    ui.horizontal(|ui| {
                                        let mic_ic = if self.mic_muted {
                                            Icon::MicMuted
                                        } else {
                                            Icon::Mic
                                        };
                                        let mic_col = if self.mic_muted {
                                            ACCENT_REC
                                        } else {
                                            ACCENT_NV
                                        };
                                        let (ic_r, _) = ui
                                            .allocate_exact_size(vec2(22.0, 22.0), Sense::hover());
                                        paint_svg_icon(ui, ic_r.center(), 18.5, mic_ic, mic_col);
                                        ui.add_space(4.0);
                                        ui.label(
                                            RichText::new("Микрофон")
                                                .font(font_semibold(14.5))
                                                .color(TEXT_PRIMARY),
                                        );
                                        ui.label(muted_text(format!("({mic_hk_label})")));

                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let mut mic_on = !self.mic_muted;
                                                if nv_toggle(ui, &mut mic_on)
                                                    .on_hover_text(
                                                        "Включить или выключить микрофон",
                                                    )
                                                    .changed()
                                                {
                                                    toggle_mic_clicked = true;
                                                }
                                            },
                                        );
                                    });

                                    ui.add_space(12.0);

                                    // Clean full-width microphone level bar.
                                    let mic_lvl = if self.mic_muted {
                                        0.0
                                    } else {
                                        meter_snap.mic_peak.clamp(0.0, 1.0)
                                    };
                                    let (bar_r, bar_resp) = ui.allocate_exact_size(
                                        vec2(ui.available_width(), 10.0),
                                        Sense::hover(),
                                    );
                                    let cy = bar_r.center().y;
                                    let track = Rect::from_min_max(
                                        pos2(bar_r.min.x, cy - 2.5),
                                        pos2(bar_r.max.x, cy + 2.5),
                                    );
                                    ui.painter().rect_filled(track, 2.5, BG_TRACK);
                                    if mic_lvl > 0.005 {
                                        let filled = Rect::from_min_max(
                                            track.min,
                                            pos2(track.min.x + track.width() * mic_lvl, track.max.y),
                                        );
                                        ui.painter().rect_filled(filled, 2.5, ACCENT_NV);
                                    }
                                    bar_resp.on_hover_text(format!(
                                        "Микрофон: {}",
                                        meter_snap.mic_status
                                    ));
                                });

                            child_ui.add_space(12.0);

                            // 6. Standalone «Дорожки приложений» row (separated cleanly from Microphone).
                            let tracks_detail = if split_apps_count > 0 {
                                Some(format!("{split_apps_count} отд."))
                            } else {
                                None
                            };
                            if nv_nav_row(
                                &mut child_ui,
                                Icon::Sliders,
                                "Дорожки приложений",
                                None,
                                tracks_detail.as_deref(),
                                false,
                            ) {
                                push_next = Some(Screen::AudioTracks);
                            }

                            if conflicts > 0 {
                                child_ui.add_space(12.0);
                                let warn_resp = egui::Frame::new()
                                    .fill(ACCENT_WARN_SURFACE)
                                    .stroke(Stroke::new(1.0, ACCENT_WARN))
                                    .corner_radius(CornerRadius::same(SMALL_RADIUS as u8))
                                    .inner_margin(egui::Margin::symmetric(12, 9))
                                    .show(&mut child_ui, |ui| {
                                        ui.set_width(ui.available_width());
                                        ui.horizontal(|ui| {
                                            let (ic_r, _) = ui.allocate_exact_size(
                                                vec2(15.0, 15.0),
                                                Sense::hover(),
                                            );
                                            paint_svg_icon(
                                                ui,
                                                ic_r.center(),
                                                14.0,
                                                Icon::Alert,
                                                ACCENT_WARN,
                                            );
                                            ui.label(
                                                RichText::new(format!(
                                                    "Конфликт клавиш ({conflicts}) — нажмите для настройки"
                                                ))
                                                .size(12.0)
                                                .color(ACCENT_WARN),
                                            );
                                        });
                                    })
                                    .response
                                    .interact(Sense::click())
                                    .on_hover_cursor(egui::CursorIcon::PointingHand);
                                if warn_resp.clicked() {
                                    push_next =
                                        Some(Screen::SettingsSubpage(SettingsSection::Hotkeys));
                                }
                            }

                            // 7. Bottom action bar pinned cleanly inside `clip_rect` with exact top-down
                            //    pixel math (1px divider + 12px gap + 40px buttons = 53px, zero clipping).
                            let footer_h = 54.0_f32;
                            let footer_top = (clip_rect.max.y - footer_h)
                                .max(child_ui.cursor().min.y + 12.0);
                            let footer_rect = Rect::from_min_max(
                                pos2(clip_rect.min.x + trans_shift_x, footer_top),
                                pos2(clip_rect.max.x + trans_shift_x, footer_top + footer_h),
                            );
                            let mut footer_ui = child_ui.new_child(
                                egui::UiBuilder::new()
                                    .max_rect(footer_rect)
                                    .layout(egui::Layout::top_down(egui::Align::Min)),
                            );
                            footer_ui.spacing_mut().item_spacing.y = 0.0;
                            hairline_divider(&mut footer_ui);
                            footer_ui.add_space(12.0);
                            let half_w = ((footer_ui.available_width() - 10.0) * 0.5).max(120.0);
                            footer_ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;
                                if draw_bottom_action_btn(
                                    ui,
                                    half_w,
                                    "Папка клипов",
                                    Icon::Folder,
                                ) {
                                    open_folder_clicked = true;
                                }
                                if draw_bottom_action_btn(
                                    ui,
                                    half_w,
                                    "Настройки",
                                    Icon::Settings,
                                ) {
                                    push_next = Some(Screen::Settings);
                                }
                            });
                        }
                        Screen::Gallery => {
                            gallery_outcome = self.gallery.ui(&mut child_ui, &mut self.renderer);
                            if gallery_outcome.go_back {
                                go_back = true;
                            }
                        }
                        Screen::ReplaySettings => {
                            let (acts, back, open_tracks) =
                                self.settings
                                    .render_replay_settings(&mut child_ui, &mut self.config);
                            settings_actions = acts;
                            if back {
                                go_back = true;
                            } else if open_tracks {
                                push_next = Some(Screen::AudioTracks);
                            }
                        }
                        Screen::AudioTracks => {
                            let (acts, back) = self.settings.render_audio_tracks_screen(
                                &mut child_ui,
                                &mut self.config,
                                &audio_apps_snapshot,
                            );
                            settings_actions = acts;
                            if back {
                                go_back = true;
                            }
                        }
                        Screen::Settings => {
                            let (selected, back) = self.settings.render_menu(
                                &mut child_ui,
                                &self.config,
                                &hotkey_results,
                            );
                            if back {
                                go_back = true;
                            } else if let Some(sec) = selected {
                                push_next = Some(Screen::SettingsSubpage(sec));
                            }
                        }
                        Screen::SettingsSubpage(sec) => {
                            let (acts, back) = self.settings.render_section(
                                &mut child_ui,
                                sec,
                                &mut self.config,
                                &hotkey_results,
                                &audio_apps_snapshot,
                            );
                            settings_actions = acts;
                            if back {
                                go_back = true;
                            }
                        }
                        Screen::Player => {}
                    }
                });
        });

        let primitives = self
            .egui_ctx
            .tessellate(full_output.shapes, full_output.pixels_per_point);
        self.renderer.render(
            &self.swap_chain,
            [20.0 / 255.0, 20.0 / 255.0, 20.0 / 255.0, 1.0],
            full_output.pixels_per_point,
            &mut full_output.textures_delta,
            &primitives,
        )?;
        self.swap_chain.present(true)?;

        // Execute deferred UI intents cleanly after frame submission.
        if exit_fullscreen_on_esc {
            self.toggle_player_fullscreen();
        }
        if open_folder_clicked || mini_outcome.open_clips_folder {
            self.open_clips_folder();
        }
        if mini_outcome.open_full_gallery {
            push_next = Some(Screen::Gallery);
        }

        for note in gallery_outcome.notifications {
            self.toast.show_toast(note.title, note.subtitle, note.kind);
        }

        if let Some(clip_path) = mini_outcome.open_clip.or(gallery_outcome.open_clip) {
            self.open_player_for_clip(clip_path);
        } else if go_back {
            self.pop_screen();
        } else if let Some(next_screen) = push_next {
            self.push_screen(next_screen);
        }

        for act in player_actions {
            match act {
                PlayerAction::BackToCaller => self.pop_screen(),
                PlayerAction::ToggleFullscreen => self.toggle_player_fullscreen(),
                PlayerAction::Notify(note) => {
                    self.toast.show_toast(note.title, note.subtitle, note.kind);
                }
                PlayerAction::RefreshGallery => self.gallery.refresh(),
            }
        }

        for act in settings_actions {
            match act {
                SettingsAction::SaveConfig => self.save_config_quietly(),
                SettingsAction::OpenOutputDir => self.open_clips_folder(),
                SettingsAction::BrowseOutputDir => {
                    self.modal_dialog_open = true;
                    let pick_res =
                        pick_folder_dialog(Some(self.overlay.hwnd()), Some(&self.config.output_dir));
                    self.modal_dialog_open = false;
                    self.overlay.clear_pending_deactivated();
                    match pick_res {
                        Ok(Some(chosen)) => {
                            if let Err(err) = std::fs::create_dir_all(&chosen) {
                                self.toast.show_toast(
                                    "Папка недоступна для записи",
                                    err.to_string(),
                                    ToastKind::Error,
                                );
                            } else {
                                self.config.output_dir = chosen.clone();
                                self.settings.sync_from_config(&self.config);
                                self.save_config_quietly();
                                self.toast.show_toast(
                                    "Папка сохранения обновлена",
                                    chosen.display().to_string(),
                                    ToastKind::Success,
                                );
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            crate::log_warn!(Subsystem::Ui, "Folder picker error: {err}");
                            self.toast.show_toast(
                                "Не удалось открыть выбор папки",
                                err.to_string(),
                                ToastKind::Error,
                            );
                        }
                    }
                }
                SettingsAction::ToggleAutostart(enabled) => self.apply_autostart(enabled),
                SettingsAction::StartHotkeyCapture(_action) => {
                    self.hotkeys = None;
                    self.overlay.set_capture_hotkey_mode(true);
                }
                SettingsAction::CancelHotkeyCapture => {
                    self.overlay.set_capture_hotkey_mode(false);
                    self.restart_hotkeys_with_toast(false);
                }
            }
        }

        if toggle_replay_clicked {
            self.toggle_instant_replay();
        }
        if save_replay_clicked {
            self.trigger_instant_replay_save();
        }
        if toggle_record_clicked {
            self.toggle_manual_recording();
        }
        if screenshot_clicked {
            self.trigger_screenshot();
        }
        if toggle_mic_clicked {
            self.toggle_mic_mute();
        }
        if close_clicked {
            self.hide_overlay(true);
        }

        Ok(())
    }
}

/// Neat icon-only Save button inside the «Мгновенный повтор» card.
fn draw_save_replay_icon_btn(ui: &mut Ui, enabled: bool, save_hk: &str) -> bool {
    let sense = if enabled { Sense::click() } else { Sense::hover() };
    let (rect, resp) = ui.allocate_exact_size(vec2(34.0, 34.0), sense);
    let (fill, border, fg) = if !enabled {
        (BG_SURFACE, BORDER_SUBTLE, Color32::from_rgb(76, 76, 76))
    } else if resp.is_pointer_button_down_on() {
        (Color32::from_rgb(98, 155, 0), ACCENT_NV, Color32::from_rgb(14, 14, 14))
    } else if resp.hovered() {
        (Color32::from_rgb(134, 206, 0), ACCENT_NV, Color32::from_rgb(14, 14, 14))
    } else {
        (ACCENT_NV, ACCENT_NV, Color32::from_rgb(14, 14, 14))
    };

    ui.painter().rect_filled(rect, SMALL_RADIUS, fill);
    ui.painter()
        .rect_stroke(rect, SMALL_RADIUS, Stroke::new(1.0, border), StrokeKind::Inside);
    paint_svg_icon(ui, rect.center(), 17.0, Icon::Save, fg);

    let tip = if enabled {
        format!("Сохранить повтор ({save_hk})")
    } else {
        "Сначала включите мгновенный повтор".to_string()
    };
    if enabled {
        resp.on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(tip)
            .clicked()
    } else {
        let _ = resp.on_hover_text(tip);
        false
    }
}

fn draw_bottom_action_btn(ui: &mut Ui, width: f32, label: &str, icon: Icon) -> bool {
    let (rect, resp) = ui.allocate_exact_size(vec2(width, 40.0), Sense::click());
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

    let font = font_semibold(13.5);
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font.clone(), TEXT_PRIMARY);
    let icon_w = 22.0;
    let total_w = icon_w + galley.size().x;
    let start_x = rect.center().x - total_w * 0.5;

    paint_svg_icon(
        ui,
        pos2(start_x + 8.0, rect.center().y),
        16.0,
        icon,
        if resp.hovered() { ACCENT_NV } else { TEXT_SECONDARY },
    );
    ui.painter().text(
        pos2(start_x + icon_w, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        font,
        TEXT_PRIMARY,
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn draw_action_tile(
    ui: &mut Ui,
    size: Vec2,
    icon: Icon,
    title: &str,
    subtitle: &str,
    accent: Option<Color32>,
    active: bool,
) -> bool {
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let fill = if active && accent == Some(ACCENT_REC) {
        ACCENT_REC_SURFACE
    } else if resp.is_pointer_button_down_on() {
        BG_ACTIVE
    } else if resp.hovered() {
        BG_HOVER
    } else {
        BG_SURFACE
    };
    let border = if active {
        accent.unwrap_or(ACCENT_NV)
    } else if resp.hovered() {
        BORDER_HOVER
    } else {
        BORDER_SUBTLE
    };

    ui.painter().rect_filled(rect, CARD_RADIUS, fill);
    ui.painter()
        .rect_stroke(rect, CARD_RADIUS, Stroke::new(1.0, border), StrokeKind::Inside);

    if active {
        let strip = Rect::from_min_max(
            pos2(rect.min.x, rect.min.y + 10.0),
            pos2(rect.min.x + 3.0, rect.max.y - 10.0),
        );
        ui.painter()
            .rect_filled(strip, 1.5, accent.unwrap_or(ACCENT_NV));
    }

    let icon_col = accent.unwrap_or(if resp.hovered() { ACCENT_NV } else { TEXT_PRIMARY });
    paint_svg_icon(
        ui,
        pos2(rect.min.x + 24.0, rect.min.y + 26.0),
        21.0,
        icon,
        icon_col,
    );

    ui.painter().text(
        pos2(rect.min.x + 15.0, rect.max.y - 32.0),
        Align2::LEFT_CENTER,
        title,
        font_semibold(14.5),
        TEXT_PRIMARY,
    );
    ui.painter().text(
        pos2(rect.min.x + 15.0, rect.max.y - 15.0),
        Align2::LEFT_CENTER,
        subtitle,
        font_regular(12.0),
        if active {
            accent.unwrap_or(TEXT_SECONDARY)
        } else {
            TEXT_MUTED
        },
    );

    resp.on_hover_cursor(egui::CursorIcon::PointingHand).clicked()
}

fn compute_tray_status(recording: bool, mic_muted: bool, hotkey_conflicts: usize) -> TrayStatus {
    if recording {
        TrayStatus::Recording
    } else if hotkey_conflicts > 0 {
        TrayStatus::Warning
    } else if mic_muted {
        TrayStatus::MicMuted
    } else {
        TrayStatus::Ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_bottom_action_bar_fits_strictly_inside_panel_clip_rect() {
        let ctx = egui::Context::default();
        for height in [1080.0_f32, 1440.0_f32] {
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(640.0, height))),
                ..Default::default()
            };
            let mut clip_max_y = 0.0_f32;
            let mut btn_row_rect = Rect::NOTHING;
            let mut out = ctx.run_ui(raw, |ui| {
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().inner_margin(egui::Margin::same(18)))
                    .show(ui, |ui| {
                        let clip_rect = ui.max_rect();
                        clip_max_y = clip_rect.max.y;
                        let footer_h = 54.0_f32;
                        let footer_top = clip_rect.max.y - footer_h;
                        let footer_rect = Rect::from_min_max(
                            pos2(clip_rect.min.x, footer_top),
                            pos2(clip_rect.max.x, footer_top + footer_h),
                        );
                        let mut footer_ui = ui.new_child(
                            egui::UiBuilder::new()
                                .max_rect(footer_rect)
                                .layout(egui::Layout::top_down(egui::Align::Min)),
                        );
                        footer_ui.spacing_mut().item_spacing.y = 0.0;
                        hairline_divider(&mut footer_ui);
                        footer_ui.add_space(12.0);
                        let half_w = ((footer_ui.available_width() - 10.0) * 0.5).max(120.0);
                        btn_row_rect = footer_ui
                            .horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 10.0;
                                let _ = draw_bottom_action_btn(ui, half_w, "Папка клипов", Icon::Folder);
                                let _ = draw_bottom_action_btn(ui, half_w, "Настройки", Icon::Settings);
                            })
                            .response
                            .rect;
                    });
            });
            out.textures_delta.clear();
            assert!(
                btn_row_rect.height() >= 39.5,
                "Expected full 40px button height, got {}",
                btn_row_rect.height()
            );
            assert!(
                btn_row_rect.max.y <= clip_max_y + 0.5,
                "Bottom buttons clipped past clip_rect ({} > {}) at height {height}",
                btn_row_rect.max.y,
                clip_max_y
            );
        }
    }
}
