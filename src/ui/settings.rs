//! Minimalist single-panel Settings, Instant Replay Settings, and Application Audio Tracks UI.
//!
//! Design principles:
//! - Zero manual Apply/Save/Reset/Refresh buttons: every setting saves and applies immediately.
//! - Compact `< FPS >` and `< 2560×1440 >` steppers (never displays the word "Родное").
//! - Human monitor names via `QueryDisplayConfig`, plain-language codec explanations.
//! - «Сочетание клавиш»: click directly on the binding (`Alt+Z`) to rebind; warning dot ONLY on conflict.
//! - Simple split audio model: toggle ON = separate MP4 track, toggle OFF = mixed into «Основной звук».

use egui::{pos2, vec2, Align2, CornerRadius, Rect, RichText, Sense, Stroke, StrokeKind, Ui};

use crate::capture::app_audio::ActiveAudioApp;
use crate::capture::audio::{list_audio_endpoints, AudioEndpointInfo, AudioSourceKind};
use crate::capture::{enumerate_monitors, MonitorInfo};
use crate::config::{
    build_fps_stepper_options, Config, HotkeyBinding, RecordResolution, VideoCodec, MAX_FPS,
    MAX_REPLAY_SECS, MIN_FPS, MIN_REPLAY_SECS, MOD_ALT_FLAG, MOD_CONTROL_FLAG, MOD_SHIFT_FLAG,
    MOD_WIN_FLAG,
};
use crate::logging;
use crate::platform::win32::{HotkeyAction, HotkeyRegistrationResult};
use crate::ui::style::{
    body_text, font_semibold, hairline_divider, muted_text, nv_button,
    nv_icon_button, nv_nav_row, nv_screen_header, nv_segmented, nv_slider_u32, nv_stepper,
    nv_toggle, paint_svg_icon, secondary_text, section_text, Icon, ACCENT_NV, ACCENT_NV_SURFACE,
    ACCENT_REC, ACCENT_WARN, ACCENT_WARN_SURFACE, BG_HOVER, BG_SURFACE, BG_TRACK, BG_WELL,
    BORDER_HOVER, BORDER_SUBTLE, CARD_RADIUS, SMALL_RADIUS, TEXT_MUTED, TEXT_PRIMARY,
    TEXT_SECONDARY,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsSection {
    Video,
    Audio,
    Hotkeys,
    FilesAndSystem,
    Log,
}

impl SettingsSection {
    pub const ALL: [Self; 5] = [
        Self::Video,
        Self::Audio,
        Self::Hotkeys,
        Self::FilesAndSystem,
        Self::Log,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Video => "Видео",
            Self::Audio => "Аудио",
            Self::Hotkeys => "Сочетание клавиш",
            Self::FilesAndSystem => "Файлы и система",
            Self::Log => "Журнал",
        }
    }

    pub const fn icon(self) -> Icon {
        match self {
            Self::Video => Icon::Video,
            Self::Audio => Icon::Audio,
            Self::Hotkeys => Icon::Keyboard,
            Self::FilesAndSystem => Icon::Folder,
            Self::Log => Icon::Log,
        }
    }
}

/// Actions emitted by Settings screens to the host coordinator.
#[derive(Debug, Clone)]
pub enum SettingsAction {
    SaveConfig,
    OpenOutputDir,
    BrowseOutputDir,
    ToggleAutostart(bool),
    StartHotkeyCapture(HotkeyAction),
    CancelHotkeyCapture,
}

/// Formats a Win32 `HotkeyBinding` into a human-readable label (e.g. `Alt+Z`, `Ctrl+Shift+F9`).
pub fn format_hotkey_binding(binding: HotkeyBinding) -> String {
    let mut parts: Vec<String> = Vec::with_capacity(4);
    if (binding.modifiers & MOD_CONTROL_FLAG) != 0 {
        parts.push("Ctrl".into());
    }
    if (binding.modifiers & MOD_ALT_FLAG) != 0 {
        parts.push("Alt".into());
    }
    if (binding.modifiers & MOD_SHIFT_FLAG) != 0 {
        parts.push("Shift".into());
    }
    if (binding.modifiers & MOD_WIN_FLAG) != 0 {
        parts.push("Win".into());
    }
    parts.push(vk_display_name(binding.vk));
    parts.join("+")
}

/// Counts failed hotkey registrations for tray/menu warning indicators.
pub fn hotkey_conflict_count(results: &[HotkeyRegistrationResult]) -> usize {
    results.iter().filter(|r| r.status.is_err()).count()
}

