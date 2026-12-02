use std::{
    ffi::OsString,
    mem::ManuallyDrop,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use eframe::egui;
use sha2::{Digest, Sha256};
use tray_icon::{
    MouseButton, MouseButtonState, TrayIcon, TrayIconBuilder, TrayIconEvent,
    menu::{CheckMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem},
};
use windows::{
    Foundation::{TimeSpan, TypedEventHandler},
    Media::{
        MediaPlaybackStatus, MediaPlaybackType, PlaybackPositionChangeRequestedEventArgs,
        SystemMediaTransportControls, SystemMediaTransportControlsButton as Button,
        SystemMediaTransportControlsButtonPressedEventArgs,
        SystemMediaTransportControlsTimelineProperties,
    },
    Storage::Streams::{IRandomAccessStream, RandomAccessStreamReference},
    Win32::{
        Foundation::{CloseHandle, E_OUTOFMEMORY, HANDLE, HWND, RECT, WAIT_OBJECT_0},
        Graphics::{
            Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute},
            Gdi::{CreateRoundRectRgn, DeleteObject, HGDIOBJ, SetWindowRgn},
        },
        Storage::EnhancedStorage::PKEY_AppUserModel_ID,
        System::{
            Com::{
                CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemFree, IPersistFile,
                StructuredStorage::{
                    PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
                    PropVariantClear,
                },
            },
            Threading::{
                CreateEventW, EVENT_MODIFY_STATE, OpenEventW, SetEvent, WaitForSingleObject,
            },
            Variant::VT_LPWSTR,
            WinRT::{
                BSOS_DEFAULT, CreateRandomAccessStreamOverStream,
                ISystemMediaTransportControlsInterop,
            },
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Shell::{
                FOLDERID_Programs, IShellLinkW, KF_FLAG_DEFAULT, PropertiesSystem::IPropertyStore,
                SHCreateMemStream, SHGetKnownFolderPath, SHStrDupW,
                SetCurrentProcessExplicitAppUserModelID, ShellLink,
            },
            WindowsAndMessaging::{
                AllowSetForegroundWindow, GetWindowRect, IsIconic, IsWindowVisible, IsZoomed,
                PostMessageW, WM_PAINT,
            },
        },
    },
    core::{HSTRING, Interface, PCWSTR, Result, factory, w},
};

use fnmusic::library::Track;

const APP_ID: PCWSTR = w!("KlousCan.FnMusic");

pub fn register_shell_identity() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let programs = unsafe {
        let folder = SHGetKnownFolderPath(&FOLDERID_Programs, KF_FLAG_DEFAULT, None)?;
        let programs = PathBuf::from(OsString::from_wide(folder.as_wide()));
        CoTaskMemFree(Some(folder.0.cast()));
        programs
    };
    save_shell_shortcut(&std::env::current_exe()?, &programs.join("飞牛音乐.lnk"))?;
    unsafe { SetCurrentProcessExplicitAppUserModelID(APP_ID)? };
    Ok(())
}

fn save_shell_shortcut(exe: &Path, shortcut: &Path) -> Result<()> {
    let wide_path = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain(Some(0))
            .collect::<Vec<_>>()
    };
    let exe = wide_path(exe);
    let shortcut = wide_path(shortcut);
    unsafe {
        let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER)?;
        link.SetPath(PCWSTR(exe.as_ptr()))?;
        link.SetIconLocation(PCWSTR(exe.as_ptr()), 0)?;
        link.SetDescription(w!("飞牛音乐"))?;
        let properties = link.cast::<IPropertyStore>()?;
        // Match InitPropVariantFromString: a VT_LPWSTR owns a COM-allocated string.
        let mut id = PROPVARIANT {
            Anonymous: PROPVARIANT_0 {
                Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                    vt: VT_LPWSTR,
                    Anonymous: PROPVARIANT_0_0_0 {
                        pwszVal: SHStrDupW(APP_ID)?,
                    },
                    ..Default::default()
                }),
            },
        };
        let set_id = properties.SetValue(&PKEY_AppUserModel_ID, &id);
        let clear_id = PropVariantClear(&mut id);
        set_id?;
        clear_id?;
        properties.Commit()?;
        link.cast::<IPersistFile>()?
            .Save(PCWSTR(shortcut.as_ptr()), true)?;
    }
    Ok(())
}

