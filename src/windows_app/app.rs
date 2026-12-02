use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use eframe::egui::emath::GuiRounding as _;
use eframe::egui::{
    self, Align, Color32, CornerRadius, Frame, Layout, RichText, TextureHandle, Vec2,
};
use fnmusic::{
    api::{self, Api, Credentials, Error, Session},
    library::{self, Collection, Kind, Listing, Page, Track},
    playback::{self, LyricLine, Queue, Repeat},
    recommendation,
    relay::Relay,
    storage::random_id,
};
use tokio::{runtime::Runtime, sync::Semaphore};

use super::{
    artwork, daily,
    desktop::{Command, Desktop},
    experience::{LyricFollow, SleepTimer},
    icons::{self, Icon},
    media::{Media, MediaEvent},
    mini_player,
    notifications::{Action as TipAction, Notifications},
    oauth::{Broker, Hooks},
    track_table::{Column, Table},
    updater,
    vault::{self, Accent, ColorMode, Preferences, TrackTransition, Vault},
    widgets,
};

pub(super) const ACCENT: Color32 = Color32::from_rgb(235, 54, 87);
const COVER_CAPACITY: usize = 240;
const SIDEBAR_BREAKPOINT: f32 = 980.0;
const SIDEBAR_WIDTH: f32 = 220.0;
const TRACK_ROW_HEIGHT: f32 = 56.0;
const TRACK_COVER_SIZE: f32 = 38.0;
const PANEL_BREAKPOINT: f32 = 1240.0;
const TITLE_BAR_HEIGHT: f32 = 48.0;
const HISTORY_LIMIT: usize = 40;

struct HistoryEntry {
    page: Page,
    listing: Listing,
    number: u32,
    scroll: f32,
    table: Table,
}

struct Connection {
    credentials: Credentials,
    session: Arc<Session>,
    queue_path: PathBuf,
    queue: Queue,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct FailedTrack {
    title: String,
    reason: String,
    attempts: u32,
}

struct PreparedNext {
    index: usize,
    track_id: String,
    mode: TrackTransition,
    address: String,
    media: Media,
}

struct FadingTrack {
    media: Media,
    address: String,
    duration_ms: u64,
}

enum Event {
    Daily(u64, recommendation::Day, api::Result<recommendation::Cache>),
    UpdateChecked(u64, std::result::Result<Option<updater::Release>, String>),
    UpdateProgress(u64, u64, u64),
    UpdateDownloaded(u64, std::result::Result<updater::Staged, String>),
    UpdateInstallerReady(u64, std::result::Result<(), String>),
    Connected(api::Result<Box<Connection>>),
    LoggedOut(api::Result<()>),
    Page(u64, u32, api::Result<Listing>),
    Lyrics(u64, api::Result<String>),
    Cover(u64, String, Option<(egui::ColorImage, Color32, Vec<u8>)>),
    Favorite(u64, String, bool, api::Result<()>),
    SidebarPlaylists(u64, api::Result<Listing>),
    SidebarPlaylistCovers(u64, String, Instant, api::Result<Vec<String>>),
    PlaylistUpdated(u64, Collection, api::Result<()>),
}

#[derive(Clone)]
struct Events {
    send: mpsc::Sender<Event>,
    ctx: egui::Context,
}

impl Events {
    fn send(&self, event: Event) {
        let _ = self.send.send(event);
        self.ctx.request_repaint();
    }
}

enum Cover {
    Ready(TextureHandle, u64, Color32, Vec<u8>),
    Pending,
    Missing(Instant),
}

enum SidebarPlaylistCover {
    Loading(Instant),
    Ready(Vec<String>),
    Retry(Instant),
}

#[derive(PartialEq, Eq)]
enum Panel {
    None,
    Queue,
    #[allow(dead_code)]
    Lyrics,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum PlaybackQuality {
    #[default]
    Auto,
    Standard,
    Lossless,
    HiRes,
}

impl PlaybackQuality {
    fn label(self) -> &'static str {
        match self {
            Self::Auto => "自动",
            Self::Standard => "标准",
            Self::Lossless => "无损",
            Self::HiRes => "Hi-Res",
        }
    }

    fn parameter(self) -> Option<&'static str> {
        match self {
            Self::Auto => None,
            Self::Standard => Some("standard"),
            Self::Lossless => Some("lossless"),
            Self::HiRes => Some("hires"),
        }
    }
}

#[derive(Clone, Copy)]
enum TrackAction {
    Queue,
    Next,
    Favorite(bool),
}

struct TrackDrag {
    session: u64,
    tracks: Vec<Track>,
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum UpdatePhase {
    #[default]
    Idle,
    Checking,
    Downloading,
    Installing,
}

struct UpdateUi {
    open: bool,
    phase: UpdatePhase,
    release: Option<updater::Release>,
    message: Option<String>,
    progress: (u64, u64),
    epoch: u64,
    cancel: Option<tokio_util::sync::CancellationToken>,
    automatic_due: Option<Instant>,
    startup_ack: Option<PathBuf>,
}

impl Default for UpdateUi {
    fn default() -> Self {
        Self {
            open: false,
            phase: UpdatePhase::Idle,
            release: None,
            message: None,
            progress: (0, 0),
            epoch: 0,
            cancel: None,
            automatic_due: Some(Instant::now() + Duration::from_secs(5)),
            startup_ack: std::env::var_os("FNMUSIC_UPDATE_ACK").map(PathBuf::from),
        }
    }
}

pub struct MusicApp {
    daily_cache: Option<recommendation::Cache>,
    daily_day: recommendation::Day,
    daily_path: Option<PathBuf>,
    daily_loading: bool,
    daily_error: Option<String>,
    daily_check_at: Instant,
    update: UpdateUi,
    desktop: Option<Desktop>,
    close_to_tray: bool,
    preferences: Preferences,
    last_system_theme: Option<egui::Theme>,
    appearance_open: bool,
    mini_player: mini_player::Window,
    failed_tracks: HashMap<String, FailedTrack>,
    failed_in_sequence: HashSet<String>,
    failures_open: bool,
    exiting: bool,
    window_title: String,
    runtime: Runtime,
    relay: Relay,
    api: Api,
    vault: Vault,
    browser: Broker,
    events: Events,
    receive: mpsc::Receiver<Event>,
    session: Option<Arc<Session>>,
    saved: Option<Credentials>,
    server_input: String,
    use_fn_connect: bool,
    auth_busy: bool,
    logging_out: bool,
    close_after_logout: bool,
    session_epoch: u64,
    page: Page,
    previous: Vec<HistoryEntry>,
    forward: Vec<HistoryEntry>,
    library_scroll: f32,
    restore_scroll: Option<f32>,
    listing: Listing,
    track_table: Table,
    page_number: u32,
    page_epoch: u64,
    loading: bool,
    page_error: Option<String>,
    notice: Option<String>,
    notifications: Notifications,
    search: String,
    search_due: Option<Instant>,
    search_focus: bool,
    sidebar_collapsed: bool,
    sidebar_playlists: Vec<Collection>,
    sidebar_playlist_covers: HashMap<String, SidebarPlaylistCover>,
    playlist_pending: HashSet<String>,
    panel: Panel,
    lyrics_detail: bool,
    detail_lyrics_enabled: bool,
    detail_record: super::motion::RecordRotation,
    spectrum_view: super::spectrum::SpectrumView,
    covers: HashMap<String, Cover>,
    cover_limit: Arc<Semaphore>,
    cover_clock: u64,
    favorite_pending: HashSet<String>,
    favorite_confirmed: HashMap<String, bool>,
    queue: Queue,
    queue_path: Option<PathBuf>,
    saved_at: Instant,
    dirty: bool,
    media: Option<Media>,
    media_address: Option<String>,
    prepared_next: Option<PreparedNext>,
    fading_track: Option<FadingTrack>,
    preload_failed: Option<(usize, String)>,
    media_open: bool,
    playing: bool,
    playback_quality: PlaybackQuality,
    position_hold: Instant,
    seek_preview: Option<u64>,
    volume_before_mute: f32,
    track_epoch: u64,
    lyrics: Vec<LyricLine>,
    lyrics_loading: bool,
    lyric_error: Option<String>,
    last_lyric: Option<usize>,
    detail_follow: LyricFollow,
    sidebar_follow: LyricFollow,
    sleep_timer: SleepTimer,
    locate_queue: bool,
}

impl MusicApp {
    pub fn install_desktop(&mut self, hwnd: windows::Win32::Foundation::HWND) {
        let (desktop, errors) = Desktop::new(hwnd, self.events.ctx.clone(), self.close_to_tray);
        desktop.set_mini_player(self.preferences.mini_player.visible);
        self.desktop = Some(desktop);
        if !errors.is_empty() {
            self.notifications.error(
                "系统集成暂时不可用",
                "部分托盘或媒体控制功能未能启动。",
                errors.join("；"),
                None,
            );
        }
    }

    fn set_close_preference(&mut self, enabled: bool) {
        self.preferences.close_to_tray = enabled;
        match self.vault.save_preferences(&self.preferences) {
            Ok(()) => self.close_to_tray = enabled,
            Err(_) => self.notifications.error(
                "设置保存失败",
                "关闭窗口的设置未能保存。",
                "关闭窗口的设置保存失败",
                None,
            ),
        }
    }

    fn accent(&self) -> Color32 {
        match self.preferences.accent {
            Accent::Red => ACCENT,
            Accent::Green => Color32::from_rgb(42, 133, 104),
            Accent::Blue => Color32::from_rgb(48, 119, 201),
        }
    }

    fn apply_appearance(&self, ctx: &egui::Context) {
        let use_dark = match self.preferences.color_mode {
            ColorMode::Light => false,
            ColorMode::Dark => true,
            ColorMode::System => ctx
                .system_theme()
                .is_some_and(|theme| theme == egui::Theme::Dark),
        };
        let mut visuals = if use_dark {
            egui::Visuals::dark()
        } else {
            egui::Visuals::light()
        };
        let accent = self.accent();
        visuals.hyperlink_color = if use_dark {
            accent
        } else {
            accent.lerp_to_gamma(Color32::BLACK, 0.18)
        };
        visuals.selection.bg_fill = accent.gamma_multiply(if use_dark { 0.28 } else { 0.14 });
        visuals.selection.stroke.color = visuals.text_color();
        visuals.widgets.active.bg_fill = accent.gamma_multiply(0.84);
        visuals.widgets.hovered.bg_stroke.color = accent.gamma_multiply(0.65);
        visuals.menu_corner_radius = CornerRadius::same(12);
        visuals.window_corner_radius = CornerRadius::same(16);
        super::motion::set_theme(ctx, visuals);
        ctx.style_mut(|style| {
            style
                .text_styles
                .insert(egui::TextStyle::Small, egui::FontId::proportional(12.0));
            // Keep scrolling understated: the default wide, opaque handle is
            // especially distracting in narrow queue and lyrics popovers.
            let scroll = &mut style.spacing.scroll;
            scroll.floating = true;
            scroll.bar_width = 6.0;
            scroll.floating_width = 3.0;
            scroll.floating_allocated_width = 0.0;
            scroll.handle_min_length = 30.0;
            scroll.foreground_color = false;
            scroll.dormant_background_opacity = 0.0;
            scroll.active_background_opacity = 0.0;
            scroll.interact_background_opacity = 0.16;
            scroll.dormant_handle_opacity = 0.0;
            scroll.active_handle_opacity = 0.38;
            scroll.interact_handle_opacity = 0.72;
        });
    }

    fn refresh_system_appearance(&mut self, ctx: &egui::Context) {
        if self.preferences.color_mode != ColorMode::System {
            return;
        }
        let system_theme = ctx.system_theme();
        if self.last_system_theme != system_theme {
            self.last_system_theme = system_theme;
            self.apply_appearance(ctx);
        }
    }

    fn save_appearance(&mut self, ctx: &egui::Context) {
        self.save_preferences();
        self.close_to_tray = self.preferences.close_to_tray;
        self.apply_appearance(ctx);
    }

    fn save_preferences(&mut self) {
        if self.vault.save_preferences(&self.preferences).is_err() {
            self.notifications.error(
                "外观设置保存失败",
                "请检查本地存储是否可写。",
                "外观设置保存失败",
                None,
            );
        }
    }

