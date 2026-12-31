//! The editor and the compact queue share occurrence-based selection. The
//! player, remote endpoint, and preloader still see exactly one live Queue.
mod shelf;

use std::{cell::{Cell, RefCell}, collections::HashSet, rc::Rc, time::Duration};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};
use crate::{feature_context::Context, playback_session::{self as session, SavedPlayback},
    player::PlaybackPhase, queue::{self, Queue}, remote_playback, DeskRow, QueueDesk, StudioWindow};

#[derive(Default)]
struct Selection {
    ids: HashSet<u64>,
    anchor: Option<u64>,
}

impl Selection {
    fn mark(&mut self, row: u64, additive: bool, range: bool, visible: impl Iterator<Item=u64>) {
        if !additive { self.ids.clear(); }
        if range {
            if let Some(anchor) = self.anchor {
                let mut in_range = false;
                let mut found = false;
                let mut span = Vec::new();
                for id in visible {
                    if id == anchor || id == row {
                        if in_range || anchor == row { span.push(id); found = true; break; }
                        in_range = true;
                    }
                    if in_range { span.push(id); }
                }
                if found { self.ids.extend(span); return; }
            }
        }
        self.anchor = Some(row);
        if !additive || !self.ids.remove(&row) { self.ids.insert(row); }
    }
}

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
    remote: Rc<remote_playback::State>,
    timer: Timer,
    revision: Cell<u64>,
    instance: Cell<u64>,
    filter: Cell<i32>,
    selection: RefCell<Selection>,
    shelf: RefCell<Option<shelf::Shelf>>,
    startup_slot: Option<usize>,
    swap_timer: Timer,
    last_position: Cell<(Option<u64>, f32)>,
    duration: Cell<i32>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow, remote: Rc<remote_playback::State>) -> Rc<State> {
    let state = Rc::new(State {
        ctx: ctx.clone(), window: window.as_weak(), remote, timer: Timer::default(),
        revision: Cell::new(0), instance: Cell::new(0), filter: Cell::new(0), selection: RefCell::default(),
        shelf: RefCell::default(), swap_timer: Timer::default(), last_position: Cell::new((None, 0.)),
        duration: Cell::new(0),
        startup_slot: ctx.queue.borrow().workspace(),
    });
    if let Some(ui) = ctx.ui.upgrade() {
        state.attach(&ui.global::<QueueDesk>(), false);
        let weak = Rc::downgrade(&state);
        ui.global::<QueueDesk>().on_can_edit(move || weak.upgrade().is_some_and(|s| s.can_edit()));
    }
    let panel = window.global::<QueueDesk>();
    state.attach(&panel, true);
    let weak = Rc::downgrade(&state);
    panel.on_refresh(move || {
        if let Some(s) = weak.upgrade() {
            if let Err(error) = s.load_shelf() { s.message(error); }
            s.paint();
        }
    });
    let weak = Rc::downgrade(&state);
    panel.on_workspace(move |action, i, name| {
        let Some(s) = weak.upgrade() else { return };
        match s.workspace(action.as_str(), i as usize, name.as_str()) {
            Ok(()) => s.message("Очереди сохранены. После открытия нажмите воспроизведение в плеере."),
            Err(error) => s.message(&error),
        }
        s.paint();
    });
    let weak = Rc::downgrade(&state);
    state.timer.start(TimerMode::Repeated, Duration::from_millis(200), move || {
        if let Some(s) = weak.upgrade() { s.tick(); }
    });
    state.tick();
    state
}

fn starts(q: &Queue, duration: f32) -> Vec<i32> {
    let mut result = vec![-1; q.items().len()];
    let mut sum = q.current().map_or(0, |item| {
        if duration.is_finite() && duration > 0. { duration.round() as i32 }
        else { i32::try_from(item.duration_s).unwrap_or(-1) }
    });
    if q.current().is_some() && sum <= 0 { return result; }
    for i in q.upcoming() {
        result[i] = sum;
        let seconds = q.items()[i].duration_s;
        if seconds == 0 { break; }
        let Some(next) = sum.checked_add_unsigned(seconds) else { break };
        sum = next;
    }
    result
}

impl State {
    fn private(&self) -> bool { self.ctx.hub.private_mode.get() || self.ctx.hub.listening.borrow().private_attempt() }

    fn policy(&self) -> Option<u64> {
        self.ctx.hub.modes.borrow().upgrade().map(|s| s.policy_revision())
    }

