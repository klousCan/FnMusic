use std::{
    cell::Cell,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Color32, FontId, Rect, Sense, Stroke, StrokeKind, TextureHandle, pos2, vec2,
};
use fnmusic::library::Track;
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            ClientToScreen, GetMonitorInfoW, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY,
            MONITORINFO, MonitorFromPoint,
        },
        System::Threading::GetCurrentThreadId,
        UI::{
            HiDpi::{GetDpiForSystem, GetDpiForWindow},
            Input::KeyboardAndMouse::{
                GetAsyncKeyState, GetCapture, ReleaseCapture, SetCapture, VK_LBUTTON, VK_RBUTTON,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::{
                AppendMenuW, CreatePopupMenu, DestroyMenu, EnumThreadWindows, GA_ROOT, GWL_EXSTYLE,
                GWL_STYLE, GetAncestor, GetClientRect, GetCursorPos, GetPropW, GetSystemMetrics,
                GetWindowLongPtrW, GetWindowRect, GetWindowTextW, GetWindowThreadProcessId,
                IsWindowVisible, KillTimer, MA_NOACTIVATE, MF_CHECKED, MF_STRING, RemovePropW,
                SM_SWAPBUTTON, STYLESTRUCT, SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE,
                SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SetPropW, SetTimer, SetWindowLongPtrW,
                SetWindowPos, SetWindowTextW, ShowWindow, TPM_NONOTIFY, TPM_RETURNCMD,
                TPM_RIGHTBUTTON, TrackPopupMenu, WM_CANCELMODE, WM_CAPTURECHANGED, WM_ERASEBKGND,
                WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_NCDESTROY,
                WM_STYLECHANGING, WM_TIMER, WS_CAPTION, WS_EX_APPWINDOW, WS_EX_NOACTIVATE,
                WS_EX_TOOLWINDOW, WindowFromPoint,
            },
        },
    },
    core::{BOOL, PCWSTR, w},
};

use super::{
    artwork,
    desktop::set_rounded_region,
    icons::{self, Icon},
    vault::MiniPlayerPreferences,
    widgets,
};

const WIDTH: f32 = 260.0;
const HEIGHT: f32 = 56.0;
const CORNER_RADIUS: u8 = 11;
const PLAY_CENTER_FROM_RIGHT: f32 = 98.0;
const DRAG_SUBCLASS_ID: usize = 1;
const DRAG_TIMER_ID: usize = 0x464e;
const TITLE: &str = "桌面播放精灵 · 飞牛音乐";
const TITLE_WIDE: PCWSTR = w!("桌面播放精灵 · 飞牛音乐");
const MINI_PLAYER_MARKER: PCWSTR = w!("FnMusic.MiniPlayer");
static ICON: OnceLock<Option<Arc<egui::IconData>>> = OnceLock::new();

#[derive(Clone, Copy)]
struct Drag {
    hwnd: HWND,
    offset: POINT,
}

thread_local! {
    static DRAG: Cell<Option<Drag>> = const { Cell::new(None) };
}

pub enum Action {
    Previous,
    TogglePlayback,
    Next,
    OpenDetails,
    ToggleLyrics,
    ToggleTopmost,
    Hide,
}

pub struct NowPlaying<'a> {
    pub track: Option<&'a Track>,
    pub cover: Option<&'a TextureHandle>,
    pub cover_color: Option<Color32>,
    pub playing: bool,
    pub lyric: Option<&'a str>,
}

#[derive(Default)]
pub struct Window {
    placed: bool,
    last_position: Option<([i32; 2], Instant)>,
    rounded: Option<(HWND, i32, i32, u32)>,
    drag_window: Option<HWND>,
}