    fn appearance_window(&mut self, ctx: &egui::Context) {
        if !self.appearance_open {
            return;
        }
        if ctx.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
            self.appearance_open = false;
            return;
        }
        let mut close = false;
        egui::Window::new("外观")
            .id(egui::Id::new("appearance-settings"))
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .movable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .fixed_size(Vec2::new(536.0, 405.0))
            .frame(
                Frame::window(&ctx.style())
                    .corner_radius(18)
                    .inner_margin(22),
            )
            .show(ctx, |ui| {
                super::motion::popup(ui);
                ui.spacing_mut().item_spacing.y = 6.0;
                ui.horizontal(|ui| {
                    let badge = ui
                        .allocate_exact_size(Vec2::splat(38.0), egui::Sense::hover())
                        .0;
                    ui.painter().rect_filled(
                        badge,
                        12,
                        ui.visuals().hyperlink_color.gamma_multiply(0.09),
                    );
                    icons::glyph(
                        ui,
                        badge.center(),
                        Icon::Palette,
                        ui.visuals().hyperlink_color,
                    );
                    ui.add_space(5.0);
                    ui.vertical(|ui| {
                        ui.label(RichText::new("外观").size(20.0).strong());
                        ui.label(RichText::new("选择显示模式与主题色").size(12.0).weak());
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        close = icons::small(ui, Icon::WindowClose, "关闭外观设置（Esc）", false)
                            .clicked();
                    });
                });
                ui.add_space(14.0);
                ui.label(RichText::new("显示模式").size(13.0).strong());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let width = (ui.available_width() - 20.0) / 3.0;
                    for (mode, icon, label, dark) in [
                        (ColorMode::System, Icon::Monitor, "跟随系统", None),
                        (ColorMode::Light, Icon::Sun, "浅色", Some(false)),
                        (ColorMode::Dark, Icon::Moon, "深色", Some(true)),
                    ] {
                        if widgets::mode_card(
                            ui,
                            icon,
                            label,
                            dark,
                            self.preferences.color_mode == mode,
                            width,
                        )
                        .clicked()
                            && self.preferences.color_mode != mode
                        {
                            self.preferences.color_mode = mode;
                            self.save_appearance(ctx);
                        }
                    }
                });
                ui.add_space(14.0);
                ui.label(RichText::new("主题色").size(13.0).strong());
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let width = (ui.available_width() - 20.0) / 3.0;
                    for (accent, label, color) in [
                        (Accent::Red, "经典红", ACCENT),
                        (Accent::Green, "墨绿", Color32::from_rgb(42, 133, 104)),
                        (Accent::Blue, "海蓝", Color32::from_rgb(48, 119, 201)),
                    ] {
                        if widgets::accent_card(
                            ui,
                            label,
                            color,
                            self.preferences.accent == accent,
                            width,
                        )
                        .clicked()
                            && self.preferences.accent != accent
                        {
                            self.preferences.accent = accent;
                            self.save_appearance(ctx);
                        }
                    }
                });
                ui.add_space(14.0);
                Frame::new()
                    .fill(ui.visuals().faint_bg_color)
                    .corner_radius(12)
                    .inner_margin(egui::Margin::symmetric(6, 4))
                    .show(ui, |ui| {
                        if widgets::action(
                            ui,
                            Icon::Spectrum,
                            "歌词背景频谱",
                            Some("播放栏频谱开启时生效"),
                            widgets::Row::Toggle(self.preferences.spectrum_in_lyrics),
                        )
                        .clicked()
                        {
                            self.preferences.spectrum_in_lyrics =
                                !self.preferences.spectrum_in_lyrics;
                            self.save_preferences();
                        }
                    });
                ui.add_space(5.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        RichText::new("设置即时生效并自动保存")
                            .size(12.0)
                            .color(widgets::secondary_text(ui)),
                    );
                });
            });
        if close {
            self.appearance_open = false;
        }
    }

    fn check_updates(&mut self, manual: bool) {
        if self.update.phase != UpdatePhase::Idle {
            self.update.open |= manual;
            return;
        }
        self.update.automatic_due = None;
        self.update.epoch += 1;
        self.update.phase = UpdatePhase::Checking;
        self.update.open |= manual;
        self.update.message = None;
        let epoch = self.update.epoch;
        let events = self.events.clone();
        self.runtime.spawn(async move {
            events.send(Event::UpdateChecked(epoch, updater::check().await));
        });
    }

    fn download_update(&mut self) {
        let Some(release) = self.update.release.clone() else {
            return;
        };
        if self.update.phase != UpdatePhase::Idle {
            return;
        }
        self.update.epoch += 1;
        self.update.phase = UpdatePhase::Downloading;
        self.update.message = None;
        self.update.progress = (0, 0);
        let cancel = tokio_util::sync::CancellationToken::new();
        self.update.cancel = Some(cancel.clone());
        let epoch = self.update.epoch;
        let root = self.vault.updates();
        let events = self.events.clone();
        self.runtime.spawn(async move {
            let result = updater::download(release, root, cancel, |received, total| {
                events.send(Event::UpdateProgress(epoch, received, total));
            })
            .await;
            events.send(Event::UpdateDownloaded(epoch, result));
        });
    }

    fn update_window(&mut self, ctx: &egui::Context) {
        if !self.update.open {
            return;
        }
        let mut close = false;
        egui::Window::new("软件更新")
            .id(egui::Id::new("software-update"))
            .title_bar(false)
            .resizable(false)
            .collapsible(false)
            .movable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(480.0)
            .frame(
                Frame::window(&ctx.style())
                    .corner_radius(18)
                    .inner_margin(20),
            )
            .show(ctx, |ui| {
                super::motion::popup(ui);
                ui.horizontal(|ui| {
                    let rect = ui
                        .allocate_exact_size(Vec2::splat(36.0), egui::Sense::hover())
                        .0;
                    ui.painter().rect_filled(
                        rect,
                        11,
                        ui.visuals().hyperlink_color.gamma_multiply(0.08),
                    );
                    icons::glyph(
                        ui,
                        rect.center(),
                        Icon::Refresh,
                        ui.visuals().hyperlink_color,
                    );
                    ui.vertical(|ui| {
                        ui.label(RichText::new("软件更新").size(18.0).strong());
                        ui.label(
                            RichText::new(format!("当前版本 v{}", updater::VERSION))
                                .size(12.0)
                                .weak(),
                        );
                    });
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        close = ui
                            .add_enabled_ui(self.update.phase != UpdatePhase::Installing, |ui| {
                                icons::small(ui, Icon::WindowClose, "关闭更新窗口", false)
                            })
                            .inner
                            .clicked();
                    });
                });
                ui.add_space(14.0);
                if let Some(release) = self.update.release.clone() {
                    ui.label(
                        RichText::new(format!("发现新版本 v{}", release.version))
                            .size(16.0)
                            .strong(),
                    );
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .id_salt("update-notes")
                        .max_height(130.0)
                        .show(ui, |ui| {
                            ui.set_width((ui.available_width() - 10.0).max(0.0));
                            ui.add(egui::Label::new(&release.notes).wrap());
                        });
                    ui.add_space(8.0);
                    if ui.link("查看此版本的发布说明").clicked() {
                        ctx.open_url(egui::OpenUrl::new_tab(release.page));
                    }
                }
                if let Some(message) = &self.update.message {
                    ui.add_space(8.0);
                    ui.add(egui::Label::new(RichText::new(message).size(13.0)).wrap());
                }
                ui.add_space(12.0);
                match self.update.phase {
                    UpdatePhase::Checking => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("正在检查正式版本…");
                        });
                    }
                    UpdatePhase::Downloading => {
                        let (received, total) = self.update.progress;
                        let fraction = if total > 0 {
                            received as f32 / total as f32
                        } else {
                            0.0
                        };
                        ui.add(egui::ProgressBar::new(fraction).text(format!(
                            "下载中 · {:.1} MB / {:.1} MB",
                            received as f64 / 1048576.0,
                            total as f64 / 1048576.0
                        )));
                        if ui.button("取消下载").clicked() {
                            if let Some(cancel) = self.update.cancel.take() {
                                cancel.cancel();
                            }
                            self.update.epoch += 1;
                            self.update.phase = UpdatePhase::Idle;
                            self.update.message = Some("已取消下载".into());
                        }
                    }
                    UpdatePhase::Installing => {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("正在准备更新，应用即将重启…");
                        });
                    }
                    UpdatePhase::Idle => {
                        if self.update.release.is_some() {
                            ui.label(
                                RichText::new("确认后下载并重启，当前播放将暂停。")
                                    .size(12.0)
                                    .weak(),
                            );
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui
                                    .add(
                                        egui::Button::new(
                                            RichText::new("下载并重启更新").color(Color32::WHITE),
                                        )
                                        .fill(ui.visuals().hyperlink_color)
                                        .corner_radius(16)
                                        .min_size(Vec2::new(148.0, 34.0)),
                                    )
                                    .clicked()
                                {
                                    self.download_update();
                                }
                                if ui.button("稍后再说").clicked() {
                                    close = true;
                                }
                            });
                        } else if widgets::pill(ui, Icon::Refresh, "检查更新").clicked() {
                            self.check_updates(true);
                        }
                    }
                }
                ui.add_space(8.0);
                if ui.link("打开 GitHub 发布页面").clicked() {
                    ctx.open_url(egui::OpenUrl::new_tab(updater::RELEASES));
                }
                ui.separator();
                if widgets::action(
                    ui,
                    Icon::Refresh,
                    "启动时检查更新",
                    Some("仅检查正式版本，更新前会征求确认"),
                    widgets::Row::Toggle(self.preferences.auto_check_updates),
                )
                .clicked()
                {
                    self.preferences.auto_check_updates = !self.preferences.auto_check_updates;
                    if self.vault.save_preferences(&self.preferences).is_err() {
                        self.notifications.error(
                            "更新设置保存失败",
                            "请检查本地存储是否可写。",
                            "更新偏好保存失败",
                            None,
                        );
                    }
                    if self.preferences.auto_check_updates {
                        self.update.automatic_due = Some(Instant::now() + Duration::from_secs(2));
                    }
                }
            });
        if close {
            self.update.open = false;
        }
    }

    fn system_command(&mut self, command: Command, ctx: &egui::Context) {
        match command {
            Command::Show => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            }
            Command::Exit => {
                self.exiting = true;
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            Command::ClosePreference => self.set_close_preference(!self.close_to_tray),
            Command::MiniPlayer => {
                self.set_mini_player_visible(!self.preferences.mini_player.visible)
            }
            _ if self.session.is_none() => {}
            Command::Toggle => self.toggle_playing(),
            Command::Play if !self.playing => self.toggle_playing(),
            Command::Pause if self.playing => self.toggle_playing(),
            Command::Stop => {
                self.stop_media();
                self.seek(0);
            }
            Command::Previous => self.previous_track(),
            Command::Next => self.next_track(false),
            Command::Seek(position) => self.seek(position.min(self.duration())),
            _ => {}
        }
    }

    fn update_desktop(&mut self, ctx: &egui::Context) {
        if self.vault.activation.take() {
            self.system_command(Command::Show, ctx);
        }
        if let Some(desktop) = &self.desktop {
            for command in desktop.commands() {
                self.system_command(command, ctx);
            }
        }
        let title = self
            .queue
            .current()
            .map(|track| format!("{} · {} — 飞牛音乐", track.title, track.artist))
            .unwrap_or_else(|| "飞牛音乐 · FnMusic".into());
        if title != self.window_title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title.clone()));
            self.window_title = title;
        }
        let duration = self.duration();
        if self.desktop.is_some()
            && let Some(track) = self.queue.current()
        {
            let cover = track.cover.clone();
            self.cover(&cover);
        }
        let thumbnail =
            self.queue
                .current()
                .and_then(|track| match self.covers.get(&track.cover) {
                    Some(Cover::Ready(_, _, _, bytes)) if !bytes.is_empty() => {
                        Some(bytes.as_slice())
                    }
                    _ => None,
                });
        if let Some(desktop) = &mut self.desktop {
            desktop.sync(
                self.queue.current(),
                self.playing,
                self.queue.position_ms,
                duration,
                self.close_to_tray,
                thumbnail,
            );
        }
        // Also wakes a hidden idle window when another process signals activation.
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    fn set_mini_player_visible(&mut self, visible: bool) {
        self.preferences.mini_player.visible = visible;
        if !visible {
            self.mini_player = mini_player::Window::default();
        }
        if let Some(desktop) = &self.desktop {
            desktop.set_mini_player(visible);
        }
        self.save_preferences();
    }

    fn show_mini_player(&mut self, ctx: &egui::Context) {
        if !self.preferences.mini_player.visible || self.exiting {
            return;
        }
        if self.session.is_none() {
            self.mini_player = mini_player::Window::default();
            return;
        }
        let track = self.queue.current().cloned();
        let cover = track
            .as_ref()
            .and_then(|track| self.cover(&track.cover))
            .cloned();
        let cover_color = track
            .as_ref()
            .and_then(|track| match self.covers.get(&track.cover) {
                Some(Cover::Ready(_, _, color, _)) => Some(*color),
                _ => None,
            });
        let lyric = playback::active_lyric(&self.lyrics, self.queue.position_ms)
            .and_then(|index| self.lyrics.get(index))
            .map(|line| line.text.trim())
            .filter(|text| !text.is_empty());
        let (action, position) = self.mini_player.show(
            ctx,
            self.preferences.mini_player,
            mini_player::NowPlaying {
                track: track.as_ref(),
                cover: cover.as_ref(),
                cover_color,
                playing: self.playing,
                lyric,
            },
        );
        if let Some(position) = position {
            self.preferences.mini_player.position = Some(position);
            self.save_preferences();
        }
        if let Some(action) = action {
            match action {
                mini_player::Action::Previous => self.previous_track(),
                mini_player::Action::TogglePlayback => self.toggle_playing(),
                mini_player::Action::Next => self.next_track(false),
                mini_player::Action::OpenDetails => {
                    self.lyrics_detail = true;
                    self.last_lyric = None;
                    self.system_command(Command::Show, ctx);
                }
                mini_player::Action::ToggleLyrics => {
                    self.preferences.mini_player.show_lyrics =
                        !self.preferences.mini_player.show_lyrics;
                    self.save_preferences();
                }
                mini_player::Action::ToggleTopmost => {
                    self.preferences.mini_player.always_on_top =
                        !self.preferences.mini_player.always_on_top;
                    self.save_preferences();
                }
                mini_player::Action::Hide => self.set_mini_player_visible(false),
            }
            ctx.request_repaint();
        }
    }

    fn account_menu(&mut self, ui: &mut egui::Ui, compact: bool) {
        let name = self
            .saved
            .as_ref()
            .map(|a| a.username.as_str())
            .unwrap_or("账户");
        let initial = name.chars().next().unwrap_or('用');
        let name: String = name.chars().take(12).collect();
        let button = egui::Button::new("")
            .min_size(Vec2::new(ui.available_width(), 48.0))
            .corner_radius(12.0)
            .fill(ui.visuals().faint_bg_color);
        let response = egui::menu::menu_custom_button(ui, button, |ui| {
            super::motion::popup(ui);
            ui.set_width(248.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            if let Some(account) = &self.saved {
                ui.add_space(5.0);
                ui.label(RichText::new(&account.username).strong().size(16.0));
                ui.label(
                    RichText::new(account.base.origin().ascii_serialization())
                        .small()
                        .weak(),
                );
                ui.add_space(5.0);
            }
            ui.separator();
            let mode = match self.preferences.color_mode {
                ColorMode::System => "跟随系统",
                ColorMode::Light => "浅色",
                ColorMode::Dark => "深色",
            };
            let color = match self.preferences.accent {
                Accent::Red => "经典红",
                Accent::Green => "墨绿",
                Accent::Blue => "海蓝",
            };
            if widgets::action(
                ui,
                Icon::Palette,
                "外观与主题色…",
                Some(&format!("{mode} · {color}")),
                widgets::Row::Action,
            )
            .clicked()
            {
                ui.close_menu();
                self.appearance_open = true;
            }
            ui.separator();
            widgets::submenu(ui, Icon::Sparkles, "动画效果", |ui| {
                widgets::menu(ui, "动画效果");
                use super::vault::AnimationMode;
                for (mode, icon, label, description) in [
                    (
                        AnimationMode::On,
                        Icon::Sparkles,
                        "开启",
                        "显示完整的界面动效",
                    ),
                    (
                        AnimationMode::System,
                        Icon::Monitor,
                        "跟随系统",
                        "遵循 Windows 动画设置",
                    ),
                    (AnimationMode::Off, Icon::Power, "关闭", "界面变化立即生效"),
                ] {
                    if widgets::action(
                        ui,
                        icon,
                        label,
                        Some(description),
                        widgets::Row::Selected(self.preferences.animation_mode == mode),
                    )
                    .clicked()
                    {
                        self.preferences.animation_mode = mode;
                        self.save_appearance(ui.ctx());
                        super::motion::configure(ui.ctx(), mode);
                        ui.close_menu();
                    }
                }
            });
            widgets::submenu(ui, Icon::WindowClose, "关闭窗口时", |ui| {
                widgets::menu(ui, "关闭窗口时");
                if widgets::action(
                    ui,
                    Icon::Tray,
                    "留在托盘，继续播放",
                    Some("隐藏窗口，音乐继续播放"),
                    widgets::Row::Selected(self.close_to_tray),
                )
                .clicked()
                {
                    self.set_close_preference(true);
                    ui.close_menu();
                }
                if widgets::action(
                    ui,
                    Icon::Power,
                    "直接退出应用",
                    Some("关闭窗口时停止播放并退出"),
                    widgets::Row::Selected(!self.close_to_tray),
                )
                .clicked()
                {
                    self.set_close_preference(false);
                    ui.close_menu();
                }
            });
            if widgets::action(
                ui,
                Icon::Monitor,
                "桌面播放精灵",
                None,
                widgets::Row::Toggle(self.preferences.mini_player.visible),
            )
            .clicked()
            {
                self.set_mini_player_visible(!self.preferences.mini_player.visible);
                ui.close_menu();
            }
            self.sleep_menu(ui);
            ui.separator();
            let update_description = if self.update.phase == UpdatePhase::Checking {
                "正在检查新版本…".to_owned()
            } else if let Some(release) = &self.update.release {
                format!("发现新版本 v{}", release.version)
            } else {
                format!("当前版本 v{}", updater::VERSION)
            };
            if widgets::action(
                ui,
                Icon::Refresh,
                "检查更新…",
                Some(&update_description),
                widgets::Row::Action,
            )
            .clicked()
            {
                ui.close_menu();
                if self.update.release.is_some() {
                    self.update.open = true;
                } else {
                    self.check_updates(true);
                }
            }
            ui.separator();
            if widgets::action(
                ui,
                Icon::Logout,
                "退出登录",
                Some("退出当前 NAS 账号"),
                widgets::Row::Destructive,
            )
            .clicked()
            {
                ui.close_menu();
                self.disconnect(true);
            }
            if widgets::action(
                ui,
                Icon::Power,
                "退出飞牛音乐",
                Some("停止播放并关闭应用"),
                widgets::Row::Action,
            )
            .clicked()
            {
                ui.close_menu();
                self.system_command(Command::Exit, ui.ctx());
            }
        })
        .response
        .on_hover_text("账户与应用设置");
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "账户与应用设置")
        });
        let rect = response.rect;
        let center = egui::pos2(
            if compact {
                rect.center().x
            } else {
                rect.left() + 27.0
            },
            rect.center().y,
        );
        let accent = ui.visuals().hyperlink_color;
        ui.painter()
            .circle_filled(center, 16.0, accent.gamma_multiply(0.14));
        ui.painter().text(
            center,
            egui::Align2::CENTER_CENTER,
            initial,
            egui::FontId::proportional(14.0),
            accent,
        );
        if !compact {
            let mut job = egui::text::LayoutJob::simple_singleline(
                name,
                egui::FontId::proportional(14.0),
                ui.visuals().text_color(),
            );
            job.wrap.max_width = (rect.width() - 63.0).max(0.0);
            job.wrap.max_rows = 1;
            let galley = ui.painter().layout_job(job);
            ui.painter().galley(
                egui::pos2(rect.left() + 53.0, center.y - galley.size().y * 0.5),
                galley,
                ui.visuals().text_color(),
            );
            let point = egui::pos2(rect.right() - 13.0, center.y);
            ui.painter().line_segment(
                [point + Vec2::new(-3.0, 1.5), point + Vec2::new(0.0, -1.5)],
                (1.2, ui.visuals().weak_text_color()),
            );
            ui.painter().line_segment(
                [point + Vec2::new(0.0, -1.5), point + Vec2::new(3.0, 1.5)],
                (1.2, ui.visuals().weak_text_color()),
            );
        }
    }

    fn library_action(&self, ui: &mut egui::Ui, icon: Icon, label: &str) -> egui::Response {
        let primary = icon == Icon::Play;
        let size = Vec2::new(if primary { 116.0 } else { 138.0 }, 36.0);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        response.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, true, label));
        let accent = ui.visuals().hyperlink_color;
        let fill = if !primary {
            let state = ui.style().interact(&response);
            state.weak_bg_fill
        } else if response.is_pointer_button_down_on() {
            accent.gamma_multiply(0.74)
        } else if response.hovered() {
            accent.gamma_multiply(1.10)
        } else {
            accent
        };
        let text_color = if primary {
            Color32::WHITE
        } else {
            ui.visuals().text_color()
        };
        ui.painter().rect_filled(rect, 10.0, fill);
        icons::glyph(
            ui,
            egui::pos2(rect.left() + 17.0, rect.center().y),
            icon,
            text_color,
        );
        ui.painter().text(
            egui::pos2(rect.left() + 30.0, rect.center().y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(14.0),
            text_color,
        );
        response.on_hover_text(label)
    }

    #[cfg(test)]
    pub fn new(ctx: egui::Context) -> api::Result<Self> {
        Self::with_vault(ctx, Vault::open()?)
    }

    pub fn with_vault(ctx: egui::Context, vault: Vault) -> api::Result<Self> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|_| Error::Invalid("无法启动后台任务".into()))?;
        let relay =
            Relay::start(&runtime).map_err(|_| Error::Invalid("无法启动本地播放服务".into()))?;
        let browser = Broker::start(vault.profiles())?;
        let (send, receive) = mpsc::channel();
        let now = Instant::now();
        let preferences = vault.preferences();
        let mut app = Self {
            daily_cache: None,
            daily_day: daily::today(),
            daily_path: None,
            daily_loading: false,
            daily_error: None,
            daily_check_at: now,
            update: UpdateUi::default(),
            desktop: None,
            close_to_tray: preferences.close_to_tray,
            preferences: preferences.clone(),
            last_system_theme: None,
            appearance_open: false,
            mini_player: mini_player::Window::default(),
            failed_tracks: HashMap::new(),
            failed_in_sequence: HashSet::new(),
            failures_open: false,
            exiting: false,
            window_title: String::new(),
            runtime,
            relay,
            api: Api::new()?,
            vault,
            browser,
            events: Events { send, ctx },
            receive,
            session: None,
            saved: None,
            server_input: String::new(),
            use_fn_connect: false,
            auth_busy: false,
            logging_out: false,
            close_after_logout: false,
            session_epoch: 0,
            page: Page::Home,
            previous: Vec::new(),
            forward: Vec::new(),
            library_scroll: 0.0,
            restore_scroll: None,
            listing: Listing::default(),
            track_table: Table::default(),
            page_number: 0,
            page_epoch: 0,
            loading: false,
            page_error: None,
            notice: None,
            notifications: Notifications::default(),
            search: String::new(),
            search_due: None,
            search_focus: false,
            sidebar_collapsed: false,
            sidebar_playlists: Vec::new(),
            sidebar_playlist_covers: HashMap::new(),
            playlist_pending: HashSet::new(),
            panel: Panel::None,
            lyrics_detail: false,
            detail_lyrics_enabled: true,
            detail_record: super::motion::RecordRotation::default(),
            spectrum_view: super::spectrum::SpectrumView::default(),
            covers: HashMap::new(),
            cover_limit: Arc::new(Semaphore::new(3)),
            cover_clock: 0,
            favorite_pending: HashSet::new(),
            favorite_confirmed: HashMap::new(),
            queue: Queue::default(),
            queue_path: None,
            saved_at: now,
            dirty: false,
            media: None,
            media_address: None,
            prepared_next: None,
            fading_track: None,
            preload_failed: None,
            media_open: false,
            playing: false,
            playback_quality: PlaybackQuality::Auto,
            position_hold: now,
            seek_preview: None,
            volume_before_mute: 0.8,
            track_epoch: 0,
            lyrics: Vec::new(),
            lyrics_loading: false,
            lyric_error: None,
            last_lyric: None,
            detail_follow: LyricFollow::default(),
            sidebar_follow: LyricFollow::default(),
            sleep_timer: SleepTimer::Off,
            locate_queue: false,
        };
        app.apply_appearance(&app.events.ctx);
        if let Some(message) = updater::take_error(&app.vault.updates()) {
            app.notifications.error(
                "更新未能完成",
                "可打开更新页面重新尝试。",
                message,
                Some(TipAction::OpenUpdates),
            );
            app.update.automatic_due = None;
        }
        let updates = app.vault.updates();
        app.runtime
            .spawn_blocking(move || updater::cleanup_old_stages(&updates));
        match app.vault.load() {
            Ok(Some(credentials)) => {
                app.use_fn_connect = credentials.fn_id.is_some();
                app.server_input = credentials
                    .fn_id
                    .clone()
                    .unwrap_or_else(|| credentials.base.to_string());
                app.saved = Some(credentials);
                app.connect(true);
            }
            Ok(None) => {}
            Err(error) => app.notifications.error(
                "无法恢复登录",
                "请重新登录以连接 NAS。",
                error.to_string(),
                Some(TipAction::Login),
            ),
        }
        Ok(app)
    }

    fn connect(&mut self, restore: bool) {
        if self.auth_busy {
            return;
        }
        let input = self.server_input.clone();
        let use_fn_connect = self.use_fn_connect;
        let api = self.api.clone();
        let vault = self.vault.clone();
        let browser = self.browser.clone();
        let events = self.events.clone();
        let saved = self.saved.clone();
        self.auth_busy = true;
        self.notice = None;
        self.runtime.spawn(async move {
            let result = async {
                let restored = if restore {
                    Some(vault.load()?.ok_or(Error::Expired)?)
                } else {
                    None
                };
                let fn_id = if let Some(credentials) = &restored {
                    credentials.fn_id.clone()
                } else if use_fn_connect {
                    Some(fnmusic::fn_connect::parse_id(&input)?)
                } else {
                    fnmusic::fn_connect::id_from_link(&input).transpose()?
                };
                let (api, base, authorization) = if let Some(id) = fn_id.as_deref() {
                    let (api, base, authorization) = api.resolve_fn_connect(id).await?;
                    (api, base, Some(authorization))
                } else {
                    let base = match &restored {
                        Some(credentials) => credentials.base.clone(),
                        None => api::normalize_base(&input)?,
                    };
                    let api = api.with_nas_certificate_compatibility(&base)?;
                    (api, base, None)
                };
                let credentials = if let Some(mut credentials) = restored {
                    // Persist a newly resolved relay before validation, since
                    // validation may renew and save a newer token itself.
                    if credentials.base != base {
                        credentials.base = base;
                        vault.save(&credentials)?;
                    }
                    credentials
                } else {
                    let request = match authorization {
                        Some(request) => request,
                        None => api.authorization(&base).await?,
                    };
                    let same = saved.as_ref().filter(|old| match (&old.fn_id, &fn_id) {
                        (Some(old), Some(new)) => old == new,
                        (None, None) => old.base == base,
                        _ => false,
                    });
                    let profile = same
                        .map(|old| old.profile.clone())
                        .unwrap_or_else(random_id);
                    let device = same
                        .map(|old| old.device_id.clone())
                        .unwrap_or_else(random_id);
                    let attempt = async {
                        let code = browser.authorize(request, profile.clone(), false).await?;
                        let credentials = api.exchange(base, device, profile.clone(), code).await?;
                        vault.save(&credentials)?;
                        Ok::<_, Error>(credentials)
                    }
                    .await;
                    match &attempt {
                        Ok(_) => {
                            if let Some(old) = saved.as_ref().filter(|old| old.profile != profile) {
                                let _ = browser.clear(old.profile.clone()).await;
                            }
                        }
                        Err(_) if same.is_none() => {
                            let _ = browser.clear(profile).await;
                        }
                        Err(_) => {}
                    }
                    attempt?
                };
                let session = Arc::new(Session::new(
                    api,
                    credentials.clone(),
                    Box::new(Hooks {
                        browser,
                        vault: vault.clone(),
                    }),
                ));
                if restore {
                    session.validate().await?;
                }
                let queue_path = vault.queue_file(&credentials);
                let queue = vault::read_queue(&queue_path);
                Ok(Box::new(Connection {
                    credentials,
                    session,
                    queue_path,
                    queue,
                }))
            }
            .await;
            events.send(Event::Connected(result));
        });
    }

    fn disconnect(&mut self, explicit: bool) {
        self.failed_tracks.clear();
        self.failed_in_sequence.clear();
        self.failures_open = false;
        self.notifications.clear();
        self.persist();
        self.daily_cache = None;
        self.daily_path = None;
        self.daily_loading = false;
        self.daily_error = None;
        let session = self.session.take();
        self.stop_media();
        self.session_epoch += 1;
        self.page_epoch += 1;
        self.track_epoch += 1;
        self.previous.clear();
        self.forward.clear();
        self.search.clear();
        self.search_due = None;
        self.search_focus = false;
        self.sidebar_playlists.clear();
        self.sidebar_playlist_covers.clear();
        self.playlist_pending.clear();
        self.panel = Panel::None;
        self.lyrics_detail = false;
        self.listing = Listing::default();
        self.track_table = Table::default();
        self.covers.clear();
        self.sleep_timer = SleepTimer::Off;
        self.detail_follow.resume();
        self.sidebar_follow.resume();
        self.locate_queue = false;
        self.favorite_pending.clear();
        self.favorite_confirmed.clear();
        self.lyrics.clear();
        self.queue = Queue::default();
        self.volume_before_mute = self.queue.volume;
        self.queue_path = None;
        self.dirty = false;

        if explicit {
            self.auth_busy = true;
            self.logging_out = true;
            let saved = self.saved.clone();
            let vault = self.vault.clone();
            let browser = self.browser.clone();
            let events = self.events.clone();
            self.runtime.spawn(async move {
                let revoke = async {
                    if let Some(session) = session {
                        session.logout().await;
                    }
                };
                let clear = async {
                    if let Some(credentials) = saved {
                        return browser.clear(credentials.profile).await;
                    }
                    Ok(())
                };
                let (_, clear) = tokio::join!(revoke, clear);
                let local = vault.forget();
                events.send(Event::LoggedOut(local.and(clear)));
            });
        } else {
            self.notifications.error(
                "登录已过期",
                "请重新登录以继续使用音乐资料库。",
                Error::Expired.to_string(),
                Some(TipAction::Login),
            );
        }
    }

    fn open_page(&mut self, page: Page, remember: bool) {
        let changed = self.page != page;
        if page == Page::Daily
            && !changed
            && self
                .daily_cache
                .as_ref()
                .is_some_and(|cache| cache.current.tracks.is_empty())
        {
            self.daily_cache = None;
        }
        if remember && self.page != page {
            let entry = self.take_history_entry();
            if self.previous.len() == HISTORY_LIMIT {
                self.previous.remove(0);
            }
            self.previous.push(entry);
            self.forward.clear();
        }
        if changed {
            self.track_table = Table::default();
        }
        self.page = page;
        self.page_epoch += 1;
        self.listing = Listing::default();
        self.page_number = 0;
        self.library_scroll = 0.0;
        self.restore_scroll = None;
        self.load_page(1);
    }

    fn take_history_entry(&mut self) -> HistoryEntry {
        HistoryEntry {
            page: self.page.clone(),
            listing: std::mem::take(&mut self.listing),
            number: self.page_number,
            scroll: self.restore_scroll.unwrap_or(self.library_scroll),
            table: std::mem::take(&mut self.track_table),
        }
    }

    fn travel(&mut self, forward: bool) {
        let destination = if forward {
            self.forward.pop()
        } else {
            self.previous.pop()
        };
        let Some(destination) = destination else {
            return;
        };
        let current = self.take_history_entry();
        if forward {
            self.previous.push(current);
        } else {
            self.forward.push(current);
        }
        self.page = destination.page;
        self.search = match &self.page {
            Page::Search(query) => query.clone(),
            _ => String::new(),
        };
        self.search_due = None;
        self.page_epoch += 1;
        self.loading = false;
        self.page_error = None;
        self.page_number = destination.number;
        self.listing = destination.listing;
        self.track_table = destination.table;
        self.library_scroll = destination.scroll;
        self.restore_scroll = Some(destination.scroll);
        if self.page_number == 0 {
            self.load_page(1);
        }
    }

    fn load_page(&mut self, number: u32) {
        if self.page == Page::Daily {
            self.show_daily_listing();
            self.request_daily();
            return;
        }
        let Some(session) = self.session.clone() else {
            return;
        };
        self.loading = true;
        self.page_error = None;
        let page = self.page.clone();
        let epoch = self.page_epoch;
        let events = self.events.clone();
        self.runtime.spawn(async move {
            let result = library::load(&session, &page, number).await;
            events.send(Event::Page(epoch, number, result));
        });
    }

    fn show_daily_listing(&mut self) {
        if self.page != Page::Daily {
            return;
        }
        self.listing = Listing::default();
        self.page_number = 0;
        self.loading = self.daily_loading;
        self.page_error = self.daily_error.clone();
        if let Some(cache) = self
            .daily_cache
            .as_ref()
            .filter(|cache| cache.current.day == self.daily_day)
        {
            self.listing.tracks = cache.current.tracks.clone();
            for track in &mut self.listing.tracks {
                if let Some(on) = self.favorite_confirmed.get(&track.id) {
                    track.favorite = *on;
                }
            }
            self.track_table.sort_tracks(&mut self.listing.tracks);
            self.track_table.retain(&self.listing.tracks);
            self.page_number = 1;
            self.loading = false;
        }
    }

    fn request_daily(&mut self) {
        if self.daily_loading
            || self
                .daily_cache
                .as_ref()
                .is_some_and(|cache| cache.current.day == self.daily_day)
        {
            return;
        }
        let (Some(session), Some(path)) = (self.session.clone(), self.daily_path.clone()) else {
            return;
        };
        self.daily_loading = true;
        self.daily_error = None;
        self.show_daily_listing();
        let epoch = self.session_epoch;
        let day = self.daily_day;
        let events = self.events.clone();
        self.runtime.spawn(async move {
            events.send(Event::Daily(
                epoch,
                day,
                daily::load(&session, &path, day).await,
            ));
        });
    }

    fn check_daily_date(&mut self, ctx: &egui::Context) {
        if self.session.is_none() {
            return;
        }
        if Instant::now() >= self.daily_check_at {
            self.daily_check_at = Instant::now() + Duration::from_secs(30);
            let day = daily::today();
            if self.daily_day != day {
                self.daily_day = day;
                self.daily_cache = None;
                self.daily_loading = false;
                self.daily_error = None;
                // Historical daily pages must not bring yesterday's list back.
                for entry in self
                    .previous
                    .iter_mut()
                    .chain(&mut self.forward)
                    .filter(|entry| entry.page == Page::Daily)
                {
                    entry.listing = Listing::default();
                    entry.number = 0;
                }
                self.show_daily_listing();
                self.request_daily();
            }
        }
        ctx.request_repaint_after(Duration::from_secs(30));
    }

    fn play_daily(&mut self) {
        if let Some(cache) = &self.daily_cache {
            if !cache.current.tracks.is_empty() {
                let mut tracks = cache.current.tracks.clone();
                for track in &mut tracks {
                    if let Some(on) = self.favorite_confirmed.get(&track.id) {
                        track.favorite = *on;
                    }
                }
                self.queue.replace(tracks, 0);
                self.track_changed(true);
            }
        }
    }

    fn request_lyrics(&mut self) {
        self.track_epoch += 1;
        self.lyrics.clear();
        self.lyric_error = None;
        self.last_lyric = None;
        self.detail_follow.resume();
        self.sidebar_follow.resume();
        self.lyrics_loading = false;
        let (Some(session), Some(track)) = (self.session.clone(), self.queue.current()) else {
            return;
        };
        let id = track.id.clone();
        let events = self.events.clone();
        let epoch = self.track_epoch;
        self.lyrics_loading = true;
        self.runtime.spawn(async move {
            events.send(Event::Lyrics(epoch, library::lyric(&session, &id).await));
        });
    }

    fn load_sidebar_playlists(&self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let events = self.events.clone();
        let epoch = self.session_epoch;
        self.runtime.spawn(async move {
            let mut all = Listing::default();
            let result = async {
                for number in 1..=40 {
                    let listing = library::load(&session, &Page::Playlists, number).await?;
                    all.append(listing);
                    if !all.has_more {
                        break;
                    }
                }
                Ok(all)
            }
            .await;
            events.send(Event::SidebarPlaylists(epoch, result));
        });
    }

    fn add_to_playlist(&mut self, playlist: Collection, tracks: &[Track]) {
        let Some(session) = self.session.clone() else {
            return;
        };
        if tracks.is_empty() || !self.playlist_pending.insert(playlist.id.clone()) {
            return;
        }
        let ids: Vec<_> = tracks.iter().map(|track| track.id.clone()).collect();
        let events = self.events.clone();
        let epoch = self.session_epoch;
        self.runtime.spawn(async move {
            let result = library::add_playlist_tracks(&session, &playlist.id, &ids).await;
            events.send(Event::PlaylistUpdated(epoch, playlist, result));
        });
    }

    fn favorite(&mut self, track: &Track) {
        self.set_tracks_favorite(std::slice::from_ref(track), !self.is_favorite(track));
    }

    fn is_favorite(&self, track: &Track) -> bool {
        self.favorite_confirmed
            .get(&track.id)
            .copied()
            .unwrap_or(track.favorite)
    }

    fn set_tracks_favorite(&mut self, tracks: &[Track], on: bool) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let mut ids = Vec::new();
        for track in tracks {
            if self.is_favorite(track) != on && self.favorite_pending.insert(track.id.clone()) {
                ids.push(track.id.clone());
            }
        }
        if ids.is_empty() {
            return;
        }
        let events = self.events.clone();
        let epoch = self.session_epoch;
        self.runtime.spawn(async move {
            for id in ids {
                let result = library::favorite(&session, &id, on).await;
                events.send(Event::Favorite(epoch, id, on, result));
            }
        });
    }

    fn cover(&mut self, id: &str) -> Option<&TextureHandle> {
        if id.is_empty() {
            return None;
        }
        self.cover_clock += 1;
        let now = Instant::now();
        let request = self
            .covers
            .get(id)
            .is_none_or(|cover| matches!(cover, Cover::Missing(until) if now >= *until));
        if request
            && let Some(session) = self.session.clone()
            && let Ok(permit) = self.cover_limit.clone().try_acquire_owned()
        {
            if self.covers.len() >= COVER_CAPACITY {
                let old = self
                    .covers
                    .iter()
                    .filter(|(_, cover)| !matches!(cover, Cover::Pending))
                    .min_by_key(|(_, cover)| match cover {
                        Cover::Ready(_, used, ..) => *used,
                        _ => 0,
                    })
                    .map(|(key, _)| key.clone());
                if let Some(old) = old {
                    self.covers.remove(&old);
                }
            }
            let id = id.to_owned();
            self.covers.insert(id.clone(), Cover::Pending);
            let events = self.events.clone();
            let epoch = self.session_epoch;
            self.runtime.spawn(async move {
                let cover = match session.cover(&id, "600").await {
                    Ok(data) => tokio::task::spawn_blocking(move || {
                        artwork::decode(&data).map(|image| {
                            let color = artwork::dominant_color(&image);
                            let thumbnail = artwork::system_thumbnail(&image);
                            (image, color, thumbnail)
                        })
                    })
                    .await
                    .ok()
                    .flatten(),
                    Err(_) => None,
                };
                drop(permit);
                events.send(Event::Cover(epoch, id, cover));
            });
        }
        match self.covers.get_mut(id) {
            Some(Cover::Ready(texture, used, ..)) => {
                *used = self.cover_clock;
                Some(texture)
            }
            _ => None,
        }
    }

    fn sidebar_playlist_image(
        &mut self,
        ui: &egui::Ui,
        playlist: &Collection,
    ) -> Option<TextureHandle> {
        // The playlist API can return a bare track GUID instead of a cover ID.
        if playlist.cover.contains('_') {
            let primary = self.cover(&playlist.cover).cloned();
            if primary.is_some()
                || !matches!(self.covers.get(&playlist.cover), Some(Cover::Missing(_)))
            {
                return primary;
            }
        }
        let now = Instant::now();
        match self.sidebar_playlist_covers.get(&playlist.id) {
            Some(SidebarPlaylistCover::Ready(ids)) => {
                for id in ids.clone() {
                    if id == playlist.cover && id.contains('_') {
                        continue;
                    }
                    if let Some(Cover::Missing(retry)) = self.covers.get(&id)
                        && *retry > now
                    {
                        ui.ctx().request_repaint_after(*retry - now);
                        continue;
                    }
                    return self.cover(&id).cloned();
                }
            }
            Some(SidebarPlaylistCover::Loading(_)) => {}
            Some(SidebarPlaylistCover::Retry(retry)) if *retry > now => {
                ui.ctx().request_repaint_after(*retry - now);
            }
            _ => {
                if let Some(session) = self.session.clone()
                    && let Ok(permit) = self.cover_limit.clone().try_acquire_owned()
                {
                    self.sidebar_playlist_covers
                        .insert(playlist.id.clone(), SidebarPlaylistCover::Loading(now));
                    let id = playlist.id.clone();
                    let events = self.events.clone();
                    let epoch = self.session_epoch;
                    self.runtime.spawn(async move {
                        let result = library::playlist_cover_candidates(&session, &id).await;
                        drop(permit);
                        events.send(Event::SidebarPlaylistCovers(epoch, id, now, result));
                    });
                }
            }
        }
        None
    }

    fn process_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.receive.try_recv() {
            match event {
                Event::UpdateChecked(epoch, result) if epoch == self.update.epoch => {
                    self.update.phase = UpdatePhase::Idle;
                    match result {
                        Ok(Some(release)) => {
                            self.update.release = Some(release);
                            self.update.open = true;
                            self.update.message = None;
                        }
                        Ok(None) => self.update.message = Some("当前已是最新正式版本".into()),
                        Err(error) => self.notifications.error(
                            "检查更新失败",
                            "请检查网络，稍后可以再次检查。",
                            error,
                            Some(TipAction::CheckUpdates),
                        ),
                    }
                }
                Event::UpdateProgress(epoch, received, total) if epoch == self.update.epoch => {
                    self.update.progress = (received, total);
                }
                Event::UpdateDownloaded(epoch, result) if epoch == self.update.epoch => {
                    self.update.cancel = None;
                    match result {
                        Ok(staged) => {
                            self.update.phase = UpdatePhase::Installing;
                            let root = self.vault.updates();
                            let events = self.events.clone();
                            self.runtime.spawn_blocking(move || {
                                events.send(Event::UpdateInstallerReady(
                                    epoch,
                                    updater::launch_installer(staged, root),
                                ));
                            });
                        }
                        Err(error) => {
                            self.update.phase = UpdatePhase::Idle;
                            self.notifications.error(
                                "更新下载失败",
                                "请检查网络后重新下载。",
                                error,
                                Some(TipAction::DownloadUpdate),
                            );
                        }
                    }
                }
                Event::UpdateInstallerReady(epoch, result) if epoch == self.update.epoch => {
                    match result {
                        Ok(()) => {
                            self.update_media();
                            self.persist();
                            self.stop_media();
                            self.exiting = true;
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        Err(error) => {
                            self.update.phase = UpdatePhase::Idle;
                            self.notifications.error(
                                "更新未能安装",
                                "可打开更新页面重新尝试。",
                                error,
                                Some(TipAction::OpenUpdates),
                            );
                        }
                    }
                }
                Event::Connected(result) => {
                    self.auth_busy = false;
                    match result {
                        Ok(connection) => {
                            self.notifications.clear();
                            let Connection {
                                credentials,
                                session,
                                queue_path,
                                queue,
                            } = *connection;
                            self.failed_tracks =
                                std::fs::read(self.vault.failed_tracks_file(&credentials))
                                    .ok()
                                    .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                                    .unwrap_or_default();
                            self.session_epoch += 1;
                            self.daily_cache = None;
                            self.daily_day = daily::today();
                            self.daily_path = Some(self.vault.daily_file(&credentials));
                            self.daily_loading = false;
                            self.daily_error = None;
                            self.use_fn_connect = credentials.fn_id.is_some();
                            self.server_input = credentials
                                .fn_id
                                .clone()
                                .unwrap_or_else(|| credentials.base.to_string());
                            self.saved = Some(credentials);
                            self.session = Some(session);
                            self.queue_path = Some(queue_path);
                            self.queue = queue;
                            if self.queue.volume > 0.0 {
                                self.volume_before_mute = self.queue.volume;
                            }
                            self.saved_at = Instant::now();
                            self.open_page(Page::Home, false);
                            self.load_sidebar_playlists();
                            self.request_daily();
                            self.request_lyrics();
                        }
                        Err(error) => self.notifications.error(
                            "连接 NAS 失败",
                            "请检查地址和网络后重新登录。",
                            error.to_string(),
                            Some(TipAction::Login),
                        ),
                    }
                }
                Event::LoggedOut(result) => {
                    self.auth_busy = false;
                    self.logging_out = false;
                    match result {
                        Ok(()) => {
                            self.saved = None;
                            self.notice = Some("已退出登录".into());
                        }
                        Err(error) => self.notifications.error(
                            "退出登录未能完成",
                            "本地会话或授权窗口的数据未能清除。",
                            error.to_string(),
                            None,
                        ),
                    }
                    if self.close_after_logout {
                        self.exiting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
                Event::Daily(epoch, day, result)
                    if epoch == self.session_epoch && day == self.daily_day =>
                {
                    self.daily_loading = false;
                    match result {
                        Ok(mut cache) => {
                            for track in &mut cache.current.tracks {
                                if let Some(on) = self.favorite_confirmed.get(&track.id) {
                                    track.favorite = *on;
                                }
                            }
                            if let Some(path) = &self.daily_path {
                                if daily::save(path, &cache).is_err() {
                                    self.notifications.error(
                                        "推荐缓存保存失败",
                                        "今日推荐可继续使用，缓存未能保存。",
                                        "今日推荐已生成，但无法保存本地缓存",
                                        None,
                                    );
                                }
                            }
                            self.daily_error = None;
                            self.daily_cache = Some(cache);
                        }
                        Err(err) => {
                            self.daily_error = Some(err.to_string());
                            self.notifications.error(
                                "每日推荐加载失败",
                                "请检查 NAS 连接后重试。",
                                err.to_string(),
                                Some(TipAction::Page(Page::Daily, 1)),
                            );
                        }
                    }
                    self.show_daily_listing();
                }
                Event::Page(epoch, number, result) if epoch == self.page_epoch => {
                    self.loading = false;
                    match result {
                        Ok(mut listing) => {
                            for track in &mut listing.tracks {
                                if let Some(&confirmed) = self.favorite_confirmed.get(&track.id) {
                                    track.favorite = confirmed;
                                } else {
                                    self.queue.set_favorite(&track.id, track.favorite);
                                }
                            }
                            if number == 1 {
                                self.listing = listing;
                            } else {
                                self.listing.append(listing);
                            }
                            self.page_number = number;
                            self.track_table.sort_tracks(&mut self.listing.tracks);
                            if number == 1 {
                                self.track_table.retain(&self.listing.tracks);
                            }
                        }
                        Err(error) => {
                            self.page_error = Some(error.to_string());
                            self.notifications.error(
                                "资料库加载失败",
                                "本次内容未能加载，请重试。",
                                error.to_string(),
                                Some(TipAction::Page(self.page.clone(), number)),
                            );
                        }
                    }
                }
                Event::Lyrics(epoch, result) if epoch == self.track_epoch => {
                    self.lyrics_loading = false;
                    match result {
                        Ok(text) => self.lyrics = playback::parse_lrc(&text),
                        Err(error) => {
                            self.lyric_error = Some(error.to_string());
                            self.notifications.error(
                                "歌词加载失败",
                                "暂时无法读取这首歌曲的歌词。",
                                error.to_string(),
                                Some(TipAction::Lyrics(self.track_epoch)),
                            );
                        }
                    }
                }
                Event::Cover(epoch, id, cover) if epoch == self.session_epoch => {
                    let cover = if let Some((image, color, thumbnail)) = cover {
                        Cover::Ready(
                            ctx.load_texture(&id, image, egui::TextureOptions::LINEAR),
                            self.cover_clock,
                            color,
                            thumbnail,
                        )
                    } else {
                        Cover::Missing(Instant::now() + Duration::from_secs(30))
                    };
                    self.covers.insert(id, cover);
                }
                Event::Favorite(epoch, id, on, result) if epoch == self.session_epoch => {
                    self.favorite_pending.remove(&id);
                    match result {
                        Ok(()) => {
                            self.favorite_confirmed.insert(id.clone(), on);
                            self.queue.set_favorite(&id, on);
                            if let Some(cache) = &mut self.daily_cache {
                                for track in cache
                                    .current
                                    .tracks
                                    .iter_mut()
                                    .filter(|track| track.id == id)
                                {
                                    track.favorite = on;
                                }
                                if let Some(path) = &self.daily_path {
                                    let _ = daily::save(path, cache);
                                }
                            }
                            self.dirty = true;
                            for entry in self.previous.iter_mut().chain(&mut self.forward) {
                                if entry.page == Page::Favorites {
                                    // Membership changes invalidate the server's pagination.
                                    entry.listing = Listing::default();
                                    entry.number = 0;
                                } else {
                                    for track in entry
                                        .listing
                                        .tracks
                                        .iter_mut()
                                        .filter(|track| track.id == id)
                                    {
                                        track.favorite = on;
                                    }
                                }
                            }
                            for track in self
                                .listing
                                .tracks
                                .iter_mut()
                                .filter(|track| track.id == id)
                            {
                                track.favorite = on;
                            }
                        }
                        Err(error) => self.notifications.error(
                            "收藏操作失败",
                            "歌曲收藏未能保存，请稍后重试。",
                            error.to_string(),
                            Some(TipAction::Favorite(self.session_epoch, id.clone(), on)),
                        ),
                    }
                    if self.page == Page::Favorites && self.favorite_pending.is_empty() {
                        self.open_page(Page::Favorites, false);
                    }
                }
                Event::SidebarPlaylists(epoch, Ok(listing)) if epoch == self.session_epoch => {
                    self.sidebar_playlists = listing.playlists;
                }
                Event::SidebarPlaylistCovers(epoch, id, requested, result)
                    if epoch == self.session_epoch
                        && matches!(
                            self.sidebar_playlist_covers.get(&id),
                            Some(SidebarPlaylistCover::Loading(started)) if *started == requested
                        ) =>
                {
                    let cover = match result {
                        Ok(ids) => SidebarPlaylistCover::Ready(ids),
                        Err(_) => {
                            SidebarPlaylistCover::Retry(Instant::now() + Duration::from_secs(30))
                        }
                    };
                    self.sidebar_playlist_covers.insert(id, cover);
                }
                Event::PlaylistUpdated(epoch, playlist, result) if epoch == self.session_epoch => {
                    self.playlist_pending.remove(&playlist.id);
                    match result {
                        Ok(()) => {
                            self.sidebar_playlist_covers.remove(&playlist.id);
                            let matches_playlist = |page: &Page| matches!(page, Page::Detail(item) if item.kind == Kind::Playlist && item.id == playlist.id);
                            for entry in self.previous.iter_mut().chain(&mut self.forward) {
                                if matches_playlist(&entry.page) {
                                    entry.listing = Listing::default();
                                    entry.number = 0;
                                }
                            }
                            if matches_playlist(&self.page) {
                                self.open_page(self.page.clone(), false);
                            }
                            self.notice = Some(format!("已添加到「{}」", playlist.title));
                        }
                        Err(error) => self.notifications.error(
                            "歌单添加失败",
                            "歌曲未能添加到歌单，请稍后重试。",
                            error.to_string(),
                            None,
                        ),
                    }
                }
                _ => {}
            }
        }
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.expired())
        {
            self.disconnect(false);
        }
    }

    fn play_track(&mut self, index: usize) {
        self.queue.replace(self.listing.tracks.clone(), index);
        self.track_changed(true);
    }

    fn track_changed(&mut self, playing: bool) {
        self.failed_in_sequence.clear();
        self.stop_media();
        self.request_lyrics();
        self.dirty = true;
        if playing {
            self.open_media();
        }
    }

    fn stop_media(&mut self) {
        self.relay.revoke();
        self.media = None;
        self.media_address = None;
        self.prepared_next = None;
        self.fading_track = None;
        self.preload_failed = None;
        self.media_open = false;
        self.playing = false;
        self.seek_preview = None;
    }

    fn open_media(&mut self) {
        let (Some(session), Some(track)) = (self.session.clone(), self.queue.current()) else {
            return;
        };
        let address = self.relay.issue(
            session,
            track.id.clone(),
            &track.format,
            self.playback_quality.parameter(),
        );
        match Media::open(&address, self.queue.volume) {
            Ok(media) => {
                media.set_spectrum_enabled(
                    self.preferences.show_spectrum
                        && (!self.lyrics_detail || self.preferences.spectrum_in_lyrics),
                );
                self.media = Some(media);
                self.media_address = Some(address);
                self.media_open = false;
                self.playing = true;
            }
            Err(error) => self.media_failed(&error.to_string()),
        }
    }

    fn media_failed(&mut self, reason: &str) {
        self.stop_media();
        let device = reason.contains("设备");
        self.notifications.error(
            if device {
                "音频设备暂时不可用"
            } else {
                "歌曲播放失败"
            },
            if device {
                "请检查耳机或系统默认输出设备。"
            } else {
                "暂时无法读取或播放这首歌曲，请重试。"
            },
            reason,
            self.queue
                .current()
                .map(|track| TipAction::Playback(track.id.clone())),
        );
    }

    fn on_track_error(&mut self, reason: &str) {
        let global = reason.contains("设备")
            || ["HTTP 401", "HTTP 403", "HTTP 429", "HTTP 5"]
                .iter()
                .any(|status| reason.contains(status))
            || reason.contains("连接音频服务失败");
        if global {
            self.media_failed(reason);
            return;
        }

        let Some(track) = self.queue.current() else {
            self.media_failed(reason);
            return;
        };
        let title = track.title.clone();
        let record = self
            .failed_tracks
            .entry(track.id.clone())
            .or_insert_with(|| FailedTrack {
                title: title.clone(),
                reason: String::new(),
                attempts: 0,
            });
        record.reason = reason.into();
        record.attempts = record.attempts.saturating_add(1);
        self.failed_in_sequence.insert(track.id.clone());
        self.save_failed_tracks();

        if self.preferences.skip_failed_tracks
            && self.playing
            && !matches!(self.sleep_timer, SleepTimer::EndOfTrack)
            && self.queue.skip_failed(&self.failed_in_sequence)
        {
            self.stop_media();
            self.request_lyrics();
            self.dirty = true;
            self.notifications
                .error("已跳过播放失败的歌曲", &title, reason, None);
            self.open_media();
        } else {
            self.media_failed(reason);
        }
    }

    fn save_failed_tracks(&mut self) {
        if let Some(credentials) = &self.saved {
            let result = serde_json::to_vec(&self.failed_tracks)
                .map_err(std::io::Error::other)
                .and_then(|bytes| {
                    fnmusic::storage::replace(&self.vault.failed_tracks_file(credentials), &bytes)
                });
            if let Err(error) = result {
                self.notifications.error(
                    "播放失败记录未保存",
                    "请检查本地存储。",
                    error.to_string(),
                    None,
                );
            }
        }
    }

    fn failures_window(&mut self, ctx: &egui::Context) {
        if !self.failures_open {
            return;
        }
        let mut clear = false;
        egui::Window::new("播放失败记录")
            .open(&mut self.failures_open)
            .default_width(440.0)
            .show(ctx, |ui| {
                if self.failed_tracks.is_empty() {
                    ui.label("暂无记录");
                    return;
                }
                clear = ui.button("清除记录").clicked();
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        let mut records: Vec<_> = self.failed_tracks.values().collect();
                        records.sort_by(|a, b| a.title.cmp(&b.title));
                        for record in records {
                            ui.collapsing(
                                format!("{} · {} 次", record.title, record.attempts),
                                |ui| {
                                    ui.add(
                                        egui::Label::new(&record.reason).wrap().selectable(true),
                                    );
                                },
                            );
                        }
                    });
            });
        if clear {
            self.failed_tracks.clear();
            self.save_failed_tracks();
        }
    }

    fn set_playback_quality(&mut self, quality: PlaybackQuality) {
        if self.playback_quality == quality {
            return;
        }
        self.playback_quality = quality;
        let was_playing = self.playing;
        if self.queue.current().is_some() {
            self.stop_media();
            if was_playing {
                self.open_media();
            }
        }
        self.dirty = true;
    }

    fn toggle_playing(&mut self) {
        if self.media.is_none() {
            self.open_media();
            return;
        }
        self.playing = !self.playing;
        if let Some(fading) = &self.fading_track {
            let _ = fading.media.set_playing(self.playing);
        }
        if self.media_open
            && let Some(media) = &self.media
            && let Err(error) = media.set_playing(self.playing)
        {
            self.media_failed(&error.to_string());
        }
    }

    fn previous_track(&mut self) {
        if self.queue.previous() {
            self.track_changed(self.playing);
        } else {
            self.seek(0);
        }
    }

    fn next_track(&mut self, natural: bool) {
        if self.queue.next(natural) {
            self.track_changed(self.playing || natural);
        } else if natural {
            self.stop_media();
            self.queue.position_ms = 0;
            if self.queue.clear_after_playback {
                self.request_lyrics();
            }
            self.dirty = true;
        }
    }

    fn pause_for_sleep(&mut self) {
        self.playing = false;
        self.cancel_preload();
        self.finish_fade();
        if let Some(media) = &self.media
            && self.media_open
            && media.set_playing(false).is_err()
        {
            self.stop_media();
        }
        self.dirty = true;
        self.notice = Some("睡眠定时已暂停播放".into());
    }

    fn locate_current(&mut self, ctx: &egui::Context) {
        self.lyrics_detail = false;
        self.panel = Panel::Queue;
        self.locate_queue = true;
        self.last_lyric = None;
        ctx.request_repaint();
    }

    fn sleep_status(&self) -> Option<String> {
        if let Some(remaining) = self.sleep_timer.remaining(Instant::now()) {
            Some(format!("{} 后暂停", clock(remaining.as_millis() as u64)))
        } else if matches!(self.sleep_timer, SleepTimer::EndOfTrack) {
            Some("本首结束后暂停".into())
        } else {
            None
        }
    }

    fn sleep_menu(&mut self, ui: &mut egui::Ui) {
        widgets::submenu(ui, Icon::Moon, "睡眠定时", |ui| {
            widgets::menu(ui, "暂停播放");
            let status = self
                .sleep_status()
                .unwrap_or_else(|| "选择暂停播放的时间".into());
            widgets::status(ui, Icon::Timer, "睡眠定时", &status);
            ui.add_enabled_ui(self.queue.current().is_some(), |ui| {
                let width = (ui.available_width() - 8.0) * 0.5;
                for row in [[15, 30], [60, 90]] {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for minutes in row {
                            if widgets::duration_tile(
                                ui,
                                minutes,
                                self.sleep_timer.preset() == Some(minutes),
                                width,
                            )
                            .clicked()
                            {
                                self.sleep_timer = SleepTimer::after(minutes);
                                ui.ctx().request_repaint();
                                ui.close_menu();
                            }
                        }
                    });
                    ui.add_space(3.0);
                }
                if widgets::action(
                    ui,
                    Icon::Music,
                    "本首结束后",
                    Some("当前歌曲播放完成时暂停"),
                    widgets::Row::Selected(matches!(self.sleep_timer, SleepTimer::EndOfTrack)),
                )
                .clicked()
                {
                    self.sleep_timer = SleepTimer::EndOfTrack;
                    ui.close_menu();
                }
            });
            ui.separator();
            if widgets::action(
                ui,
                Icon::Power,
                "关闭定时",
                None,
                widgets::Row::Selected(matches!(self.sleep_timer, SleepTimer::Off)),
            )
            .clicked()
            {
                self.sleep_timer = SleepTimer::Off;
                ui.close_menu();
            }
        });
    }

    fn playback_options(&mut self, ui: &mut egui::Ui) {
        widgets::menu(ui, "播放操作");
        if ui
            .add_enabled_ui(self.queue.current().is_some(), |ui| {
                widgets::action(
                    ui,
                    Icon::Locate,
                    "定位当前歌曲",
                    Some("在播放列表中显示"),
                    widgets::Row::Action,
                )
            })
            .inner
            .clicked()
        {
            self.locate_current(ui.ctx());
            ui.close_menu();
        }
        widgets::submenu(ui, Icon::Repeat, "循环播放", |ui| {
            if let Some(mode) = self.repeat_choices(ui) {
                self.set_repeat(mode);
                ui.close_menu();
            }
        });
        let enabled = self.queue.clear_after_playback;
        if widgets::action(
            ui,
            Icon::Trash,
            "播完列表后清空",
            Some("列表自然播放结束后清空"),
            widgets::Row::Toggle(enabled),
        )
        .clicked()
        {
            self.queue.clear_after_playback = !enabled;
            if self.queue.clear_after_playback {
                self.set_repeat(Repeat::Off);
            }
            self.dirty = true;
        }
        ui.separator();
        widgets::submenu(ui, Icon::Next, "曲目衔接", |ui| {
            widgets::menu(ui, "曲目衔接");
            for (mode, label) in [
                (TrackTransition::Off, "关闭"),
                (TrackTransition::Gapless, "无缝播放"),
                (TrackTransition::Crossfade, "交叉淡入淡出 · 5 秒"),
            ] {
                if widgets::action(
                    ui,
                    Icon::Music,
                    label,
                    None,
                    widgets::Row::Selected(self.preferences.track_transition == mode),
                )
                .clicked()
                {
                    self.preferences.track_transition = mode;
                    self.save_preferences();
                    ui.close_menu();
                }
            }
        });
        if widgets::action(
            ui,
            Icon::Next,
            "自动跳过播放失败的歌曲",
            None,
            widgets::Row::Toggle(self.preferences.skip_failed_tracks),
        )
        .clicked()
        {
            self.preferences.skip_failed_tracks = !self.preferences.skip_failed_tracks;
            self.failed_in_sequence.clear();
            self.save_preferences();
        }
        if widgets::action(ui, Icon::More, "播放失败记录", None, widgets::Row::Action).clicked()
        {
            self.failures_open = true;
            ui.close_menu();
        }
        self.sleep_menu(ui);
    }

    fn seek(&mut self, position: u64) {
        self.cancel_preload();
        self.finish_fade();
        self.queue.position_ms = position;
        self.dirty = true;
        if self.media_open
            && let Some(media) = &self.media
        {
            if media.seek(position).is_err() {
                self.notifications.error(
                    "暂时无法跳转",
                    "可以继续播放这首歌曲。",
                    "这首歌曲暂时无法跳转",
                    None,
                );
            }
            self.position_hold = Instant::now() + Duration::from_millis(450);
        }
    }

    fn duration(&self) -> u64 {
        self.media
            .as_ref()
            .and_then(Media::duration)
            .or_else(|| self.queue.current().map(|track| track.duration_ms))
            .unwrap_or_default()
    }

    fn update_media(&mut self) {
        if let Some(media) = &self.media {
            media.set_spectrum_enabled(
                self.preferences.show_spectrum
                    && (!self.lyrics_detail || self.preferences.spectrum_in_lyrics)
                    && !self
                        .events
                        .ctx
                        .input(|input| input.viewport().minimized.unwrap_or(false)),
            );
        }
        let sleep_expired = self.sleep_timer.poll(Instant::now());
        if sleep_expired {
            self.pause_for_sleep();
        }
        self.update_transition();
        while let Some(event) = self.media.as_ref().and_then(Media::event) {
            match event {
                MediaEvent::Opened => {
                    self.media_open = true;
                    if self.queue.position_ms > 0 {
                        self.seek(self.queue.position_ms);
                    }
                    if let Some(media) = &self.media
                        && let Err(error) = media.set_playing(self.playing)
                    {
                        self.media_failed(&error.to_string());
                    }
                }
                MediaEvent::Ended => {
                    if self.sleep_timer.track_ended() {
                        self.stop_media();
                        self.queue.position_ms = 0;
                        self.dirty = true;
                    } else if !sleep_expired && !self.promote_next(0) {
                        self.next_track(true);
                    }
                }
                MediaEvent::Failed(reason) => self.on_track_error(&reason),
                MediaEvent::SeekFailed => {
                    self.position_hold = Instant::now();
                    self.notifications.error(
                        "暂时无法跳转",
                        "可以继续播放这首歌曲。",
                        "这首歌曲暂时无法跳转",
                        None,
                    );
                }
            }
        }
        if self.media_open
            && self.seek_preview.is_none()
            && Instant::now() >= self.position_hold
            && let Some(position) = self.media.as_ref().and_then(Media::position)
        {
            self.dirty |= self.queue.position_ms != position;
            self.queue.position_ms = position;
        }
    }

    fn cancel_preload(&mut self) {
        if let Some(prepared) = self.prepared_next.take() {
            self.relay.release(&prepared.address);
        }
    }

    fn finish_fade(&mut self) {
        if let Some(old) = self.fading_track.take() {
            self.relay.release(&old.address);
            if let Some(media) = &self.media {
                media.set_gain(1.0);
            }
        }
    }

    fn update_transition(&mut self) {
        if let Some(fading) = &self.fading_track {
            if let Some(media) = &self.media {
                let t = (media.position().unwrap_or(0) as f32 / fading.duration_ms as f32)
                    .clamp(0.0, 1.0);
                let theta = t * std::f32::consts::FRAC_PI_2;
                media.set_gain(theta.sin());
                fading.media.set_gain(theta.cos());
                if t >= 1.0
                    || matches!(
                        fading.media.event(),
                        Some(MediaEvent::Ended | MediaEvent::Failed(_))
                    )
                {
                    self.finish_fade();
                } else if self.playing {
                    self.events
                        .ctx
                        .request_repaint_after(Duration::from_millis(16));
                }
            }
            return;
        }
        let mode = self.preferences.track_transition;
        let candidate = if mode != TrackTransition::Off
            && !matches!(self.sleep_timer, SleepTimer::EndOfTrack)
        {
            self.queue
                .next_candidate()
                .map(|(index, track)| (index, track.clone()))
        } else {
            None
        };
        if self.prepared_next.as_ref().is_some_and(|next| {
            next.mode != mode
                || candidate
                    .as_ref()
                    .is_none_or(|(index, track)| *index != next.index || track.id != next.track_id)
        }) {
            self.cancel_preload();
        }
        if let Some(next) = &self.prepared_next {
            while let Some(event) = next.media.event() {
                if matches!(event, MediaEvent::Failed(_) | MediaEvent::Ended) {
                    self.preload_failed = Some((next.index, next.track_id.clone()));
                    self.cancel_preload();
                    break;
                }
            }
        }
        let (Some((index, track)), Some(session), Some(media)) =
            (candidate, self.session.clone(), &self.media)
        else {
            return;
        };
        if !self.playing || !self.media_open || self.seek_preview.is_some() {
            return;
        }
        let duration = self.duration();
        let Some(position) = media.position() else {
            return;
        };
        let remaining = duration.saturating_sub(position);
        if duration > 0
            && remaining <= 12_000
            && self.prepared_next.is_none()
            && self
                .preload_failed
                .as_ref()
                .is_none_or(|(failed_index, id)| *failed_index != index || *id != track.id)
        {
            let address = self.relay.issue_additional(
                session,
                track.id.clone(),
                &track.format,
                self.playback_quality.parameter(),
            );
            match media.prepare(
                &address,
                self.queue.volume,
                mode == TrackTransition::Gapless,
            ) {
                Ok(next) => {
                    self.prepared_next = Some(PreparedNext {
                        index,
                        track_id: track.id.clone(),
                        mode,
                        address,
                        media: next,
                    })
                }
                Err(_) => {
                    self.relay.release(&address);
                    self.preload_failed = Some((index, track.id.clone()));
                }
            }
        }
        let fade = 5_000.min(duration / 2).min(if track.duration_ms > 0 {
            track.duration_ms / 2
        } else {
            5_000
        });
        if mode == TrackTransition::Crossfade
            && remaining <= fade
            && remaining >= 150
            && self
                .prepared_next
                .as_ref()
                .is_some_and(|next| next.media.ready())
        {
            self.promote_next(remaining);
        }
    }

    fn promote_next(&mut self, fade_ms: u64) -> bool {
        let Some(prepared) = &self.prepared_next else {
            return false;
        };
        if !prepared.media.ready() {
            // A slow or failed preload uses the regular next-track path.
            return false;
        }
        let next = self.prepared_next.take().unwrap();
        let old = self.media.replace(next.media);
        let old_address = self.media_address.replace(next.address);
        self.queue.select(next.index);
        self.request_lyrics();
        self.dirty = true;
        self.media_open = true;
        self.playing = true;
        self.preload_failed = None;
        self.position_hold = Instant::now();
        if let (Some(media), Some(address)) = (old, old_address) {
            if fade_ms > 0 {
                self.fading_track = Some(FadingTrack {
                    media,
                    address,
                    duration_ms: fade_ms,
                });
            } else {
                self.relay.release(&address);
            }
        }
        if let Some(media) = &self.media {
            media.set_gain(if fade_ms > 0 { 0.0 } else { 1.0 });
            media.activate();
        }
        true
    }

    fn persist(&mut self) {
        if self.dirty
            && let Some(path) = &self.queue_path
        {
            self.saved_at = Instant::now();
            if vault::save_queue(path, &self.queue).is_ok() {
                self.dirty = false;
            } else {
                self.notifications.error(
                    "播放记录保存失败",
                    "当前播放列表未能保存到本地。",
                    Error::Storage.to_string(),
                    None,
                );
            }
        }
    }

    fn search_now(&mut self) {
        self.search_due = None;
        let query = self.search.trim().to_owned();
        if query.is_empty() {
            if matches!(self.page, Page::Search(_)) {
                if self.previous.is_empty() {
                    self.open_page(Page::Home, false);
                } else {
                    self.travel(false);
                    self.forward.clear();
                }
            }
        } else {
            let page = Page::Search(query);
            if self.page != page {
                self.forward.clear();
                self.open_page(page, !matches!(self.page, Page::Search(_)));
            }
        }
    }

    fn login_view(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((ui.available_height() * 0.22).max(20.0));
                let (rect, _) = ui.allocate_exact_size(artwork::square(72.0), egui::Sense::hover());
                icons::app_logo(ui, rect);
                ui.add_space(16.0);
                ui.label(RichText::new("飞牛音乐").size(36.0).strong());
                ui.label(RichText::new("连接你的 NAS，播放自己的音乐资料库").weak());
                ui.add_space(25.0);
                ui.add_enabled_ui(!self.auth_busy, |ui| {
                    ui.horizontal(|ui| {
                        ui.add_space(((ui.available_width() - 340.0) * 0.5).max(0.0));
                        ui.spacing_mut().item_spacing.x = 8.0;
                        for (connect, label) in [(false, "IP / 域名"), (true, "FN Connect")] {
                            if widgets::connection_choice(
                                ui,
                                label,
                                self.use_fn_connect == connect,
                                166.0,
                            )
                            .clicked()
                            {
                                self.use_fn_connect = connect;
                                self.notice = None;
                            }
                        }
                    });
                    ui.add_space(14.0);
                    let field = ui.add(
                        egui::TextEdit::singleline(&mut self.server_input)
                            .hint_text(if self.use_fn_connect {
                                "FN ID 或 https://fnos.net/你的FNID"
                            } else {
                                "NAS 地址，支持 http:// 或 https://"
                            })
                            .desired_width(340.0),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new(if self.use_fn_connect {
                            "通过 HTTPS 中继连接，密码只在 NAS 官方页面输入"
                        } else {
                            "填写 NAS 地址，也可直接粘贴 FN Connect 链接"
                        })
                        .size(12.0)
                        .weak(),
                    );
                    ui.add_space(12.0);
                    let login = ui.add(
                        egui::Button::new(RichText::new("使用 NAS 账号登录").color(Color32::WHITE))
                            .fill(ui.visuals().hyperlink_color)
                            .min_size(Vec2::new(340.0, 36.0)),
                    );
                    if login.clicked()
                        || (field.lost_focus()
                            && ui.input(|input| input.key_pressed(egui::Key::Enter)))
                    {
                        self.connect(false);
                    }
                    if self.saved.is_some() {
                        ui.add_space(10.0);
                        ui.horizontal(|ui| {
                            // Center the pair within the login form.
                            ui.add_space((ui.available_width() - 260.0).max(0.0) * 0.5);
                            if ui.button("重试已保存的会话").clicked() {
                                self.connect(true);
                            }
                            if ui.button("清除会话").clicked() {
                                self.disconnect(true);
                            }
                        });
                    }
                });
                ui.add_space(14.0);
                if ui
                    .link(format!("v{} · 检查更新", updater::VERSION))
                    .clicked()
                {
                    self.check_updates(true);
                }
                if self.auth_busy {
                    ui.add_space(12.0);
                    ui.spinner();
                    ui.label("正在解析连接或等待 NAS 授权…");
                }
            });
        });
    }

    fn sidebar_width(&self, ctx: &egui::Context) -> f32 {
        let compact = self.sidebar_collapsed || ctx.screen_rect().width() < SIDEBAR_BREAKPOINT;
        let width = if compact { 64.0 } else { SIDEBAR_WIDTH };
        ctx.animate_value_with_time(
            egui::Id::new("sidebar-width"),
            width,
            ctx.style().animation_time,
        )
    }

    fn sidebar_background(ctx: &egui::Context) -> Color32 {
        super::motion::themed_color(
            ctx,
            Color32::from_rgb(244, 243, 245),
            Color32::from_rgb(31, 31, 36),
        )
    }

    fn detail_background(&self, ctx: &egui::Context) -> Color32 {
        let color = self
            .queue
            .current()
            .and_then(|track| self.covers.get(&track.cover))
            .and_then(|cover| match cover {
                Cover::Ready(_, _, color, _) => Some(*color),
                _ => None,
            })
            .unwrap_or_else(|| self.accent());
        let background = super::motion::themed_color(
            ctx,
            Color32::from_rgb(250, 249, 248).lerp_to_gamma(color, 0.08),
            Color32::from_rgb(21, 22, 25).lerp_to_gamma(color, 0.24),
        );
        super::motion::smooth_color(ctx, egui::Id::new("cover-background"), background)
    }

    fn sidebar(&mut self, ctx: &egui::Context, compact: bool) {
        let width = self.sidebar_width(ctx);
        // Delay expanded content until it fits; do not let text force the
        // animated panel beyond its requested width.
        let compact = compact || width < 190.0;
        let fill = Self::sidebar_background(ctx);
        egui::SidePanel::left("sidebar")
            .exact_width(width)
            .resizable(false)
            .frame(Frame::new().fill(fill).inner_margin(12))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                ui.add_space(6.0);
                if !compact {
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        ui.label(RichText::new("资料库").size(12.0).color(widgets::secondary_text(ui)));
                    });
                }
                ui.add_space(4.0);
                let highlight = ui.painter().add(egui::Shape::Noop);
                for (page, icon) in [
                    (Page::Home, Icon::Home),
                    (Page::Daily, Icon::Sparkles),
                    (Page::Tracks, Icon::Music),
                    (Page::Albums, Icon::Albums),
                    (Page::Artists, Icon::Artist),
                    (Page::Playlists, Icon::Playlist),
                    (Page::Favorites, Icon::Heart),
                ] {
                    let label = page.title();
                    let selected = self.page == page;
                    let response = icons::navigation(
                        ui,
                        icon,
                        label,
                        (!compact).then_some(label),
                        selected,
                        Vec2::new(ui.available_width(), if compact { 32.0 } else { 38.0 }),
                    );
                    if selected {
                        let origin = ui.min_rect().top();
                        let y = ctx.animate_value_with_time(
                            egui::Id::new("sidebar-selection-y"),
                            response.rect.top() - origin,
                            ctx.style().animation_time,
                        );
                        let rect = response
                            .rect
                            .translate(egui::vec2(0.0, origin + y - response.rect.top()))
                            .shrink(1.0);
                        ui.painter().set(
                            highlight,
                            egui::Shape::rect_filled(rect, 10.0, ui.visuals().selection.bg_fill),
                        );
                    }
                    if page == Page::Favorites
                        && let Some(payload) = track_drop(ui, &response, self.session_epoch)
                    {
                        self.set_tracks_favorite(&payload.tracks, true);
                    }
                    if response.clicked() && !selected {
                        self.search.clear();
                        self.search_due = None;
                        self.open_page(page, true);
                    }
                }
                if !compact && !self.sidebar_playlists.is_empty() && ui.available_height() > 120.0 {
                    ui.add_space(18.0);
                    ui.horizontal(|ui| {
                        ui.add_space(10.0);
                        ui.label(RichText::new("我的歌单").size(12.0).color(widgets::secondary_text(ui)));
                    });
                    ui.add_space(4.0);
                    egui::ScrollArea::vertical()
                        .id_salt("sidebar-playlists")
                        .max_height(ui.available_height() - 72.0)
                        .show_rows(ui, widgets::PLAYLIST_ROW_HEIGHT, self.sidebar_playlists.len(), |ui, rows| {
                            for index in rows {
                                let playlist = self.sidebar_playlists[index].clone();
                                let selected =
                                    matches!(&self.page, Page::Detail(item) if item == &playlist);
                                let (response, thumbnail) = widgets::playlist_row(ui, &playlist.title, selected);
                                if ui.is_rect_visible(thumbnail) {
                                    if let Some(texture) = self.sidebar_playlist_image(ui, &playlist) {
                                        let source = texture.size_vec2();
                                        let uv = egui::Rect::from_center_size(
                                            egui::pos2(0.5, 0.5),
                                            Vec2::splat(source.x.min(source.y)) / source,
                                        );
                                        egui::Image::new((texture.id(), thumbnail.size()))
                                            .uv(uv)
                                            .corner_radius(7)
                                            .paint_at(ui, thumbnail);
                                    } else {
                                        ui.painter().rect_filled(thumbnail, 7, ui.visuals().faint_bg_color);
                                        icons::glyph(ui, thumbnail.center(), Icon::Playlist, widgets::secondary_text(ui));
                                    }
                                }
                                if let Some(payload) = track_drop(ui, &response, self.session_epoch)
                                {
                                    self.add_to_playlist(playlist.clone(), &payload.tracks);
                                }
                                if response.clicked() && !selected {
                                    self.search.clear();
                                    self.search_due = None;
                                    self.open_page(Page::Detail(playlist), true);
                                }
                            }
                        });
                }
                ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
                    self.account_menu(ui, compact);
                    ui.add_space(8.0);
                });
            });
    }

    fn search_field(&mut self, ui: &mut egui::Ui, width: f32) {
        let id = egui::Id::new("library-search");
        let (rect, hit) = ui.allocate_exact_size(Vec2::new(width, 32.0), egui::Sense::click());
        let focused = ui.memory(|memory| memory.has_focus(id));
        let fill = super::motion::themed_color(
            ui.ctx(),
            Color32::from_rgb(230, 230, 235),
            Color32::from_rgb(42, 43, 49),
        );
        ui.painter().rect(
            rect,
            9.0,
            fill,
            egui::Stroke::new(
                if focused { 1.5_f32 } else { 1.0_f32 },
                if focused {
                    self.accent()
                } else {
                    Color32::TRANSPARENT
                },
            ),
            egui::StrokeKind::Inside,
        );
        icons::glyph(
            ui,
            egui::pos2(rect.left() + 16.0, rect.center().y),
            Icon::Search,
            if focused {
                self.accent()
            } else {
                ui.visuals().weak_text_color()
            },
        );
        let mut edit = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("library-search-field")
                .max_rect(egui::Rect::from_min_max(
                    egui::pos2(rect.left() + 30.0, rect.top()),
                    rect.max - egui::vec2(10.0, 0.0),
                ))
                .layout(Layout::left_to_right(Align::Center)),
        );
        let field = edit.add(
            egui::TextEdit::singleline(&mut self.search)
                .id(id)
                .frame(false)
                .desired_width((rect.width() - 40.0).max(18.0))
                .hint_text("搜索音乐"),
        );
        if hit.clicked() {
            field.request_focus();
        }
        if std::mem::take(&mut self.search_focus) {
            field.request_focus();
        }
        if field.changed() {
            self.search_due = Some(Instant::now() + Duration::from_millis(300));
            ui.ctx().request_repaint_after(Duration::from_millis(300));
        }
        if (field.has_focus() || field.lost_focus())
            && ui.input(|input| input.key_pressed(egui::Key::Enter))
        {
            self.search_now();
        }
    }

    fn daily_banner(&mut self, ui: &mut egui::Ui) -> bool {
        let (rect, _) =
            ui.allocate_exact_size(Vec2::new(ui.available_width(), 146.0), egui::Sense::hover());
        let accent = ui.visuals().hyperlink_color;
        ui.painter().rect(
            rect,
            18,
            accent.gamma_multiply(0.07),
            egui::Stroke::new(0.7_f32, accent.gamma_multiply(0.16)),
            egui::StrokeKind::Inside,
        );
        let calendar = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 60.0, rect.center().y),
            Vec2::splat(80.0),
        );
        ui.painter()
            .rect_filled(calendar, 17, accent.gamma_multiply(0.14));
        ui.painter().text(
            egui::pos2(calendar.center().x, calendar.top() + 19.0),
            egui::Align2::CENTER_CENTER,
            format!("{}月", self.daily_day.month),
            egui::FontId::proportional(13.0),
            accent,
        );
        ui.painter().text(
            egui::pos2(calendar.center().x, calendar.top() + 51.0),
            egui::Align2::CENTER_CENTER,
            self.daily_day.day.to_string(),
            egui::FontId::proportional(36.0),
            accent,
        );
        let left = calendar.right() + 22.0;
        let width = (rect.right() - left - 18.0).max(50.0);
        let description = if self.daily_loading {
            "正在为你挑选今天的音乐…".to_owned()
        } else if self.daily_error.is_some() {
            "暂时无法生成，打开每日推荐可重试".to_owned()
        } else if let Some(cache) = &self.daily_cache {
            if cache.current.tracks.is_empty() {
                "曲库里还没有可推荐的歌曲".to_owned()
            } else if cache.current.personalized {
                format!("参考你的收藏 · 今日精选 {} 首", cache.current.tracks.len())
            } else {
                format!(
                    "让熟悉的曲库带来新鲜感 · 今日 {} 首",
                    cache.current.tracks.len()
                )
            }
        } else {
            "每天更新，发现曲库里值得再听的好歌".to_owned()
        };
        for (value, y, size, color) in [
            (
                "每日推荐".to_owned(),
                rect.top() + 18.0,
                24.0,
                ui.visuals().text_color(),
            ),
            (
                description,
                rect.top() + 54.0,
                12.0,
                widgets::secondary_text(ui),
            ),
        ] {
            let mut job = egui::text::LayoutJob::simple_singleline(
                value,
                egui::FontId::proportional(size),
                color,
            );
            job.wrap.max_width = width;
            job.wrap.max_rows = 1;
            ui.painter().galley(
                egui::pos2(left, y).round_to_pixels(ui.ctx().pixels_per_point()),
                ui.painter().layout_job(job),
                color,
            );
        }
        let title_hit = ui.interact(
            egui::Rect::from_min_max(rect.min, egui::pos2(rect.right(), rect.top() + 84.0)),
            ui.id().with("daily-open"),
            egui::Sense::click(),
        );
        let mut open = title_hit
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked();
        let mut play = false;
        let ready = self
            .daily_cache
            .as_ref()
            .is_some_and(|cache| !cache.current.tracks.is_empty());
        let mut controls = ui.new_child(
            egui::UiBuilder::new()
                .id_salt("daily-actions")
                .max_rect(egui::Rect::from_min_max(
                    egui::pos2(left, rect.top() + 91.0),
                    egui::pos2(rect.right() - 18.0, rect.bottom() - 16.0),
                ))
                .layout(Layout::left_to_right(Align::Center)),
        );
        controls.add_enabled_ui(ready, |ui| {
            play = self.library_action(ui, Icon::Play, "立即播放").clicked();
        });
        controls.add_space(6.0);
        open |= widgets::pill(&mut controls, Icon::Forward, "查看推荐").clicked();
        if play {
            self.play_daily();
        }
        open
    }

    fn library_view(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(ctx.style().visuals.panel_fill)
                    .inner_margin(24),
            )
            .show(ctx, |ui| {
                ui.set_opacity(super::motion::reveal(
                    ctx,
                    egui::Id::new("library-reveal"),
                    egui::Id::new((self.page_epoch, self.lyrics_detail)),
                ));
                let mut open = None;
                let mut open_daily = false;
                let mut play = None;
                let mut load_more = false;
                let mut area = egui::ScrollArea::vertical().id_salt(("library", self.page_epoch));
                if self.page_number != 0
                    && let Some(offset) = self.restore_scroll.take()
                {
                    area = area.vertical_scroll_offset(offset);
                }
                let scroll = area.show(ui, |ui| {
                    let title = self.page.title().to_owned();
                    ui.label(RichText::new(title).size(34.0).strong());
                    let subtitle = match &self.page {
                        Page::Home => Some("来自 NAS 的音乐资料库".to_owned()),
                        Page::Daily => Some(format!(
                            "{} · 每天为你挑选，今日列表保持不变",
                            self.daily_day.label()
                        )),
                        Page::Detail(collection) => Some(collection.subtitle.clone()),
                        Page::Search(query) => Some(format!("“{query}”")),
                        _ => None,
                    };
                    if let Some(subtitle) = subtitle.filter(|text| !text.is_empty()) {
                        ui.label(
                            RichText::new(subtitle)
                                .size(13.0)
                                .color(widgets::secondary_text(ui)),
                        );
                    }
                    ui.add_space(14.0);

                    if self.page == Page::Home {
                        open_daily = self.daily_banner(ui);
                        ui.add_space(16.0);
                    } else if self.page == Page::Daily && !self.listing.tracks.is_empty() {
                        ui.horizontal(|ui| {
                            if self.library_action(ui, Icon::Play, "播放全部").clicked() {
                                play = Some(0);
                            }
                            if self
                                .library_action(ui, Icon::Queue, "加入播放列表")
                                .clicked()
                            {
                                for track in self.listing.tracks.clone() {
                                    self.add_to_queue(track, false);
                                }
                                self.notice = Some(format!(
                                    "已添加 {} 首到播放列表",
                                    self.listing.tracks.len()
                                ));
                            }
                        });
                        ui.add_space(14.0);
                    }

                    if let Page::Detail(collection) = self.page.clone() {
                        ui.horizontal(|ui| {
                            self.art(ui, &collection.cover, &collection.title, 84.0);
                            if !self.listing.tracks.is_empty()
                                && self.library_action(ui, Icon::Play, "播放全部").clicked()
                            {
                                play = Some(0);
                            }
                        });
                    }
                    for (heading, cards) in [
                        (
                            if self.page == Page::Home {
                                "最近添加"
                            } else {
                                "专辑"
                            },
                            self.listing.albums.clone(),
                        ),
                        ("艺人", self.listing.artists.clone()),
                        ("歌单", self.listing.playlists.clone()),
                    ] {
                        if !cards.is_empty() {
                            ui.add_space(6.0);
                            ui.label(RichText::new(heading).size(19.0).strong());
                            ui.add_space(8.0);
                            if let Some(card) = self.cards(ui, &cards) {
                                open = Some(card);
                            }
                        }
                    }
                    if !self.listing.tracks.is_empty() {
                        ui.add_space(8.0);
                        ui.label(RichText::new("歌曲").size(19.0).strong());
                        ui.add_space(4.0);
                        play = self.track_list(ui).or(play);
                    }
                    if self.loading {
                        ui.add_space(12.0);
                        ui.label(RichText::new("正在读取资料库…").small().weak());
                        self.loading_skeleton(ui);
                    } else if self.page_error.is_some() {
                        ui.add_space(12.0);
                        ui.label(RichText::new("内容暂未加载").weak());
                        load_more = ui.button("重试").clicked();
                    } else if self.listing.has_more {
                        ui.add_space(12.0);
                        load_more = ui.button("加载更多").clicked();
                    } else if self.page_number == 1
                        && self.page != Page::Home
                        && self.listing.tracks.is_empty()
                        && self.listing.albums.is_empty()
                        && self.listing.artists.is_empty()
                        && self.listing.playlists.is_empty()
                    {
                        ui.label(
                            RichText::new(if matches!(self.page, Page::Search(_)) {
                                "没有匹配的结果"
                            } else {
                                "这里还没有内容"
                            })
                            .weak(),
                        );
                    }
                });
                if (self.library_scroll >= 48.0) != (scroll.state.offset.y >= 48.0) {
                    ctx.request_repaint();
                }
                self.library_scroll = scroll.state.offset.y;
                if load_more {
                    self.load_page(self.page_number + 1);
                }
                if let Some(index) = play {
                    self.play_track(index);
                }
                if let Some(collection) = open {
                    self.open_page(Page::Detail(collection), true);
                }
                if open_daily {
                    self.open_page(Page::Daily, true);
                }
            });
    }

    fn art(&mut self, ui: &mut egui::Ui, id: &str, seed: &str, size: f32) {
        let (rect, _) = ui.allocate_exact_size(artwork::square(size), egui::Sense::hover());
        if ui.is_rect_visible(rect) {
            let cache_id = ui.id().with(("previous-art", self.session_epoch));
            let texture = self.cover(id).cloned();
            let texture = if let Some(texture) = texture {
                ui.ctx()
                    .data_mut(|data| data.insert_temp(cache_id, texture.clone()));
                Some(texture)
            } else if !id.is_empty() && !matches!(self.covers.get(id), Some(Cover::Missing(_))) {
                ui.ctx()
                    .data(|data| data.get_temp::<TextureHandle>(cache_id))
            } else {
                None
            };
            let alpha = super::motion::reveal(
                ui.ctx(),
                ui.id().with("art-reveal"),
                egui::Id::new((id, seed)),
            );
            ui.scope(|ui| {
                ui.multiply_opacity(alpha);
                if texture.is_none()
                    && !id.is_empty()
                    && !matches!(self.covers.get(id), Some(Cover::Missing(_)))
                {
                    super::motion::skeleton(ui, rect, 9);
                } else {
                    artwork::paint(ui, rect, texture.as_ref(), seed);
                }
            });
        }
    }

    fn paint_cover(&mut self, ui: &egui::Ui, rect: egui::Rect, id: &str, seed: &str) {
        self.cover(id);
        self.paint_cached_cover(ui, rect, id, seed);
    }

    fn paint_cached_cover(&self, ui: &egui::Ui, rect: egui::Rect, id: &str, seed: &str) {
        let texture = match self.covers.get(id) {
            Some(Cover::Ready(texture, ..)) => Some(texture),
            _ => None,
        };
        if texture.is_none()
            && !id.is_empty()
            && !matches!(self.covers.get(id), Some(Cover::Missing(_)))
        {
            super::motion::skeleton(ui, rect, 9);
        } else {
            artwork::paint(ui, rect, texture, seed);
        }
    }

    fn loading_skeleton(&self, ui: &mut egui::Ui) {
        ui.add_space(10.0);
        let cards = self.page_number == 0
            && matches!(
                self.page,
                Page::Home | Page::Albums | Page::Artists | Page::Playlists
            );
        if cards {
            let count = ((ui.available_width() + 12.0) / 164.0).floor().max(2.0) as usize;
            let width = ((ui.available_width() - (count - 1) as f32 * 12.0) / count as f32)
                .clamp(80.0, 195.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                for _ in 0..count {
                    ui.allocate_ui_with_layout(
                        Vec2::new(width, width + 40.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            let rect = ui
                                .allocate_exact_size(Vec2::splat(width), egui::Sense::hover())
                                .0;
                            super::motion::skeleton(ui, rect, 9);
                            for length in [0.75, 0.45] {
                                let rect = ui
                                    .allocate_exact_size(
                                        Vec2::new(width * length, 12.0),
                                        egui::Sense::hover(),
                                    )
                                    .0;
                                super::motion::skeleton(ui, rect, 4);
                            }
                        },
                    );
                }
            });
        } else {
            for _ in 0..if self.page_number == 0 { 6 } else { 2 } {
                ui.horizontal(|ui| {
                    let rect = ui
                        .allocate_exact_size(Vec2::splat(TRACK_COVER_SIZE), egui::Sense::hover())
                        .0;
                    super::motion::skeleton(ui, rect, 7);
                    ui.vertical(|ui| {
                        for width in [ui.available_width() * 0.45, ui.available_width() * 0.25] {
                            let rect = ui
                                .allocate_exact_size(Vec2::new(width, 10.0), egui::Sense::hover())
                                .0;
                            super::motion::skeleton(ui, rect, 4);
                        }
                    });
                });
                ui.add_space(12.0);
            }
        }
    }

    fn cards(&mut self, ui: &mut egui::Ui, cards: &[Collection]) -> Option<Collection> {
        let columns = ((ui.available_width() + 12.0) / 152.0).floor().max(2.0) as usize;
        let width = ((ui.available_width() - (columns - 1) as f32 * 12.0) / columns as f32)
            .clamp(100.0, 195.0);
        let mut selected = None;
        for row in cards.chunks(columns) {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 12.0;
                for card in row {
                    ui.allocate_ui_with_layout(
                        Vec2::new(width, width + 52.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(width);
                            let (rect, hit) = ui
                                .allocate_exact_size(artwork::square(width), egui::Sense::click());
                            if ui.is_rect_visible(rect) {
                                let hover = ui
                                    .ctx()
                                    .animate_bool(hit.id.with("card-hover"), hit.hovered());
                                let press = ui.ctx().animate_bool(
                                    hit.id.with("card-press"),
                                    hit.is_pointer_button_down_on(),
                                );
                                let drawn = rect
                                    .shrink(press * 2.0)
                                    .translate(egui::vec2(0.0, -3.0 * hover));
                                self.paint_cover(ui, drawn, &card.cover, &card.title);
                                if hover > 0.0 {
                                    ui.painter().rect_filled(
                                        drawn,
                                        CornerRadius::same(9),
                                        Color32::from_black_alpha((30.0 * hover) as u8),
                                    );
                                    let center = drawn.right_bottom() - egui::vec2(24.0, 24.0);
                                    ui.painter().circle_filled(
                                        center,
                                        17.0,
                                        Color32::from_black_alpha((145.0 * hover) as u8),
                                    );
                                    icons::glyph(
                                        ui,
                                        center,
                                        Icon::Play,
                                        Color32::from_white_alpha((255.0 * hover) as u8),
                                    );
                                }
                            }
                            let title = ui.add(
                                egui::Button::new(RichText::new(&card.title).size(15.0).strong())
                                    .frame(false)
                                    .truncate(),
                            );
                            if hit.clicked() || title.clicked() {
                                selected = Some(card.clone());
                            }
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&card.subtitle)
                                        .size(13.0)
                                        .color(widgets::secondary_text(ui)),
                                )
                                .truncate(),
                            );
                        },
                    );
                }
            });
            ui.add_space(8.0);
        }
        selected
    }

    fn track_list(&mut self, ui: &mut egui::Ui) -> Option<usize> {
        const ROW_HEIGHT: f32 = TRACK_ROW_HEIGHT;
        const ACTIONS: f32 = 102.0;
        const DURATION: f32 = 58.0;

        let rows = self.listing.tracks.len();
        let number_width = 32.0 + 7.0 * rows.to_string().len().saturating_sub(2) as f32;
        let art_column = number_width + 46.0;
        let width = (ui.available_width() - 8.0).max(0.0);
        let artist = if width >= 470.0 { width * 0.19 } else { 0.0 };
        let album = if width >= 630.0 { width * 0.22 } else { 0.0 };
        let columns = [
            (
                Column::Title,
                (width - art_column - ACTIONS - artist - album - DURATION).max(40.0),
            ),
            (Column::Artist, artist),
            (Column::Album, album),
            (Column::Duration, DURATION),
        ];
        let list_id = ui.make_persistent_id("track-list");
        let header = ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            let muted = widgets::secondary_text(ui);
            let (number, _) =
                ui.allocate_exact_size(egui::vec2(art_column, 30.0), egui::Sense::hover());
            paint_track_text(
                ui,
                number.left() + 9.0,
                number.center().y,
                number_width,
                "#",
                muted,
                12.0,
            );
            for (column, width) in columns.into_iter().filter(|(_, width)| *width > 0.0) {
                let sort = self
                    .track_table
                    .sort
                    .filter(|(current, _)| *current == column);
                let title = match sort {
                    Some((_, true)) => format!("{} ↓", column.title()),
                    Some((_, false)) => format!("{} ↑", column.title()),
                    None => column.title().into(),
                };
                let (cell, response) =
                    ui.allocate_exact_size(egui::vec2(width, 30.0), egui::Sense::click());
                response.widget_info(|| {
                    egui::WidgetInfo::labeled(egui::WidgetType::Button, true, &title)
                });
                let color = if response.hovered() || response.has_focus() {
                    ui.visuals().text_color()
                } else {
                    muted
                };
                paint_track_text(ui, cell.left(), cell.center().y, width, &title, color, 12.0);
                if response.clicked() {
                    self.track_table
                        .toggle_sort(column, &mut self.listing.tracks);
                }
            }
        });
        ui.interact(
            header.response.rect,
            list_id,
            egui::Sense::focusable_noninteractive(),
        )
        .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Other, true, "歌曲列表"));
        ui.add_space(4.0);

        let row_top = ui.next_widget_position();
        let mut play = None;
        if ui.memory(|memory| memory.has_focus(list_id)) {
            let (step, extend, enter) = ui.input_mut(|input| {
                let modifiers = input.modifiers;
                let up = input.consume_key(modifiers, egui::Key::ArrowUp);
                let down = input.consume_key(modifiers, egui::Key::ArrowDown);
                let enter = input.consume_key(egui::Modifiers::NONE, egui::Key::Enter);
                (i32::from(down) - i32::from(up), modifiers.shift, enter)
            });
            let cursor = self.track_table.cursor(&self.listing.tracks);
            if step != 0 {
                let next = cursor.map_or(if step < 0 { rows - 1 } else { 0 }, |index| {
                    index.saturating_add_signed(step as isize).min(rows - 1)
                });
                self.track_table
                    .select(&self.listing.tracks, next, extend, false);
                let row = egui::Rect::from_min_size(
                    row_top + egui::vec2(0.0, ROW_HEIGHT * next as f32),
                    Vec2::new(width, ROW_HEIGHT),
                );
                ui.scroll_to_rect(row, None);
            }
            if enter {
                play = cursor.or(Some(0));
            }
        }

        let clip = ui.clip_rect();
        let first = (((clip.top() - row_top.y) / ROW_HEIGHT).floor() as usize)
            .saturating_sub(1)
            .min(rows);
        let end = (((clip.bottom() - row_top.y) / ROW_HEIGHT).ceil() as usize)
            .saturating_add(1)
            .clamp(first, rows);
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(first as f32 * ROW_HEIGHT);
            for index in first..end {
                let track = self.listing.tracks[index].clone();
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::new(width, ROW_HEIGHT), egui::Sense::hover());
                let row_id = list_id.with(index);
                let row = ui.interact(rect, row_id, egui::Sense::click_and_drag());
                if row.clicked()
                    || (row.secondary_clicked() && !self.track_table.selected.contains(&track.id))
                {
                    let modifiers = ui.input(|input| input.modifiers);
                    self.track_table.select(
                        &self.listing.tracks,
                        index,
                        row.clicked() && modifiers.shift,
                        row.clicked() && modifiers.ctrl,
                    );
                    ui.memory_mut(|memory| memory.request_focus(list_id));
                }
                let selected = self.track_table.selected.contains(&track.id);
                if row.drag_started_by(egui::PointerButton::Primary) {
                    let tracks = if selected {
                        self.selected_tracks()
                    } else {
                        vec![track.clone()]
                    };
                    row.dnd_set_drag_payload(TrackDrag {
                        session: self.session_epoch,
                        tracks,
                    });
                }
                row.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        selected,
                        &track.title,
                    )
                });
                if row.double_clicked() && ui.input(|input| input.modifiers.is_none()) {
                    play = Some(index);
                }
                if selected || row.hovered() {
                    let fill = if selected {
                        ui.visuals().selection.bg_fill
                    } else {
                        ui.visuals().widgets.hovered.weak_bg_fill
                    };
                    ui.painter()
                        .rect_filled(rect.shrink2(egui::vec2(0.0, 2.0)), 10.0, fill);
                }
                let muted = widgets::secondary_text(ui);
                paint_track_text(
                    ui,
                    rect.left() + 9.0,
                    rect.center().y,
                    number_width,
                    &format!("{:02}", index + 1),
                    muted,
                    12.0,
                );
                let cover = egui::Rect::from_center_size(
                    egui::pos2(rect.left() + number_width + 16.0, rect.center().y),
                    Vec2::splat(TRACK_COVER_SIZE),
                );
                if ui.is_rect_visible(cover) {
                    self.paint_cover(ui, cover, &track.cover, &track.title);
                    if self
                        .queue
                        .current()
                        .is_some_and(|current| current.id == track.id)
                    {
                        let badge = egui::Rect::from_center_size(
                            cover.right_bottom() - egui::vec2(6.0, 6.0),
                            Vec2::splat(16.0),
                        );
                        ui.painter().rect_filled(badge, 4, ui.visuals().panel_fill);
                        super::motion::playing_indicator(ui, badge.shrink(3.0), self.playing);
                    }
                }
                let color = if selected {
                    ui.visuals().selection.stroke.color
                } else {
                    ui.visuals().text_color()
                };
                let mut x = rect.left() + art_column;
                for (column, width) in columns.into_iter().filter(|(_, width)| *width > 0.0) {
                    let duration;
                    let text = match column {
                        Column::Title => &track.title,
                        Column::Artist => &track.artist,
                        Column::Album => &track.album,
                        Column::Duration => {
                            duration = clock(track.duration_ms);
                            &duration
                        }
                    };
                    if column == Column::Title && artist == 0.0 {
                        paint_track_text(ui, x, rect.center().y - 8.0, width, text, color, 15.0);
                        paint_track_text(
                            ui,
                            x,
                            rect.center().y + 9.0,
                            width,
                            &track.artist,
                            muted,
                            12.0,
                        );
                    } else {
                        let (color, size) = if column == Column::Title {
                            (color, 15.0)
                        } else if column == Column::Duration {
                            (muted, 12.0)
                        } else {
                            (muted, 13.0)
                        };
                        paint_track_text(ui, x, rect.center().y, width, text, color, size);
                    }
                    x += width;
                }

                let mut controls = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(row_id.with("actions"))
                        .max_rect(egui::Rect::from_min_max(
                            egui::pos2(x, rect.center().y - 15.0),
                            egui::pos2(rect.right(), rect.center().y + 15.0),
                        ))
                        .layout(Layout::left_to_right(Align::Min)),
                );
                controls.spacing_mut().item_spacing.x = 1.0;
                if icons::small(&mut controls, Icon::Play, "播放", false).clicked() {
                    play = Some(index);
                }
                self.favorite_button(&mut controls, &track);
                let more = icons::small(&mut controls, Icon::More, "歌曲操作", false);
                let popup = row_id.with("menu");
                if more.clicked() {
                    if !selected {
                        self.track_table
                            .select(&self.listing.tracks, index, false, false);
                    }
                    ui.memory_mut(|memory| memory.toggle_popup(popup));
                }
                let count = self.track_table.selected.len();
                let mut menu = None;
                row.context_menu(|ui| menu = track_actions(ui, count));
                let popup_action = egui::popup_below_widget(
                    ui,
                    popup,
                    &more,
                    egui::PopupCloseBehavior::CloseOnClickOutside,
                    |ui| track_actions(ui, count),
                )
                .flatten();
                if let Some(action) = menu.or(popup_action) {
                    ui.memory_mut(|memory| memory.close_popup());
                    self.apply_track_action(action);
                }
            }
            ui.add_space((rows - end) as f32 * ROW_HEIGHT);
        });
        play
    }

    fn selected_tracks(&self) -> Vec<Track> {
        let mut seen = HashSet::new();
        self.listing
            .tracks
            .iter()
            .filter(|track| {
                self.track_table.selected.contains(&track.id) && seen.insert(track.id.as_str())
            })
            .cloned()
            .collect()
    }

    fn apply_track_action(&mut self, action: TrackAction) {
        let mut tracks = self.selected_tracks();
        match action {
            TrackAction::Favorite(on) => self.set_tracks_favorite(&tracks, on),
            TrackAction::Queue => {
                for track in tracks {
                    self.add_to_queue(track, false);
                }
            }
            TrackAction::Next => {
                if self.queue.current().is_none() && !tracks.is_empty() {
                    self.add_to_queue(tracks.remove(0), false);
                }
                for track in tracks.into_iter().rev() {
                    self.add_to_queue(track, true);
                }
            }
        }
    }

    fn favorite_button(&mut self, ui: &mut egui::Ui, track: &Track) {
        let on = self
            .favorite_confirmed
            .get(&track.id)
            .copied()
            .unwrap_or(track.favorite);
        let label = if on {
            "取消喜欢"
        } else {
            "喜欢这首歌"
        };
        let button = ui
            .add_enabled_ui(!self.favorite_pending.contains(&track.id), |ui| {
                icons::small(ui, Icon::Heart, label, on)
            })
            .inner;
        if button.clicked() {
            self.favorite(track);
        }
    }

    fn add_to_queue(&mut self, track: Track, next: bool) {
        let empty = self.queue.current().is_none();
        self.queue.add(track, next);
        self.dirty = true;
        if empty {
            self.request_lyrics();
        }
    }

    fn player_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("player")
            .exact_height(104.0)
            .show_separator_line(false)
            .frame(
                Frame::new()
                    .fill(super::motion::themed_color(
                        ctx,
                        Color32::from_rgb(243, 243, 247),
                        Color32::from_rgb(20, 20, 23),
                    ))
                    .inner_margin(12),
            )
            .show(ctx, |ui| {
                let track = self.queue.current().cloned();
                let enabled = track.is_some();
                let levels = self
                    .media
                    .as_ref()
                    .map(Media::spectrum)
                    .unwrap_or([0.0; fnmusic::spectrum::BANDS]);
                self.spectrum_view.paint(
                    ui,
                    ui.max_rect().expand(12.0),
                    levels,
                    self.preferences.show_spectrum,
                    self.playing,
                    self.preferences.accent,
                    false,
                );
                const TRANSPORT_WIDTH: f32 = 4.0 * 32.0 + 44.0 + 4.0 * 6.0;
                let (header, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), 48.0),
                    egui::Sense::hover(),
                );
                let center = header.center().x;
                let side_bottom = ui.max_rect().bottom();
                let left = egui::Rect::from_min_max(
                    header.min,
                    egui::pos2(center - TRANSPORT_WIDTH * 0.5, side_bottom),
                );
                let transport = egui::Rect::from_min_max(
                    egui::pos2(left.right(), header.top()),
                    egui::pos2(center + TRANSPORT_WIDTH * 0.5, header.bottom()),
                );
                let right = egui::Rect::from_min_max(
                    egui::pos2(transport.right(), header.top()),
                    egui::pos2(header.right(), side_bottom),
                );
                let info = egui::Rect::from_min_max(
                    left.min,
                    egui::pos2(
                        (left.left() + 300.0).min(left.right() - if enabled { 36.0 } else { 0.0 }),
                        left.bottom(),
                    ),
                );
                let mut info_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("now-playing")
                        .max_rect(info)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                info_ui.set_clip_rect(info.intersect(ui.clip_rect()));
                self.player_song_info(&mut info_ui, track.as_ref());
                if let Some(track) = &track {
                    let favorite = egui::Rect::from_min_max(
                        egui::pos2(info.right() + 4.0, left.top()),
                        egui::pos2(info.right() + 36.0, left.bottom()),
                    );
                    let mut favorite_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .id_salt("player-favorite")
                            .max_rect(favorite)
                            .layout(Layout::left_to_right(Align::Center)),
                    );
                    self.favorite_button(&mut favorite_ui, track);
                }
                let mut controls = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("transport-controls")
                        .max_rect(transport)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                controls.spacing_mut().item_spacing.x = 6.0;
                controls.add_enabled_ui(enabled, |ui| self.transport_controls(ui));
                let mut accessories = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("player-accessories")
                        .max_rect(right)
                        .layout(Layout::right_to_left(Align::Center)),
                );
                accessories.set_clip_rect(right.intersect(ui.clip_rect()));
                accessories.spacing_mut().item_spacing.x = 4.0;
                self.player_accessories(&mut accessories);

                ui.add_space(4.0);
                if track.is_some() {
                    let available = ui.available_width();
                    let width = (available * 0.38).clamp(240.0, 560.0).min(available);
                    ui.horizontal(|ui| {
                        ui.add_space((available - width) * 0.5);
                        ui.allocate_ui_with_layout(
                            Vec2::new(width, 22.0),
                            Layout::top_down(Align::Min),
                            |ui| {
                                ui.set_width(width);
                                self.progress_bar(ui, enabled);
                            },
                        );
                    });
                } else {
                    self.progress_bar(ui, enabled);
                }
            });
    }

    fn transport_controls(&mut self, ui: &mut egui::Ui) {
        if icons::small(ui, Icon::Shuffle, "随机播放", self.queue.shuffle).clicked() {
            self.queue.toggle_shuffle();
            self.dirty = true;
        }
        if icons::small(ui, Icon::Previous, "上一首", false).clicked() {
            self.previous_track();
        }
        if icons::transport(ui, self.playing).clicked() {
            self.toggle_playing();
        }
        if icons::small(ui, Icon::Next, "下一首", false).clicked() {
            self.next_track(false);
        }
        let (icon, label) = match self.queue.repeat {
            Repeat::Off => (Icon::Repeat, "循环播放 · 已关闭"),
            Repeat::All => (Icon::Repeat, "循环播放 · 列表循环"),
            Repeat::One => (Icon::RepeatOne, "循环播放 · 单曲循环"),
        };
        let button = icons::small(ui, icon, label, self.queue.repeat != Repeat::Off);
        let popup = button.id.with("repeat-options");
        if button.clicked() {
            ui.memory_mut(|memory| memory.toggle_popup(popup));
        }
        if let Some(Some(mode)) = egui::popup::popup_above_or_below_widget(
            ui,
            popup,
            &button,
            egui::AboveOrBelow::Above,
            egui::popup::PopupCloseBehavior::CloseOnClickOutside,
            |ui| self.repeat_choices(ui),
        ) {
            self.set_repeat(mode);
            ui.memory_mut(|memory| memory.close_popup());
        }
    }

    fn repeat_choices(&self, ui: &mut egui::Ui) -> Option<Repeat> {
        widgets::menu(ui, "循环播放");
        let mut selected = None;
        for (mode, icon, label) in [
            (Repeat::Off, Icon::Play, "关闭循环"),
            (Repeat::All, Icon::Repeat, "列表循环"),
            (Repeat::One, Icon::RepeatOne, "单曲循环"),
        ] {
            if widgets::action(
                ui,
                icon,
                label,
                None,
                widgets::Row::Selected(self.queue.repeat == mode),
            )
            .clicked()
            {
                selected = Some(mode);
            }
        }
        selected
    }

    fn set_repeat(&mut self, mode: Repeat) {
        if self.queue.repeat == mode {
            return;
        }
        self.cancel_preload();
        self.queue.repeat = mode;
        self.preload_failed = None;
        if mode != Repeat::Off {
            self.queue.clear_after_playback = false;
        }
        self.dirty = true;
    }

    fn player_accessories(&mut self, ui: &mut egui::Ui) {
        if icons::small(
            ui,
            Icon::Queue,
            "播放列表",
            !self.lyrics_detail && self.panel == Panel::Queue,
        )
        .clicked()
        {
            self.toggle_panel(Panel::Queue);
        }
        if icons::small(
            ui,
            Icon::Spectrum,
            if self.preferences.show_spectrum {
                "隐藏频谱"
            } else {
                "显示频谱"
            },
            self.preferences.show_spectrum,
        )
        .clicked()
        {
            self.preferences.show_spectrum = !self.preferences.show_spectrum;
            if self.vault.save_preferences(&self.preferences).is_err() {
                self.notifications.error(
                    "频谱设置保存失败",
                    "请检查本地存储是否可写。",
                    "频谱显示设置未能保存",
                    None,
                );
            }
        }
        let volume_width = (ui.available_width() - 86.0).clamp(24.0, 92.0);
        let mut volume = self.queue.volume;
        let slider = playback_slider(ui, volume_width, false, |ui| {
            ui.add(
                egui::Slider::new(&mut volume, 0.0..=1.0)
                    .show_value(false)
                    .trailing_fill(true),
            )
        });
        slider.widget_info(|| egui::WidgetInfo::slider(ui.is_enabled(), f64::from(volume), "音量"));
        if slider
            .on_hover_text(format!("音量 {}%", (volume * 100.0).round()))
            .changed()
        {
            self.set_volume(volume);
        }
        let muted = self.queue.volume == 0.0;
        let (icon, label) = if muted {
            (Icon::Mute, "取消静音")
        } else {
            (Icon::Volume, "静音")
        };
        if icons::small(ui, icon, label, false).clicked() {
            if muted {
                self.set_volume(self.volume_before_mute);
            } else {
                self.volume_before_mute = self.queue.volume;
                self.set_volume(0.0);
            }
        }
        if let Some(track) = self.queue.current().cloned() {
            let label = match self.playback_quality {
                PlaybackQuality::Auto => track.quality_label().unwrap_or("自动"),
                selected => selected.label(),
            };
            let mut selected = None;
            egui::menu::menu_custom_button(
                ui,
                egui::Button::new(RichText::new(label).size(12.0).strong())
                    .corner_radius(7)
                    .min_size(Vec2::new(42.0, 26.0)),
                |ui| {
                    widgets::menu(ui, "播放质量");
                    for quality in [
                        PlaybackQuality::Auto,
                        PlaybackQuality::Standard,
                        PlaybackQuality::Lossless,
                        PlaybackQuality::HiRes,
                    ] {
                        let description = match quality {
                            PlaybackQuality::Auto => "跟随源文件",
                            PlaybackQuality::Standard => "标准音质",
                            PlaybackQuality::Lossless => "无损音质",
                            PlaybackQuality::HiRes => "高解析度音质",
                        };
                        if widgets::action(
                            ui,
                            Icon::Quality,
                            quality.label(),
                            Some(description),
                            widgets::Row::Selected(self.playback_quality == quality),
                        )
                        .clicked()
                        {
                            selected = Some(quality);
                            ui.close_menu();
                        }
                    }
                },
            )
            .response
            .on_hover_text("切换播放质量");
            if let Some(quality) = selected {
                self.set_playback_quality(quality);
            }
        }
    }

    fn set_volume(&mut self, volume: f32) {
        if volume > 0.0 {
            self.volume_before_mute = volume;
        }
        self.queue.volume = volume;
        if let Some(media) = &self.media {
            let _ = media.volume(volume);
        }
        if let Some(prepared) = &self.prepared_next {
            let _ = prepared.media.volume(volume);
        }
        if let Some(fading) = &self.fading_track {
            let _ = fading.media.volume(volume);
        }
        self.dirty = true;
    }

    fn progress_bar(&mut self, ui: &mut egui::Ui, enabled: bool) {
        ui.horizontal(|ui| {
            let duration = self.duration();
            let mut position = self
                .seek_preview
                .unwrap_or(self.queue.position_ms)
                .min(duration);
            ui.add_sized(
                [51.0, 22.0],
                egui::Label::new(RichText::new(clock(position)).monospace().small().weak()),
            );
            let width = (ui.available_width() - 86.0).max(48.0);
            let slider = playback_slider(ui, width, true, |ui| {
                ui.add_enabled(
                    enabled && duration > 0,
                    egui::Slider::new(&mut position, 0..=duration.max(1))
                        .show_value(false)
                        .smart_aim(false)
                        .trailing_fill(true)
                        .handle_shape(egui::style::HandleShape::Circle),
                )
            });
            slider.widget_info(|| {
                egui::WidgetInfo::slider(enabled && duration > 0, position as f64, "播放进度")
            });
            if duration > 0
                && let Some(pointer) = slider.hover_pos()
            {
                let preview = scrub_position(slider.rect, pointer.x, duration);
                slider.clone().on_hover_ui_at_pointer(|ui| {
                    ui.label(RichText::new(clock(preview)).monospace());
                });
            }
            if slider.dragged() {
                self.seek_preview = Some(position);
            } else if slider.drag_stopped() || slider.changed() {
                self.seek_preview = None;
                self.seek(position);
            }
            let remaining = if duration > 0 {
                format!("-{}", clock(duration.saturating_sub(position)))
            } else {
                clock(0)
            };
            ui.add_sized(
                [55.0, 22.0],
                egui::Label::new(RichText::new(remaining).monospace().small().weak()),
            );
            if self.playing
                && (!self.media_open || self.media.as_ref().is_some_and(Media::buffering))
            {
                ui.add(egui::Spinner::new().size(14.0));
            }
        });
    }

    fn player_song_info(&mut self, ui: &mut egui::Ui, track: Option<&Track>) {
        let sense = if track.is_some() {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let layout = *ui.layout();
        let response = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .id_salt("player_song_info")
                    .layout(layout)
                    .sense(sense),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let content = egui::Id::new(track.map(|track| track.id.as_str()));
                    ui.set_opacity(super::motion::reveal(
                        ui.ctx(),
                        egui::Id::new("song-info-reveal"),
                        content,
                    ));
                    self.art(
                        ui,
                        track.map_or("", |track| &track.cover),
                        track.map_or("FnMusic", |track| track.title.as_str()),
                        48.0,
                    );
                    ui.allocate_ui_with_layout(
                        Vec2::new(ui.available_width().clamp(40.0, 260.0), 48.0),
                        Layout::top_down(Align::Min),
                        |ui| {
                            ui.add_space(5.0);
                            let title = track.map_or("尚未播放", |track| &track.title);
                            ui.add(
                                egui::Label::new(RichText::new(title).strong())
                                    .selectable(false)
                                    .truncate(),
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 5.0;
                                if let Some(track) = track {
                                    ui.add(
                                        egui::Label::new(RichText::new(&track.artist).weak())
                                            .selectable(false)
                                            .truncate(),
                                    );
                                } else {
                                    ui.add(
                                        egui::Label::new(RichText::new("从资料库选择歌曲").weak())
                                            .selectable(false)
                                            .truncate(),
                                    );
                                }
                            });
                        },
                    );
                },
            )
            .response;
        if track.is_some() {
            response.context_menu(|ui| self.playback_options(ui));
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, true, "打开歌词详情")
            });
            if response
                .on_hover_cursor(egui::CursorIcon::PointingHand)
                .on_hover_text("打开歌词详情")
                .clicked()
                && !self.lyrics_detail
            {
                self.lyrics_detail = true;
                self.last_lyric = None;
            }
        }
    }

    fn lyrics_detail_view(&mut self, ctx: &egui::Context, record_angle: f32) {
        let Some(track) = self.queue.current().cloned() else {
            return;
        };
        let background = self.detail_background(ctx);
        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(background)
                    .inner_margin(egui::Margin::symmetric(64, 30)),
            )
            .show(ctx, |ui| {
                if self.preferences.show_spectrum && self.preferences.spectrum_in_lyrics {
                    let levels = self
                        .media
                        .as_ref()
                        .map(Media::spectrum)
                        .unwrap_or([0.0; fnmusic::spectrum::BANDS]);
                    self.spectrum_view.paint(
                        ui,
                        ui.max_rect().expand2(egui::vec2(64.0, 30.0)),
                        levels,
                        true,
                        self.playing,
                        self.preferences.accent,
                        true,
                    );
                }
                ui.set_opacity(super::motion::reveal(
                    ctx,
                    egui::Id::new("detail-reveal"),
                    egui::Id::new((self.track_epoch, self.detail_lyrics_enabled)),
                ));
                ui.add_space(18.0);
                let has_lyrics = self.lyrics.iter().any(|line| !line.text.trim().is_empty());
                let show_lyrics = self.detail_lyrics_enabled && (has_lyrics || self.lyrics_loading);
                ui.columns(if show_lyrics { 2 } else { 1 }, |columns| {
                    let available = columns[0].available_rect_before_wrap();
                    let size = (available.width() - 42.0)
                        .min(available.height() - 286.0)
                        .clamp(112.0, 480.0);
                    let left = if show_lyrics {
                        available.left()
                    } else {
                        available.center().x - size * 0.5
                    };
                    let rect = egui::Rect::from_min_size(
                        egui::pos2(
                            ctx.animate_value_with_time(
                                egui::Id::new("detail-player-x"),
                                left,
                                ctx.style().animation_time,
                            ),
                            available.top(),
                        ),
                        Vec2::new(size, available.height()),
                    );
                    columns[0].scope_builder(
                        egui::UiBuilder::new()
                            .max_rect(rect)
                            .layout(Layout::top_down(Align::Min)),
                        |ui| {
                            // Leave room below the record for the playback controls.
                            ui.set_width(size);
                            let (record_rect, _) =
                                ui.allocate_exact_size(artwork::square(size), egui::Sense::hover());
                            if ui.is_rect_visible(record_rect) {
                                let texture = self.cover(&track.cover);
                                artwork::paint_record(
                                    ui,
                                    record_rect,
                                    texture,
                                    &track.title,
                                    record_angle,
                                );
                            }
                            ui.add_space(18.0);
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    Vec2::new((size - 86.0).max(80.0), 32.0),
                                    Layout::left_to_right(Align::Center),
                                    |ui| {
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(&track.title).size(24.0).strong(),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                                self.favorite_button(ui, &track);
                                widgets::icon_menu(ui, Icon::More, "播放操作", |ui| {
                                    self.playback_options(ui);
                                    ui.separator();
                                    if widgets::action(
                                        ui,
                                        Icon::Queue,
                                        "添加到播放列表末尾",
                                        None,
                                        widgets::Row::Action,
                                    )
                                    .clicked()
                                    {
                                        self.add_to_queue(track.clone(), false);
                                        ui.close_menu();
                                    }
                                });
                            });
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&track.artist)
                                        .size(17.0)
                                        .color(ui.visuals().weak_text_color()),
                                )
                                .truncate(),
                            );
                            ui.add_space(12.0);
                            self.detail_progress(ui, &track, size);
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = ((size - 172.0) / 4.0).max(3.0);
                                self.transport_controls(ui);
                            });
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                let muted = self.queue.volume == 0.0;
                                let (icon, label) = if muted {
                                    (Icon::Mute, "取消静音")
                                } else {
                                    (Icon::Volume, "静音")
                                };
                                if icons::small(ui, icon, label, false).clicked() {
                                    if muted {
                                        self.set_volume(self.volume_before_mute);
                                    } else {
                                        self.volume_before_mute = self.queue.volume;
                                        self.set_volume(0.0);
                                    }
                                }
                                let mut volume = self.queue.volume;
                                if playback_slider(
                                    ui,
                                    (size * 0.48).clamp(72.0, 200.0),
                                    false,
                                    |ui| {
                                        ui.add(
                                            egui::Slider::new(&mut volume, 0.0..=1.0)
                                                .show_value(false)
                                                .trailing_fill(true),
                                        )
                                    },
                                )
                                .changed()
                                {
                                    self.set_volume(volume);
                                }
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    if ui
                                        .add_enabled(
                                            has_lyrics,
                                            egui::Button::new("歌词")
                                                .selected(self.detail_lyrics_enabled && has_lyrics)
                                                .corner_radius(12),
                                        )
                                        .on_hover_text(if has_lyrics {
                                            "显示或隐藏歌词"
                                        } else {
                                            "这首歌曲暂无歌词"
                                        })
                                        .clicked()
                                    {
                                        self.detail_lyrics_enabled = !self.detail_lyrics_enabled;
                                        self.last_lyric = None;
                                        ctx.request_repaint();
                                    }
                                });
                            });
                        },
                    );
                    if show_lyrics {
                        let lyrics = &mut columns[1];
                        lyrics.add_space(28.0);
                        self.lyrics_detail_lines(lyrics);
                    }
                });
            });
    }

    fn detail_progress(&mut self, ui: &mut egui::Ui, track: &Track, width: f32) {
        let duration = self.duration();
        let mut position = self
            .seek_preview
            .unwrap_or(self.queue.position_ms)
            .min(duration);
        let response = playback_slider(ui, width, true, |ui| {
            ui.add_enabled(
                duration > 0,
                egui::Slider::new(&mut position, 0..=duration.max(1))
                    .show_value(false)
                    .smart_aim(false)
                    .trailing_fill(true),
            )
        });
        if response.dragged() {
            self.seek_preview = Some(position);
        } else if response.drag_stopped() || response.changed() {
            self.seek_preview = None;
            self.seek(position);
        }
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(clock(position))
                    .small()
                    .color(ui.visuals().weak_text_color()),
            );
            let remaining = format!("-{}", clock(duration.saturating_sub(position)));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(remaining)
                        .small()
                        .color(ui.visuals().weak_text_color()),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(track.audio_description())
                            .small()
                            .color(ui.visuals().weak_text_color()),
                    )
                    .truncate(),
                );
            });
        });
    }

    fn lyrics_detail_lines(&mut self, ui: &mut egui::Ui) {
        if self.lyrics_loading {
            lyric_skeleton(ui);
            return;
        }
        if self.lyrics.is_empty() {
            ui.label(RichText::new("暂无同步歌词").size(22.0).weak());
            return;
        }
        let active = playback::active_lyric(&self.lyrics, self.queue.position_ms);
        let resumed = lyric_follow_ui(ui, &mut self.detail_follow);
        let scroll_to_active =
            self.detail_follow.following() && (resumed || active != self.last_lyric);
        let seek = egui::ScrollArea::vertical()
            .id_salt(("detail_lyric_lines", self.track_epoch))
            .max_height(ui.available_height().max(100.0))
            .show(ui, |ui| {
                ui.set_width((ui.available_width() - 12.0).max(0.0));
                lyric_rows(
                    ui,
                    &self.lyrics,
                    active,
                    scroll_to_active,
                    [22.0, 30.0],
                    ui.visuals().text_color(),
                )
            })
            .inner;
        self.last_lyric = active;
        if let Some(position) = seek {
            self.detail_follow.resume();
            self.last_lyric = None;
            let duration = self.duration();
            self.seek(if duration == 0 {
                position
            } else {
                position.min(duration)
            });
        }
    }

    fn toggle_panel(&mut self, panel: Panel) {
        self.panel = if !self.lyrics_detail && self.panel == panel {
            Panel::None
        } else {
            panel
        };
        self.lyrics_detail = false;
        self.last_lyric = None;
    }

    fn side_content(&mut self, ctx: &egui::Context) {
        if self.panel == Panel::None {
            return;
        }
        if ctx.screen_rect().width() >= PANEL_BREAKPOINT {
            egui::SidePanel::right("playing_details")
                .default_width(320.0)
                .width_range(280.0..=400.0)
                .frame(
                    Frame::new()
                        .fill(ctx.style().visuals.window_fill)
                        .inner_margin(14),
                )
                .show(ctx, |ui| self.playing_details(ui));
        } else {
            egui::Window::new(if self.panel == Panel::Queue {
                "播放列表"
            } else {
                "歌词"
            })
            .id(egui::Id::new("playing_details_popup"))
            .title_bar(false)
            .collapsible(false)
            .resizable(false)
            .default_width(320.0)
            .default_height(460.0)
            .max_height((ctx.screen_rect().height() - 178.0).max(220.0))
            .frame(
                Frame::window(&ctx.style())
                    .corner_radius(16)
                    .inner_margin(14),
            )
            .anchor(egui::Align2::RIGHT_BOTTOM, [-18.0, -120.0])
            .show(ctx, |ui| self.playing_details(ui));
        }
    }

    fn playing_details(&mut self, ui: &mut egui::Ui) {
        let queue = self.panel == Panel::Queue;
        let title = if queue {
            "播放列表"
        } else {
            "同步歌词"
        };
        let caption = if queue {
            format!("共 {} 首歌曲", self.queue.entries().count())
        } else {
            self.queue
                .current()
                .map(|track| track.title.clone())
                .unwrap_or_else(|| "正在播放".into())
        };
        ui.horizontal(|ui| {
            let icon_rect = ui
                .allocate_exact_size(Vec2::splat(26.0), egui::Sense::hover())
                .0;
            icons::glyph(
                ui,
                icon_rect.center(),
                if queue { Icon::Queue } else { Icon::Music },
                ui.visuals().hyperlink_color,
            );
            ui.vertical(|ui| {
                ui.label(RichText::new(title).size(18.0).strong());
                ui.label(RichText::new(caption).size(12.0).weak());
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if icons::small(ui, Icon::WindowClose, &format!("关闭{title}"), false).clicked() {
                    self.panel = Panel::None;
                }
            });
        });
        ui.add_space(12.0);
        if queue {
            self.queue_view(ui);
        } else {
            self.lyrics_view(ui);
        }
    }

    fn queue_view(&mut self, ui: &mut egui::Ui) {
        const ROW_HEIGHT: f32 = 58.0;
        ui.horizontal(|ui| {
            if ui
                .add_enabled_ui(self.queue.current().is_some(), |ui| {
                    widgets::pill(ui, Icon::Locate, "定位当前歌曲")
                })
                .inner
                .clicked()
            {
                self.locate_current(ui.ctx());
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                widgets::icon_menu(ui, Icon::More, "播放列表选项", |ui| {
                    self.playback_options(ui)
                });
            });
        });
        ui.add_space(8.0);
        if let Some(status) = self.sleep_status() {
            widgets::status(ui, Icon::Moon, "睡眠定时", &status);
        }
        if self.queue.current().is_none() {
            ui.add_space(28.0);
            ui.vertical_centered(|ui| {
                let rect = ui
                    .allocate_exact_size(Vec2::splat(40.0), egui::Sense::hover())
                    .0;
                ui.painter().rect_filled(
                    rect,
                    12,
                    ui.visuals().hyperlink_color.gamma_multiply(0.08),
                );
                icons::glyph(ui, rect.center(), Icon::Queue, ui.visuals().hyperlink_color);
                ui.add_space(12.0);
                ui.label(RichText::new("播放列表为空").size(14.0).strong());
                ui.label(RichText::new("从资料库选择歌曲开始播放").size(12.0).weak());
            });
            return;
        }
        enum Action {
            Play(usize),
            Remove(usize),
            Move(usize, isize),
        }
        let mut action = None;
        let mut area = egui::ScrollArea::vertical().id_salt("queue_rows");
        if std::mem::take(&mut self.locate_queue) {
            let cursor = self
                .queue
                .entries()
                .position(|(_, _, current)| current)
                .unwrap_or(0);
            area = area.vertical_scroll_offset(
                (cursor as f32 * ROW_HEIGHT - ui.available_height() * 0.4).max(0.0),
            );
        }
        area.show(ui, |ui| {
            ui.set_width((ui.available_width() - 10.0).max(0.0));
            let origin = ui.next_widget_position();
            let first = (((ui.clip_rect().top() - origin.y) / ROW_HEIGHT)
                .floor()
                .max(0.0) as usize)
                .saturating_sub(1);
            let visible = (ui.clip_rect().height() / ROW_HEIGHT).ceil() as usize + 3;
            let covers: Vec<_> = self
                .queue
                .entries()
                .skip(first)
                .take(visible)
                .map(|(_, track, _)| track.cover.clone())
                .collect();
            for id in covers {
                self.cover(&id);
            }
            let mut occurrences = HashMap::<&str, usize>::new();
            for (index, track, current) in self.queue.entries() {
                let occurrence = occurrences.entry(track.id.as_str()).or_default();
                let id = ui.id().with((self.session_epoch, &track.id, *occurrence));
                *occurrence += 1;
                let (target, _) = ui.allocate_exact_size(
                    Vec2::new(ui.available_width(), ROW_HEIGHT),
                    egui::Sense::hover(),
                );
                if !ui.is_rect_visible(target) {
                    continue;
                }
                let y = ui.ctx().animate_value_with_time(
                    id.with("row-y"),
                    target.top() - origin.y,
                    ui.style().animation_time,
                );
                let rect = target
                    .translate(egui::vec2(0.0, origin.y + y - target.top()))
                    .shrink2(egui::vec2(0.0, 2.0));
                let row = ui.interact(rect, id.with("select"), egui::Sense::click());
                row.widget_info(|| {
                    egui::WidgetInfo::selected(
                        egui::WidgetType::SelectableLabel,
                        true,
                        current,
                        &track.title,
                    )
                });
                if row.clicked() {
                    action = Some(Action::Play(index));
                }
                let mut row_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(id)
                        .max_rect(rect)
                        .layout(Layout::left_to_right(Align::Center)),
                );
                row_ui.set_opacity(super::motion::reveal(ui.ctx(), id.with("row-reveal"), id));
                let hover = ui
                    .ctx()
                    .animate_bool(id.with("hover"), row.hovered() || row.has_focus());
                let fill = if current {
                    ui.visuals()
                        .hyperlink_color
                        .gamma_multiply(0.09 + hover * 0.04)
                } else {
                    ui.visuals()
                        .widgets
                        .hovered
                        .weak_bg_fill
                        .gamma_multiply(hover * 0.65)
                };
                row_ui.painter().rect_filled(rect, 10, fill);
                let cover = egui::Rect::from_center_size(
                    egui::pos2(rect.left() + 25.0, rect.center().y),
                    Vec2::splat(34.0),
                );
                self.paint_cached_cover(&row_ui, cover, &track.cover, &track.title);
                if current {
                    let badge = egui::Rect::from_center_size(
                        cover.right_bottom() - egui::vec2(5.0, 5.0),
                        Vec2::splat(15.0),
                    );
                    row_ui
                        .painter()
                        .rect_filled(badge, 4, ui.visuals().window_fill);
                    super::motion::playing_indicator(&row_ui, badge.shrink(3.0), self.playing);
                }
                let text_color = if current {
                    ui.visuals().hyperlink_color
                } else {
                    ui.visuals().text_color()
                };
                let text_width = (rect.width() - 90.0).max(0.0);
                paint_track_text(
                    &row_ui,
                    rect.left() + 48.0,
                    rect.center().y - 9.0,
                    text_width,
                    &track.title,
                    text_color,
                    13.0,
                );
                paint_track_text(
                    &row_ui,
                    rect.left() + 48.0,
                    rect.center().y + 10.0,
                    text_width,
                    &track.artist,
                    ui.visuals().weak_text_color(),
                    11.0,
                );
                if row.has_focus() {
                    row_ui.painter().rect_stroke(
                        rect.shrink(1.0),
                        10,
                        egui::Stroke::new(1.0_f32, ui.visuals().hyperlink_color),
                        egui::StrokeKind::Inside,
                    );
                }
                let mut more_ui = row_ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt("more")
                        .max_rect(egui::Rect::from_center_size(
                            egui::pos2(rect.right() - 18.0, rect.center().y),
                            Vec2::new(30.0, 28.0),
                        ))
                        .layout(Layout::left_to_right(Align::Center)),
                );
                widgets::icon_menu(&mut more_ui, Icon::More, "歌曲操作", |ui| {
                    widgets::menu(ui, "播放列表");
                    for (icon, label, candidate, kind) in [
                        (
                            Icon::ArrowUp,
                            "上移",
                            Action::Move(index, -1),
                            widgets::Row::Action,
                        ),
                        (
                            Icon::ArrowDown,
                            "下移",
                            Action::Move(index, 1),
                            widgets::Row::Action,
                        ),
                        (
                            Icon::Trash,
                            "从播放列表移除",
                            Action::Remove(index),
                            widgets::Row::Destructive,
                        ),
                    ] {
                        if widgets::action(ui, icon, label, None, kind).clicked() {
                            action = Some(candidate);
                            ui.close_menu();
                        }
                    }
                });
            }
        });
        match action {
            Some(Action::Play(index)) => {
                self.queue.select(index);
                self.track_changed(true);
            }
            Some(Action::Remove(index)) => {
                if self.queue.remove(index) {
                    self.track_changed(self.playing);
                }
                self.dirty = true;
            }
            Some(Action::Move(index, delta)) => {
                self.queue.move_entry(index, delta);
                self.dirty = true;
            }
            None => {}
        }
    }

    fn lyrics_view(&mut self, ui: &mut egui::Ui) {
        if self.lyrics_loading {
            lyric_skeleton(ui);
        } else if self.lyric_error.is_some() {
            ui.label(RichText::new("歌词暂未加载").weak());
            if ui.button("重试").clicked() {
                self.request_lyrics();
            }
        } else if self.lyrics.is_empty() {
            ui.label(RichText::new("暂无歌词").weak());
        } else {
            let active = playback::active_lyric(&self.lyrics, self.queue.position_ms);
            let resumed = lyric_follow_ui(ui, &mut self.sidebar_follow);
            let scroll_to_active =
                self.sidebar_follow.following() && (resumed || active != self.last_lyric);
            let seek = egui::ScrollArea::vertical()
                .id_salt(("lyric_lines", self.track_epoch))
                .show(ui, |ui| {
                    lyric_rows(
                        ui,
                        &self.lyrics,
                        active,
                        scroll_to_active,
                        [16.0, 20.0],
                        ui.visuals().hyperlink_color,
                    )
                })
                .inner;
            self.last_lyric = active;
            if let Some(position) = seek {
                self.sidebar_follow.resume();
                self.last_lyric = None;
                let duration = self.duration();
                self.seek(if duration == 0 {
                    position
                } else {
                    position.min(duration)
                });
            }
        }
    }
}

