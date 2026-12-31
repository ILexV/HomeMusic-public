//! Full-screen player input and the actual successor at the next natural boundary.
use crate::{queue::{Item, Queue}, AppWindow, Stage};
use slint::winit_030::winit::event::{ElementState, MouseButton, TouchPhase, WindowEvent};
use slint::ComponentHandle;

// Observe before dispatch so moving over the lyrics, a popup, or a slider
// wakes the controls without an overlay intercepting the original gesture.
pub(crate) fn activity(ui: &AppWindow, event: &WindowEvent) {
    let stage = ui.global::<Stage>();
    match event {
        WindowEvent::MouseInput { state, button: MouseButton::Left, .. } => {
            stage.set_pressed(*state == ElementState::Pressed);
        }
        WindowEvent::Touch(touch) => {
            stage.set_pressed(matches!(touch.phase, TouchPhase::Started | TouchPhase::Moved));
        }
        WindowEvent::Focused(false) => {
            stage.set_pressed(false);
            return;
        }
        WindowEvent::CursorEntered { .. } | WindowEvent::CursorMoved { .. }
        | WindowEvent::MouseWheel { .. } | WindowEvent::MouseInput { .. }
        | WindowEvent::KeyboardInput { .. } | WindowEvent::ModifiersChanged(_)
        | WindowEvent::Focused(true) => {}
        _ => return,
    }
    stage.set_activity(stage.get_activity().wrapping_add(1));
}

fn successor(queue: &Queue) -> Option<&Item> {
    // A repeated occurrence is not an upcoming track, but two separate
    // occurrences of the same recording are legitimate neighbors.
    let current = queue.row_token(queue.index()?)?;
    if queue.peek_next_token()? == current { return None; }
    queue.peek_next()
}

pub(crate) fn show_queue(ui: &AppWindow, queue: &Queue) {
    let stage = ui.global::<Stage>();
    let (title, artist) = match successor(queue) {
        Some(item) => (item.title.trim(), item.artist.trim()),
        None => ("", ""),
    };
    stage.set_next_title(title.into());
    stage.set_next_artist(artist.into());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Repeat;

    #[test]
    fn preview_follows_edits_and_natural_repeat_not_manual_next() {
        let song = Item::file("a", "А");
        let mut queue = Queue::from_tracks(String::new(), vec![song.clone(), song, Item::file("b", "Б")]);
        assert!(successor(&queue).is_none());
        queue.select(0);
        assert_eq!(successor(&queue).unwrap().title, "А");
        queue.play_next(2);
        assert_eq!(successor(&queue).unwrap().title, "Б");
        queue.set_repeat(Repeat::One);
        assert!(successor(&queue).is_none());
        queue.set_repeat(Repeat::Off);
        queue.select(2);
        assert!(successor(&queue).is_none());
        queue.set_repeat(Repeat::All);
        assert_eq!(successor(&queue).unwrap().title, "А");
    }

    #[test]
    fn idle_controls_wake_without_motion_and_stay_visible_on_pause() {
        use slint::winit_030::winit::{dpi::PhysicalPosition, event::DeviceId};
        let (ui, advance) = crate::tests::offscreen_player();
        let theme = ui.global::<crate::Theme>();
        let mut look = theme.get_look();
        look.speed = 0;
        theme.set_look(look);
        ui.window().set_size(slint::PhysicalSize::new(800, 600));
        ui.set_music_mode(true);
        ui.set_playing(true);
        let frame = || {
            advance(30);
            ui.window().take_snapshot().unwrap()
        };
        frame();
        let shown = frame();
        advance(6000);
        let idle = frame();
        assert!(shown.as_slice() != idle.as_slice(), "controls never hid");
        // The card is independent of the hidden controls and must disappear
        // immediately if a seek takes us back out of the transition window.
        ui.global::<Stage>().set_next_title("Дальше".into());
        ui.set_duration(120.0);
        ui.set_position(112.0);
        assert!(idle.as_slice() != frame().as_slice(), "next track is missing near the end");
        ui.set_position(10.0);
        assert!(idle.as_slice() == frame().as_slice(), "preview survived a seek backwards");
        ui.set_position(0.0);
        ui.set_duration(0.0);
        activity(&ui, &WindowEvent::CursorMoved {
            device_id: DeviceId::dummy(), position: PhysicalPosition::new(100.0, 200.0),
        });
        assert!(shown.as_slice() == frame().as_slice(), "pointer motion did not restore controls");
        ui.set_playing(false);
        let paused = frame();
        advance(6000);
        assert!(paused.as_slice() == frame().as_slice(), "paused controls disappeared");
    }
}
