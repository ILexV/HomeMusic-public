//! Snap the compact strip to the current monitor's work area, never over the taskbar.
use std::cell::Cell;
use std::time::{Duration, Instant};

use slint::winit_030::WinitWindowAccessor;
use slint::{ComponentHandle, LogicalPosition as Pos, LogicalSize as Size};

use crate::{AppWindow, Mode, Theme};

#[derive(Clone, Copy, Debug, PartialEq)]
struct Placement {
    position: Pos,
    tab: Option<(Pos, Size)>,
}

fn placement(pos: Pos, size: Size, origin: Pos, area: Size) -> Placement {
    const SNAP: f32 = 14.0;
    const TAB: f32 = 8.0;
    let right = origin.x + (area.width - size.width).max(0.0);
    let bottom = origin.y + (area.height - size.height).max(0.0);
    let mut position = pos;
    let mut tab = None;
    if pos.x <= origin.x + SNAP || pos.x >= right - SNAP {
        position.x = if pos.x <= origin.x + SNAP { origin.x } else { right };
        let x = if position.x == right { right + size.width - TAB } else { origin.x };
        tab = Some((Pos::new(x, pos.y), Size::new(TAB, size.height)));
    }
    if pos.y <= origin.y + SNAP || pos.y >= bottom - SNAP {
        position.y = if pos.y <= origin.y + SNAP { origin.y } else { bottom };
        let y = if position.y == bottom { bottom + size.height - TAB } else { origin.y };
        tab = Some((Pos::new(position.x, y), Size::new(size.width, TAB)));
    }
    Placement { position, tab }
}

#[derive(Default)]
pub(super) struct Dock {
    pub position: Cell<Option<(f32, f32)>>,
    last: Cell<Option<(Pos, Size)>>,
    restoring: Cell<bool>,
    settled: Cell<Option<Placement>>,
    idle_since: Cell<Option<Instant>>,
}

impl Dock {
    pub fn wake(&self, ui: &AppWindow) {
        self.idle_since.set(None);
        if ui.get_tucked() {
            ui.set_tucked(false);
            if let Some((pos, size)) = self.last.get() {
                // Native move/resize events may arrive after the same key or tray
                // action has already switched layouts. Never persist the tab.
                self.restoring.set(true);
                crate::set_window_size(ui, size);
                crate::position_in_monitor(ui, pos, size);
            }
        }
    }

    // Run on the existing transport timer. Only query the monitor after a move
    // has settled; fighting the window manager during a drag makes it stick.
    pub fn tick(&self, ui: &AppWindow) {
        if ui.get_mode() != Mode::Ultra || ui.get_music_mode() || !ui.window().is_visible() || ui.window().is_minimized() {
            self.restoring.set(false);
            self.idle_since.set(None);
            self.settled.set(None);
            return;
        }
        let hide = ui.global::<Theme>().get_look().auto_hide && !ui.get_ultra_hover() && ui.get_ultra_action() == 0;
        if ui.get_tucked() {
            if !hide { self.wake(ui); }
            return;
        }
        let Some((pos, size)) = crate::window_geometry(ui) else { return };
        if self.restoring.get() {
            if let Some(dock) = self.settled.get() {
                if let Some((edge, tab)) = dock.tab {
                    if size == tab || (edge != dock.position && pos == edge) { return; }
                }
            }
            self.restoring.set(false);
        }
        if self.last.replace(Some((pos, size))) != Some((pos, size)) {
            self.idle_since.set(None);
            self.settled.set(None);
            return;
        }
        let target = if let Some(known) = self.settled.get() { known } else {
            let Some(monitor) = ui.window().with_winit_window(|w| w.current_monitor()).flatten() else { return };
            let (origin, area) = crate::window_place::work_area(&monitor);
            let scale = ui.window().scale_factor() as f64;
            let origin = origin.to_logical::<f32>(scale);
            let area = area.to_logical::<f32>(scale);
            let next = placement(pos, size, Pos::new(origin.x, origin.y), Size::new(area.width, area.height));
            self.settled.set(Some(next));
            if next.position.to_physical(scale as f32) != pos.to_physical(scale as f32) {
                ui.window().set_position(next.position);
                return;
            }
            next
        };
        let Some((edge, strip)) = target.tab.filter(|_| hide) else {
            self.idle_since.set(None);
            return;
        };
        let Some(since) = self.idle_since.get() else {
            self.idle_since.set(Some(Instant::now()));
            return;
        };
        if since.elapsed() >= Duration::from_secs(2) {
            // Shrink inside the work area rather than moving onto an adjacent monitor.
            ui.set_tucked(true);
            crate::set_window_size(ui, strip);
            ui.window().set_position(edge);
        }
    }

    pub fn expanded_geometry(&self, ui: &AppWindow) -> Option<(Pos, Size)> {
        if ui.get_mode() == Mode::Ultra && (ui.get_tucked() || self.restoring.get()) {
            self.last.get()
        } else {
            crate::window_geometry(ui)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revealing_window_actions_keeps_transport_and_like_in_place() {
        let (ui, advance) = crate::tests::offscreen_player();
        ui.set_mode(Mode::Ultra);
        ui.window().set_size(slint::PhysicalSize::new(380, 64));
        ui.set_track_title("Короткий трек".into());
        let frame = |hovered| {
            ui.set_ultra_hover(hovered);
            advance(20);
            ui.window().take_snapshot().unwrap()
        };
        let hidden = frame(false);
        let shown = frame(true);
        let left = frame(false);
        assert!(hidden.as_slice() == left.as_slice(), "window actions stayed visible after pointer exit");
        // Only the rightmost column may change, not the transport, heart or title.
        let mut changed = [false; 2];
        for (i, (before, after)) in hidden.as_slice().iter().zip(shown.as_slice()).enumerate() {
            if before != after {
                assert!(i % 380 >= 348, "control moved at pixel ({}, {})", i % 380, i / 380);
                changed[usize::from(i / 380 >= 25)] = true;
            }
        }
        assert_eq!(changed, [true, true], "both window actions must appear on hover");
    }

    #[test]
    fn respects_secondary_display_origin_taskbar_and_drag_away() {
        let snap = |x, y| placement(Pos::new(x, y), Size::new(380., 64.), Pos::new(-1920., 40.), Size::new(1920., 1040.));
        let corner = snap(-1914., 1008.);
        assert_eq!(corner.position, Pos::new(-1920., 1016.));
        assert_eq!(corner.tab, Some((Pos::new(-1920., 1072.), Size::new(380., 8.))));
        assert_eq!(snap(-390., 100.).tab, Some((Pos::new(-8., 100.), Size::new(8., 64.))));
        assert_eq!(snap(-980., 36.).position, Pos::new(-980., 40.));
        assert_eq!(snap(-1940., 110.).position, Pos::new(-1920., 110.));
        assert_eq!(snap(-400., 200.), Placement { position: Pos::new(-400., 200.), tab: None });
    }
}