impl eframe::App for MusicApp {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        super::motion::configure(ctx, self.preferences.animation_mode);
        self.refresh_system_appearance(ctx);
        super::motion::update_theme(ctx);
        if let Some(ack) = self.update.startup_ack.take() {
            updater::acknowledge_startup(&self.vault.updates(), &ack);
        }
        if self
            .update
            .automatic_due
            .is_some_and(|due| Instant::now() >= due)
        {
            self.update.automatic_due = None;
            if self.preferences.auto_check_updates {
                self.check_updates(false);
            }
        }
        if !self.exiting
            && self.update.phase == UpdatePhase::Installing
            && ctx.input(|input| input.viewport().close_requested())
        {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if self.logging_out && ctx.input(|input| input.viewport().close_requested()) {
            self.close_after_logout = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        self.process_events(ctx);
        self.check_daily_date(ctx);
        self.update_media();
        self.update_desktop(ctx);
        self.show_mini_player(ctx);
        self.title_bar(ctx);
        self.appearance_window(ctx);
        self.failures_window(ctx);
        self.update_window(ctx);
        if !self.exiting
            && !self.logging_out
            && self.close_to_tray
            && self.update.phase != UpdatePhase::Installing
            && self.desktop.as_ref().is_some_and(Desktop::has_tray)
            && ctx.input(|input| input.viewport().close_requested())
        {
            self.persist();
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }
        if self.session.is_none() {
            self.login_view(ctx);
            self.show_notifications(ctx);
            return;
        }
        if self
            .search_due
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            self.search_now();
        }
        if self.dirty && self.saved_at.elapsed() >= Duration::from_secs(5) {
            self.persist();
        }
        if !ctx.wants_keyboard_input()
            && self.queue.current().is_some()
            && ctx.input(|input| input.key_pressed(egui::Key::Space))
        {
            self.toggle_playing();
        }
        self.render_library_shell(ctx);
        self.show_notifications(ctx);
        if self.playing || self.media.is_some() || self.dirty {
            ctx.request_repaint_after(Duration::from_millis(150));
        }
    }
}

