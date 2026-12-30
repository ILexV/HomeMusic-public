//! Personal file choices are routing information, not new queue entries.
use std::borrow::Cow;
use std::cell::Cell;
use std::collections::HashMap;
use std::fmt::Write;
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{feature_context::Context, hub, queue::Item, remote_playback, RecordingRow, ToolsWindow};

#[derive(Default, Clone, PartialEq, Eq)]
pub(super) struct Preferences {
    pub(super) known: bool,
    catalog: HashMap<String, String>,
    library: HashMap<String, String>,
}

impl Preferences {
    pub(super) fn parse(body: &Value) -> Result<Self, String> {
        let mut prefs = Self { known: true, ..Default::default() };
        for row in body["items"].as_array().ok_or("Хаб не вернул список выбранных записей")? {
            let reference = text(row, "ref");
            let file = text(row, "file_ref");
            if reference.is_empty() || !file.starts_with("file:") { return Err("Неверный ответ о выбранной записи".into()); }
            prefs.set(reference, file);
        }
        Ok(prefs)
    }

    fn set(&mut self, reference: &str, file: &str) {
        let (map, key) = match reference.strip_prefix("nd:") {
            Some(id) => (&mut self.library, id),
            None => (&mut self.catalog, reference),
        };
        if file.is_empty() { map.remove(key); } else { map.insert(key.to_owned(), file.to_owned()); }
    }

    pub(super) fn library_file(&self, id: &str) -> Option<&str> {
        self.library.get(id).map(String::as_str)
    }

    pub(super) fn catalog_file(&self, reference: &str) -> Option<&str> {
        self.catalog.get(reference).map(String::as_str)
    }

    pub(super) fn selected(&self, item: &Item) -> Option<&str> {
        if item.listen_ref.is_empty() { return self.library_file(&item.id); }
        if let Some(id) = item.listen_ref.strip_prefix("nd:") { return self.library_file(id); }
        self.catalog_file(&item.listen_ref)
    }
}

pub(super) fn reference(item: &Item) -> Option<Cow<'_, str>> {
    if matches!(item.listen_ref.split_once(':'), Some(("nd" | "dz" | "hm", id)) if !id.is_empty()) {
        Some(Cow::Borrowed(&item.listen_ref))
    } else if !item.id.is_empty() {
        Some(Cow::Owned(format!("nd:{}", item.id)))
    } else { None }
}

fn text<'a>(value: &'a Value, name: &str) -> &'a str { value[name].as_str().unwrap_or("") }

fn recording_row(row: &Value) -> Option<RecordingRow> {
    let key = text(row, "file_ref");
    if !key.starts_with("file:") { return None; }
    let mut detail = crate::stream_details::provider(text(row, "provider"));
    if let Some(seconds) = row["duration_s"].as_f64().filter(|s| *s > 0.0) {
        let seconds = seconds.round() as u32;
        let _ = write!(detail, " · {}:{:02}", seconds / 60, seconds % 60);
    }
    if let Some(rate) = row["bitrate_kbps"].as_f64().filter(|rate| *rate > 0.0) {
        let _ = write!(detail, " · {rate:.0} кбит/с");
    }
    let title = match (text(row, "artist"), text(row, "title")) {
        ("", title) => title.into(),
        (artist, "") => artist.into(),
        (artist, title) => format!("{artist} — {title}").into(),
    };
    Some(RecordingRow { key: key.into(), title, detail: detail.into() })
}

pub(super) enum Startup {
    Restore { token: u64, position: f32 },
    Library,
    None,
}

enum Job {
    Sync { generation: u64 },
    List { token: u64 },
    Save { token: u64, reference: String },
}
struct Reply { job: Job, result: Result<Value, String> }

pub(super) struct State {
    ctx: Context,
    remote: Rc<remote_playback::State>,
    tools: slint::Weak<ToolsWindow>,
    timer: slint::Timer,
    token: Cell<Option<u64>>,
    startup: Cell<Startup>,
    syncing: Cell<bool>,
    next_sync: Cell<Instant>,
    tx: mpsc::Sender<Reply>,
    rx: mpsc::Receiver<Reply>,
}