pub fn vk_display_name(vk: u32) -> String {
    match vk {
        0x30..=0x39 => format!("{}", (vk as u8) as char),
        0x41..=0x5A => format!("{}", (vk as u8) as char),
        0x70..=0x87 => format!("F{}", vk - 0x70 + 1),
        0x08 => "Backspace".into(),
        0x09 => "Tab".into(),
        0x0D => "Enter".into(),
        0x1B => "Esc".into(),
        0x20 => "Пробел".into(),
        0x21 => "Стр. вверх".into(),
        0x22 => "Стр. вниз".into(),
        0x23 => "В конец".into(),
        0x24 => "В начало".into(),
        0x25 => "Влево".into(),
        0x26 => "Вверх".into(),
        0x27 => "Вправо".into(),
        0x28 => "Вниз".into(),
        0x2D => "Вставка".into(),
        0x2E => "Удалить".into(),
        0xC0 => "`".into(),
        other => format!("Кл. 0x{other:02X}"),
    }
}

pub struct SettingsState {
    pub rebinding_action: Option<HotkeyAction>,
    output_dir_edit: String,
    monitors: Vec<MonitorInfo>,
    render_devices: Vec<AudioEndpointInfo>,
    capture_devices: Vec<AudioEndpointInfo>,
    devices_loaded: bool,
}

impl SettingsState {
    pub fn new(config: &Config) -> Self {
        Self {
            rebinding_action: None,
            output_dir_edit: config.output_dir.to_string_lossy().into_owned(),
            monitors: Vec::new(),
            render_devices: Vec::new(),
            capture_devices: Vec::new(),
            devices_loaded: false,
        }
    }

    pub fn sync_from_config(&mut self, config: &Config) {
        self.output_dir_edit = config.output_dir.to_string_lossy().into_owned();
    }

    /// Automatically refreshes connected monitors (with `QueryDisplayConfig` names) and audio
    /// endpoints whenever the user enters a settings screen.
    pub fn refresh_devices(&mut self) {
        self.monitors = enumerate_monitors();
        self.render_devices =
            list_audio_endpoints(AudioSourceKind::SystemLoopback).unwrap_or_default();
        self.capture_devices =
            list_audio_endpoints(AudioSourceKind::Microphone).unwrap_or_default();
        self.devices_loaded = true;
    }

    fn active_monitor(&self, config: &Config) -> Option<&MonitorInfo> {
        config
            .monitor_device_name
            .as_deref()
            .and_then(|name| {
                self.monitors
                    .iter()
                    .find(|m| m.device_name.eq_ignore_ascii_case(name))
            })
            .or_else(|| self.monitors.iter().find(|m| m.is_primary))
            .or_else(|| self.monitors.first())
    }

    fn active_monitor_dims(&self, config: &Config) -> (u32, u32) {
        self.active_monitor(config)
            .map(|m| (m.width, m.height))
            .unwrap_or((1920, 1080))
    }

    fn active_monitor_hz(&self, config: &Config) -> Option<u32> {
        self.active_monitor(config)
            .map(|m| m.refresh_rate_hz.clamp(MIN_FPS, MAX_FPS))
    }

    /// Top-level Settings menu inside the unified single panel.
    /// Returns `(selected_subpage, back_clicked)`.
    pub fn render_menu(
        &mut self,
        ui: &mut Ui,
        config: &Config,
        hotkey_results: &[HotkeyRegistrationResult],
    ) -> (Option<SettingsSection>, bool) {
        if !self.devices_loaded {
            self.refresh_devices();
        }

        let back_clicked = nv_screen_header(ui, "Настройки", None);
        ui.add_space(10.0);
        hairline_divider(ui);
        ui.add_space(14.0);

        let conflicts = hotkey_conflict_count(hotkey_results);
        let (src_w, src_h) = self.active_monitor_dims(config);
        let (out_w, out_h) = config.record_resolution.resolve_dimensions(src_w, src_h);
        let video_sub = format!(
            "{out_w}×{out_h} · {} к/с · {}",
            config.fps,
            config.codec.display_name()
        );
        let audio_sub = if config.split_audio_apps.is_empty() {
            "Основной звук и микрофон".to_string()
        } else {
            format!("Отдельных дорожек: {}", config.split_audio_apps.len())
        };
        let hotkeys_sub = if conflicts > 0 {
            format!("Есть конфликты ({conflicts})")
        } else {
            format!(
                "Оверлей: {}",
                format_hotkey_binding(config.hotkeys.toggle_overlay)
            )
        };
        let folder_name = config
            .output_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("ShadowRS");
        let files_sub = if config.autostart {
            format!("{folder_name} · Автозапуск вкл.")
        } else {
            folder_name.to_string()
        };

        let mut open_section = None;
        ui.spacing_mut().item_spacing.y = 8.0;

        if nv_nav_row(ui, Icon::Video, "Видео", Some(&video_sub), None, false) {
            open_section = Some(SettingsSection::Video);
        }
        if nv_nav_row(ui, Icon::Audio, "Аудио", Some(&audio_sub), None, false) {
            open_section = Some(SettingsSection::Audio);
        }
        if nv_nav_row(
            ui,
            Icon::Keyboard,
            "Сочетание клавиш",
            Some(&hotkeys_sub),
            None,
            conflicts > 0,
        ) {
            open_section = Some(SettingsSection::Hotkeys);
        }
        if nv_nav_row(
            ui,
            Icon::Folder,
            "Файлы и система",
            Some(&files_sub),
            None,
            false,
        ) {
            open_section = Some(SettingsSection::FilesAndSystem);
        }
        if nv_nav_row(
            ui,
            Icon::Log,
            "Журнал",
            Some("События и диагностика"),
            None,
            false,
        ) {
            open_section = Some(SettingsSection::Log);
        }

        (open_section, back_clicked)
    }