impl Window {
    pub fn show(
        &mut self,
        ctx: &egui::Context,
        preferences: MiniPlayerPreferences,
        now: NowPlaying<'_>,
    ) -> (Option<Action>, Option<[i32; 2]>) {
        let lyric = now.lyric.filter(|_| preferences.show_lyrics);
        let size = vec2(WIDTH, HEIGHT);
        let mut builder = egui::ViewportBuilder::default()
            .with_title(TITLE)
            .with_decorations(false)
            .with_resizable(false)
            .with_active(false)
            .with_visible(false)
            .with_taskbar(false)
            .with_inner_size(size)
            .with_window_level(if preferences.always_on_top {
                egui::WindowLevel::AlwaysOnTop
            } else {
                egui::WindowLevel::Normal
            });
        if let Some(icon) = ICON.get_or_init(|| icons::window_icon().map(Arc::new)) {
            builder = builder.with_icon(icon.clone());
        }
        let (mut action, position, open_menu) = ctx.show_viewport_immediate(
            egui::ViewportId::from_hash_of("fnmusic-mini-player"),
            builder,
            |ctx, class| {
                if class == egui::ViewportClass::Embedded {
                    return (None, None, false);
                }
                let viewport = ctx.input(|input| input.viewport().clone());
                if viewport.close_requested() {
                    return (Some(Action::Hide), None, false);
                }
                let position = self.place(ctx, viewport.outer_rect, preferences.position, size);
                let action = egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ctx, |ui| card(ui, &now, lyric))
                    .inner;
                let open_menu = ctx.input(|input| input.pointer.secondary_clicked());
                (action, position, open_menu)
            },
        );
        if !matches!(action, Some(Action::Hide)) {
            self.configure_native_window();
        }
        if open_menu {
            action = native_menu(preferences);
        }
        (action, position)
    }

    fn configure_native_window(&mut self) {
        let mut rect = RECT::default();
        let Some(hwnd) = native_window() else {
            return;
        };
        if unsafe { GetWindowRect(hwnd, &mut rect) }.is_err() {
            return;
        }
        unsafe {
            let current = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let tool = (current | (WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE).0 as isize)
                & !(WS_EX_APPWINDOW.0 as isize);
            let frame = GetWindowLongPtrW(hwnd, GWL_STYLE);
            let frameless = frame & !(WS_CAPTION.0 as isize);
            if frame != frameless {
                SetWindowLongPtrW(hwnd, GWL_STYLE, frameless);
            }
            if current != tool {
                SetWindowLongPtrW(hwnd, GWL_EXSTYLE, tool);
            }
            if current != tool || frame != frameless {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                );
            }
        }
        if self.drag_window != Some(hwnd) {
            self.drag_window =
                unsafe { SetWindowSubclass(hwnd, Some(drag_subclass), DRAG_SUBCLASS_ID, 0) }
                    .as_bool()
                    .then_some(hwnd);
        }
        if self.drag_window == Some(hwnd) {
            unsafe {
                // The title identifies the hidden window on creation. Use a window property
                // once it has been found so Shell has no caption to show as a tooltip.
                if GetPropW(hwnd, MINI_PLAYER_MARKER).is_invalid()
                    && SetPropW(hwnd, MINI_PLAYER_MARKER, Some(HANDLE(hwnd.0))).is_ok()
                {
                    let _ = SetWindowTextW(hwnd, w!(""));
                }
            }
        }
        let width = rect.right - rect.left;
        let height = rect.bottom - rect.top;
        let dpi = unsafe { GetDpiForWindow(hwnd) }.max(96);
        let geometry = (hwnd, width, height, dpi);
        if width > 0 && height > 0 && self.rounded != Some(geometry) {
            let diameter = (2 * u32::from(CORNER_RADIUS) * dpi / 96) as i32;
            if set_rounded_region(hwnd, width, height, diameter) {
                self.rounded = Some(geometry);
            }
        }
        // Show after setting the tool-window style so Shell never sees an ordinary app window.
        if !unsafe { IsWindowVisible(hwnd) }.as_bool() {
            let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
        }
    }

    fn place(
        &mut self,
        ctx: &egui::Context,
        outer: Option<Rect>,
        saved: Option<[i32; 2]>,
        size: egui::Vec2,
    ) -> Option<[i32; 2]> {
        if DRAG.get().is_some() {
            return None;
        }
        let scale = ctx.pixels_per_point();
        let Some(outer) = outer else { return None };
        let current = [
            (outer.min.x * scale).round() as i32,
            (outer.min.y * scale).round() as i32,
        ];
        if !self.placed {
            self.placed = true;
            let primary_scale = unsafe { GetDpiForSystem() }.max(96) as f32 / 96.0;
            if let Some(position) =
                restore_position(saved, size, scale, primary_scale * ctx.zoom_factor())
            {
                move_to(ctx, position, scale);
                self.last_position = Some((position, Instant::now()));
                ctx.request_repaint_after(Duration::from_millis(450));
                return None;
            }
        }

        let now = Instant::now();
        let (position, changed) = self.last_position.get_or_insert((current, now));
        if *position != current {
            (*position, *changed) = (current, now);
        }
        let delay = Duration::from_millis(450);
        if now.duration_since(*changed) < delay {
            ctx.request_repaint_after(delay.saturating_sub(now.duration_since(*changed)));
            return None;
        }
        let center = [
            (outer.center().x * scale).round() as i32,
            (outer.center().y * scale).round() as i32,
        ];
        if work_area(center, false).is_none()
            && let Some(position) = restore_position(None, size, scale, scale)
        {
            move_to(ctx, position, scale);
            return Some(position);
        }
        (saved != Some(current)).then_some(current)
    }
}

