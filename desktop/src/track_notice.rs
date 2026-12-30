//! A separate, non-activating window: the player itself can be unmapped in the tray.
use crate::{feature_context::Context, queue::Queue, AppWindow, Theme, TrackNotice};
use slint::winit_030::{winit, EventResult, WinitWindowAccessor};
use slint::ComponentHandle;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::window::WindowAttributes;

// Slint calls the backend hook synchronously while constructing the window
// adapter, before it knows the component's title. Don't affect other windows.
thread_local! {
    static CREATING_NOTICE: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn window_attributes(attrs: WindowAttributes) -> WindowAttributes {
    if !CREATING_NOTICE.replace(false) { return attrs; }
    let attrs = attrs.with_active(false).with_decorations(false).with_resizable(false);
    #[cfg(windows)]
    let attrs = {
        use winit::platform::windows::WindowAttributesExtWindows;
        attrs.with_skip_taskbar(true)
    };
    #[cfg(target_os = "linux")]
    let attrs = {
        use winit::platform::x11::{WindowAttributesExtX11, WindowType};
        attrs.with_override_redirect(true).with_x11_window_type(vec![WindowType::Notification])
    };
    attrs
}

pub(super) fn player_hidden(ui: &AppWindow) -> bool {
    let window = ui.window();
    // Some window managers minimize without sending a resize/occlusion event,
    // leaving Slint's cached flag unchanged. Query the native window on a track change.
    !window.is_visible() || window.with_winit_window(|w| w.is_minimized())
        .flatten().unwrap_or_else(|| window.is_minimized())
}

pub(super) fn bind(ctx: &Context) -> Result<TrackNotice, slint::PlatformError> {
    CREATING_NOTICE.set(true);
    let notice = TrackNotice::new();
    CREATING_NOTICE.set(false);
    let notice = notice?;
    let popup = notice.as_weak();
    notice.on_closed(move || {
        if let Some(notice) = popup.upgrade() {
            if let Err(err) = notice.hide() { eprintln!("Track notice: {err}"); }
            notice.set_cover(slint::Image::default());
        }
    });
    let player = ctx.ui.clone();
    notice.window().on_winit_window_event(move |window, event| {
        // Moving between monitors can change the notification's physical size.
        if matches!(event, winit::event::WindowEvent::Resized(_)) && window.is_visible() {
            if let Some(ui) = player.upgrade() { position(&ui, window); }
        }
        EventResult::Propagate
    });
    let popup = notice.as_weak();
    let player = ctx.ui.clone();
    let queue = ctx.queue.clone();
    ctx.ui.unwrap().on_track_started(move || {
        let Some(token) = queue.borrow().current_token() else { return };
        // The playback tick publishes time labels and applies pending artwork
        // just after the occurrence gate. Read them once that tick completes.
        let (popup, player, queue) = (popup.clone(), player.clone(), queue.clone());
        slint::Timer::single_shot(Duration::ZERO, move || {
            if let Some(notice) = popup.upgrade() { present(&notice, player, queue, token); }
        });
    });
    Ok(notice)
}

fn present(notice: &TrackNotice, player: slint::Weak<AppWindow>, queue: Rc<RefCell<Queue>>, token: u64) {
    let can_like = queue.borrow().current().is_some_and(|item| !item.id.is_empty() || !item.listen_ref.is_empty());
    // Validate again at click time, even between a queue change and the next refresh.
    let current = move || player.upgrade().filter(|ui| {
        queue.borrow().current_token() == Some(token)
            && player_hidden(ui)
            && ui.global::<Theme>().get_notice_corner() != 0
    });
    let Some(ui) = current() else { return };
    notice.global::<Theme>().set_look(ui.global::<Theme>().get_look());
    notice.set_track_title(ui.get_track_title());
    notice.set_artist(ui.get_track_artist());
    notice.set_album(ui.get_track_album());
    notice.set_can_like(can_like);
    refresh(&ui, notice);

    let popup = notice.as_weak();
    let active = current.clone();
    notice.on_toggle_like(move || {
        if let (Some(ui), Some(notice)) = (active(), popup.upgrade()) {
            ui.invoke_toggle_like();
            notice.set_liked(ui.get_liked());
        }
    });
    let popup = notice.as_weak();
    notice.on_refresh(move || {
        let Some(notice) = popup.upgrade() else { return };
        if let Some(ui) = current() {
            refresh(&ui, &notice);
        } else {
            notice.invoke_cancel();
        }
    });
    if !notice.window().is_visible() {
        position(&ui, notice.window());
        if let Err(err) = notice.show() {
            eprintln!("Track notice: {err}");
            return;
        }
        #[cfg(windows)]
        notice.window().with_winit_window(prevent_activation);
    }
    notice.invoke_present();
}

fn refresh(ui: &AppWindow, notice: &TrackNotice) {
    let theme = notice.global::<Theme>();
    let source = ui.global::<Theme>();
    theme.set_orange(source.get_orange());
    theme.set_tint(source.get_tint());
    notice.set_cover(ui.get_cover());
    notice.set_liked(ui.get_liked());
    notice.set_duration_label(ui.get_duration_label());
}

fn position(ui: &AppWindow, popup: &slint::Window) {
    let monitor = ui.window().with_winit_window(|w| w.current_monitor()).flatten();
    let corner = ui.global::<Theme>().get_notice_corner();
    popup.with_winit_window(|window| {
        let Some(monitor) = monitor.or_else(|| window.primary_monitor()).or_else(|| window.current_monitor()) else { return };
        let (origin, screen) = work_area(&monitor);
        let size = window.inner_size();
        let inset = (16.0 * monitor.scale_factor()).round() as u32;
        let offset = |space: u32, far: bool| {
            let margin = inset.min(space / 2);
            (if far { space - margin } else { margin }) as i32
        };
        window.set_outer_position(PhysicalPosition::new(
            origin.x + offset(screen.width.saturating_sub(size.width), matches!(corner, 1 | 3)),
            origin.y + offset(screen.height.saturating_sub(size.height), matches!(corner, 1 | 2)),
        ));
    });
}

fn work_area(monitor: &winit::monitor::MonitorHandle) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFO};
        use winit::platform::windows::MonitorHandleExtWindows;
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        // SAFETY: winit owns this monitor handle and info is a sized, writable MONITORINFO.
        if unsafe { GetMonitorInfoW(monitor.hmonitor() as _, &mut info) } != 0 {
            let r = info.rcWork;
            return (PhysicalPosition::new(r.left, r.top),
                PhysicalSize::new((r.right - r.left) as u32, (r.bottom - r.top) as u32));
        }
    }
    (monitor.position(), monitor.size())
}

#[cfg(windows)]
fn prevent_activation(window: &winit::window::Window) {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };
    let Ok(handle) = window.window_handle() else { return };
    let RawWindowHandle::Win32(handle) = handle.as_raw() else { return };
    let hwnd = handle.hwnd.get() as _;
    // with_active(false) prevents initial focus. Winit rewrites the styles on
    // show, so add the non-activating mouse behaviour after each mapping.
    // SAFETY: the HWND belongs to this live window on the UI thread.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_EXSTYLE) as u32;
        let style = (style & !WS_EX_APPWINDOW) | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE;
        SetWindowLongW(hwnd, GWL_EXSTYLE, style as i32);
    }
}
