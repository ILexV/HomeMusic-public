//! Queue modes and the Hub's existing smart-shuffle protocol.
use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};
use crate::feature_context::Context;
use crate::queue::{Item, Queue, Recommendation, Repeat, Shuffle};
use crate::{ModeRecommendation, ToolsWindow};

enum ReplyKind {
    Plan { start: bool, revision: u64, policy: u64, events: Vec<Value> },
    Action { row: u64, hide: bool },
    Smooth { revision: u64, recording: u64, processed: usize },
}
struct Reply { epoch: u64, instance: u64, kind: ReplyKind, result: Result<Value, String> }

pub(crate) struct State {
    ctx: Context,
    tools: slint::Weak<ToolsWindow>,
    timer: Timer,
    tx: SyncSender<Reply>,
    rx: Receiver<Reply>,
    epoch: Cell<u64>,
    policy: Cell<u64>,
    instance: Cell<u64>,
    revision: Cell<u64>,
    busy: Cell<bool>,
    smoothing: Cell<bool>,
    session: RefCell<String>,
    seen: RefCell<HashSet<String>>,
    events: RefCell<Vec<Value>>,
    token: Cell<Option<u64>>,
    pending: Cell<bool>,
    due: Cell<Instant>,
    actions: RefCell<HashSet<u64>>,
    displayed: RefCell<Vec<u64>>,
}

pub(crate) fn bind(ctx: &Context, tools: &ToolsWindow) -> Rc<State> {
    let (tx, rx) = mpsc::sync_channel(16);
    let state = Rc::new(State {
        ctx: ctx.clone(), tools: tools.as_weak(), timer: Timer::default(), tx, rx,
        epoch: Cell::new(0), policy: Cell::new(0), instance: Cell::new(ctx.queue.borrow().instance()), revision: Cell::new(0),
        busy: Cell::new(false), session: RefCell::new(String::new()), seen: RefCell::new(HashSet::new()),
        smoothing: Cell::new(false),
        events: RefCell::new(Vec::new()), token: Cell::new(None), pending: Cell::new(false),
        due: Cell::new(Instant::now()), actions: RefCell::new(HashSet::new()), displayed: RefCell::new(Vec::new()),
    });
    let weak = Rc::downgrade(&state);
    tools.on_modes_set_repeat(move |value| {
        let Some(s) = weak.upgrade() else { return };
        s.ctx.queue.borrow_mut().set_repeat(match value { 1 => Repeat::All, 2 => Repeat::One, _ => Repeat::Off });
        s.refresh();
    });
    let weak = Rc::downgrade(&state);
    tools.on_modes_set_shuffle(move |value| {
        let Some(s) = weak.upgrade() else { return };
        let mode = Shuffle::from_code(value as u64);
        if s.ctx.queue.borrow().context().starts_with("wave:") && mode.custom() {
            s.message("Порядком треков в волне управляет Хаб. Выберите другую очередь.");
            return;
        }
        if mode == Shuffle::Smart && !s.can_smart() { s.message("Умное перемешивание доступно для плейлистов и понравившихся"); return; }
        s.reset();
        s.message("");
        s.ctx.queue.borrow_mut().set_shuffle(mode);
        s.refresh();
        s.tick();
    });
    let weak = Rc::downgrade(&state);
    tools.on_modes_smooth(move || {
        let Some(s) = weak.upgrade() else { return };
        if s.smoothing.get() {
            s.reset();
            s.ctx.queue.borrow_mut().cancel_order();
            s.message("Анализ отменён. Новый порядок не применён.");
            s.refresh();
        } else {
            s.start_smooth();
        }
    });
    let weak = Rc::downgrade(&state);
    tools.on_modes_enable_smart(move |on| {
        let Some(s) = weak.upgrade() else { return };
        if !s.smoothing.get() { s.reset(); }
        s.ctx.queue.borrow_mut().set_smart_enabled(on);
        s.refresh();
    });
    let weak = Rc::downgrade(&state);
    tools.on_modes_add(move |index| { if let Some(s) = weak.upgrade() { s.action(index, false); } });
    let weak = Rc::downgrade(&state);
    tools.on_modes_hide(move |index| { if let Some(s) = weak.upgrade() { s.action(index, true); } });
    let weak = Rc::downgrade(&state);
    state.timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        if let Some(s) = weak.upgrade() { s.tick(); }
    });
    state.refresh();
    state
}