    /// Renders a single Settings subpage inside the unified panel.
    /// Returns `(actions, back_clicked)`.
    pub fn render_section(
        &mut self,
        ui: &mut Ui,
        section: SettingsSection,
        config: &mut Config,
        hotkey_results: &[HotkeyRegistrationResult],
        active_apps: &[ActiveAudioApp],
    ) -> (Vec<SettingsAction>, bool) {
        if !self.devices_loaded {
            self.refresh_devices();
        }

        let mut actions = Vec::new();
        let mut commit_save = false;

        let back_clicked = nv_screen_header(ui, section.label(), None);
        ui.add_space(10.0);
        hairline_divider(ui);
        ui.add_space(12.0);

        egui::ScrollArea::vertical()
            .id_salt(("settings_subpage_scroll", section as u8))
            .auto_shrink([false, false])
            .show(ui, |ui| match section {
                SettingsSection::Video => {
                    self.render_video_section(ui, config, &mut commit_save);
                }
                SettingsSection::Audio => {
                    self.render_audio_section(ui, config, active_apps, &mut commit_save);
                }
                SettingsSection::Hotkeys => {
                    self.render_hotkeys_section(ui, config, hotkey_results, &mut actions);
                }
                SettingsSection::FilesAndSystem => {
                    self.render_files_section(ui, config, &mut commit_save, &mut actions);
                }
                SettingsSection::Log => {
                    self.render_log_section(ui);
                }
            });

        if commit_save {
            actions.push(SettingsAction::SaveConfig);
        }

        (actions, back_clicked)
    }

    /// Dedicated Instant Replay settings screen inside the single panel.
    /// Returns `(actions, back_clicked, open_audio_tracks_clicked)`.
    pub fn render_replay_settings(
        &mut self,
        ui: &mut Ui,
        config: &mut Config,
    ) -> (Vec<SettingsAction>, bool, bool) {
        if !self.devices_loaded {
            self.refresh_devices();
        }

        let mut actions = Vec::new();
        let mut commit_save = false;
        let mut open_audio_tracks = false;

        let back_clicked = nv_screen_header(ui, "Мгновенный повтор", None);
        ui.add_space(10.0);
        hairline_divider(ui);
        ui.add_space(12.0);

        egui::ScrollArea::vertical()
            .id_salt("replay_single_panel_settings_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                // 1. Duration (one smooth slider 15 s - 20 min, auto RAM under the hood).
                settings_card(ui, "Длительность повтора", |ui| {
                    render_duration_slider(ui, config, &mut commit_save);
                });

                ui.add_space(12.0);

                // 2. Video resolution stepper, FPS stepper, and Codec with explanation.
                let (src_w, src_h) = self.active_monitor_dims(config);
                let monitor_hz = self.active_monitor_hz(config);
                settings_card(ui, "Видео", |ui| {
                    render_resolution_stepper_row(ui, config, src_w, src_h, &mut commit_save);
                    row_sep(ui);
                    render_fps_stepper_row(ui, config, monitor_hz, &mut commit_save);
                    row_sep(ui);
                    render_codec_selector(ui, config, &mut commit_save);
                });

                ui.add_space(12.0);

                let tracks_detail = if config.split_audio_apps.is_empty() {
                    None
                } else {
                    Some(format!("{} отд.", config.split_audio_apps.len()))
                };
                if nv_nav_row(
                    ui,
                    Icon::Sliders,
                    "Дорожки приложений",
                    Some("Разделение звука игр и программ"),
                    tracks_detail.as_deref(),
                    false,
                ) {
                    open_audio_tracks = true;
                }
            });

        if commit_save {
            actions.push(SettingsAction::SaveConfig);
        }