impl MusicApp {
    fn show_notifications(&mut self, ctx: &egui::Context) {
        if let Some(message) = self.notice.take() {
            self.notifications.info(message);
        }
        for action in self.notifications.show(ctx, TITLE_BAR_HEIGHT + 14.0) {
            match action {
                TipAction::Playback(id) => {
                    if self.session.is_some()
                        && self.queue.current().is_some_and(|track| track.id == id)
                    {
                        self.stop_media();
                        self.open_media();
                    }
                }
                TipAction::Login => {
                    if self.session.is_none() && !self.logging_out {
                        self.connect(false);
                    }
                }
                TipAction::Page(page, number) => {
                    if self.session.is_some() && !self.loading {
                        if self.page == page {
                            let number = if number == self.page_number + 1 {
                                number
                            } else {
                                1
                            };
                            self.load_page(number);
                        } else {
                            self.open_page(page, true);
                        }
                    }
                }
                TipAction::Lyrics(epoch) => {
                    if epoch == self.track_epoch && !self.lyrics_loading {
                        self.request_lyrics();
                    }
                }
                TipAction::Favorite(epoch, id, on) => {
                    if epoch == self.session_epoch {
                        self.set_tracks_favorite(
                            &[Track {
                                id,
                                favorite: !on,
                                ..Default::default()
                            }],
                            on,
                        );
                    }
                }
                TipAction::CheckUpdates => self.check_updates(true),
                TipAction::DownloadUpdate => self.download_update(),
                TipAction::OpenUpdates => self.update.open = true,
            }
        }
    }