fn thumbnail_reference(bytes: &[u8]) -> Result<RandomAccessStreamReference> {
    let stream = unsafe { SHCreateMemStream(Some(bytes)) }
        .ok_or_else(|| windows::core::Error::from_hresult(E_OUTOFMEMORY))?;
    let adapted: IRandomAccessStream =
        unsafe { CreateRandomAccessStreamOverStream(&stream, BSOS_DEFAULT)? };
    RandomAccessStreamReference::CreateFromStream(&adapted)
}

// A kernel event can be signalled and waited on from any thread. The Arc in Vault
// keeps it alive until all background users have released the data-directory lock.
pub struct Activation(HANDLE);
unsafe impl Send for Activation {}
unsafe impl Sync for Activation {}
impl Activation {
    fn name(root: &Path) -> HSTRING {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let hash = Sha256::digest(root.to_string_lossy().to_lowercase().as_bytes());
        HSTRING::from(format!("Local\\FnMusic-{:x}", hash))
    }
    pub fn new(root: &Path) -> Result<Self> {
        unsafe { CreateEventW(None, false, false, &Self::name(root)).map(Self) }
    }
    pub fn signal(root: &Path) -> bool {
        // A second launch grants the first instance permission to take focus.
        if let Some(pid) = std::fs::read_to_string(root.join("process.id"))
            .ok()
            .and_then(|text| text.parse::<u32>().ok())
        {
            unsafe {
                let _ = AllowSetForegroundWindow(pid);
            }
        }
        for _ in 0..10 {
            if let Ok(event) = unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &Self::name(root)) } {
                let success = unsafe { SetEvent(event).is_ok() };
                unsafe {
                    let _ = CloseHandle(event);
                }
                return success;
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        false
    }
    pub fn take(&self) -> bool {
        unsafe { WaitForSingleObject(self.0, 0) == WAIT_OBJECT_0 }
    }
}
impl Drop for Activation {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Command {
    Show,
    Toggle,
    Play,
    Pause,
    Stop,
    Previous,
    Next,
    Seek(u64),
    ClosePreference,
    MiniPlayer,
    Exit,
}

pub(super) struct BackgroundWake {
    stop: mpsc::Sender<()>,
    thread: Option<std::thread::JoinHandle<()>>,
}
impl BackgroundWake {
    pub(super) fn new(hwnd: HWND) -> std::io::Result<Self> {
        let address = hwnd.0 as isize;
        let (stop, receive) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("fnmusic-background-wake".into())
            .spawn(move || {
                let hwnd = HWND(address as *mut _);
                while matches!(
                    receive.recv_timeout(Duration::from_millis(200)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    // Windows does not generate WM_PAINT for hidden windows, so egui's
                    // redraw request alone cannot drive queue/media processing in the tray.
                    // Post onto the owning UI thread; never call its window procedure here.
                    unsafe {
                        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
                            let _ = PostMessageW(
                                Some(hwnd),
                                WM_PAINT,
                                Default::default(),
                                Default::default(),
                            );
                        }
                    }
                }
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}
impl Drop for BackgroundWake {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct WindowCorners {
    hwnd: HWND,
    native: bool,
    last: Option<(i32, i32, u32, bool)>,
}

impl WindowCorners {
    fn new(hwnd: HWND) -> Self {
        let preference = DWMWCP_ROUND;
        let native = unsafe {
            DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::from_ref(&preference).cast(),
                std::mem::size_of_val(&preference) as u32,
            )
            .is_ok()
        };
        let mut corners = Self {
            hwnd,
            native,
            last: None,
        };
        corners.sync();
        corners
    }

    fn sync(&mut self) {
        if self.native || unsafe { IsIconic(self.hwnd).as_bool() } {
            return;
        }
        unsafe {
            let mut rect = RECT::default();
            if GetWindowRect(self.hwnd, &mut rect).is_err() {
                return;
            }
            let (width, height) = (rect.right - rect.left, rect.bottom - rect.top);
            let dpi = GetDpiForWindow(self.hwnd).max(96);
            let maximized = IsZoomed(self.hwnd).as_bool();
            let state = (width, height, dpi, maximized);
            if self.last == Some(state) || width <= 0 || height <= 0 {
                return;
            }
            if maximized {
                if SetWindowRgn(self.hwnd, None, true) != 0 {
                    self.last = Some(state);
                }
                return;
            }
            let diameter = (28 * dpi / 96) as i32;
            if set_rounded_region(self.hwnd, width, height, diameter) {
                self.last = Some(state);
            }
        }
    }
}

pub(super) fn set_rounded_region(hwnd: HWND, width: i32, height: i32, diameter: i32) -> bool {
    unsafe {
        let region = CreateRoundRectRgn(0, 0, width + 1, height + 1, diameter, diameter);
        if region.0.is_null() {
            return false;
        }
        // Windows owns the region after a successful SetWindowRgn call.
        if SetWindowRgn(hwnd, Some(region), true) != 0 {
            return true;
        }
        let _ = DeleteObject(HGDIOBJ(region.0));
        false
    }
}

pub struct Desktop {
    corners: WindowCorners,
    wake: Option<BackgroundWake>,
    tray: Option<TrayIcon>,
    play: MenuItem,
    previous: MenuItem,
    next: MenuItem,
    background: CheckMenuItem,
    mini_player: CheckMenuItem,
    controls: Option<Controls>,
    receiver: mpsc::Receiver<Command>,
    last: Option<(Option<Track>, bool, bool, bool)>,
}

impl Desktop {
    pub fn new(hwnd: HWND, ctx: egui::Context, close_to_tray: bool) -> (Self, Vec<String>) {
        let (send, receiver) = mpsc::channel();
        let menu = Menu::new();
        let show = MenuItem::new("显示飞牛音乐", true, None);
        let play = MenuItem::new("播放", false, None);
        let previous = MenuItem::new("上一首", false, None);
        let next = MenuItem::new("下一首", false, None);
        let background = CheckMenuItem::new("关闭窗口后继续播放", true, close_to_tray, None);
        let mini_player = CheckMenuItem::new("桌面播放精灵", true, false, None);
        let exit = MenuItem::new("退出飞牛音乐", true, None);
        let mut errors = Vec::new();
        let background_wake = match BackgroundWake::new(hwnd) {
            Ok(wake) => Some(wake),
            Err(_) => {
                errors.push("无法启动后台事件唤醒，关闭窗口将退出应用".into());
                None
            }
        };
        let result = menu.append_items(&[
            &show,
            &PredefinedMenuItem::separator(),
            &play,
            &previous,
            &next,
            &PredefinedMenuItem::separator(),
            &mini_player,
            &background,
            &exit,
        ]);
        let tray = result.map_err(|e| e.to_string()).and_then(|_| {
            let image = super::icons::window_icon().ok_or("无法读取托盘图标")?;
            let icon = tray_icon::Icon::from_rgba(image.rgba, image.width, image.height)
                .map_err(|e| e.to_string())?;
            TrayIconBuilder::new()
                .with_icon(icon)
                .with_tooltip("飞牛音乐")
                .with_menu(Box::new(menu))
                .with_menu_on_left_click(false)
                .build()
                .map_err(|e| e.to_string())
        });
        let tray = match tray {
            Ok(tray) => Some(tray),
            Err(err) => {
                errors.push(format!("系统托盘不可用：{err}，关闭窗口将退出应用"));
                None
            }
        };
        let ids = [
            show.id().clone(),
            play.id().clone(),
            previous.id().clone(),
            next.id().clone(),
            background.id().clone(),
            mini_player.id().clone(),
            exit.id().clone(),
        ];
        let sender = send.clone();
        let wake = ctx.clone();
        MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
            let command = if event.id == ids[0] {
                Command::Show
            } else if event.id == ids[1] {
                Command::Toggle
            } else if event.id == ids[2] {
                Command::Previous
            } else if event.id == ids[3] {
                Command::Next
            } else if event.id == ids[4] {
                Command::ClosePreference
            } else if event.id == ids[5] {
                Command::MiniPlayer
            } else if event.id == ids[6] {
                Command::Exit
            } else {
                return;
            };
            let _ = sender.send(command);
            wake.request_repaint();
        }));
        let sender = send.clone();
        let wake = ctx.clone();
        TrayIconEvent::set_event_handler(Some(move |event| {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    button_state: MouseButtonState::Up,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                let _ = sender.send(Command::Show);
                wake.request_repaint();
            }
        }));
        let controls = match Controls::new(hwnd, send, ctx) {
            Ok(controls) => Some(controls),
            Err(err) => {
                errors.push(format!("Windows 媒体控制不可用：{err}"));
                None
            }
        };
        (
            Self {
                corners: WindowCorners::new(hwnd),
                wake: background_wake,
                tray,
                play,
                previous,
                next,
                background,
                mini_player,
                controls,
                receiver,
                last: None,
            },
            errors,
        )
    }