        (actions, back_clicked, open_audio_tracks)
    }

    /// Standalone «Дорожки приложений» screen inside the unified panel.
    /// Returns `(actions, back_clicked)`.
    pub fn render_audio_tracks_screen(
        &mut self,
        ui: &mut Ui,
        config: &mut Config,
        active_apps: &[ActiveAudioApp],
    ) -> (Vec<SettingsAction>, bool) {
        let mut actions = Vec::new();
        let mut commit_save = false;

        let back_clicked = nv_screen_header(ui, "Дорожки приложений", None);
        ui.add_space(10.0);
        hairline_divider(ui);
        ui.add_space(12.0);

        ui.label(secondary_text(
            "Включённые приложения пишутся на отдельную дорожку. Все остальные автоматически сводятся в общую дорожку «Основной звук».",
        ));
        ui.add_space(12.0);

        egui::ScrollArea::vertical()
            .id_salt("audio_tracks_screen_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                render_split_audio_apps_list(ui, config, active_apps, &mut commit_save);
            });

        if commit_save {
            actions.push(SettingsAction::SaveConfig);
        }

        (actions, back_clicked)
    }

    fn render_video_section(&mut self, ui: &mut Ui, config: &mut Config, commit_save: &mut bool) {
        let (src_w, src_h) = self.active_monitor_dims(config);
        let monitor_hz = self.active_monitor_hz(config);

        settings_card(ui, "Экран", |ui| {
            setting_stacked_row(ui, "Монитор", |ui| {
                let current_mon_label = config
                    .monitor_device_name
                    .as_deref()
                    .and_then(|name| {
                        self.monitors
                            .iter()
                            .find(|m| m.device_name.eq_ignore_ascii_case(name))
                            .map(MonitorInfo::display_label)
                    })
                    .unwrap_or_else(|| {
                        self.monitors
                            .iter()
                            .find(|m| m.is_primary)
                            .map(MonitorInfo::display_label)
                            .unwrap_or_else(|| "Основной монитор".to_string())
                    });
                let combo_w = ui.available_width().max(200.0);
                egui::ComboBox::from_id_salt("capture_monitor_combo")
                    .width(combo_w)
                    .selected_text(current_mon_label)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_value(
                                &mut config.monitor_device_name,
                                None,
                                "Основной монитор (авто)",
                            )
                            .changed()
                        {
                            *commit_save = true;
                        }
                        for mon in &self.monitors {
                            if ui
                                .selectable_value(
                                    &mut config.monitor_device_name,
                                    Some(mon.device_name.clone()),
                                    mon.display_label(),
                                )
                                .changed()
                            {
                                *commit_save = true;
                            }
                        }
                    });
            });
        });

        ui.add_space(12.0);

        settings_card(ui, "Качество записи", |ui| {
            render_resolution_stepper_row(ui, config, src_w, src_h, commit_save);
            row_sep(ui);
            render_fps_stepper_row(ui, config, monitor_hz, commit_save);
            row_sep(ui);
            render_codec_selector(ui, config, commit_save);
        });

        ui.add_space(12.0);

        settings_card(ui, "Длительность повтора", |ui| {
            render_duration_slider(ui, config, commit_save);
        });
    }

    fn render_audio_section(
        &mut self,
        ui: &mut Ui,
        config: &mut Config,
        active_apps: &[ActiveAudioApp],
        commit_save: &mut bool,
    ) {
        settings_card(ui, "Устройства", |ui| {
            setting_stacked_row(ui, "Основной звук", |ui| {
                let current_sys_label = config
                    .system_audio_device_id
                    .as_deref()
                    .and_then(|id| {
                        self.render_devices
                            .iter()
                            .find(|d| d.id == id)
                            .map(|d| d.friendly_name.as_str())
                    })
                    .unwrap_or("Устройство по умолчанию");
                let combo_w = ui.available_width().max(200.0);
                egui::ComboBox::from_id_salt("sys_audio_combo")
                    .width(combo_w)
                    .selected_text(current_sys_label)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_value(
                                &mut config.system_audio_device_id,
                                None,
                                "Устройство по умолчанию",
                            )
                            .changed()
                        {
                            *commit_save = true;
                        }
                        for dev in &self.render_devices {
                            if ui
                                .selectable_value(
                                    &mut config.system_audio_device_id,
                                    Some(dev.id.clone()),
                                    &dev.friendly_name,
                                )
                                .changed()
                            {
                                *commit_save = true;
                            }
                        }
                    });
            });

            row_sep(ui);

            setting_stacked_row(ui, "Микрофон", |ui| {
                let current_mic_label = config
                    .mic_audio_device_id
                    .as_deref()
                    .and_then(|id| {
                        self.capture_devices
                            .iter()
                            .find(|d| d.id == id)
                            .map(|d| d.friendly_name.as_str())
                    })
                    .unwrap_or("Устройство по умолчанию");
                let combo_w = ui.available_width().max(200.0);
                egui::ComboBox::from_id_salt("mic_audio_combo")
                    .width(combo_w)
                    .selected_text(current_mic_label)
                    .show_ui(ui, |ui| {
                        if ui
                            .selectable_value(
                                &mut config.mic_audio_device_id,
                                None,
                                "Устройство по умолчанию",
                            )
                            .changed()
                        {
                            *commit_save = true;
                        }
                        for dev in &self.capture_devices {
                            if ui
                                .selectable_value(
                                    &mut config.mic_audio_device_id,
                                    Some(dev.id.clone()),
                                    &dev.friendly_name,
                                )
                                .changed()
                            {
                                *commit_save = true;
                            }
                        }
                    });
            });
        });

        ui.add_space(12.0);

        settings_card(ui, "Дорожки приложений", |ui| {
            ui.label(muted_text(
                "Отмеченные пишутся отдельно, остальные — в «Основной звук».",
            ));
            ui.add_space(8.0);
            render_split_audio_apps_list(ui, config, active_apps, commit_save);
        });
    }

    fn render_hotkeys_section(
        &mut self,
        ui: &mut Ui,
        config: &Config,
        hotkey_results: &[HotkeyRegistrationResult],
        actions: &mut Vec<SettingsAction>,
    ) {
        let conflicts = hotkey_conflict_count(hotkey_results);
        if conflicts > 0 {
            egui::Frame::new()
                .fill(ACCENT_WARN_SURFACE)
                .stroke(Stroke::new(1.0, ACCENT_WARN))
                .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                .inner_margin(egui::Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let (ic_r, _) = ui.allocate_exact_size(vec2(16.0, 16.0), Sense::hover());
                        paint_svg_icon(ui, ic_r.center(), 15.0, Icon::Alert, ACCENT_WARN);
                        ui.label(
                            RichText::new(
                                "Некоторые сочетания заняты другой программой. Нажмите на бинд, чтобы переназначить.",
                            )
                            .size(12.0)
                            .color(ACCENT_WARN),
                        );
                    });
                });
            ui.add_space(12.0);
        }

        settings_card(ui, "Нажмите на бинд для изменения", |ui| {
            for (idx, action) in HotkeyAction::ALL.iter().copied().enumerate() {
                if idx > 0 {
                    row_sep(ui);
                }
                let binding = action.binding_from(&config.hotkeys);
                let reg_err = hotkey_results
                    .iter()
                    .find(|r| r.action == action)
                    .and_then(|r| r.status.as_ref().err())
                    .map(|e| e.to_string());
                let is_capturing = self.rebinding_action == Some(action);

                ui.horizontal(|ui| {
                    let label_w = (ui.available_width() - 165.0).max(140.0);
                    ui.add_sized(
                        vec2(label_w, 32.0),
                        egui::Label::new(body_text(action.display_name())).wrap(),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;

                        let label_text = if is_capturing {
                            "Нажмите клавиши...".to_string()
                        } else {
                            format_hotkey_binding(binding)
                        };
                        let font = if is_capturing {
                            font_semibold(12.0)
                        } else {
                            font_semibold(12.5)
                        };
                        let galley = ui
                            .painter()
                            .layout_no_wrap(label_text.clone(), font.clone(), TEXT_PRIMARY);
                        let btn_w = galley.size().x.max(76.0) + 22.0;
                        let (rect, resp) =
                            ui.allocate_exact_size(vec2(btn_w, 32.0), Sense::click());

                        let (fill, border, fg) = if is_capturing {
                            (ACCENT_NV_SURFACE, ACCENT_NV, ACCENT_NV)
                        } else if reg_err.is_some() {
                            (
                                if resp.hovered() { BG_HOVER } else { ACCENT_WARN_SURFACE },
                                ACCENT_WARN,
                                TEXT_PRIMARY,
                            )
                        } else if resp.hovered() {
                            (BG_HOVER, BORDER_HOVER, TEXT_PRIMARY)
                        } else {
                            (BG_WELL, BORDER_SUBTLE, TEXT_PRIMARY)
                        };

                        ui.painter().rect_filled(rect, SMALL_RADIUS, fill);
                        ui.painter().rect_stroke(
                            rect,
                            SMALL_RADIUS,
                            Stroke::new(1.0, border),
                            StrokeKind::Inside,
                        );
                        ui.painter()
                            .text(rect.center(), Align2::CENTER_CENTER, label_text, font, fg);

                        let tip = if is_capturing {
                            "Нажмите новое сочетание или Esc для отмены"
                        } else {
                            "Нажмите, чтобы назначить другое сочетание"
                        };
                        if resp
                            .on_hover_cursor(egui::CursorIcon::PointingHand)
                            .on_hover_text(tip)
                            .clicked()
                        {
                            if is_capturing {
                                self.rebinding_action = None;
                                actions.push(SettingsAction::CancelHotkeyCapture);
                            } else {
                                self.rebinding_action = Some(action);
                                actions.push(SettingsAction::StartHotkeyCapture(action));
                            }
                        }

                        // Subtle warning indicator ONLY when the shortcut is genuinely occupied.
                        if let Some(err_txt) = reg_err {
                            let (dot_r, dot_resp) =
                                ui.allocate_exact_size(vec2(12.0, 12.0), Sense::hover());
                            ui.painter()
                                .circle_filled(dot_r.center(), 4.2, ACCENT_WARN);
                            dot_resp.on_hover_text(format!(
                                "Сочетание занято другой программой ({err_txt})"
                            ));
                        }
                    });
                });
            }
        });
    }

    fn render_files_section(
        &mut self,
        ui: &mut Ui,
        config: &mut Config,
        commit_save: &mut bool,
        actions: &mut Vec<SettingsAction>,
    ) {
        settings_card(ui, "Хранилище и запуск", |ui| {
            setting_stacked_row(ui, "Папка сохранения", |ui| {
                let path_w = (ui.available_width() - 122.0).max(120.0);
                egui::Frame::new()
                    .fill(BG_WELL)
                    .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                    .corner_radius(CornerRadius::same(SMALL_RADIUS as u8))
                    .inner_margin(egui::Margin::symmetric(10, 6))
                    .show(ui, |ui| {
                        let resp = ui.add(
                            egui::TextEdit::singleline(&mut self.output_dir_edit)
                                .frame(egui::Frame::NONE)
                                .desired_width(path_w),
                        );
                        if resp.changed() {
                            config.output_dir = self.output_dir_edit.clone().into();
                        }
                        if resp.lost_focus() {
                            *commit_save = true;
                        }
                    });

                if nv_button(ui, "Выбрать", None, false, false)
                    .on_hover_text("Выбрать папку через диалог Windows")
                    .clicked()
                {
                    actions.push(SettingsAction::BrowseOutputDir);
                }
                if nv_icon_button(ui, Icon::Folder, TEXT_SECONDARY, "Открыть в проводнике")
                    .clicked()
                {
                    actions.push(SettingsAction::OpenOutputDir);
                }
            });

            row_sep(ui);

            setting_row(ui, "Сортировать по папкам игр", None, |ui| {
                if nv_toggle(ui, &mut config.sort_by_game_folder).changed() {
                    *commit_save = true;
                }
            });

            row_sep(ui);

            setting_row(ui, "Запускать вместе с Windows", None, |ui| {
                let prev = config.autostart;
                if nv_toggle(ui, &mut config.autostart).changed() && config.autostart != prev {
                    actions.push(SettingsAction::ToggleAutostart(config.autostart));
                    *commit_save = true;
                }
            });
        });

        ui.add_space(12.0);

        settings_card(ui, "Отображение поверх игр", |ui| {
            ui.label(secondary_text(
                "ShadowRS работает как внешний оверлей без внедрения в процесс игры и отображается поверх оконных игр и режима «Без рамки».",
            ));
        });
    }

    fn render_log_section(&mut self, ui: &mut Ui) {
        settings_card(ui, "Последние события", |ui| {
            let entries = logging::recent_entries(30);
            egui::Frame::new()
                .fill(BG_WELL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(SMALL_RADIUS as u8))
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    if entries.is_empty() {
                        ui.label(muted_text("Записей в журнале пока нет"));
                    } else {
                        for entry in entries.iter().rev() {
                            let color = match entry.level {
                                logging::LogLevel::Error => ACCENT_REC,
                                logging::LogLevel::Warn => ACCENT_WARN,
                                logging::LogLevel::Info => TEXT_SECONDARY,
                                logging::LogLevel::Debug => TEXT_MUTED,
                            };
                            ui.label(
                                RichText::new(entry.format_line())
                                    .monospace()
                                    .size(10.5)
                                    .color(color),
                            );
                        }
                    }
                });
        });
    }
}

