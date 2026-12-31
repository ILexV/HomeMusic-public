//! Queue edits preserve playback unless the selected occurrence is removed.
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use slint::ComponentHandle;

use crate::{
    cancel_queue_load, clear_track, clear_wave, navidrome, note_wave_leave,
    play_current, player::Player, push_playback, queue, show_queue, show_status, wave,
    AppWindow, HubState, QueueDesk,
};

pub fn connect_queue_actions(
    ui: &AppWindow,
    hub: &Rc<HubState>,
    player: &Rc<RefCell<Player>>,
    queue: &Rc<RefCell<queue::Queue>>,
    config: &Rc<navidrome::ServerConfig>,
    status: &Rc<String>,
    waves: &Arc<wave::WaveHub>,
) {
    let weak = ui.as_weak();
    let state = hub.clone();
    let items = queue.clone();
    let playback = player.clone();
    ui.on_move_queue_row(move |from, to| {
        let Some(ui) = weak.upgrade() else { return };
        if from < 0 || to < 0 || !ui.global::<QueueDesk>().invoke_can_edit() { return; }
        let Some(row) = items.borrow().row_token(from as usize) else { return };
        if items.borrow().pinned(from as usize) || items.borrow().pinned(to as usize) {
            ui.set_queue_error("Позиция закреплена. Снимите закрепление в Студии → Очереди.".into());
            return;
        }
        let moved = items.borrow_mut().move_rows(&[row].into(), to as usize, true);
        if moved {
            playback.borrow_mut().cancel_preload();
            cancel_queue_load(&ui, &state);
            show_queue(&ui, &items.borrow(), &state);
        }
    });

    let weak = ui.as_weak();
    let state = hub.clone();
    let items = queue.clone();
    let playback = player.clone();
    ui.on_queue_row_next(move |source| {
        let Some(ui) = weak.upgrade() else { return };
        if !ui.global::<QueueDesk>().invoke_can_edit() { return; }
        let moved = source >= 0 && items.borrow_mut().play_next(source as usize);
        if !moved && source >= 0 && items.borrow().pinned(source as usize) {
            ui.set_queue_error("Сначала открепите трек в Студии → Очереди.".into());
        }
        if moved {
            playback.borrow_mut().cancel_preload();
            cancel_queue_load(&ui, &state);
            show_queue(&ui, &items.borrow(), &state);
        }
    });

    let weak = ui.as_weak();
    let state = hub.clone();
    let items = queue.clone();
    let playback = player.clone();
    let suspended = Rc::new(RefCell::new(None));
    let restore = suspended.clone();
    ui.on_undo_queue_removal(move || {
        let Some(ui) = weak.upgrade() else { return };
        if !ui.global::<QueueDesk>().invoke_can_edit() { return; }
        let empty = items.borrow().is_empty();
        if items.borrow_mut().undo_removal() {
            if empty {
                if let Some((instance, wave, album)) = restore.borrow_mut().take() {
                    if items.borrow().instance() == instance {
                        state.wave.replace(wave);
                        state.album_id.replace(album);
                    }
                }
            }
            playback.borrow_mut().cancel_preload();
            cancel_queue_load(&ui, &state);
            show_queue(&ui, &items.borrow(), &state);
        }
    });

    let weak = ui.as_weak();
    let state = hub.clone();
    let items = queue.clone();
    let playback = player.clone();
    let config = config.clone();
    let status = status.clone();
    let waves = waves.clone();
    ui.on_remove_queue_row(move |source| {
        let Some(ui) = weak.upgrade() else { return };
        if source < 0 || !ui.global::<QueueDesk>().invoke_can_edit() { return; }
        let source = source as usize;
        let Some(row) = items.borrow().row_token(source) else { return };
        if !items.borrow().can_remove(&[row].into()) {
            ui.set_queue_error("Удаление затронет закреплённую позицию. Открепите её в Студии → Очереди.".into());
            return;
        }
        let current_removed = items.borrow().index() == Some(source);
        let was_playing = playback.borrow().snapshot().playing;
        if current_removed {
            if let Some(item) = items.borrow().current() {
                note_wave_leave(&playback.borrow(), item, &state, false);
            }
        }
        if !items.borrow_mut().remove_with_undo(source) {
            return;
        }
        playback.borrow_mut().cancel_preload();
        cancel_queue_load(&ui, &state);
        if current_removed {
            playback.borrow_mut().stop();
            if items.borrow().is_empty() {
                suspended.replace(Some((items.borrow().instance(), state.wave.take(), state.album_id.take())));
                clear_wave(&state);
                crate::show_wave(&ui, waves.load(None));
                clear_track(&ui);
                ui.set_error(String::new().into());
            } else {
                let _ = play_current(&ui, &playback, &items, &config, &waves, &state, crate::queue::Start::Auto);
                if !was_playing {
                    playback.borrow_mut().set_paused(true);
                }
            }
        }
        show_queue(&ui, &items.borrow(), &state);
        push_playback(&ui, &playback.borrow().snapshot());
        show_status(&ui, &playback.borrow(), &state, &status);
    });
}