    pub fn commands(&self) -> Vec<Command> {
        self.receiver.try_iter().collect()
    }
    pub fn has_tray(&self) -> bool {
        self.tray.is_some() && self.wake.is_some()
    }
    pub fn set_mini_player(&self, visible: bool) {
        self.mini_player.set_checked(visible);
    }
    pub fn sync(
        &mut self,
        track: Option<&Track>,
        playing: bool,
        position: u64,
        duration: u64,
        background: bool,
        thumbnail: Option<&[u8]>,
    ) {
        self.corners.sync();
        let state = (track.cloned(), playing, background, thumbnail.is_some());
        if self.last.as_ref() != Some(&state) {
            self.play.set_text(if playing { "暂停" } else { "播放" });
            self.play.set_enabled(track.is_some());
            self.previous.set_enabled(track.is_some());
            self.next.set_enabled(track.is_some());
            self.background.set_checked(background);
            if let Some(tray) = &self.tray {
                let title = track
                    .map(|t| format!("{} · {} — 飞牛音乐", t.title, t.artist))
                    .unwrap_or_else(|| "飞牛音乐".into());
                // Shell tooltip limit is 127 UTF-16 code units, including the terminator.
                let title =
                    String::from_utf16_lossy(&title.encode_utf16().take(126).collect::<Vec<_>>());
                let _ = tray.set_tooltip(Some(title));
            }
            if let Some(controls) = &self.controls {
                let _ = controls.metadata(track, playing, thumbnail);
            }
            self.last = Some(state);
        }
        if let Some(controls) = &self.controls {
            let _ = controls.timeline(position, duration);
        }
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        MenuEvent::set_event_handler(None::<fn(MenuEvent)>);
        TrayIconEvent::set_event_handler(None::<fn(TrayIconEvent)>);
    }
}