    fn pending(&self, row: u64) -> bool {
        self.ctx.hub.modes.borrow().upgrade().is_some_and(|s| s.action_pending(row))
    }

    fn can_edit(&self) -> bool {
        if self.remote.can_compare() && !self.ctx.hub.wave.borrow().retuning { return true; }
        let error = "Дождитесь окончания передачи, команды плеера или настройки волны.";
        self.message(error);
        if let Some(ui) = self.ctx.ui.upgrade() { ui.set_queue_error(error.into()); }
        false
    }

    fn attach(self: &Rc<Self>, panel: &QueueDesk<'_>, studio: bool) {
        let weak = Rc::downgrade(self);
        panel.on_mark(move |source, additive, range| {
            let Some(s) = weak.upgrade() else { return };
            let q = s.ctx.queue.borrow();
            if s.revision.get() != q.revision() && studio { s.paint(); return; }
            let Some(row) = q.row_token(source as usize) else { return };
            if studio {
                let Some(window) = s.window.upgrade() else { return };
                let model = window.global::<QueueDesk>().get_rows();
                s.selection.borrow_mut().mark(row, additive, range, model.iter().filter_map(|line| q.row_token(line.source as usize)));
            } else {
                let Some(ui) = s.ctx.ui.upgrade() else { return };
                let model = ui.get_queue();
                s.selection.borrow_mut().mark(row, additive, range, model.iter().filter_map(|line| q.row_token(line.source as usize)));
            }
            s.message("");
            s.paint();
        });
        let weak = Rc::downgrade(self);
        panel.on_edit(move |action, target| {
            let Some(s) = weak.upgrade() else { return };
            s.message("");
            if let Err(error) = s.edit(action.as_str(), target) {
                s.message(error);
                if !studio { if let Some(ui) = s.ctx.ui.upgrade() { ui.set_queue_error(error.into()); } }
            }
            s.paint();
        });
    }

    fn message(&self, text: &str) {
        if let Some(window) = self.window.upgrade() { window.global::<QueueDesk>().set_notice(text.into()); }
    }