fn native_window() -> Option<HWND> {
    unsafe extern "system" fn match_title(hwnd: HWND, result: LPARAM) -> BOOL {
        let mut title = [0u16; 64];
        let len = unsafe { GetWindowTextW(hwnd, &mut title) } as usize;
        if !unsafe { GetPropW(hwnd, MINI_PLAYER_MARKER) }.is_invalid()
            || title.get(..len) == Some(unsafe { TITLE_WIDE.as_wide() })
        {
            // EnumThreadWindows invokes this callback synchronously.
            unsafe { *(result.0 as *mut HWND) = hwnd };
            return false.into();
        }
        true.into()
    }

    let mut hwnd = HWND::default();
    let _ = unsafe {
        EnumThreadWindows(
            GetCurrentThreadId(),
            Some(match_title),
            LPARAM(std::ptr::from_mut(&mut hwnd) as isize),
        )
    };
    (!hwnd.is_invalid()).then_some(hwnd)
}

fn song_area(rect: Rect) -> Rect {
    Rect::from_min_max(
        pos2(rect.left() + 14.0, rect.center().y - 18.0),
        pos2(
            rect.right() - PLAY_CENTER_FROM_RIGHT - 42.0,
            rect.center().y + 18.0,
        ),
    )
}

unsafe extern "system" fn drag_subclass(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    subclass: usize,
    _: usize,
) -> LRESULT {
    if message == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    if message == WM_ERASEBKGND {
        // The card paints its entire surface. Skip Windows' background erase to avoid a flash.
        return LRESULT(1);
    }
    if message == WM_STYLECHANGING && wparam.0 as i32 == GWL_STYLE.0 && lparam.0 != 0 {
        // winit keeps WS_CAPTION for regular frameless windows so they can Aero Snap.
        // The mini player moves itself, and must stay caption-free on style refreshes.
        unsafe { (*(lparam.0 as *mut STYLESTRUCT)).styleNew &= !WS_CAPTION.0 };
    }
    if message == WM_LBUTTONDOWN {
        let mut point = POINT {
            x: (lparam.0 as u16 as i16) as i32,
            y: ((lparam.0 >> 16) as u16 as i16) as i32,
        };
        let mut client = RECT::default();
        if unsafe { GetClientRect(hwnd, &mut client) }.is_ok()
            && client.right > 0
            && client.bottom > 0
        {
            let position = pos2(
                point.x as f32 * WIDTH / client.right as f32,
                point.y as f32 * HEIGHT / client.bottom as f32,
            );
            let rect = Rect::from_min_size(egui::Pos2::ZERO, vec2(WIDTH, HEIGHT)).shrink(0.5);
            if song_area(rect).contains(position)
                && unsafe { ClientToScreen(hwnd, &mut point) }.as_bool()
            {
                let mut rect = RECT::default();
                if unsafe { GetWindowRect(hwnd, &mut rect) }.is_ok() {
                    let _ = unsafe { SetCapture(hwnd) };
                    DRAG.set(Some(Drag {
                        hwnd,
                        offset: POINT {
                            x: point.x - rect.left,
                            y: point.y - rect.top,
                        },
                    }));
                    // Also sample the cursor in case it outruns the non-activating window.
                    unsafe { SetTimer(Some(hwnd), DRAG_TIMER_ID, 15, None) };
                    return LRESULT(0);
                }
            }
        }
    } else if message == WM_MOUSEMOVE || (message == WM_TIMER && wparam.0 == DRAG_TIMER_ID) {
        if let Some(drag) = DRAG.get().filter(|drag| drag.hwnd == hwnd) {
            let primary_button = if unsafe { GetSystemMetrics(SM_SWAPBUTTON) } == 0 {
                VK_LBUTTON
            } else {
                VK_RBUTTON
            };
            if unsafe { GetAsyncKeyState(i32::from(primary_button.0)) } >= 0 {
                end_drag(hwnd);
            } else {
                let mut cursor = POINT::default();
                if unsafe { GetCursorPos(&mut cursor) }.is_ok() {
                    let _ = unsafe {
                        SetWindowPos(
                            hwnd,
                            None,
                            cursor.x - drag.offset.x,
                            cursor.y - drag.offset.y,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                        )
                    };
                }
            }
            return LRESULT(0);
        }
    } else if matches!(message, WM_LBUTTONUP | WM_CAPTURECHANGED | WM_CANCELMODE) {
        if end_drag(hwnd) && message == WM_LBUTTONUP {
            return LRESULT(0);
        }
    } else if message == WM_NCDESTROY {
        end_drag(hwnd);
        let _ = unsafe { RemovePropW(hwnd, MINI_PLAYER_MARKER) };
        let _ = unsafe { RemoveWindowSubclass(hwnd, Some(drag_subclass), subclass) };
    }
    unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
}