    fn title_bar(&mut self, ctx: &egui::Context) {
        let maximized = ctx.input(|input| input.viewport().maximized.unwrap_or(false));
        let library = self.session.is_some() && !self.lyrics_detail;
        let wide = ctx.screen_rect().width() >= SIDEBAR_BREAKPOINT;
        let background = if self.lyrics_detail {
            self.detail_background(ctx)
        } else {
            ctx.style().visuals.panel_fill
        };
        if library && ctx.input_mut(|input| input.consume_key(egui::Modifiers::CTRL, egui::Key::F))
        {
            self.search_focus = true;
        }

        egui::TopBottomPanel::top("custom-title-bar")
            .exact_height(TITLE_BAR_HEIGHT)
            .resizable(false)
            .show_separator_line(false)
            .frame(Frame::new().fill(background).inner_margin(0.0))
            .show(ctx, |ui| {
                let bar = ui.max_rect();
                let body = bar.shrink2(egui::vec2(12.0, 4.0));
                let surface = ui.visuals().widgets.noninteractive.bg_stroke.color;
                ui.painter()
                    .rect_filled(body, 10, surface.gamma_multiply(0.22));
                ui.allocate_ui_with_layout(
                    ui.available_size(),
                    Layout::left_to_right(Align::Center),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(16.0);
                        let (brand, brand_response) = ui.allocate_exact_size(
                            egui::vec2(110.0, TITLE_BAR_HEIGHT),
                            egui::Sense::click_and_drag(),
                        );
                        let logo = egui::Rect::from_center_size(
                            brand.left_center() + egui::vec2(12.0, 0.0),
                            egui::vec2(24.0, 24.0),
                        )
                        .round_to_pixels(ctx.pixels_per_point());
                        icons::app_logo(ui, logo);
                        paint_track_text(
                            ui,
                            brand.left() + 34.0,
                            brand.center().y,
                            72.0,
                            "飞牛音乐",
                            ui.visuals().text_color(),
                            14.0,
                        );
                        if brand_response.drag_started() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        if brand_response.double_clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                        }
                        ui.add_space(8.0);
                        if library {
                            let sidebar_label = if self.sidebar_collapsed {
                                "显示侧边栏（Ctrl+B）"
                            } else {
                                "隐藏侧边栏（Ctrl+B）"
                            };
                            if titlebar_button(ui, Icon::Sidebar, sidebar_label, false, wide, 36.0)
                            {
                                self.sidebar_collapsed = !self.sidebar_collapsed;
                                ctx.request_repaint();
                            }
                            ui.add_space(8.0);
                            if titlebar_button(
                                ui,
                                Icon::Back,
                                "后退（Alt+←）",
                                false,
                                !self.previous.is_empty(),
                                32.0,
                            ) {
                                self.travel(false);
                            }
                            if titlebar_button(
                                ui,
                                Icon::Forward,
                                "前进（Alt+→）",
                                false,
                                !self.forward.is_empty(),
                                32.0,
                            ) {
                                self.travel(true);
                            }

                            ui.add_space(12.0);
                            self.search_field(ui, (bar.width() * 0.29).clamp(160.0, 280.0));
                            ui.add_space(8.0);
                            if titlebar_button(
                                ui,
                                Icon::Refresh,
                                "刷新",
                                false,
                                !self.loading,
                                34.0,
                            ) {
                                self.open_page(self.page.clone(), false);
                            }
                            ui.add_space(8.0);
                        } else if self.lyrics_detail
                            && titlebar_button(
                                ui,
                                Icon::Back,
                                "退出播放详情（Esc）",
                                false,
                                true,
                                36.0,
                            )
                        {
                            self.lyrics_detail = false;
                            self.last_lyric = None;
                        }

                        const WINDOW_BUTTON_WIDTH: f32 = 40.0;
                        const RIGHT_PADDING: f32 = 16.0;
                        let drag_width =
                            (ui.available_width() - 3.0 * WINDOW_BUTTON_WIDTH - RIGHT_PADDING)
                                .max(0.0);
                        let (rect, drag) = ui.allocate_exact_size(
                            Vec2::new(drag_width, TITLE_BAR_HEIGHT),
                            egui::Sense::click_and_drag(),
                        );
                        let title = if self.lyrics_detail {
                            self.queue
                                .current()
                                .map(|track| format!("{} · {}", track.title, track.artist))
                                .unwrap_or_default()
                        } else if library {
                            if self.library_scroll >= 48.0 {
                                self.page.title().to_owned()
                            } else {
                                String::new()
                            }
                        } else {
                            String::new()
                        };
                        paint_track_text(
                            ui,
                            rect.left() + 6.0,
                            rect.center().y,
                            (rect.width() - 12.0).max(0.0),
                            &title,
                            widgets::secondary_text(ui),
                            13.0,
                        );
                        if drag.drag_started() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                        }
                        if drag.double_clicked() {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                        }

                        if titlebar_button(
                            ui,
                            Icon::WindowMinimize,
                            "最小化",
                            false,
                            true,
                            WINDOW_BUTTON_WIDTH,
                        ) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        let (resize_icon, resize_label) = if maximized {
                            (Icon::WindowRestore, "还原")
                        } else {
                            (Icon::WindowMaximize, "最大化")
                        };
                        if titlebar_button(
                            ui,
                            resize_icon,
                            resize_label,
                            false,
                            true,
                            WINDOW_BUTTON_WIDTH,
                        ) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                        }
                        if titlebar_button(
                            ui,
                            Icon::WindowClose,
                            "关闭",
                            true,
                            true,
                            WINDOW_BUTTON_WIDTH,
                        ) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                    },
                );
            });
    }

    fn render_library_shell(&mut self, ctx: &egui::Context) {
        let detail_changed = ctx.data_mut(|data| {
            let previous = data
                .get_temp_mut_or_insert_with(egui::Id::new("previous-detail-mode"), || {
                    self.lyrics_detail
                });
            let changed = *previous != self.lyrics_detail;
            *previous = self.lyrics_detail;
            changed
        });
        if detail_changed {
            ctx.data_mut(|data| {
                data.remove::<(egui::Id, f64)>(egui::Id::new("detail-reveal"));
                data.remove::<(egui::Id, f64)>(egui::Id::new("library-reveal"));
            });
        }
        if self.lyrics_detail
            && (self.queue.current().is_none()
                || ctx
                    .input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Escape)))
        {
            self.lyrics_detail = false;
            self.last_lyric = None;
        }
        let was_detail = self.lyrics_detail;
        if !was_detail {
            let (back, forward, collapse) = ctx.input_mut(|input| {
                let back = input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowLeft)
                    || input.pointer.button_clicked(egui::PointerButton::Extra1);
                let forward = input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowRight)
                    || input.pointer.button_clicked(egui::PointerButton::Extra2);
                let collapse = input.consume_key(egui::Modifiers::CTRL, egui::Key::B);
                (back, forward, collapse)
            });
            if back || forward {
                self.travel(!back);
            }
            if collapse && ctx.screen_rect().width() >= SIDEBAR_BREAKPOINT {
                self.sidebar_collapsed = !self.sidebar_collapsed;
            }
        }
        let compact = self.sidebar_collapsed || ctx.screen_rect().width() < SIDEBAR_BREAKPOINT;
        if !was_detail {
            self.sidebar(ctx, compact);
        }
        if self.session.is_none() {
            self.login_view(ctx);
            ctx.request_repaint();
            return;
        }
        if was_detail != self.lyrics_detail {
            ctx.request_repaint();
        }
        let turning = self.lyrics_detail
            && ctx.style().animation_time > 0.0
            && self.playing
            && self.media_open
            && !ctx.input(|input| input.viewport().minimized.unwrap_or(false))
            && self.media.as_ref().is_some_and(Media::is_playing);
        let record_angle = self.detail_record.advance(ctx, self.track_epoch, turning);
        if self.lyrics_detail {
            self.lyrics_detail_view(ctx, record_angle);
        } else {
            self.player_bar(ctx);
            self.side_content(ctx);
            self.library_view(ctx);
        }
    }
}