fn render_duration_slider(ui: &mut Ui, config: &mut Config, commit_save: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(body_text("Длительность"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(
                RichText::new(format_duration_ru(config.replay_duration_secs))
                    .font(font_semibold(16.0))
                    .color(ACCENT_NV),
            );
        });
    });
    ui.add_space(6.0);
    let w = ui.available_width();
    let resp = nv_slider_u32(
        ui,
        &mut config.replay_duration_secs,
        MIN_REPLAY_SECS..=MAX_REPLAY_SECS,
        5,
        w,
    );
    if resp.drag_stopped() || (resp.clicked() && !resp.dragged()) {
        *commit_save = true;
    }
    ui.horizontal(|ui| {
        ui.label(muted_text("15 с"));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.label(muted_text("20 мин"));
        });
    });
}

fn render_resolution_stepper_row(
    ui: &mut Ui,
    config: &mut Config,
    src_w: u32,
    src_h: u32,
    commit_save: &mut bool,
) {
    let options = RecordResolution::options_for_monitor(src_w, src_h);
    let cur_dims = config.record_resolution.resolve_dimensions(src_w, src_h);
    let cur_idx = options
        .iter()
        .position(|(_, d)| *d == cur_dims)
        .unwrap_or(options.len().saturating_sub(1));
    let label = format!("{}×{}", cur_dims.0, cur_dims.1);

    setting_row(ui, "Разрешение", None, |ui| {
        let can_dec = cur_idx > 0;
        let can_inc = cur_idx + 1 < options.len();
        let step = nv_stepper(ui, &label, can_dec, can_inc, 88.0);
        if step < 0 && can_dec {
            config.record_resolution = options[cur_idx - 1].0;
            *commit_save = true;
        } else if step > 0 && can_inc {
            config.record_resolution = options[cur_idx + 1].0;
            *commit_save = true;
        }
    });
}