impl State {
    pub(crate) fn policy_revision(&self) -> u64 { self.policy.get() }
    pub(crate) fn action_pending(&self, row: u64) -> bool { self.actions.borrow().contains(&row) }
    pub(crate) fn switching_blocked(&self) -> bool {
        self.smoothing.get() || self.busy.get() || !self.actions.borrow().is_empty()
    }

    pub(crate) fn policy_changed(&self) {
        self.policy.set(self.policy.get().wrapping_add(1));
        self.pending.set(true);
        self.due.set(Instant::now());
    }

    pub(crate) fn queue_event(&self, event: Value) {
        if self.ctx.hub.private_mode.get() { return; }
        let mut pending = self.events.borrow_mut();
        pending.push(event);
        crate::listening_events::trim_feedback(&mut pending);
        self.pending.set(true);
        self.due.set(Instant::now());
    }
    fn message(&self, message: &str) {
        if let Some(tools) = self.tools.upgrade() { tools.set_modes_status(message.into()); }
    }

    fn can_smart(&self) -> bool {
        let q = self.ctx.queue.borrow();
        q.smart_enabled() && (q.context() == "liked" || q.context().starts_with("playlist:")) && !q.is_empty()
            && q.items().len() <= 5000 && q.items().iter().all(|item| {
                let key = Queue::song_key(item);
                !key.is_empty() && key.len() <= 80
            })
    }