impl Drop for MusicApp {
    fn drop(&mut self) {
        self.persist();
        self.stop_media();
        self.browser.stop();
    }
}

fn lyric_follow_ui(ui: &mut egui::Ui, follow: &mut LyricFollow) -> bool {
    let mut resumed = false;
    // Keep the header height fixed so entering browse mode doesn't shift lines.
    ui.allocate_ui_with_layout(
        Vec2::new(ui.available_width(), 30.0),
        Layout::left_to_right(Align::Center),
        |ui| {
            ui.set_min_height(30.0);
            if !follow.following() && widgets::pill(ui, Icon::Locate, "回到当前歌词").clicked()
            {
                follow.resume();
                resumed = true;
            }
        },
    );
    let region = ui.available_rect_before_wrap();
    let manual = ui.input(|input| {
        input.pointer.hover_pos().is_some_and(|pointer| {
            region.contains(pointer)
                && (input.raw_scroll_delta.y != 0.0
                    || (input.pointer.primary_down()
                        && input.pointer.is_decidedly_dragging()
                        && input.pointer.delta().y != 0.0))
        })
    });
    if manual {
        follow.pause();
        resumed = false;
        ui.ctx().request_repaint();
    }
    resumed
}

fn lyric_rows(
    ui: &mut egui::Ui,
    lines: &[LyricLine],
    active: Option<usize>,
    scroll_to_active: bool,
    sizes: [f32; 2],
    highlight: Color32,
) -> Option<u64> {
    let motion = ui.style().animation_time > 0.0;
    let scroll = if motion {
        egui::style::ScrollAnimation::duration(0.40)
    } else {
        egui::style::ScrollAnimation::none()
    };
    let width = ui.available_width();
    let indent = 8.0;
    let wrap = (width - indent - 4.0).max(1.0);
    let low = widgets::secondary_text(ui).lerp_to_gamma(ui.visuals().panel_fill, 0.22);
    let mut seek = None;
    for (index, line) in lines.iter().enumerate() {
        let current = active == Some(index);
        let layout = |ui: &egui::Ui, size| {
            ui.painter().layout_job(egui::text::LayoutJob::simple(
                line.text.clone(),
                egui::FontId::proportional(size),
                Color32::PLACEHOLDER,
                wrap,
            ))
        };
        // Reserve the largest text size so animating the text can't shift the scroll target.
        let full = layout(ui, sizes[1]);
        let timed = line.position_ms.is_some();
        let (rect, row) = ui.allocate_exact_size(
            Vec2::new(width, full.size().y.max(sizes[1]) + 12.0),
            if timed {
                egui::Sense::click()
            } else {
                egui::Sense::hover()
            },
        );
        row.widget_info(|| {
            egui::WidgetInfo::labeled(
                if timed {
                    egui::WidgetType::Button
                } else {
                    egui::WidgetType::Label
                },
                ui.is_enabled(),
                &line.text,
            )
        });
        if timed && row.clicked() {
            seek = line.position_ms;
        }
        if scroll_to_active && current {
            row.scroll_to_me_animation(Some(Align::Center), scroll);
        }
        let emphasis = ui.ctx().animate_bool_with_time_and_easing(
            row.id.with("lyric-emphasis"),
            current,
            ui.style().animation_time * 1.8,
            egui::emath::easing::quadratic_out,
        );
        if ui.is_rect_visible(rect) {
            let size = egui::lerp(sizes[0]..=sizes[1], emphasis).round();
            let galley = if size == sizes[1] {
                full
            } else {
                layout(ui, size)
            };
            let x = rect.left() + indent * emphasis;
            let y = rect.center().y - galley.size().y * 0.5;
            let position = egui::pos2(x, y).round_to_pixels(ui.ctx().pixels_per_point());
            let color = low.lerp_to_gamma(highlight, emphasis);
            ui.painter()
                .with_clip_rect(rect)
                .galley(position, galley, color);
        }
    }
    seek
}

