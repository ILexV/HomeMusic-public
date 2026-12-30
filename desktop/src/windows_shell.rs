//! The tray follows playback even when winit has destroyed the player's HWND.
use super::{AppWindow, Mode, PlayerTray};
use slint::{ComponentHandle, SharedString};

pub(super) struct Shell {
    tray: PlayerTray,
    track: (SharedString, SharedString),
    #[cfg(windows)]
    taskbar: native::Taskbar,
}

pub(super) fn bind(ui: &AppWindow, tray: &PlayerTray) -> Shell {
    let forward = |action: fn(&AppWindow)| {
        let weak = ui.as_weak();
        move || {
            if let Some(ui) = weak.upgrade() { action(&ui); }
        }
    };
    tray.on_prev(forward(AppWindow::invoke_prev));
    tray.on_play_pause(forward(AppWindow::invoke_play_pause));
    tray.on_next(forward(AppWindow::invoke_next));
    tray.on_toggle_like(forward(AppWindow::invoke_toggle_like));
    tray.on_open_tools(forward(AppWindow::invoke_open_tools));
    tray.on_hide_window(forward(AppWindow::invoke_minimize));
    tray.on_toggle_ultra(forward(|ui| {
        if !ui.get_music_mode() {
            ui.invoke_set_mode(if ui.get_mode() == Mode::Ultra { 0 } else { 3 });
        }
    }));
    let mut shell = Shell {
        tray: tray.clone_strong(),
        track: Default::default(),
        #[cfg(windows)]
        taskbar: native::Taskbar::new(ui),
    };
    shell.sync(ui);
    shell
}

impl Shell {
    pub(super) fn sync(&mut self, ui: &AppWindow) {
        let tray = &self.tray;
        let track = (ui.get_track_artist(), ui.get_track_title());
        if track != self.track {
            let mut text: SharedString = match (track.0.trim(), track.1.trim()) {
                ("", title) => title.into(),
                (artist, "") => artist.into(),
                (artist, title) => slint::format!("{artist} — {title}"),
            };
            // AppendMenuW treats '&' as an accelerator and tabs as shortcut separators.
            let separators = ['\0', '\r', '\n', '\t'];
            if text.contains(separators) { text = text.replace(separators, " ").into(); }
            tray.set_track_tip(text.clone());
            #[cfg(windows)]
            if text.contains('&') { text = text.replace('&', "&&").into(); }
            tray.set_track_label(text);
            self.track = track;
        }
        tray.set_artwork(ui.get_cover());
        tray.set_has_track(ui.get_has_track());
        tray.set_playing(ui.get_playing());
        tray.set_liked(ui.get_liked());
        tray.set_player_visible(ui.window().is_visible() && !ui.window().is_minimized());
        tray.set_ultra(ui.get_mode() == Mode::Ultra);
        tray.set_music_mode(ui.get_music_mode());
        #[cfg(windows)]
        self.taskbar.sync(ui);
    }
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, PartialEq, Debug)]
enum Progress {
    Off,
    Busy,
    Error,
    Playing(u64),
    Paused(u64),
}

#[cfg(any(windows, test))]
impl Progress {
    const FULL: u64 = 1000;

    fn current(playing: bool, paused: bool, busy: bool, error: bool, position: f32, duration: f32) -> Self {
        if error { return Self::Error; }
        if busy { return Self::Busy; }
        if !playing && !paused { return Self::Off; }
        if duration <= 0.0 || !duration.is_finite() {
            return if paused { Self::Paused(Self::FULL) } else { Self::Busy };
        }
        let value = ((position / duration).clamp(0.0, 1.0) * Self::FULL as f32) as u64;
        if paused { Self::Paused(value.max(1)) } else { Self::Playing(value) }
    }
}