struct Controls {
    controls: SystemMediaTransportControls,
    button: i64,
    seek: i64,
}
impl Controls {
    fn new(hwnd: HWND, send: mpsc::Sender<Command>, ctx: egui::Context) -> Result<Self> {
        let interop: ISystemMediaTransportControlsInterop =
            factory::<SystemMediaTransportControls, _>()?;
        let controls: SystemMediaTransportControls = unsafe { interop.GetForWindow(hwnd)? };
        let sender = send.clone();
        let wake = ctx.clone();
        let button = controls.ButtonPressed(&TypedEventHandler::<
            SystemMediaTransportControls,
            SystemMediaTransportControlsButtonPressedEventArgs,
        >::new(move |_, args| {
            if let Some(args) = args.as_ref() {
                let command = match args.Button()? {
                    Button::Play => Command::Play,
                    Button::Pause => Command::Pause,
                    Button::Stop => Command::Stop,
                    Button::Previous => Command::Previous,
                    Button::Next => Command::Next,
                    _ => return Ok(()),
                };
                let _ = sender.send(command);
                wake.request_repaint();
            }
            Ok(())
        }))?;
        let seek = controls.PlaybackPositionChangeRequested(&TypedEventHandler::<
            SystemMediaTransportControls,
            PlaybackPositionChangeRequestedEventArgs,
        >::new(move |_, args| {
            if let Some(args) = args.as_ref() {
                let _ = send.send(Command::Seek(
                    args.RequestedPlaybackPosition()?.Duration.max(0) as u64 / 10_000,
                ));
                ctx.request_repaint();
            }
            Ok(())
        }));
        let seek = match seek {
            Ok(token) => token,
            Err(err) => {
                let _ = controls.RemoveButtonPressed(button);
                return Err(err);
            }
        };
        let result = Self {
            controls,
            button,
            seek,
        };
        result.controls.SetIsPlayEnabled(true)?;
        result.controls.SetIsPauseEnabled(true)?;
        result.controls.SetIsStopEnabled(true)?;
        result.controls.SetIsPreviousEnabled(true)?;
        result.controls.SetIsNextEnabled(true)?;
        result.controls.SetIsEnabled(false)?;
        Ok(result)
    }
    fn metadata(
        &self,
        track: Option<&Track>,
        playing: bool,
        thumbnail: Option<&[u8]>,
    ) -> Result<()> {
        self.controls.SetIsEnabled(track.is_some())?;
        self.controls.SetPlaybackStatus(if track.is_none() {
            MediaPlaybackStatus::Closed
        } else if playing {
            MediaPlaybackStatus::Playing
        } else {
            MediaPlaybackStatus::Paused
        })?;
        let updater = self.controls.DisplayUpdater()?;
        updater.ClearAll()?;
        if let Some(track) = track {
            updater.SetType(MediaPlaybackType::Music)?;
            let music = updater.MusicProperties()?;
            music.SetTitle(&HSTRING::from(&track.title))?;
            music.SetArtist(&HSTRING::from(&track.artist))?;
            music.SetAlbumTitle(&HSTRING::from(&track.album))?;
            let bytes = thumbnail.unwrap_or(include_bytes!("../../assets/icon.png"));
            if let Ok(reference) = thumbnail_reference(bytes) {
                let _ = updater.SetThumbnail(&reference);
            }
        }
        updater.Update()
    }
    fn timeline(&self, position: u64, duration: u64) -> Result<()> {
        let span = |ms: u64| TimeSpan {
            Duration: ms.min(i64::MAX as u64 / 10_000) as i64 * 10_000,
        };
        let timeline = SystemMediaTransportControlsTimelineProperties::new()?;
        timeline.SetStartTime(span(0))?;
        timeline.SetMinSeekTime(span(0))?;
        timeline.SetEndTime(span(duration))?;
        timeline.SetMaxSeekTime(span(duration))?;
        timeline.SetPosition(span(position.min(duration)))?;
        self.controls.UpdateTimelineProperties(&timeline)
    }
}
impl Drop for Controls {
    fn drop(&mut self) {
        let _ = self.controls.RemoveButtonPressed(self.button);
        let _ = self
            .controls
            .RemovePlaybackPositionChangeRequested(self.seek);
        let _ = self.controls.SetIsEnabled(false);
        if let Ok(updater) = self.controls.DisplayUpdater() {
            let _ = updater.ClearAll();
            let _ = updater.Update();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_shortcut_saves_app_id_and_can_be_replaced() {
        use windows::Win32::System::Com::STGM_READ;
        let _apartment = super::super::media::Apartment::new().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let shortcut = directory.path().join("飞牛音乐.lnk");
        let exe = std::env::current_exe().unwrap();
        save_shell_shortcut(&exe, &shortcut).unwrap();
        save_shell_shortcut(&exe, &shortcut).unwrap();
        let wide: Vec<_> = shortcut.as_os_str().encode_wide().chain(Some(0)).collect();
        unsafe {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).unwrap();
            link.cast::<IPersistFile>()
                .unwrap()
                .Load(PCWSTR(wide.as_ptr()), STGM_READ)
                .unwrap();
            let mut id = link
                .cast::<IPropertyStore>()
                .unwrap()
                .GetValue(&PKEY_AppUserModel_ID)
                .unwrap();
            let value = &*id.Anonymous.Anonymous;
            let matches =
                value.vt == VT_LPWSTR && value.Anonymous.pwszVal.as_wide() == APP_ID.as_wide();
            PropVariantClear(&mut id).unwrap();
            assert!(matches);
        }
    }

    #[test]
    fn system_thumbnail_stream_retains_its_contents() {
        use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize};
        unsafe { RoInitialize(RO_INIT_MULTITHREADED).unwrap() };
        let _apartment = super::super::media::Apartment;
        let bytes = include_bytes!("../../assets/icon.png").to_vec();
        let reference = thumbnail_reference(&bytes).unwrap();
        let length = bytes.len() as u64;
        drop(bytes);
        let stream = reference.OpenReadAsync().unwrap().get().unwrap();
        assert_eq!(stream.Size().unwrap(), length);
    }