    fn edit(self: &Rc<Self>, action: &str, target: i32) -> Result<(), &'static str> {
        let Some(ui) = self.ctx.ui.upgrade() else { return Ok(()) };
        if action == "open" { ui.invoke_open_studio(18); return Ok(()); }
        if matches!(action, "filter" | "clear") {
            if action == "filter" { self.filter.set(target); }
            self.selection.take();
            return Ok(());
        }
        if !self.can_edit() { return Ok(()); }
        if action == "undo" { ui.invoke_undo_queue_removal(); return Ok(()); }
        let selected = self.selection.borrow();
        let ids = &selected.ids;
        if ids.is_empty() { return Err("Сначала выберите треки."); }
        let mut q = self.ctx.queue.borrow_mut();
        if self.revision.get() != q.revision() { return Err("Очередь изменилась. Проверьте выделение и повторите действие."); }
        let picked = |i| q.row_token(i).is_some_and(|row| ids.contains(&row));
        let all_pinned = (0..q.items().len()).filter(|&i| picked(i)).all(|i| q.pinned(i));
        let current = q.index();
        let includes_current = current.is_some_and(picked);
        let changed = match action {
            "pin" => q.pin_rows(ids, !all_pinned),
            "replace" => {
                if ids.len() != 1 { return Err("Выберите одну будущую рекомендацию."); }
                let row = *ids.iter().next().unwrap();
                drop(q);
                return self.swap(row);
            }
            "remove" => {
                if !q.can_remove(ids) { return Err("Сначала открепите затронутые позиции. Ничего не удалено."); }
                if includes_current {
                    if ids.len() != 1 { return Err("Снимите выделение с текущего трека, чтобы не прерывать воспроизведение."); }
                    drop(q);
                    ui.invoke_remove_queue_row(current.unwrap() as i32);
                    return Ok(());
                }
                q.remove_rows(ids, true)
            }
            "next" | "move" => {
                let to = target as usize;
                if q.pinned(to) || (0..q.items().len()).any(|i| picked(i) && q.pinned(i)) {
                    return Err("Сначала открепите позицию или выберите другое место.");
                }
                if action == "next" {
                    if includes_current { return Err("Снимите выделение с текущего трека."); }
                    q.move_next(ids)
                } else { q.move_rows(ids, to, true) }
            }
            _ => false,
        };
        drop(q);
        if changed {
            crate::cancel_queue_load(&ui, &self.ctx.hub);
            self.ctx.refresh_queue();
        }
        Ok(())
    }

    fn tick(&self) {
        let (Some(ui), Some(window)) = (self.ctx.ui.upgrade(), self.window.upgrade()) else { return };
        let q = self.ctx.queue.borrow();
        if ui.get_queue_undo_available() && !q.show_undo() { ui.set_queue_undo_available(false); }
        let panel = window.global::<QueueDesk>();
        let private = self.private();
        if private != panel.get_private_mode() { panel.set_private_mode(private); }
        let snapshot = self.ctx.player.borrow().snapshot();
        if matches!(snapshot.phase, PlaybackPhase::Playing | PlaybackPhase::Paused | PlaybackPhase::Buffering) {
            self.last_position.set((q.current_token(), session::usable_position(snapshot.position_s, q.current())));
        }
        let position = self.position(&q).floor() as i32;
        if panel.get_position() != position { panel.set_position(position); }
        let duration = snapshot.duration_s.round() as i32;
        if self.revision.get() != q.revision() || (window.get_page() == 18 && self.duration.get() != duration) { self.paint(); }
    }

    fn position(&self, q: &Queue) -> f32 {
        let (token, position) = self.last_position.get();
        if token == q.current_token() { position } else { 0. }
    }

    fn paint(&self) {
        let (Some(ui), Some(window)) = (self.ctx.ui.upgrade(), self.window.upgrade()) else { return };
        let panel = window.global::<QueueDesk>();
        let small = ui.global::<QueueDesk>();
        let q = self.ctx.queue.borrow();
        if self.instance.replace(q.instance()) != q.instance() {
            self.selection.take();
            self.filter.set(0);
        }
        self.revision.set(q.revision());
        let mut selection = self.selection.borrow_mut();
        let duplicates = q.duplicates();
        let mut rows = Vec::with_capacity(q.items().len());
        let mut visible = Vec::new();
        let mut live = HashSet::with_capacity(selection.ids.len());
        let mut all_pinned = true;
        let mut replaceable = false;
        let snapshot = self.ctx.player.borrow().snapshot();
        let studio_open = window.get_page() == 18;
        self.duration.set(snapshot.duration_s.round() as i32);
        let starts = if studio_open { starts(&q, snapshot.duration_s) } else { Vec::new() };
        for (i, item) in q.items().iter().enumerate() {
            let token = q.row_token(i).unwrap();
            let selected = selection.ids.contains(&token);
            let pinned = q.pinned(i);
            let suggested = q.suggested(i);
            if selected {
                live.insert(token);
                all_pinned &= pinned;
                replaceable = suggested && !pinned && q.index().is_none_or(|now| now < i);
            }
            let row = DeskRow { source: i as i32, selected, pinned, current: q.index() == Some(i),
                suggested, duplicate: duplicates[i], ..DeskRow::default() };
            if studio_open && match self.filter.get() { 1 => !suggested, 2 => suggested, 3 => row.duplicate, _ => true } {
                visible.push(DeskRow {
                    title: item.title.as_str().into(), artist: item.artist.as_str().into(),
                    duration: crate::row_duration(item).into(), start: starts[i], ..row.clone()
                });
            }
            rows.push(row);
        }
        selection.ids = live;
        let count = selection.ids.len() as i32;
        drop(selection);
        panel.set_filter(self.filter.get());
        panel.set_selected(count);
        panel.set_count(rows.len() as i32);
        let repeated = duplicates.into_iter().filter(|dup| *dup).count() as i32;
        panel.set_duplicates(repeated);
        small.set_duplicates(repeated);
        panel.set_replaceable(count == 1 && replaceable);
        panel.set_unpin(count > 0 && all_pinned);
        panel.set_undo(q.has_undo());
        panel.set_busy(self.swap_timer.running());
        small.set_selected(count);
        small.set_rows(ModelRc::new(VecModel::from(rows)));
        panel.set_rows(ModelRc::new(VecModel::from(visible)));
        if let Some(shelf) = self.shelf.borrow().as_ref() {
            panel.set_saved(ModelRc::new(VecModel::from(shelf.lines(&q, self.position(&q)))));
        }
    }

    fn load_shelf(&self) -> Result<(), &'static str> {
        if self.shelf.borrow().is_none() {
            let account = session::account_key(&self.ctx.config);
            let path = crate::paths::dir().join("listening-data").join(&account).join("queues-v1");
            let mut shelf = shelf::Shelf::load(account, path)?;
            shelf.resume(self.startup_slot);
            self.shelf.replace(Some(shelf));
        }
        Ok(())
    }

    fn workspace(&self, action: &str, index: usize, name: &str) -> Result<(), String> {
        if self.private() { return Err("В приватном режиме очереди не сохраняются.".into()); }
        if !self.can_edit() { return Err("Дождитесь завершения команды плеера.".into()); }
        let ctx = &self.ctx;
        let ui = ctx.ui.upgrade().ok_or("Окно плеера закрыто")?;
        let hub = &ctx.hub;
        let snapshot = ctx.player.borrow().snapshot();
        if hub.wave_busy.get() || hub.wave.borrow().asking || ui.get_queue_busy() || snapshot.phase == PlaybackPhase::Loading
            || hub.modes.borrow().upgrade().is_some_and(|s| s.switching_blocked()) {
            return Err("Дождитесь загрузки трека или пополнения очереди.".into());
        }
        self.load_shelf()?;
        let mut shelf = self.shelf.borrow_mut();
        let shelf = shelf.as_mut().unwrap();
        let switching = matches!(action, "create" | "open");
        if switching {
            ctx.queue.borrow_mut().set_workspace(shelf.active());
            let wave = hub.wave.borrow();
            hub.playback_store.borrow_mut().record(&ctx.queue.borrow(), &snapshot,
                &hub.album_id.borrow(), wave.on().then_some(&*wave), true)?;
        }
        let q = ctx.queue.borrow();
        let position = if matches!(snapshot.phase, PlaybackPhase::Playing | PlaybackPhase::Paused | PlaybackPhase::Buffering) {
            session::usable_position(snapshot.position_s, q.current())
        } else { self.position(&q) };
        shelf.checkpoint(&q, position, &hub.album_id.borrow(), &hub.wave.borrow())?;
        let Some((old, mut saved)) = shelf.change(action, index, name)? else {
            drop(q);
            ctx.queue.borrow_mut().set_workspace(shelf.active());
            crate::record_playback(&ui, hub, &ctx.queue.borrow(), &snapshot, true);
            return Ok(());
        };
        saved.queue.set_workspace(shelf.active());
        saved.queue.activate();
        if let Some(item) = q.current() { crate::note_wave_leave(&ctx.player.borrow(), item, hub, false); }
        drop(q);
        crate::cancel_queue_load(&ui, hub);
        ctx.player.borrow_mut().stop();
        ui.set_queue_search("".into());
        let wave = hub.wave.replace(saved.wave.unwrap_or_default());
        shelf.park(old, SavedPlayback { queue: ctx.queue.replace(saved.queue), album_id: hub.album_id.replace(saved.album_id),
            position_s: position, wave: wave.on().then_some(wave) });
        let token = ctx.queue.borrow().current_token();
        self.last_position.set((token, saved.position_s));
        hub.playback_ready.set(true);
        let opened = if token.is_some() {
            hub.playback_store.borrow_mut().resume_at(&ctx.queue.borrow(), saved.position_s);
            ctx.play_current_at(saved.position_s, true)
        } else {
            crate::clear_track(&ui);
            ui.set_error("".into());
            crate::show_wave(&ui, ctx.waves.load(None));
            ctx.refresh_queue();
            Ok(())
        };
        let snapshot = ctx.player.borrow().snapshot();
        crate::push_playback(&ui, &snapshot);
        crate::record_playback(&ui, hub, &ctx.queue.borrow(), &snapshot, true);
        opened
    }

    fn swap(self: &Rc<Self>, row: u64) -> Result<(), &'static str> {
        if self.private() { return Err("В приватном режиме запросы замены отключены."); }
        if self.swap_timer.running() { return Err("Дождитесь завершения поиска."); }
        let q = self.ctx.queue.borrow();
        let error = "Выберите одну будущую незакреплённую рекомендацию.";
        let i = q.row_index(row).ok_or(error)?;
        if !q.suggested(i) || q.pinned(i) || q.index().is_some_and(|at| i <= at) { return Err(error); }
        let seed = crate::recordings::reference(&q.items()[i]).ok_or("Нет идентификатора записи")?.into_owned();
        if self.pending(row) { return Err("Дождитесь сохранения рекомендации."); }
        let revision = q.revision();
        let policy = self.policy();
        let recording = self.ctx.hub.recording_revision.get();
        let existing: HashSet<_> = q.items().iter().flat_map(|item| [(!item.id.is_empty()).then(|| format!("nd:{}", item.id)),
            (!item.listen_ref.is_empty()).then(|| item.listen_ref.clone())]).flatten().collect();
        let hub = self.ctx.hub.hub.clone();
        self.message("Ищем похожую песню и проверяем доступность полной записи…");
        let weak = Rc::downgrade(self);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || { let _ = tx.send(find_replacement(&hub, &seed, &existing)); });
        self.swap_timer.start(TimerMode::Repeated, Duration::from_millis(180), move || {
            let result = match rx.try_recv() {
                Err(std::sync::mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("Не удалось проверить запись.".to_owned()),
                Ok(value) => value,
            };
            let Some(s) = weak.upgrade() else { return };
            s.swap_timer.stop();
            if s.private() || s.ctx.hub.recording_revision.get() != recording || s.ctx.queue.borrow().revision() != revision
                || s.policy() != policy || s.pending(row) || !s.can_edit() {
                s.message("Состояние плеера изменилось. Замена отменена.");
            } else {
                match result {
                    Ok(item) => {
                        let note = format!("Вместо рекомендации: {} — {}. Отменить: Ctrl+Z.", item.artist, item.title);
                        if s.ctx.queue.borrow_mut().replace_suggestion(row, item) {
                            s.selection.take();
                            s.ctx.refresh_queue();
                            s.message(&note);
                        } else { s.message("Замена не применена: очередь изменилась."); }
                    }
                    Err(error) => s.message(&error),
                }
            }
            s.paint();
        });
        Ok(())
    }
}