fn lyric_skeleton(ui: &mut egui::Ui) {
    for ratio in [0.7, 0.9, 0.6, 0.8, 0.65, 0.85] {
        let (rect, _) = ui.allocate_exact_size(
            Vec2::new(ui.available_width() * ratio, 20.0),
            egui::Sense::hover(),
        );
        super::motion::skeleton(ui, rect, 6);
        ui.add_space(20.0);
    }
}

fn titlebar_button(
    ui: &mut egui::Ui,
    icon: Icon,
    label: &str,
    close: bool,
    enabled: bool,
    width: f32,
) -> bool {
    ui.add_enabled_ui(enabled, |ui| {
        let (rect, response) = ui.allocate_exact_size(Vec2::new(width, 34.0), egui::Sense::click());
        response
            .widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Button, enabled, label));
        if ui.is_rect_visible(rect) {
            if response.hovered() || response.has_focus() || response.is_pointer_button_down_on() {
                let fill = if close {
                    Color32::from_rgb(196, 43, 52)
                } else if ui.visuals().dark_mode {
                    Color32::from_white_alpha(20)
                } else {
                    Color32::from_black_alpha(12)
                };
                ui.painter().rect_filled(rect.shrink(1.0), 8.0, fill);
            }
            let color = if !enabled {
                widgets::secondary_text(ui).gamma_multiply(0.48)
            } else if close && (response.hovered() || response.is_pointer_button_down_on()) {
                Color32::WHITE
            } else {
                ui.visuals().text_color()
            };
            icons::glyph(ui, rect.center(), icon, color);
        }
        response
            .on_hover_text(label)
            .on_disabled_hover_text(label)
            .clicked()
    })
    .inner
}