fn render_fps_stepper_row(
    ui: &mut Ui,
    config: &mut Config,
    monitor_hz: Option<u32>,
    commit_save: &mut bool,
) {
    let steps = build_fps_stepper_options(monitor_hz);
    let cur_fps = config.fps;
    let can_dec = steps.iter().any(|&v| v < cur_fps);
    let can_inc = steps.iter().any(|&v| v > cur_fps);
    let label = format!("{cur_fps}");

    setting_row(ui, "Частота кадров", None, |ui| {
        let step = nv_stepper(ui, &label, can_dec, can_inc, 54.0);
        if step < 0 {
            if let Some(&prev) = steps.iter().rev().find(|&&v| v < cur_fps) {
                config.fps = prev;
                *commit_save = true;
            }
        } else if step > 0 {
            if let Some(&next) = steps.iter().find(|&&v| v > cur_fps) {
                config.fps = next;
                *commit_save = true;
            }
        }
    });
}

fn render_codec_selector(ui: &mut Ui, config: &mut Config, commit_save: &mut bool) {
    setting_row(ui, "Видеокодек", None, |ui| {
        if nv_segmented(
            ui,
            &mut config.codec,
            &[
                (VideoCodec::Av1, "AV1"),
                (VideoCodec::Hevc, "HEVC"),
                (VideoCodec::H264, "H.264"),
            ],
        ) {
            *commit_save = true;
        }
    });
    ui.add_space(6.0);
    ui.label(muted_text(config.codec.description()));
}