fn verified(choice: &serde_json::Value, reference: &str) -> bool {
    choice["ref"] == reference && matches!(choice["kind"].as_str(), Some("library" | "full"))
        && choice["stream_url"].as_str().is_some_and(|url| url.starts_with("/api/listen/stream?"))
}

fn find_replacement(hub: &crate::hub::Hub, seed: &str, existing: &HashSet<String>) -> Result<queue::Item, String> {
    let encode = |key: &str| url::form_urlencoded::Serializer::new(String::new()).append_pair("ref", key).finish();
    let candidates = hub.send("GET", &format!("/api/wave/similar?{}", encode(seed)), None)?;
    let started = std::time::Instant::now();
    for song in candidates.as_array().into_iter().flatten().filter_map(crate::hub::playable)
        .filter(|song| !song.reference.is_empty() && !song.reference.contains("://") && !song.title.is_empty()
            && song.reference != seed && !existing.contains(&song.reference)
            && (song.nd_song_id.is_empty() || !existing.contains(&format!("nd:{}", song.nd_song_id)))).take(3) {
        if started.elapsed().as_secs() >= 18 { break; }
        let Ok(choice) = hub.send("GET", &format!("/api/listen?full=1&{}", encode(&song.reference)), None) else { continue };
        if verified(&choice, &song.reference) { return Ok(crate::playable_item(&song)); }
    }
    Err("Нет доступной полной записи среди похожих песен. Очередь не изменена.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shift_range_uses_the_visible_occurrences_and_preserves_a_ctrl_selection() {
        let mut selection = Selection::default();
        selection.mark(5, true, false, std::iter::empty());
        selection.mark(3, true, false, std::iter::empty());
        selection.mark(1, true, true, [1, 2, 3, 5].into_iter());
        assert_eq!(selection.ids, HashSet::from([1, 2, 3, 5]));
        selection.mark(5, false, true, [1, 2, 3, 5].into_iter());
        assert_eq!(selection.ids, HashSet::from([3, 5]));
    }
    #[test]
    fn unknown_duration_and_repeat_one_block_later_estimates() {
        let mut q = Queue::from_tracks("", vec![queue::Item::default(); 3]);
        q.select(0);
        assert_eq!(starts(&q, 157.), [-1, 157, -1]);
        q.set_repeat(queue::Repeat::One);
        assert_eq!(starts(&q, 157.), [-1, -1, -1]);
    }
    #[test]
    fn previews_mismatched_recordings_and_external_addresses_are_not_replacements() {
        let mut choice = serde_json::json!({"ref":"dz:4","kind":"preview","stream_url":"/api/listen/stream?ref=dz:4"});
        assert!(!verified(&choice, "dz:4"));
        choice["kind"] = "full".into();
        assert!(!verified(&choice, "dz:5"));
        assert!(verified(&choice, "dz:4"));
        choice["stream_url"] = "https://example.org/other".into();
        assert!(!verified(&choice, "dz:4"));
    }
}