fn end_drag(hwnd: HWND) -> bool {
    if DRAG.get().is_none_or(|drag| drag.hwnd != hwnd) {
        return false;
    }
    DRAG.set(None);
    let _ = unsafe { KillTimer(Some(hwnd), DRAG_TIMER_ID) };
    if unsafe { GetCapture() } == hwnd {
        let _ = unsafe { ReleaseCapture() };
    }
    true
}

fn native_menu(preferences: MiniPlayerPreferences) -> Option<Action> {
    // A menu painted into the tiny viewport would be clipped at the card edges.
    unsafe {
        let mut point = POINT::default();
        GetCursorPos(&mut point).ok()?;
        let owner = GetAncestor(WindowFromPoint(point), GA_ROOT);
        let mut owner_process = 0;
        GetWindowThreadProcessId(owner, Some(&mut owner_process));
        if owner_process != std::process::id() {
            return None;
        }
        let menu = CreatePopupMenu().ok()?;
        let options = [
            (1, w!("同步歌词"), preferences.show_lyrics),
            (2, w!("始终置顶"), preferences.always_on_top),
            (3, w!("隐藏播放精灵"), false),
        ];
        let result = (|| {
            for (id, label, selected) in options {
                let flags = if selected {
                    MF_STRING | MF_CHECKED
                } else {
                    MF_STRING
                };
                AppendMenuW(menu, flags, id, label).ok()?;
            }
            match TrackPopupMenu(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON,
                point.x,
                point.y,
                None,
                owner,
                None,
            )
            .0
            {
                1 => Some(Action::ToggleLyrics),
                2 => Some(Action::ToggleTopmost),
                3 => Some(Action::Hide),
                _ => None,
            }
        })();
        let _ = DestroyMenu(menu);
        result
    }
}