fn render_split_audio_apps_list(
    ui: &mut Ui,
    config: &mut Config,
    active_apps: &[ActiveAudioApp],
    commit_save: &mut bool,
) {
    if active_apps.is_empty() && config.split_audio_apps.is_empty() {
        egui::Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(1.0, BORDER_SUBTLE))
            .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
            .inner_margin(egui::Margin::same(16))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(secondary_text(
                    "Запустите игру, Discord или плеер — активные приложения появятся здесь автоматически.",
                ));
            });
        return;
    }

    for app in active_apps {
        let mut is_split = config.split_audio_apps.iter().any(|k| k == &app.exe_key);
        egui::Frame::new()
            .fill(BG_SURFACE)
            .stroke(Stroke::new(
                1.0,
                if is_split { ACCENT_NV } else { BORDER_SUBTLE },
            ))
            .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
            .inner_margin(egui::Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    let dot_col = if app.is_active && app.peak_level > 0.01 {
                        ACCENT_NV
                    } else if is_split {
                        TEXT_SECONDARY
                    } else {
                        TEXT_MUTED
                    };
                    let (dot_r, _) = ui.allocate_exact_size(vec2(10.0, 16.0), Sense::hover());
                    ui.painter().circle_filled(dot_r.center(), 3.5, dot_col);

                    ui.add_sized(
                        vec2(150.0, 20.0),
                        egui::Label::new(
                            RichText::new(&app.display_name)
                                .font(font_semibold(13.5))
                                .color(TEXT_PRIMARY),
                        )
                        .truncate(),
                    );

                    // Clean live peak level bar
                    let bar_w = (ui.available_width() - 56.0).max(36.0);
                    let (bar_r, _) = ui.allocate_exact_size(vec2(bar_w, 10.0), Sense::hover());
                    let cy = bar_r.center().y;
                    let tr = Rect::from_min_max(
                        pos2(bar_r.min.x, cy - 2.0),
                        pos2(bar_r.max.x, cy + 2.0),
                    );
                    ui.painter().rect_filled(tr, 2.0, BG_TRACK);
                    if app.peak_level > 0.005 {
                        let lvl = app.peak_level.clamp(0.0, 1.0);
                        let fl = Rect::from_min_max(
                            tr.min,
                            pos2(tr.min.x + tr.width() * lvl, tr.max.y),
                        );
                        ui.painter().rect_filled(
                            fl,
                            2.0,
                            if is_split { ACCENT_NV } else { TEXT_SECONDARY },
                        );
                    }

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if nv_toggle(ui, &mut is_split)
                            .on_hover_text(if is_split {
                                "Отдельная дорожка (выключите, чтобы вернуть в «Основной звук»)"
                            } else {
                                "В «Основном звуке» (включите для записи на отдельную дорожку)"
                            })
                            .changed()
                        {
                            if is_split {
                                if !config.split_audio_apps.iter().any(|k| k == &app.exe_key) {
                                    config.split_audio_apps.push(app.exe_key.clone());
                                }
                            } else {
                                config.split_audio_apps.retain(|k| k != &app.exe_key);
                            }
                            *commit_save = true;
                        }
                    });
                });
            });
        ui.add_space(6.0);
    }

    // Show saved split apps that are not currently running so the user can turn them off anytime.
    let offline_split: Vec<String> = config
        .split_audio_apps
        .iter()
        .filter(|k| !active_apps.iter().any(|a| &a.exe_key == *k))
        .cloned()
        .collect();
    if !offline_split.is_empty() {
        ui.add_space(8.0);
        ui.label(muted_text("Сохранённые (не запущены)"));
        ui.add_space(6.0);
        for exe in offline_split {
            let mut is_split = true;
            egui::Frame::new()
                .fill(BG_WELL)
                .stroke(Stroke::new(1.0, BORDER_SUBTLE))
                .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
                .inner_margin(egui::Margin::symmetric(14, 9))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(&exe)
                                .size(13.0)
                                .color(TEXT_SECONDARY),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if nv_toggle(ui, &mut is_split).changed() && !is_split {
                                config.split_audio_apps.retain(|k| k != &exe);
                                *commit_save = true;
                            }
                        });
                    });
                });
            ui.add_space(5.0);
        }
    }
}