    #[test]
    fn instance_activation_is_scoped_and_consumed_once() {
        let one = tempfile::tempdir().unwrap();
        let two = tempfile::tempdir().unwrap();
        let first = Activation::new(one.path()).unwrap();
        let second = Activation::new(two.path()).unwrap();
        assert!(Activation::signal(one.path()));
        assert!(first.take());
        assert!(!first.take());
        assert!(!second.take());
        drop(first);
        assert!(!Activation::signal(one.path()));
    }

    #[test]
    #[ignore = "requires an interactive Windows desktop and native SMTC"]
    fn native_tray_and_system_media_commands() {
        use raw_window_handle::HasWindowHandle;
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
        };
        use winit::platform::windows::EventLoopBuilderExtWindows as _;
        let _apartment = super::super::media::Apartment::new().unwrap();
        let event_loop = winit::event_loop::EventLoop::builder()
            .with_any_thread(true)
            .build()
            .unwrap();
        #[allow(deprecated)]
        let window = event_loop
            .create_window(winit::window::Window::default_attributes().with_visible(false))
            .unwrap();
        let raw_window_handle::RawWindowHandle::Win32(handle) =
            window.window_handle().unwrap().as_raw()
        else {
            panic!("Windows required")
        };
        let (mut desktop, errors) = Desktop::new(
            HWND(handle.hwnd.get() as *mut _),
            egui::Context::default(),
            true,
        );
        assert!(errors.is_empty(), "{errors:?}");
        assert!(desktop.has_tray());
        let title = format!("FnMusic system integration {}", std::process::id());
        let track = Track {
            title: title.clone(),
            artist: "测试艺人".into(),
            album: "测试专辑".into(),
            duration_ms: 30000,
            ..Default::default()
        };
        desktop.sync(Some(&track), true, 1000, 30000, true, None);
        let controls = &desktop.controls.as_ref().unwrap().controls;
        assert_eq!(
            controls.PlaybackStatus().unwrap(),
            MediaPlaybackStatus::Playing
        );
        assert_eq!(
            controls
                .DisplayUpdater()
                .unwrap()
                .MusicProperties()
                .unwrap()
                .Title()
                .unwrap(),
            title
        );
        let (done, result) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            unsafe {
                windows::Win32::System::WinRT::RoInitialize(
                    windows::Win32::System::WinRT::RO_INIT_MULTITHREADED,
                )
                .unwrap();
            }
            let _apartment = super::super::media::Apartment;
            let result = (|| -> Result<()> {
                let manager = windows::Media::Control::GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?.get()?;
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    for session in manager.GetSessions()? {
                        if session.TryGetMediaPropertiesAsync()?.get()?.Title()? == title {
                            assert!(session.TryPauseAsync()?.get()?);
                            assert!(session.TryChangePlaybackPositionAsync(50_000_000)?.get()?);
                            assert!(session.TrySkipNextAsync()?.get()?);
                            return Ok(());
                        }
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "SMTC session was not published"
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
            })();
            let _ = done.send(result);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let mut received = Vec::new();
        loop {
            unsafe {
                let mut message = MSG::default();
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            received.extend(desktop.commands());
            if let Ok(result) = result.try_recv() {
                result.unwrap();
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "SMTC request timed out"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        worker.join().unwrap();
        received.extend(desktop.commands());
        assert!(received.contains(&Command::Pause), "{received:?}");
        assert!(received.contains(&Command::Seek(5000)), "{received:?}");
        assert!(received.contains(&Command::Next), "{received:?}");
        desktop.sync(None, false, 0, 0, false, None);
        assert!(
            !desktop
                .controls
                .as_ref()
                .unwrap()
                .controls
                .IsEnabled()
                .unwrap()
        );
    }
}