#[cfg(windows)]
mod native {
    use super::{AppWindow, ComponentHandle, Progress};
    use std::{cell::Cell, rc::Rc, time::{Duration, Instant}};
    use windows::Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED},
        UI::{
            Shell::{
                DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, TaskbarList,
                TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS, TBPF_NORMAL, TBPF_PAUSED,
                THBF_DISABLED, THBF_ENABLED, THBN_CLICKED, THB_FLAGS, THB_ICON, THB_TOOLTIP, THUMBBUTTON,
            },
            WindowsAndMessaging::{RegisterWindowMessageW, HICON, WM_COMMAND, WM_NCDESTROY},
        },
    };
    use windows_core::{w, Result};
    use windows_sys::Win32::UI::WindowsAndMessaging::{CreateIcon, DestroyIcon};

    const PREV: u32 = 1;
    const TOGGLE: u32 = 2;
    const NEXT: u32 = 3;

    struct Events {
        ui: slint::Weak<AppWindow>,
        hwnd: Cell<Option<HWND>>,
        reset: Cell<bool>,
        button_created: u32,
        taskbar_created: u32,
    }

    impl Events {
        fn watch(self: &Rc<Self>, hwnd: Option<HWND>) {
            if self.hwnd.get() == hwnd { return; }
            self.reset.set(true);
            if let Some(old) = self.hwnd.take() {
                // SAFETY: the subclass owns a reference until it is removed on this UI thread.
                unsafe { detach(old, Rc::as_ptr(self) as usize); }
            }
            let Some(hwnd) = hwnd else { return };
            let id = Rc::into_raw(self.clone()) as usize;
            // SAFETY: winit's window is owned by this thread. Use a stable allocation, not a
            // pointer into the timer closure, since COM can dispatch messages reentrantly.
            unsafe {
                if SetWindowSubclass(hwnd, Some(subclass), id, 0).as_bool() {
                    self.hwnd.set(Some(hwnd));
                } else {
                    drop(Rc::from_raw(id as *const Events));
                }
            }
        }
    }

    unsafe fn detach(hwnd: HWND, id: usize) {
        if RemoveWindowSubclass(hwnd, Some(subclass), id).as_bool() {
            drop(Rc::from_raw(id as *const Events));
        }
    }

    unsafe extern "system" fn subclass(
        hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM, id: usize, _: usize,
    ) -> LRESULT {
        // SAFETY: `watch` installed this Rc as the subclass ID, consumed only by `detach`.
        let events = &*(id as *const Events);
        if msg == WM_NCDESTROY {
            events.hwnd.set(None);
            detach(hwnd, id);
        } else if msg != 0 && (msg == events.button_created || msg == events.taskbar_created) {
            events.reset.set(true);
        } else if msg == WM_COMMAND && (wp.0 as u32 >> 16) == THBN_CLICKED {
            let action = match wp.0 as u32 & 0xffff {
                PREV => AppWindow::invoke_prev,
                TOGGLE => AppWindow::invoke_play_pause,
                NEXT => AppWindow::invoke_next,
                _ => return DefSubclassProc(hwnd, msg, wp, lp),
            };
            // Never call into the player from a nested Windows message pump.
            let _ = events.ui.upgrade_in_event_loop(move |ui| action(&ui));
            return LRESULT(0);
        }
        DefSubclassProc(hwnd, msg, wp, lp)
    }

    pub(super) struct Taskbar {
        events: Rc<Events>,
        uninitialize: bool,
        list: Option<ITaskbarList3>,
        icons: Option<[Icon; 4]>,
        buttons: Option<(bool, bool)>,
        progress: Option<Progress>,
        retry: Option<Instant>,
    }

    impl Taskbar {
        pub(super) fn new(ui: &AppWindow) -> Self {
            // SAFETY: all COM calls and destruction stay on Slint's UI thread. An existing
            // apartment in a different mode is already usable but must not be uninitialized.
            unsafe {
                Self {
                    events: Rc::new(Events {
                        ui: ui.as_weak(), hwnd: Cell::new(None), reset: Cell::new(false),
                        button_created: RegisterWindowMessageW(w!("TaskbarButtonCreated")),
                        taskbar_created: RegisterWindowMessageW(w!("TaskbarCreated")),
                    }),
                    uninitialize: CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok(),
                    list: None, icons: None, buttons: None, progress: None, retry: None,
                }
            }
        }

        pub(super) fn sync(&mut self, ui: &AppWindow) {
            let hwnd = if ui.window().is_visible() { crate::window_hwnd(ui) } else { None };
            self.events.watch(hwnd.map(|raw| HWND(raw as _)));
            if self.events.reset.replace(false) { self.reset(); }
            let Some(hwnd) = self.events.hwnd.get() else { return };
            if self.retry.is_some_and(|time| Instant::now() < time) { return; }
            let progress = Progress::current(ui.get_playing(), ui.get_playback_paused(),
                ui.get_playback_busy(), ui.get_playback_error(), ui.get_position(), ui.get_duration());
            // The first TaskbarButtonCreated can precede the first timer tick. Try immediately;
            // reinitialize on either Explorer notification, or after a disconnected COM call.
            if self.update(hwnd, progress, (ui.get_playing(), ui.get_has_track())).is_err() {
                self.reset();
                self.retry = Some(Instant::now() + Duration::from_secs(1));
            }
        }

        fn reset(&mut self) {
            self.list = None;
            self.progress = None;
            self.buttons = None;
            self.retry = None;
        }

        fn update(&mut self, hwnd: HWND, progress: Progress, buttons: (bool, bool)) -> Result<()> {
            // SAFETY: the subclass tracks the live UI HWND; Explorer copies button data during
            // the call. The interface is released before CoUninitialize in Drop.
            unsafe {
                if self.list.is_none() {
                    let list: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)?;
                    list.HrInit()?;
                    self.list = Some(list);
                    self.retry = None;
                }
                let list = self.list.as_ref().unwrap();
                if self.progress != Some(progress) {
                    let (state, value) = match progress {
                        Progress::Off => (TBPF_NOPROGRESS, None),
                        Progress::Busy => (TBPF_INDETERMINATE, None),
                        Progress::Error => (TBPF_ERROR, Some(Progress::FULL)),
                        Progress::Paused(value) => (TBPF_PAUSED, Some(value)),
                        Progress::Playing(value) => (TBPF_NORMAL, Some(value)),
                    };
                    if self.progress.as_ref().map(std::mem::discriminant) != Some(std::mem::discriminant(&progress)) {
                        list.SetProgressState(hwnd, state)?;
                    }
                    if let Some(value) = value { list.SetProgressValue(hwnd, value, Progress::FULL)?; }
                    self.progress = Some(progress);
                }
                if self.buttons != Some(buttons) {
                    let (playing, enabled) = buttons;
                    let [prev, play, pause, next] = match &self.icons {
                        Some(icons) => icons,
                        None => self.icons.insert([
                            Glyph::Prev.icon()?, Glyph::Play.icon()?, Glyph::Pause.icon()?, Glyph::Next.icon()?,
                        ]),
                    };
                    let (middle, tip) = if playing { (pause, "Пауза") } else { (play, "Воспроизвести") };
                    let items = [
                        button(PREV, prev, "Предыдущий трек", enabled),
                        button(TOGGLE, middle, tip, enabled),
                        button(NEXT, next, "Следующий трек", enabled),
                    ];
                    // A hidden window can regain its old HWND with the toolbar still installed.
                    if self.buttons.is_some() || list.ThumbBarAddButtons(hwnd, &items).is_err() {
                        list.ThumbBarUpdateButtons(hwnd, &items)?;
                    }
                    self.buttons = Some(buttons);
                }
            }
            Ok(())
        }
    }

    impl Drop for Taskbar {
        fn drop(&mut self) {
            self.events.watch(None);
            self.list = None;
            if self.uninitialize {
                // SAFETY: balance only our successful CoInitializeEx (including S_FALSE).
                unsafe { CoUninitialize(); }
            }
        }
    }

    fn button(id: u32, icon: &Icon, tip: &str, enabled: bool) -> THUMBBUTTON {
        let mut text = [0; 260];
        for (dst, ch) in text.iter_mut().zip(tip.encode_utf16()) { *dst = ch; }
        THUMBBUTTON {
            iId: id, dwMask: THB_ICON | THB_TOOLTIP | THB_FLAGS, hIcon: icon.0, szTip: text,
            dwFlags: if enabled { THBF_ENABLED } else { THBF_DISABLED },
            ..Default::default()
        }
    }

    struct Icon(HICON);

    impl Drop for Icon {
        fn drop(&mut self) {
            // SAFETY: each handle returned by CreateIcon is uniquely owned.
            unsafe { DestroyIcon(self.0.0); }
        }
    }

    #[derive(Clone, Copy)]
    enum Glyph { Prev, Play, Pause, Next }

    impl Glyph {
        fn icon(self) -> Result<Icon> {
            // White silhouettes with a dark keyline stay visible in either taskbar theme.
            let inside = |x: i32, y: i32| {
                let dy = (2 * y - 31).abs();
                let x = if matches!(self, Self::Prev) { 31 - x } else { x };
                match self {
                    Self::Pause => dy <= 21 && matches!(x, 7..=12 | 19..=24),
                    Self::Play => x >= 7 && dy <= 27 - x,
                    Self::Prev | Self::Next => (x >= 5 && dy <= 21 - x) || (dy <= 19 && (23..=26).contains(&x)),
                }
            };
            let mut pixels = [0u32; 32 * 32];
            let mut mask = [0xffu8; 32 * 4];
            for (i, pixel) in pixels.iter_mut().enumerate() {
                let (x, y) = ((i % 32) as i32, (i / 32) as i32);
                if inside(x, y) {
                    *pixel = 0xffff_ffff;
                } else if (-2..=2).any(|dx| (-2..=2).any(|dy| inside(x + dx, y + dy))) {
                    *pixel = 0xff20_2020;
                } else {
                    continue;
                }
                mask[i / 8] &= !(0x80 >> (i % 8));
            }
            // SAFETY: word-aligned 1-bit AND and 32-bit BGRA XOR rows, both 32x32.
            let raw = unsafe { CreateIcon(std::ptr::null_mut(), 32, 32, 1, 32, mask.as_ptr(), pixels.as_ptr().cast()) };
            if raw.is_null() { Err(windows_core::Error::from_thread()) } else { Ok(Icon(HICON(raw))) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Progress;

    #[test]
    fn taskbar_handles_cache_waits_live_streams_and_track_boundaries() {
        use Progress::*;
        assert_eq!(Progress::current(true, false, true, false, 30., 60.), Busy);
        assert_eq!(Progress::current(true, false, false, false, 30., 0.), Busy);
        assert_eq!(Progress::current(false, true, false, false, 30., 0.), Paused(Progress::FULL));
        assert_eq!(Progress::current(false, true, false, false, 30., 60.), Paused(500));
        assert_eq!(Progress::current(true, false, false, false, 61., 60.), Playing(Progress::FULL));
        assert_eq!(Progress::current(false, false, false, true, 0., 0.), Error);
        assert_eq!(Progress::current(false, false, false, false, 0., 0.), Off);
    }
}