    fn reset(&self) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.session.borrow_mut().clear();
        self.seen.borrow_mut().clear();
        self.events.borrow_mut().clear();
        self.actions.borrow_mut().clear();
        self.busy.set(false);
        self.smoothing.set(false);
        self.pending.set(false);
        self.token.set(None);
    }

    fn refresh(&self) {
        let Some(tools) = self.tools.upgrade() else { return };
        let q = self.ctx.queue.borrow();
        tools.set_modes_repeat(match q.repeat() { Repeat::Off => 0, Repeat::All => 1, Repeat::One => 2 });
        tools.set_modes_shuffle(q.requested().unwrap_or(q.shuffle()) as i32);
        tools.set_modes_smart_enabled(q.smart_enabled());
        tools.set_modes_can_smart(self.can_smart());
        tools.set_modes_can_smooth(can_smooth(&q));
        tools.set_modes_smoothing(self.smoothing.get());
        let mut rows = Vec::new();
        let mut ids = self.displayed.borrow_mut();
        ids.clear();
        for (i, item) in q.items().iter().enumerate() {
            if let Some(rec) = q.recommendation(i) {
                let id = q.row_token(i).unwrap();
                ids.push(id);
                rows.push(ModeRecommendation { title: item.title.clone().into(), artist: item.artist.clone().into(),
                    label: rec.label.clone().into(), current: q.index() == Some(i), busy: self.actions.borrow().contains(&id) });
            }
        }
        tools.set_modes_recommendations(ModelRc::new(VecModel::from(rows)));
        self.revision.set(q.revision());
        drop(q);
        self.ctx.refresh_queue();
    }

    /// Call immediately before an actual departure, while queue/player still describe it.
    /// Automatic EOF/promotion uses true; manual skip/selection/removal uses false.
    pub(crate) fn note_leave(&self, automatic: bool) {
        let snapshot = self.ctx.player.borrow().snapshot();
        if let Some(item) = self.ctx.queue.borrow().current() {
            crate::note_departure(&snapshot, item, &self.ctx.hub, automatic);
        }
    }


    fn tick(&self) {
        let instance = self.ctx.queue.borrow().instance();
        if self.instance.replace(instance) != instance {
            self.reset();
            self.message("");
        }
        while let Ok(reply) = self.rx.try_recv() {
            if reply.epoch != self.epoch.get() || reply.instance != instance { continue; }
            match reply.kind {
                ReplyKind::Smooth { revision, recording, processed } => {
                    if recording != self.ctx.hub.recording_revision.get() {
                        self.message("Версия записи изменилась. Запустите анализ заново.");
                    } else {
                        match self.smooth_response(revision, processed, reply.result) {
                            Err(error) => self.message(&error),
                            Ok(false) => continue,
                            Ok(true) => {}
                        }
                    }
                    self.smoothing.set(false);
                    self.ctx.queue.borrow_mut().cancel_order();
                    self.refresh();
                }
                ReplyKind::Plan { start, revision, policy, events } => {
                    self.busy.set(false);
                    if self.ctx.queue.borrow().shuffle() != Shuffle::Smart { continue; }
                    match reply.result {
                        Ok(value) => {
                            if start {
                                let Some(session) = value["session_id"].as_str().filter(|s| !s.is_empty()) else {
                                    self.ctx.queue.borrow_mut().set_shuffle(Shuffle::Ordinary);
                                    self.message("Хаб вернул некорректную сессию; включено обычное перемешивание");
                                    self.refresh();
                                    continue;
                                };
                                *self.session.borrow_mut() = session.to_owned();
                                // Do not overwrite queue edits made while the request was in flight.
                                if self.ctx.queue.borrow().revision() == revision {
                                    let own: Vec<_> = value["own"].as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
                                    self.ctx.queue.borrow_mut().apply_smart_order(&own);
                                }
                                self.ctx.queue.borrow_mut().set_smart_session(session);
                            }
                            if policy == self.policy.get() { self.insert_recs(&value); }
                            self.pending.set(self.pending.get() || value["pending"].as_bool().unwrap_or(false) || !self.events.borrow().is_empty());
                            self.due.set(Instant::now() + Duration::from_secs(4));
                            self.message("Умное перемешивание: рекомендации добавляются между песнями");
                            self.refresh();
                        }
                        Err(error) => {
                            if start {
                                self.ctx.queue.borrow_mut().set_shuffle(Shuffle::Ordinary);
                                self.message(&format!("Умное перемешивание недоступно; обычное перемешивание. {error}"));
                                self.refresh();
                            } else {
                                let mut pending = self.events.borrow_mut();
                                pending.splice(0..0, events);
                                crate::listening_events::trim_feedback(&mut pending);
                                self.pending.set(true);
                                self.due.set(Instant::now() + Duration::from_secs(15));
                                self.message(&error);
                            }
                        }
                    }
                }
                ReplyKind::Action { row, hide } => {
                    self.actions.borrow_mut().remove(&row);
                    match reply.result {
                        Ok(value) => {
                            let at = self.ctx.queue.borrow().row_index(row);
                            if let Some(at) = at {
                                if hide {
                                    let current = self.ctx.queue.borrow().index() == Some(at);
                                    let was_playing = self.ctx.player.borrow().snapshot().playing;
                                    if current { self.note_leave(false); }
                                    let advanced = current && self.ctx.queue.borrow_mut().next();
                                    self.ctx.queue.borrow_mut().remove(at);
                                    if current {
                                        if advanced && self.ctx.queue.borrow().current().is_some() {
                                            self.ctx.play_current(crate::queue::Start::Auto);
                                            if !was_playing { self.ctx.player.borrow_mut().set_paused(true); }
                                        } else { self.ctx.player.borrow_mut().stop(); }
                                    }
                                } else { self.ctx.queue.borrow_mut().mark_own(row); }
                            }
                            self.message(if hide { "Трек больше не рекомендуется здесь" } else if value["status"] == "downloading" { "Трек скачивается и появится в плейлисте" } else { "Трек добавлен" });
                        }
                        Err(error) => self.message(&error),
                    }
                    self.refresh();
                }
            }
        }
        if self.revision.get() != self.ctx.queue.borrow().revision() { self.refresh(); }
        if self.ctx.queue.borrow().requested().is_some() {
            if !self.smoothing.get() { self.start_smooth(); }
            return;
        }
        if self.ctx.queue.borrow().shuffle() != Shuffle::Smart { return; }
        // Even an empty feedback batch normally carries the current row ("at").
        if self.ctx.hub.private_mode.get() || self.ctx.hub.listening.borrow().private_attempt() {
            self.message("Приватный режим: обновление умной очереди приостановлено.");
            return;
        }
        if !self.can_smart() { return; }
        if self.session.borrow().is_empty() && !self.busy.get() {
            // A persisted queue carries the real session, not a new recommendation run.
            let restored = {
                let q = self.ctx.queue.borrow();
                if q.smart_session().is_empty() {
                    (0..q.items().len()).find_map(|i| q.recommendation(i).map(|r| r.session.clone()))
                } else { Some(q.smart_session().to_owned()) }
            };
            if let Some(session) = restored {
                *self.session.borrow_mut() = session;
                let q = self.ctx.queue.borrow();
                self.seen.borrow_mut().extend(q.items().iter().enumerate().filter(|(i, _)| q.recommendation(*i).is_some()).map(|(_, item)| item.listen_ref.clone()));
                self.pending.set(true);
            } else { self.request(true); return; }
        }
        let token = self.ctx.queue.borrow().current_token();
        if self.token.replace(token) != token {
            self.pending.set(true);
            self.due.set(Instant::now());
        }
        if self.pending.get() && Instant::now() >= self.due.get() && !self.busy.get() { self.request(false); }
    }

    fn start_smooth(&self) {
        let q = self.ctx.queue.borrow();
        let requested = q.requested();
        if !can_smooth(&q) {
            drop(q);
            self.ctx.queue.borrow_mut().cancel_order();
            self.message("Для анализа нужно не менее двух следующих треков и не более 5000 записей.");
            self.refresh();
            return;
        }
        let mode = requested.and_then(Shuffle::analysis).unwrap_or("smooth");
        // A downloaded daily-mix item retains the catalog ref as a fallback after library cleanup.
        // Analyse its known library file unless the listener explicitly picked another version.
        let prefs = self.ctx.hub.recordings.borrow();
        let start = q.index().unwrap_or(0);
        let refs: Vec<_> = q.items()[start..].iter().enumerate().map(|(offset, item)| {
            if q.shuffle() == Shuffle::Smart && q.index() != Some(start + offset) && q.recommendation(start + offset).is_some() {
                return None;
            }
            if !item.id.is_empty() && !item.listen_ref.starts_with("nd:") &&
                (requested == Some(Shuffle::Forgotten) || prefs.selected(item).is_none()) {
                Some(std::borrow::Cow::Owned(format!("nd:{}", item.id)))
            } else {
                crate::recordings::reference(item)
            }
        }).collect();
        let mut body = json!({"refs": refs, "keep_first": q.index().is_some()});
        if requested != Some(Shuffle::Forgotten) {
            body["daily"] = json!(requested.is_none() && q.context().starts_with("mix:"));
            body["mode"] = json!(mode);
        }
        self.smoothing.set(true);
        if let Some(t) = self.tools.upgrade() { t.set_modes_smoothing(true); }
        let path = match requested {
            Some(Shuffle::Forgotten) => {
                self.message("Сопоставляем понравившиеся треки с историей прослушивания…");
                "/api/smart-shuffle/forgotten"
            }
            _ => {
                self.message("Анализируем темп, тональность и энергию…");
                "/api/mixes/smooth"
            }
        };
        self.smooth_request(q.revision(), 0, path.into(), Some(body));
    }

    fn smooth_request(&self, revision: u64, processed: usize, path: String, body: Option<Value>) {
        let (epoch, instance) = (self.epoch.get(), self.ctx.queue.borrow().instance());
        let tx = self.tx.clone();
        let hub = self.ctx.hub.hub.clone();
        let recording = self.ctx.hub.recording_revision.get();
        std::thread::spawn(move || {
            let result = hub.send("POST", &path, body);
            let _ = tx.send(Reply { epoch, instance, kind: ReplyKind::Smooth { revision, recording, processed }, result });
        });
    }

    fn smooth_response(&self, revision: u64, processed: usize, result: Result<Value, String>) -> Result<bool, String> {
        let mut value = result?;
        let q = self.ctx.queue.borrow();
        if revision != q.revision() { return Err("Очередь изменилась. Запустите анализ заново.".into()); }
        let requested = q.requested();
        let keep_first = usize::from(q.index().is_some());
        let total = q.items().len() - q.index().unwrap_or(0);
        drop(q);
        let invalid = "Хаб вернул некорректный порядок. Очередь не изменена.";
        if let Some(ticket) = value["ticket"].as_str() {
            let done = value["processed"].as_u64().and_then(|n| usize::try_from(n).ok()).ok_or(invalid)?;
            if done <= processed || done >= total || ticket.is_empty() { return Err(invalid.into()); }
            self.message(&format!("Анализ записей: {done} из {total}"));
            self.smooth_request(revision, done, format!("/api/mixes/smooth/{}", encode(ticket)), None);
            return Ok(false);
        }
        if let Some(mode) = requested.and_then(Shuffle::analysis) {
            if value["mode"].as_str() != Some(mode) {
                return Err("Хаб не поддерживает этот режим. Обновите Хаб.".into());
            }
        }
        let order: Vec<usize> = serde_json::from_value(value["order"].take()).map_err(|_| invalid)?;
        let status = if requested == Some(Shuffle::Forgotten) {
            let liked = value["liked"].as_u64().filter(|n| *n <= (total - keep_first) as u64).ok_or(invalid)?;
            if liked == 0 { return Err("Среди следующих треков нет понравившихся. Порядок не изменён.".into()); }
            format!("Забытое любимое: впереди понравившихся треков — {liked}.")
        } else {
            let features = value["features"].as_array().filter(|f| f.len() == total).ok_or(invalid)?;
            let known = features[keep_first..].iter().filter(|f| !f.is_null()).count();
            if known < 2 { return Err("Недостаточно записей с известным ритмом. Порядок не изменён.".into()); }
            let title = match requested {
                Some(Shuffle::Musical) => "Музыкальное",
                Some(Shuffle::Rising) => "По нарастающей",
                _ => "Плавный микс",
            };
            let mut message = format!("{title}: учтено {known} из {} следующих треков.", total - keep_first);
            if requested == Some(Shuffle::Musical) {
                if value["mood_count"].as_u64().unwrap_or(0) < 2 {
                    message.push_str(" Без аудиомодели настроение оценивается по ладу и динамике.");
                } else {
                    message.push_str(" Учтена оценка настроения аудиомоделью.");
                }
            }
            message
        };
        if !self.ctx.queue.borrow_mut().apply_smooth_order(revision, &order) { return Err(invalid.into()); }
        self.message(&status);
        Ok(true)
    }

    fn request(&self, start: bool) {
        if self.busy.replace(true) { return; }
        let q = self.ctx.queue.borrow();
        let events = if start { Vec::new() } else {
            let mut pending = self.events.borrow_mut();
            let count = pending.len().min(500);
            pending.drain(..count).collect()
        };
        let path = if start { "/api/smart-shuffle/start".into() } else { format!("/api/smart-shuffle/{}/next", encode(&self.session.borrow())) };
        let body = if start { json!({"context": q.context(), "songs": q.own_keys(), "current": q.current().map(Queue::song_key), "title": q.name(), "origin": if q.context() == "liked" { "liked_page" } else { "playlist_page" }, "client": "desktop"}) }
            else { json!({"played": events, "at": q.own_at()}) };
        let (epoch, instance, revision) = (self.epoch.get(), q.instance(), q.revision());
        let policy = self.policy.get();
        let hub = self.ctx.hub.hub.clone();
        let tx = self.tx.clone();
        self.pending.set(false);
        std::thread::spawn(move || {
            let result = hub.send("POST", &path, Some(body));
            let _ = tx.send(Reply { epoch, instance, kind: ReplyKind::Plan { start, revision, policy, events }, result });
        });
    }

    fn insert_recs(&self, value: &Value) {
        let mut q = self.ctx.queue.borrow_mut();
        let label = if q.context() == "liked" { "Рекомендация на основе любимых песен".to_owned() } else { format!("Рекомендация на основе «{}»", q.name()) };
        for rec in value["recs"].as_array().into_iter().flatten() {
            let Some(reference) = rec["ref"].as_str().filter(|r| !r.is_empty()) else { continue };
            if !self.seen.borrow_mut().insert(reference.to_owned()) { continue; }
            let Some(after) = rec["after"].as_str() else { continue };
            let text = |key: &str| rec[key].as_str().unwrap_or("").to_owned();
            let artist = rec["artists"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")).filter(|s| !s.is_empty()).unwrap_or_else(|| text("artist"));
            let item = Item { id: if rec["owned"].as_bool().unwrap_or(false) { text("nd_song_id") } else { String::new() }, path: String::new(), listen_ref: reference.into(), title: text("title"), artist, album: text("album_title"), meta: label.clone(), duration_s: rec["duration_s"].as_f64().unwrap_or(0.0).max(0.0) as u32 };
            q.insert_recommendation(after, item, Recommendation { session: self.session.borrow().clone(), label: label.clone() });
        }
    }

    fn action(&self, index: i32, hide: bool) {
        let Some(row) = usize::try_from(index).ok().and_then(|i| self.displayed.borrow().get(i).copied()) else { return };
        let q = self.ctx.queue.borrow();
        let Some(at) = q.row_index(row) else { return };
        let Some(rec) = q.recommendation(at) else { return };
        if self.actions.borrow().len() >= 8 || !self.actions.borrow_mut().insert(row) { return; }
        let item = q.items()[at].clone();
        let path = format!("/api/smart-shuffle/{}/{}", encode(&rec.session), if hide { "hide" } else { "add" });
        let liked = q.context() == "liked";
        let private = self.ctx.hub.private_mode.get() || self.ctx.hub.listening.borrow().private_attempt();
        let (epoch, instance) = (self.epoch.get(), q.instance());
        let hub = self.ctx.hub.hub.clone();
        let tx = self.tx.clone();
        drop(q);
        self.refresh();
        std::thread::spawn(move || {
            let result = (|| {
                let body = json!({"ref": if item.listen_ref.is_empty() { None } else { Some(&item.listen_ref) }, "nd_song_id": if item.id.is_empty() { None } else { Some(&item.id) }, "private": private});
                if liked && !hide {
                    let mut target = body.clone();
                    target["target_type"] = json!("track");
                    target["target_data"] = json!({"title": item.title, "artist": item.artist, "album": item.album, "duration_s": item.duration_s});
                    hub.send("POST", "/api/star", Some(json!({"targets": [target], "unstar": false, "client": "desktop", "context": "liked"})))?;
                }
                hub.send("POST", &path, Some(body))
            })();
            let _ = tx.send(Reply { epoch, instance, kind: ReplyKind::Action { row, hide }, result });
        });
    }
}


fn can_smooth(q: &Queue) -> bool {
    (q.shuffle() == Shuffle::Off || q.requested().is_some()) && !q.context().starts_with("wave:")
        && (2 + usize::from(q.index().is_some())..=5000).contains(&(q.items().len() - q.index().unwrap_or(0)))
}

fn encode(value: &str) -> String {
    value.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}