pub fn format_duration_ru(secs: u32) -> String {
    if secs < 60 {
        format!("{secs} с")
    } else if secs.is_multiple_of(60) {
        format!("{} мин", secs / 60)
    } else {
        format!("{} м {} с", secs / 60, secs % 60)
    }
}

fn settings_card(ui: &mut Ui, title: &str, body: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .fill(BG_SURFACE)
        .stroke(Stroke::new(1.0, BORDER_SUBTLE))
        .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
        .inner_margin(egui::Margin::same(16))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(section_text(title));
            ui.add_space(12.0);
            body(ui);
        });
}

fn setting_stacked_row(ui: &mut Ui, label: &str, control: impl FnOnce(&mut Ui)) {
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        ui.label(body_text(label));
        ui.horizontal(|ui| {
            control(ui);
        });
    });
}

fn setting_row(ui: &mut Ui, label: &str, hint: Option<&str>, control: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.label(body_text(label));
            if let Some(h) = hint {
                ui.label(muted_text(h));
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            control(ui);
        });
    });
}

fn row_sep(ui: &mut Ui) {
    ui.add_space(10.0);
    hairline_divider(ui);
    ui.add_space(10.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{HotkeyConfig, MOD_NOREPEAT_FLAG};
    use crate::platform::win32::Win32Error;

    #[test]
    fn formats_hotkey_bindings_cleanly() {
        let def = HotkeyConfig::default();
        assert_eq!(format_hotkey_binding(def.toggle_overlay), "Alt+Z");
        assert_eq!(format_hotkey_binding(def.save_replay), "Alt+F10");
        assert_eq!(format_hotkey_binding(def.toggle_mic_mute), "Alt+M");

        let combo = HotkeyBinding::new(
            MOD_CONTROL_FLAG | MOD_SHIFT_FLAG | MOD_NOREPEAT_FLAG,
            0x78, // F9
        );
        assert_eq!(format_hotkey_binding(combo), "Ctrl+Shift+F9");
    }

    #[test]
    fn counts_hotkey_registration_conflicts() {
        let def = HotkeyConfig::default();
        let results = vec![
            HotkeyRegistrationResult {
                action: HotkeyAction::ToggleOverlay,
                binding: def.toggle_overlay,
                status: Err(Win32Error::custom("RegisterHotKey", "already registered")),
            },
            HotkeyRegistrationResult {
                action: HotkeyAction::ToggleMicMute,
                binding: def.toggle_mic_mute,
                status: Ok(()),
            },
        ];
        assert_eq!(hotkey_conflict_count(&results), 1);
    }

    #[test]
    fn headless_single_panel_settings_all_screens_render_cleanly() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        let mut state = SettingsState::new(&cfg);
        state.devices_loaded = true;

        let raw = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(448.0, 760.0))),
            ..Default::default()
        };

        // Top-level Settings menu
        let mut frame = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (sec, back) = state.render_menu(ui, &cfg, &[]);
                assert!(sec.is_none());
                assert!(!back);
            });
        });
        frame.textures_delta.clear();

        // All 5 subpages + ReplaySettings + AudioTracks
        for section in SettingsSection::ALL {
            let mut out = ctx.run_ui(raw.clone(), |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    let (_, back) = state.render_section(ui, section, &mut cfg, &[], &[]);
                    assert!(!back);
                });
            });
            out.textures_delta.clear();
        }

        let mut out_replay = ctx.run_ui(raw.clone(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (_, back, open_tracks) = state.render_replay_settings(ui, &mut cfg);
                assert!(!back && !open_tracks);
            });
        });
        out_replay.textures_delta.clear();

        let mut out_audio = ctx.run_ui(raw, |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                let (_, back) = state.render_audio_tracks_screen(ui, &mut cfg, &[]);
                assert!(!back);
            });
        });
        out_audio.textures_delta.clear();
    }
}