fn track_drop(ui: &egui::Ui, response: &egui::Response, session: u64) -> Option<Arc<TrackDrag>> {
    if response.dnd_hover_payload::<TrackDrag>().is_some() {
        ui.painter().rect_stroke(
            response.rect.shrink(1.0),
            7.0,
            egui::Stroke::new(1.5_f32, ACCENT),
            egui::StrokeKind::Inside,
        );
    }
    response
        .dnd_release_payload::<TrackDrag>()
        .filter(|payload| payload.session == session)
}

fn track_actions(ui: &mut egui::Ui, count: usize) -> Option<TrackAction> {
    widgets::menu(
        ui,
        &if count > 1 {
            format!("已选 {count} 首歌曲")
        } else {
            "歌曲操作".to_owned()
        },
    );
    for (icon, label, action) in [
        (Icon::Next, "下一首播放", TrackAction::Next),
        (Icon::Queue, "添加到播放列表末尾", TrackAction::Queue),
        (Icon::Heart, "添加到喜欢的歌曲", TrackAction::Favorite(true)),
        (
            Icon::HeartOff,
            "从喜欢的歌曲移除",
            TrackAction::Favorite(false),
        ),
    ] {
        if widgets::action(ui, icon, label, None, widgets::Row::Action).clicked() {
            ui.close_menu();
            return Some(action);
        }
    }
    None
}

fn paint_track_text(
    ui: &egui::Ui,
    x: f32,
    y: f32,
    width: f32,
    text: &str,
    color: Color32,
    size: f32,
) {
    let color = if color == ui.visuals().weak_text_color() {
        widgets::secondary_text(ui)
    } else {
        color
    };
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.into(),
        egui::FontId::proportional(size.max(12.0)),
        color,
    );
    job.wrap.max_width = (width - 12.0).max(0.0);
    job.wrap.max_rows = 1;
    let galley = ui.painter().layout_job(job);
    let position =
        egui::pos2(x + 5.0, y - galley.size().y * 0.5).round_to_pixels(ui.ctx().pixels_per_point());
    ui.painter().galley(position, galley, color);
}

fn playback_slider(
    ui: &mut egui::Ui,
    width: f32,
    accent: bool,
    add: impl FnOnce(&mut egui::Ui) -> egui::Response,
) -> egui::Response {
    ui.scope(|ui| {
        ui.spacing_mut().slider_width = width;
        ui.spacing_mut().slider_rail_height = 4.0;
        ui.spacing_mut().interact_size.y = 22.0;
        let visuals = ui.visuals_mut();
        visuals.widgets.inactive.corner_radius = CornerRadius::same(2);
        if !visuals.dark_mode {
            visuals.widgets.inactive.bg_fill = Color32::from_gray(215);
            visuals.widgets.inactive.fg_stroke.color = Color32::from_gray(100);
        }
        visuals.selection.bg_fill = if accent {
            visuals.hyperlink_color
        } else {
            visuals.weak_text_color()
        };
        add(ui)
    })
    .inner
}

fn scrub_position(rect: egui::Rect, pointer: f32, duration: u64) -> u64 {
    // egui's circular handle is inset by its radius at both ends of the slider.
    let inset = rect.height() / 2.5;
    let ratio = egui::remap_clamp(
        pointer,
        (rect.left() + inset)..=(rect.right() - inset),
        0.0..=1.0,
    );
    (f64::from(ratio) * duration as f64).round() as u64
}

fn clock(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lyric_browsing_pauses_only_for_scroll_inside_the_lyrics() {
        let ctx = egui::Context::default();
        let mut follow = LyricFollow::default();
        for (pointer, expected) in [
            (egui::pos2(650.0, 120.0), true),
            (egui::pos2(100.0, 120.0), false),
        ] {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(500.0, 500.0),
                    )),
                    events: vec![
                        egui::Event::PointerMoved(pointer),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: egui::vec2(0.0, -80.0),
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        lyric_follow_ui(ui, &mut follow);
                    });
                },
            );
            assert_eq!(follow.following(), expected);
        }
        follow.resume();
        assert!(follow.following());
    }

    #[test]
    #[ignore = "interactive mock-only preview; requires 127.0.0.1:5667 and an empty FNMUSIC_DATA_DIR"]
    fn mock_experience_preview() {
        use winit::platform::windows::EventLoopBuilderExtWindows as _;
        let root = PathBuf::from(std::env::var_os("FNMUSIC_DATA_DIR").unwrap());
        assert!(
            !root.join("session.bin").exists(),
            "use an empty preview directory"
        );
        let _apartment = super::super::media::Apartment::new().unwrap();
        struct Preview {
            app: MusicApp,
            started: Instant,
            stage: u8,
        }
        impl eframe::App for Preview {
            fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
                self.app.update(ctx, frame);
                if self.stage == 0 && self.app.session.is_some() {
                    self.app.open_page(Page::Tracks, false);
                    self.stage = 1;
                } else if self.stage == 1 && !self.app.listing.tracks.is_empty() {
                    self.app.queue.volume = 0.0;
                    self.app.play_track(0);
                    self.app.lyrics_detail = true;
                    self.stage = 2;
                }
                if self.started.elapsed() >= Duration::from_secs(180) {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        eframe::run_native(
            "FnMusic 动效预览",
            eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default()
                    .with_inner_size([1200.0, 800.0])
                    .with_decorations(false),
                event_loop_builder: Some(Box::new(|builder| {
                    builder.with_any_thread(true);
                })),
                ..Default::default()
            },
            Box::new(|cc| {
                super::super::install_chinese_fonts(&cc.egui_ctx);
                let mut app = MusicApp::new(cc.egui_ctx.clone())?;
                let credentials = app.runtime.block_on(async {
                    let base = api::normalize_base("127.0.0.1:5667")?;
                    let authorization = app.api.authorization(&base).await?;
                    let response = reqwest::Client::builder()
                        .redirect(reqwest::redirect::Policy::none())
                        .build()
                        .unwrap()
                        .get(authorization.sign_in.clone())
                        .send()
                        .await
                        .unwrap();
                    let callback =
                        url::Url::parse(response.headers()["location"].to_str().unwrap()).unwrap();
                    let code = authorization.callback_code(&callback).unwrap()?;
                    app.api.exchange(base, random_id(), random_id(), code).await
                })?;
                app.vault.save(&credentials)?;
                app.server_input = credentials.base.to_string();
                app.saved = Some(credentials);
                app.connect(true);
                Ok(Box::new(Preview {
                    app,
                    started: Instant::now(),
                    stage: 0,
                }))
            }),
        )
        .unwrap();
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and an empty FNMUSIC_DATA_DIR"]
    fn native_window_hides_and_reactivates() {
        use raw_window_handle::HasWindowHandle;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsWindowVisible};
        use winit::platform::windows::EventLoopBuilderExtWindows as _;
        let root = PathBuf::from(std::env::var_os("FNMUSIC_DATA_DIR").unwrap());
        assert!(
            !root.join("session.bin").exists(),
            "use an empty test directory"
        );
        let _apartment = super::super::media::Apartment::new().unwrap();
        struct Harness {
            app: MusicApp,
            hwnd: HWND,
            stage: Arc<AtomicUsize>,
            at: Instant,
        }
        impl eframe::App for Harness {
            fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
                self.app.update(ctx, frame);
                match self.stage.load(Ordering::SeqCst) {
                    0 if self.at.elapsed() > Duration::from_millis(300)
                        && unsafe { IsWindowVisible(self.hwnd) }.as_bool() =>
                    {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        self.stage.store(1, Ordering::SeqCst);
                        self.at = Instant::now();
                    }
                    1 if self.at.elapsed() > Duration::from_millis(600) => {
                        assert!(
                            !unsafe { IsWindowVisible(self.hwnd) }.as_bool(),
                            "close should hide the window"
                        );
                        assert!(
                            Vault::open_or_activate().unwrap().is_none(),
                            "second launch should signal the existing instance"
                        );
                        self.stage.store(2, Ordering::SeqCst);
                        self.at = Instant::now();
                    }
                    2 if self.at.elapsed() > Duration::from_millis(900) => {
                        assert!(
                            unsafe { IsWindowVisible(self.hwnd) }.as_bool(),
                            "second launch should reveal the window"
                        );
                        self.app.set_close_preference(false);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                        self.stage.store(3, Ordering::SeqCst);
                    }
                    _ => {}
                }
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }
        let stage = Arc::new(AtomicUsize::new(0));
        let result = stage.clone();
        eframe::run_native(
            "FnMusic 系统集成验证",
            eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default().with_inner_size([800.0, 600.0]),
                event_loop_builder: Some(Box::new(|builder| {
                    builder.with_any_thread(true);
                })),
                ..Default::default()
            },
            Box::new(move |cc| {
                let mut app = MusicApp::new(cc.egui_ctx.clone())?;
                let raw_window_handle::RawWindowHandle::Win32(handle) =
                    cc.window_handle().unwrap().as_raw()
                else {
                    panic!("Windows required")
                };
                let hwnd = HWND(handle.hwnd.get() as *mut _);
                app.install_desktop(hwnd);
                assert!(app.desktop.as_ref().unwrap().has_tray());
                Ok(Box::new(Harness {
                    app,
                    hwnd,
                    stage,
                    at: Instant::now(),
                }))
            }),
        )
        .unwrap();
        assert_eq!(result.load(Ordering::SeqCst), 3);
    }

    #[test]
    #[ignore = "requires the automatic mock NAS on 127.0.0.1:5667 and an empty FNMUSIC_DATA_DIR"]
    fn mock_app_playback_restore_and_logout() {
        let root = PathBuf::from(std::env::var_os("FNMUSIC_DATA_DIR").unwrap());
        assert!(
            !root.join("session.bin").exists(),
            "use an empty test data directory"
        );
        use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED).unwrap();
        }
        let _apartment = super::super::media::Apartment;
        let ctx = egui::Context::default();
        let mut app = MusicApp::new(ctx.clone()).unwrap();
        let base = api::normalize_base("127.0.0.1:5667").unwrap();
        app.runtime.block_on(async {
            let profile = random_id();
            let request = app.api.authorization(&base).await.unwrap();
            let code = app
                .browser
                .authorize(request, profile.clone(), true)
                .await
                .unwrap();
            let credentials = app
                .api
                .exchange(base, random_id(), profile, code)
                .await
                .unwrap();
            app.vault.save(&credentials).unwrap();
        });

        app.server_input = "127.0.0.1:5667".into();
        app.connect(true);
        wait(&mut app, &ctx, "restore and load home", |app| {
            app.session.is_some() && !app.listing.albums.is_empty()
        });
        app.open_page(Page::Tracks, true);
        wait(&mut app, &ctx, "load tracks", |app| {
            !app.listing.tracks.is_empty()
        });
        verify_library_shell(&mut app, &ctx);
        verify_track_selection(&mut app, &ctx);
        app.search = app.listing.tracks[0].title.clone();
        app.search_now();
        wait(&mut app, &ctx, "search Chinese title", |app| {
            !app.listing.tracks.is_empty()
        });
        let track = app.listing.tracks[0].clone();
        app.favorite(&track);
        wait(&mut app, &ctx, "toggle favorite", |app| {
            app.listing.tracks[0].favorite != track.favorite
        });
        app.queue.volume = 0.0;
        app.play_track(0);
        wait(&mut app, &ctx, "play track and load lyrics", |app| {
            app.queue.position_ms > 200 && !app.lyrics.is_empty()
        });
        let lyric_position = app
            .lyrics
            .iter()
            .filter_map(|line| line.position_ms)
            .find(|&position| position > 1_000)
            .unwrap();
        app.seek(lyric_position);
        wait(&mut app, &ctx, "seek to a lyric", |app| {
            app.queue.position_ms >= lyric_position + 150
        });
        verify_player_controls(&mut app);
        verify_lyrics_detail_entry(&mut app);
        app.system_command(Command::Pause, &ctx);
        assert!(!app.playing);
        app.system_command(Command::Play, &ctx);
        assert!(app.playing);
        app.system_command(Command::Seek(lyric_position), &ctx);
        assert_eq!(app.queue.position_ms, lyric_position);
        app.update_desktop(&ctx);
        assert!(app.window_title.contains(&track.title));
        app.locate_current(&ctx);
        assert!(app.panel == Panel::Queue && !app.lyrics_detail && app.locate_queue);
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    Vec2::new(1200.0, 800.0),
                )),
                ..Default::default()
            },
            |ctx| app.render_library_shell(ctx),
        );
        assert!(!app.locate_queue);
        app.sleep_timer = SleepTimer::Deadline(Instant::now(), 0);
        app.update_media();
        assert!(!app.playing);
        assert_eq!(app.queue.current().unwrap().id, track.id);
        assert!(app.queue.position_ms >= lyric_position.saturating_sub(100));
        assert!(matches!(app.sleep_timer, SleepTimer::Off));
        app.system_command(Command::Play, &ctx);
        app.queue.clear_after_playback = true;
        app.set_close_preference(false);
        assert!(!app.vault.preferences().close_to_tray);
        app.toggle_playing();
        app.persist();
        drop(app);

        let mut restarted = MusicApp::new(ctx.clone()).unwrap();
        wait(&mut restarted, &ctx, "restore after restart", |app| {
            app.session.is_some()
        });
        assert_eq!(restarted.queue.current().unwrap().id, track.id);
        assert!(restarted.queue.position_ms >= lyric_position.saturating_sub(100));
        assert!(!restarted.playing);
        assert!(!restarted.close_to_tray);
        assert!(restarted.queue.clear_after_playback);
        restarted.sleep_timer = SleepTimer::EndOfTrack;
        restarted.disconnect(true);
        assert!(matches!(restarted.sleep_timer, SleepTimer::Off));
        wait(&mut restarted, &ctx, "logout", |app| !app.auth_busy);
        assert_eq!(restarted.notice.as_deref(), Some("已退出登录"));
        assert!(!root.join("session.bin").exists());
    }

    fn verify_library_shell(app: &mut MusicApp, events_ctx: &egui::Context) {
        let draw = |app: &mut MusicApp, ctx: &egui::Context, width, events| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(width, 640.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| app.render_library_shell(ctx),
            );
        };
        let panel = |ctx: &egui::Context, id: &str| {
            egui::panel::PanelState::load(ctx, egui::Id::new(id)).map(|state| state.rect)
        };
        app.panel = Panel::Lyrics;
        for (width, sidebar_width, docked) in [
            (979.0, 64.0, false),
            (980.0, SIDEBAR_WIDTH, false),
            (1239.0, SIDEBAR_WIDTH, false),
            (1240.0, SIDEBAR_WIDTH, true),
        ] {
            let ctx = egui::Context::default();
            draw(app, &ctx, width, Vec::new());
            let sidebar = panel(&ctx, "sidebar").unwrap();
            let player = panel(&ctx, "player").unwrap();
            assert_eq!(sidebar.width(), sidebar_width);
            assert_eq!(sidebar.bottom(), 640.0);
            assert_eq!(player.left(), sidebar.right());
            assert_eq!(panel(&ctx, "playing_details").is_some(), docked);
        }
        app.panel = Panel::None;
        let ctx = egui::Context::default();
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: Some(key),
            pressed: true,
            repeat: false,
            modifiers,
        };
        draw(
            app,
            &ctx,
            1200.0,
            vec![key(egui::Key::B, egui::Modifiers::CTRL)],
        );
        assert_eq!(panel(&ctx, "sidebar").unwrap().width(), 64.0);
        app.sidebar_collapsed = false;

        app.load_page(2);
        wait(app, events_ctx, "load the second track page", |app| {
            app.page_number == 2
        });
        app.restore_scroll = Some(400.0);
        draw(app, &ctx, 1200.0, Vec::new());
        assert!((app.library_scroll - 400.0).abs() < 1.0);
        let track_count = app.listing.tracks.len();
        app.open_page(Page::Albums, true);
        wait(app, events_ctx, "open albums", |app| app.page_number == 1);

        draw(
            app,
            &ctx,
            1200.0,
            vec![key(egui::Key::ArrowLeft, egui::Modifiers::ALT)],
        );
        assert_eq!(app.page, Page::Tracks);
        assert_eq!(app.listing.tracks.len(), track_count);
        assert!((app.library_scroll - 400.0).abs() < 1.0);
        draw(
            app,
            &ctx,
            1200.0,
            vec![key(egui::Key::ArrowRight, egui::Modifiers::ALT)],
        );
        assert_eq!(app.page, Page::Albums);
        let pos = egui::pos2(350.0, 120.0);
        for pressed in [true, false] {
            draw(
                app,
                &ctx,
                1200.0,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Extra1,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
            );
        }
        assert_eq!(app.page, Page::Tracks);
        assert!((app.library_scroll - 400.0).abs() < 1.0);
    }

    fn verify_track_selection(app: &mut MusicApp, events_ctx: &egui::Context) {
        let ctx = egui::Context::default();
        let mut list = egui::Id::NULL;
        let mut draw = |app: &mut MusicApp, modifiers, events| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(720.0, 500.0),
                    )),
                    modifiers,
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        list = ui.make_persistent_id("track-list");
                        app.track_list(ui);
                    });
                },
            );
            list
        };
        let list_id = draw(app, egui::Modifiers::NONE, Vec::new());
        let center = |index: usize| {
            ctx.read_response(list_id.with(index))
                .unwrap()
                .rect
                .center()
        };
        for (index, modifiers) in [(0, egui::Modifiers::NONE), (2, egui::Modifiers::CTRL)] {
            let pos = center(index);
            for pressed in [true, false] {
                draw(
                    app,
                    modifiers,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers,
                        },
                    ],
                );
            }
        }
        assert_eq!(app.track_table.selected.len(), 2);
        let shift = egui::Modifiers::SHIFT;
        draw(
            app,
            shift,
            vec![egui::Event::Key {
                key: egui::Key::ArrowDown,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: shift,
            }],
        );
        assert_eq!(app.track_table.cursor(&app.listing.tracks), Some(3));
        let selected = app.selected_tracks();
        assert_eq!(selected.len(), 2);
        app.apply_track_action(TrackAction::Next);
        let queued: Vec<_> = app
            .queue
            .entries()
            .map(|(_, track, _)| track.id.as_str())
            .collect();
        assert_eq!(
            queued,
            selected
                .iter()
                .map(|track| track.id.as_str())
                .collect::<Vec<_>>()
        );

        wait(app, events_ctx, "load sidebar playlists", |app| {
            !app.sidebar_playlists.is_empty()
        });
        let playlist = app.sidebar_playlists[0].clone();
        app.add_to_playlist(playlist.clone(), &selected);
        wait(
            app,
            events_ctx,
            "add the selected tracks to the playlist",
            |app| app.playlist_pending.is_empty(),
        );
        let loaded = app
            .runtime
            .block_on(library::load(
                app.session.as_ref().unwrap(),
                &Page::Detail(playlist),
                1,
            ))
            .unwrap();
        assert!(
            selected
                .iter()
                .all(|track| loaded.tracks.iter().any(|added| added.id == track.id))
        );
    }

    #[test]
    fn scrub_preview_matches_the_slider_handle_range() {
        let rect = egui::Rect::from_min_size(egui::pos2(20.0, 10.0), Vec2::new(200.0, 22.0));
        assert_eq!(scrub_position(rect, 20.0, 120_000), 0);
        assert_eq!(scrub_position(rect, rect.center().x, 120_000), 60_000);
        assert_eq!(scrub_position(rect, 220.0, 120_000), 120_000);
    }

    fn verify_player_controls(app: &mut MusicApp) {
        let ctx = egui::Context::default();
        let draw = |app: &mut MusicApp, events| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(760.0, 560.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| app.player_bar(ctx),
            );
        };
        draw(app, Vec::new());
        let bar = egui::panel::PanelState::load(&ctx, egui::Id::new("player"))
            .unwrap()
            .rect;
        let transport = ctx
            .read_response(egui::Id::new("transport-playback"))
            .unwrap()
            .rect;
        assert!(
            (transport.center().x - bar.center().x).abs() < 1.0,
            "transport should be centered: {transport:?}, player: {bar:?}"
        );
        let pos = transport.center();
        for expected in [false, true] {
            for pressed in [true, false] {
                draw(
                    app,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert_eq!(
                app.playing, expected,
                "central transport click did not toggle playback"
            );
        }
        app.set_volume(0.37);
        app.set_volume(0.0);
        assert_eq!(app.volume_before_mute, 0.37);
        app.set_volume(0.0);
    }

    fn verify_lyrics_detail_entry(app: &mut MusicApp) {
        let ctx = egui::Context::default();
        let track = app.queue.current().cloned().unwrap();
        let mut bounds = egui::Rect::NOTHING;
        let mut draw = |app: &mut MusicApp, events| {
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        Vec2::new(760.0, 560.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        bounds = ui
                            .horizontal(|ui| app.player_song_info(ui, Some(&track)))
                            .response
                            .rect;
                    });
                },
            );
            bounds.left_top()
        };
        let origin = draw(app, Vec::new());
        for offset in [
            Vec2::new(24.0, 24.0),
            Vec2::new(65.0, 8.0),
            Vec2::new(65.0, 24.0),
        ] {
            app.lyrics_detail = false;
            let pos = origin + offset;
            for pressed in [true, false] {
                draw(
                    app,
                    vec![
                        egui::Event::PointerMoved(pos),
                        egui::Event::PointerButton {
                            pos,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                );
            }
            assert!(
                app.lyrics_detail,
                "song info click at {offset:?} did not open lyrics"
            );
        }
    }

    fn wait(
        app: &mut MusicApp,
        ctx: &egui::Context,
        stage: &str,
        ready: impl Fn(&MusicApp) -> bool,
    ) {
        let start = Instant::now();
        loop {
            app.process_events(ctx);
            app.update_media();
            if ready(app) {
                return;
            }
            assert!(
                start.elapsed() < Duration::from_secs(18),
                "mock app timed out at {stage}: {:?}, playback position {} ms",
                app.notice.as_ref().or(app.page_error.as_ref()),
                app.queue.position_ms
            );
            std::thread::sleep(Duration::from_millis(30));
        }
    }
}