fn move_to(ctx: &egui::Context, position: [i32; 2], scale: f32) {
    ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos2(
        position[0] as f32 / scale,
        position[1] as f32 / scale,
    )));
}

fn work_area([x, y]: [i32; 2], primary_fallback: bool) -> Option<RECT> {
    let monitor = unsafe {
        MonitorFromPoint(
            POINT { x, y },
            if primary_fallback {
                MONITOR_DEFAULTTOPRIMARY
            } else {
                MONITOR_DEFAULTTONULL
            },
        )
    };
    if monitor.is_invalid() {
        return None;
    }
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetMonitorInfoW(monitor, &mut info) }
        .as_bool()
        .then_some(info.rcWork)
}

fn restore_position(
    saved: Option<[i32; 2]>,
    size: egui::Vec2,
    scale: f32,
    primary_scale: f32,
) -> Option<[i32; 2]> {
    if let Some([x, y]) = saved
        && let Some(area) = work_area([x, y], false)
    {
        return Some([
            x.clamp(
                area.left,
                (area.right - (size.x * scale).ceil() as i32).max(area.left),
            ),
            y.clamp(
                area.top,
                (area.bottom - (size.y * scale).ceil() as i32).max(area.top),
            ),
        ]);
    }
    let area = work_area([0, 0], true)?;
    Some([
        (area.right - ((size.x + 24.0) * primary_scale).ceil() as i32).max(area.left),
        (area.bottom - ((size.y + 24.0) * primary_scale).ceil() as i32).max(area.top),
    ])
}

fn card(ui: &mut egui::Ui, now: &NowPlaying<'_>, lyric: Option<&str>) -> Option<Action> {
    let bounds = ui.max_rect();
    let rect = bounds.shrink(0.5);
    let visuals = ui.visuals();
    let accent = visuals.hyperlink_color;
    let foreground = visuals.strong_text_color();
    let secondary = widgets::secondary_text(ui);
    let base = if visuals.dark_mode {
        Color32::from_rgb(25, 27, 31)
    } else {
        Color32::from_rgb(249, 249, 251)
    };
    let tint = now.cover_color.unwrap_or(accent);
    let colors = [
        base.lerp_to_gamma(tint, 0.03),
        base.lerp_to_gamma(tint, 0.23),
        base.lerp_to_gamma(tint, 0.15),
        base,
    ];
    let mut background = egui::Mesh::default();
    for (corner, color) in [
        bounds.left_top(),
        bounds.right_top(),
        bounds.right_bottom(),
        bounds.left_bottom(),
    ]
    .into_iter()
    .zip(colors)
    {
        background.colored_vertex(corner, color);
    }
    background.add_triangle(0, 1, 2);
    background.add_triangle(0, 2, 3);
    ui.painter().add(egui::Shape::mesh(background));
    let border = Stroke::new(1.0_f32, base.lerp_to_gamma(foreground, 0.15));
    ui.painter()
        .rect_stroke(rect, CORNER_RADIUS, border, StrokeKind::Inside);
    let cover_center = pos2(rect.right() - 27.0, rect.center().y);
    let cover_rect = Rect::from_center_size(cover_center, artwork::square(36.0));
    let center = pos2(rect.right() - PLAY_CENTER_FROM_RIGHT, rect.center().y);
    let song = song_area(rect);
    let title = now.track.map_or("尚未播放", |track| track.title.as_str());
    let artist = now.track.map_or("飞牛音乐", |track| track.artist.as_str());
    artwork::paint(ui, cover_rect, now.cover, title);
    label(ui, song.left_top(), song.width(), title, 14.0, foreground);
    label(
        ui,
        song.left_top() + vec2(0.0, 18.0),
        song.width(),
        lyric.unwrap_or(artist),
        11.0,
        if lyric.is_some() {
            foreground.lerp_to_gamma(tint, 0.48)
        } else {
            secondary
        },
    );
    let cover = ui.interact(cover_rect, ui.id().with("cover"), Sense::click());
    let drag = ui.interact(song, ui.id().with("drag"), Sense::hover());
    let mut action = None;
    if cover.double_clicked() && now.track.is_some() {
        action = Some(Action::OpenDetails);
    }
    drag.on_hover_cursor(egui::CursorIcon::Grab);
    for (offset, icon, name, command) in [
        (-27.0, Icon::Previous, "上一首", Action::Previous),
        (
            0.0,
            if now.playing { Icon::Pause } else { Icon::Play },
            if now.playing { "暂停" } else { "播放" },
            Action::TogglePlayback,
        ),
        (27.0, Icon::Next, "下一首", Action::Next),
    ] {
        let center = center + vec2(offset, 0.0);
        let bounds = Rect::from_center_size(center, vec2(26.0, 32.0));
        let response = ui
            .add_enabled_ui(now.track.is_some(), |ui| {
                ui.interact(
                    bounds,
                    ui.id().with(("transport", offset as i32)),
                    Sense::click(),
                )
            })
            .inner;
        response.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::Button, now.track.is_some(), name)
        });
        let tint = if offset == 0.0 && now.track.is_some() {
            let fill = if response.hovered() {
                foreground.lerp_to_gamma(accent, 0.18)
            } else {
                foreground.lerp_to_gamma(base, 0.06)
            };
            ui.painter().circle_filled(center, 14.0, fill);
            base
        } else if now.track.is_some() && (response.hovered() || response.has_focus()) {
            accent
        } else if now.track.is_some() {
            foreground
        } else {
            secondary.gamma_multiply(0.55)
        };
        icons::glyph(ui, center, icon, tint);
        if response.clicked() {
            action = Some(command);
        }
    }
    action
}