pub(super) fn bind(ctx: &Context, tools: &ToolsWindow, remote: Rc<remote_playback::State>, startup: Startup) -> Rc<State> {
    let (tx, rx) = mpsc::channel();
    let state = Rc::new(State {
        ctx: ctx.clone(), remote, tools: tools.as_weak(), timer: slint::Timer::default(), token: Cell::new(None),
        startup: Cell::new(startup), syncing: Cell::new(false), next_sync: Cell::new(Instant::now()), tx, rx,
    });
    let weak = Rc::downgrade(&state);
    tools.on_load_recordings(move || { if let Some(s) = weak.upgrade() { s.request(None); } });
    let weak = Rc::downgrade(&state);
    tools.on_choose_recording(move |file| { if let Some(s) = weak.upgrade() { s.request(Some(&file)); } });
    let weak = Rc::downgrade(&state);
    tools.on_compare_recording(move |file| { if let Some(s) = weak.upgrade() { s.compare(&file); } });
    let weak = Rc::downgrade(&state);
    state.timer.start(slint::TimerMode::Repeated, Duration::from_millis(200), move || {
        if let Some(s) = weak.upgrade() { s.tick(); }
    });
    state.tick();
    state
}

impl State {
    fn send(&self, job: Job, method: &'static str, path: String, body: Option<Value>) {
        let client = self.ctx.hub.hub.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = client.send(method, &path, body);
            let _ = tx.send(Reply { job, result });
        });
    }

    fn request(&self, choice: Option<&str>) {
        let Some(t) = self.tools.upgrade() else { return };
        let q = self.ctx.queue.borrow();
        let Some(token) = q.current_token().filter(|token| Some(*token) == self.token.get()) else { return };
        let Some(item) = q.current() else { return };
        let Some(reference) = reference(item) else { return };
        if t.get_recording_busy() { return; }
        self.stop(&t);
        t.set_recording_busy(true);
        t.set_recording_status(if choice.is_some() { "Сохраняем выбор…" } else { "Ищем полные записи…" }.into());
        let (method, path, body) = match choice {
            Some(file) if !file.is_empty() => ("PUT", "/api/recordings".into(), Some(json!({"ref": reference, "file_ref": file}))),
            _ => (if choice.is_some() { "DELETE" } else { "GET" }, format!("/api/recordings?ref={}", hub::encode(&reference)), None),
        };
        let job = if choice.is_some() { Job::Save { token, reference: reference.into_owned() } }
            else { Job::List { token } };
        self.send(job, method, path, body);
    }

    fn stop(&self, t: &ToolsWindow) {
        self.ctx.player.borrow_mut().stop_audition();
        t.set_recording_audition("".into());
    }

    fn compare(&self, file: &str) {
        let Some(t) = self.tools.upgrade() else { return };
        let same = t.get_recording_audition().as_str() == file;
        self.stop(&t);
        if same || self.token.get() != self.ctx.queue.borrow().current_token() { return; }
        if !self.remote.can_compare() {
            t.set_recording_status("Сейчас нельзя прерывать общий сеанс. Дождитесь завершения команды или передачи.".into());
            return;
        }
        let client = &self.ctx.hub.hub;
        let cookie = client.session_token();
        let mut url = client.listen_url(file, true);
        if cookie.is_empty() || url.is_empty() {
            t.set_recording_status("Нет сеанса Хаба. Обновите список записей.".into());
            return;
        }
        url.push_str("&audition=1");
        match self.ctx.player.borrow_mut().audition(&url, &cookie) {
            Ok(()) => t.set_recording_audition(file.into()),
            Err(error) => t.set_recording_status(error.into()),
        }
    }

    fn tick(&self) {
        let Some(t) = self.tools.upgrade() else { return };
        let token = self.ctx.queue.borrow().current_token();
        if self.token.replace(token) != token {
            self.stop(&t);
            t.set_recordings(ModelRc::default());
            t.set_recording_status("".into());
            let queue = self.ctx.queue.borrow();
            let available = queue.current().and_then(reference).is_some();
            t.set_recording_available(available);
            t.set_info_title(queue.current().map(|item| format!("{} — {}", item.artist, item.title)).unwrap_or_default().into());
            if !available { t.set_recording_status("Выберите песню из библиотеки или каталога Хаба.".into()); }
            self.show_choice(&t);
        }
        if !t.get_recording_audition().is_empty() {
            if !t.window().is_visible() || t.get_active_panel() != 2 || !self.remote.can_compare() {
                self.stop(&t);
            } else {
                match self.ctx.player.borrow_mut().poll_audition() {
                    Ok(true) => (),
                    Ok(false) => t.set_recording_audition("".into()),
                    Err(error) => { t.set_recording_audition("".into()); t.set_recording_status(error.into()); }
                }
            }
        }
        while let Ok(reply) = self.rx.try_recv() { self.apply(&t, reply); }
        if !self.syncing.get() && !t.get_recording_busy() && Instant::now() >= self.next_sync.get() {
            self.syncing.set(true);
            self.send(Job::Sync { generation: self.ctx.hub.recording_revision.get() }, "GET", "/api/recordings/preferences".into(), None);
        }
    }

    fn show_choice(&self, t: &ToolsWindow) {
        let prefs = self.ctx.hub.recordings.borrow();
        let queue = self.ctx.queue.borrow();
        t.set_recording_selected(queue.current().and_then(|item| prefs.selected(item)).unwrap_or("").into());
    }

    fn changed(&self, t: &ToolsWindow) {
        let revision = &self.ctx.hub.recording_revision;
        revision.set(revision.get().wrapping_add(1));
        self.ctx.player.borrow_mut().cancel_preload();
        self.show_choice(t);
    }

    fn startup(&self) {
        // Do not restore an old Navidrome URL before the account choices arrive.
        match self.startup.replace(Startup::None) {
            Startup::Restore { token, position } if self.ctx.queue.borrow().current_token() == Some(token)
                && self.ctx.player.borrow().snapshot().phase == crate::player::PlaybackPhase::Idle => {
                let _ = self.ctx.play_current_at(position, true);
            }
            Startup::Library if self.ctx.hub.queue_generation.get() == 0 => {
                let config = (*self.ctx.config).clone();
                let events = Arc::clone(&self.ctx.hub.events);
                std::thread::spawn(move || {
                    let result = crate::navidrome::load_queue(&config);
                    crate::push_event(&events, crate::HubEvent::QueueLoaded { ticket: 0, result });
                });
            }
            _ => (),
        }
    }

    fn apply(&self, t: &ToolsWindow, reply: Reply) {
        match reply.job {
            Job::Sync { generation } => {
                self.syncing.set(false);
                if generation == self.ctx.hub.recording_revision.get() {
                    self.next_sync.set(Instant::now() + Duration::from_secs(30));
                    if let Ok(prefs) = reply.result.and_then(|value| Preferences::parse(&value)) {
                        if **self.ctx.hub.recordings.borrow() != prefs {
                            let current_changed = self.ctx.queue.borrow().current().is_some_and(|item| {
                                self.ctx.hub.recordings.borrow().selected(item) != prefs.selected(item)
                            });
                            *self.ctx.hub.recordings.borrow_mut() = Arc::new(prefs);
                            self.changed(t);
                            if current_changed && t.get_recording_audition().is_empty() {
                                if let Err(error) = self.reload() { t.set_recording_status(error.into()); }
                            }
                        }
                    }
                }
                self.startup();
            }
            Job::List { token } => {
                t.set_recording_busy(false);
                if Some(token) != self.token.get() { return; }
                let value = match reply.result {
                    Ok(value) => value,
                    Err(error) => { t.set_recording_status(error.into()); return; }
                };
                let selected = text(&value, "selected");
                if t.get_recording_selected().as_str() != selected { self.next_sync.set(Instant::now()); }
                t.set_recording_selected(selected.into());
                let rows: Vec<_> = value["items"].as_array().into_iter().flatten().filter_map(recording_row).collect();
                let mut status = if rows.is_empty() { "Нет доступных записей." }
                    else if selected.is_empty() { "Сейчас действует автоподбор." }
                    else if rows.iter().any(|r| r.key.as_str() == selected) { "Выбранная запись отмечена в списке." }
                    else { "Выбранной записи нет среди найденных вариантов." }.to_owned();
                if value["partial"] == true { status.push_str(" Некоторые источники не ответили."); }
                t.set_recordings(ModelRc::new(VecModel::from(rows)));
                t.set_recording_status(status.into());
            }
            Job::Save { token, reference } => {
                t.set_recording_busy(false);
                let current = Some(token) == self.token.get();
                let value = match reply.result {
                    Ok(value) if matches!(value.get("selected"), Some(Value::Null | Value::String(_))) => value,
                    Ok(_) => { if current { t.set_recording_status("Хаб не подтвердил выбор".into()); } return; }
                    Err(error) => { if current { t.set_recording_status(error.into()); } return; }
                };
                let selected = text(&value, "selected");
                {
                    let mut stored = self.ctx.hub.recordings.borrow_mut();
                    let prefs = Arc::make_mut(&mut stored);
                    prefs.known = true;
                    prefs.set(&reference, selected);
                }
                self.changed(t);
                self.next_sync.set(Instant::now()); // Obtain every server-verified alias.
                if !current { return; }
                let result = if selected.is_empty() { "Автоподбор восстановлен." } else { "Выбор сохранён." };
                match self.reload() {
                    Ok(()) => t.set_recording_status(result.into()),
                    Err(error) => t.set_recording_status(format!("{result} {error}").into()),
                }
            }
        }
    }

    fn reload(&self) -> Result<(), String> {
        let mut player = self.ctx.player.borrow_mut();
        if player.is_idle() || !self.remote.can_compare() { return Ok(()); }
        let state = player.snapshot();
        let (target, cookie) = self.ctx.current_target().ok_or("Не удалось открыть запись")?;
        // Replace only the audio. Re-selecting the row would change the shared
        // occurrence and emit an interruption/start pair for a single listen.
        let loaded = player.load_cookie_at(&target, &cookie, state.position_s, !state.playing);
        if let Some(ui) = self.ctx.ui.upgrade() {
            crate::load_wave(&ui, &self.ctx.waves, &self.ctx.queue.borrow(), &self.ctx.hub,
                loaded.is_ok().then_some((target, cookie)));
        }
        loaded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preference_aliases_route_library_and_catalog_without_rewriting_queue_identity() {
        let prefs = Preferences::parse(&json!({"items":[
            {"ref":"nd:song", "file_ref":"file:p:a"}, {"ref":"dz:1", "file_ref":"file:p:a"}
        ]})).unwrap();
        let mut item = Item::file("", "Same");
        assert!(reference(&item).is_none());
        item.id = "song".into();
        assert_eq!(reference(&item).as_deref(), Some("nd:song"));
        assert_eq!(prefs.selected(&item), Some("file:p:a"));
        item.listen_ref = "dz:1".into();
        assert_eq!(reference(&item).as_deref(), Some("dz:1"));
        item.id.clear();
        assert_eq!(prefs.selected(&item), Some("file:p:a"));
        assert!(Preferences::default().selected(&item).is_none());
        item.listen_ref = "file:p:a".into();
        assert!(reference(&item).is_none());
    }

    #[test]
    fn missing_duration_and_bitrate_do_not_display_invented_zeroes() {
        let row = recording_row(&json!({"file_ref":"file:p:x", "provider":"p", "duration_s":null, "bitrate_kbps":null})).unwrap();
        assert_eq!(row.detail.as_str(), "p");
        let row = recording_row(&json!({"file_ref":"file:p:y", "provider":"p", "duration_s":123.2, "bitrate_kbps":320})).unwrap();
        assert_eq!(row.detail.as_str(), "p · 2:03 · 320 кбит/с");
    }
}