fn label(ui: &egui::Ui, pos: egui::Pos2, width: f32, text: &str, size: f32, color: Color32) {
    let mut job = egui::text::LayoutJob::simple_singleline(
        text.to_owned(),
        FontId::proportional(size),
        color,
    );
    job.wrap.max_width = width;
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.painter().layout_job(job);
    ui.painter().galley(pos, galley, color);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires the native Windows desktop"]
    fn native_card_remains_visible_when_root_is_hidden_and_can_close_independently() {
        use super::super::desktop::BackgroundWake;
        use raw_window_handle::HasWindowHandle as _;
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use windows::Win32::{
            Foundation::{HWND, LPARAM, WPARAM},
            Graphics::Gdi::{CreateRectRgn, DeleteObject, GetWindowRgn, HGDIOBJ, PtInRegion},
            UI::WindowsAndMessaging::{
                ICON_SMALL, PostMessageW, SendMessageW, WM_CLOSE, WM_GETICON,
            },
        };
        use winit::platform::windows::EventLoopBuilderExtWindows as _;

        struct Harness {
            mini: Window,
            stage: u8,
            started: Instant,
            root: HWND,
            finished: Arc<AtomicBool>,
            _wake: BackgroundWake,
        }

        impl eframe::App for Harness {
            fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
                assert!(
                    self.started.elapsed() < Duration::from_secs(8),
                    "mini player window stalled at stage {}",
                    self.stage
                );
                if self.stage < 3 {
                    let (action, _) = self.mini.show(
                        ctx,
                        MiniPlayerPreferences::default(),
                        NowPlaying {
                            track: None,
                            cover: None,
                            cover_color: None,
                            playing: false,
                            lyric: None,
                        },
                    );
                    if matches!(action, Some(Action::Hide)) {
                        assert_eq!(self.stage, 2);
                        self.stage = 3;
                    }
                }
                let card = native_window();
                match self.stage {
                    0 if card.is_some_and(|hwnd| unsafe { IsWindowVisible(hwnd).as_bool() }) => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
                        self.stage = 1;
                    }
                    1 if !unsafe { IsWindowVisible(self.root).as_bool() } => {
                        let card = card.expect("mini player survives hiding the root");
                        assert!(unsafe { IsWindowVisible(card).as_bool() });
                        assert_eq!(self.mini.drag_window, Some(card));
                        unsafe {
                            assert_eq!(
                                windows::Win32::UI::WindowsAndMessaging::GetWindowTextLengthW(card),
                                0
                            );
                            let style = GetWindowLongPtrW(card, GWL_EXSTYLE) as u32;
                            assert_ne!(style & WS_EX_TOOLWINDOW.0, 0);
                            assert_ne!(style & WS_EX_NOACTIVATE.0, 0);
                            assert_eq!(style & WS_EX_APPWINDOW.0, 0);
                            assert_eq!(
                                SendMessageW(card, WM_MOUSEACTIVATE, None, None).0,
                                MA_NOACTIVATE as isize
                            );
                            assert_eq!(SendMessageW(card, WM_ERASEBKGND, None, None).0, 1);
                            let mut client = RECT::default();
                            GetClientRect(card, &mut client).unwrap();
                            let x = (client.right / 5) as u16;
                            let y = (client.bottom / 2) as u16;
                            let click = LPARAM((u32::from(x) | (u32::from(y) << 16)) as isize);
                            SendMessageW(card, WM_LBUTTONDOWN, None, Some(click));
                            assert!(DRAG.get().is_some_and(|drag| drag.hwnd == card));
                            let frame_style = GetWindowLongPtrW(card, GWL_STYLE);
                            SetWindowLongPtrW(card, GWL_STYLE, frame_style | WS_CAPTION.0 as isize);
                            assert_eq!(GetWindowLongPtrW(card, GWL_STYLE) as u32 & WS_CAPTION.0, 0);
                            SendMessageW(card, WM_LBUTTONUP, None, Some(click));
                            assert!(DRAG.get().is_none());
                            assert_ne!(
                                SendMessageW(
                                    card,
                                    WM_GETICON,
                                    Some(WPARAM(ICON_SMALL as usize)),
                                    None,
                                )
                                .0,
                                0
                            );
                            let region = CreateRectRgn(0, 0, 0, 0);
                            GetWindowRgn(card, region);
                            let corner_is_clipped = !PtInRegion(region, 0, 0).as_bool();
                            let center_is_visible = PtInRegion(region, 24, 24).as_bool();
                            let _ = DeleteObject(HGDIOBJ(region.0));
                            assert!(corner_is_clipped && center_is_visible);
                        }
                        unsafe { PostMessageW(Some(card), WM_CLOSE, WPARAM(0), LPARAM(0)) }
                            .unwrap();
                        self.stage = 2;
                    }
                    3 if card.is_none() => {
                        self.stage = 4;
                        self.finished.store(true, Ordering::Relaxed);
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    _ => {}
                }
                ctx.request_repaint_after(Duration::from_millis(40));
            }
        }

        let finished = Arc::new(AtomicBool::new(false));
        let result = finished.clone();
        eframe::run_native(
            "FnMusic mini-player test",
            eframe::NativeOptions {
                viewport: egui::ViewportBuilder::default().with_active(false),
                event_loop_builder: Some(Box::new(|builder| {
                    builder.with_any_thread(true);
                })),
                ..Default::default()
            },
            Box::new(move |context| {
                let raw_window_handle::RawWindowHandle::Win32(handle) =
                    context.window_handle().unwrap().as_raw()
                else {
                    unreachable!("Windows required");
                };
                let root = HWND(handle.hwnd.get() as *mut _);
                Ok(Box::new(Harness {
                    mini: Window::default(),
                    stage: 0,
                    started: Instant::now(),
                    root,
                    finished,
                    _wake: BackgroundWake::new(root).unwrap(),
                }))
            }),
        )
        .unwrap();
        assert!(result.load(Ordering::Relaxed));
    }
}
