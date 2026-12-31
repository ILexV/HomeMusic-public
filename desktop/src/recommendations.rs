//! Account-scoped recommendation tools. All HTTP runs on workers; only replies touch Slint.
mod mood;
mod preview;
mod releases;
mod steering;

use std::cell::{Cell, RefCell};
use std::fmt::Write as _;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::Duration;
use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use crate::{feature_context::Context, hub, RecommendationRow, ToolsWindow};

enum Job {
    View { page: i32, key: String, generation: u64 },
    Artists { target: String },
    Pause, Undo,
    Prune { generation: u64, rows: Vec<u64> },
    Explain { target: String },
    Wave { session: String, instance: u64, current: Option<u64>, played: Vec<Value>, steering: Option<&'static str> },
    Download { ticket: u64 },
    Seen,
    ArtistSearch { generation: u64 },
    Subscription,
    Claim,
    Recording { token: Option<u64>, instance: u64, reference: String },
    UndoRecording,
}
struct Reply { job: Job, result: Result<Value, String> }

pub(crate) struct State {
    ctx: Context, tools: slint::Weak<ToolsWindow>, timer: slint::Timer,
    tx: Sender<Reply>, rx: Receiver<Reply>, requests: Cell<usize>,
    revision: Cell<u64>, selected: RefCell<Vec<u64>>, active: Cell<bool>,
    displayed_current: Cell<Option<u64>>,
    view_generation: Cell<u64>,
    policy_refresh: Cell<Option<u64>>,
    policy_generation: Cell<u64>,
    artist_target: RefCell<String>,
    starting: Cell<bool>,
    mood: RefCell<mood::Editor>,
    steering_rows: RefCell<Vec<u64>>,
    preview: RefCell<Option<preview::Draft>>,
    notices: RefCell<releases::Notices>,
    recording: RefCell<Option<(u64, String)>>,
}

pub(crate) fn bind(ctx: &Context, tools: &ToolsWindow) -> Rc<State> {
    let (tx, rx) = mpsc::channel();
    let state = Rc::new(State { ctx: ctx.clone(), tools: tools.as_weak(), timer: slint::Timer::default(),
        tx, rx, requests: Cell::new(0), revision: Cell::new(0), selected: RefCell::new(Vec::new()), active: Cell::new(false),
        view_generation: Cell::new(0), policy_refresh: Cell::new(None), policy_generation: Cell::new(0),
        artist_target: RefCell::default(), displayed_current: Cell::new(None), starting: Cell::new(false),
        mood: RefCell::default(), steering_rows: RefCell::default(), preview: RefCell::default(),
        notices: RefCell::default(), recording: RefCell::new(None) });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_preview_wave(move || { if let Some(s) = weak.upgrade() { s.preview_wave(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_accept_wave(move || { if let Some(s) = weak.upgrade() { s.accept_wave(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_discard_wave(move || { if let Some(s) = weak.upgrade() { s.discard_wave(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_find_artist(move |query| { if let Some(s) = weak.upgrade() { s.find_artist(&query); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_subscribe(move |artist, subscribe| { if let Some(s) = weak.upgrade() {
        s.request(Job::Subscription, "PUT", "/api/releases/subscriptions".into(),
            Some(json!({"ref": artist.as_str(), "subscribed": subscribe})));
    } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_refresh(move || { if let Some(s) = weak.upgrade() {
        s.refresh();
        if s.tools.upgrade().is_some_and(|t| t.get_recommendations_page() == 2) { s.check_upcoming(); }
    } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_start_wave(move || { if let Some(s) = weak.upgrade() { s.start_wave(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_apply_wave(move || { if let Some(s) = weak.upgrade() { s.apply_wave(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_load_wave(move || { if let Some(s) = weak.upgrade() { s.load_wave(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_target_changed(move || { if let Some(s) = weak.upgrade() {
        if let Some(t) = s.tools.upgrade() {
            t.set_recommendations_explanation("".into());
            s.clear_artists(&t);
        }
    } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_pause_track(move |action| { if let Some(s) = weak.upgrade() { s.pause(&action, ""); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_block_artist(move |artist| { if let Some(s) = weak.upgrade() { s.pause("block_artist", &artist); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_undo_pause(move |id| { if let Some(s) = weak.upgrade() {
        s.request(Job::Undo, "DELETE", format!("/api/recommendations/pauses/{}", encode(&id)), None);
    } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_explain(move || { if let Some(s) = weak.upgrade() { s.explain(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_open_release(move |reference| { if let Some(s) = weak.upgrade() { s.open_album(&reference); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_seen_release(move |reference, seen| { if let Some(s) = weak.upgrade() {
        s.request(Job::Seen, "PUT", "/api/releases/seen".into(), Some(json!({"ref": reference.as_str(), "seen": seen})));
    } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_wrong_recording(move || { if let Some(s) = weak.upgrade() { s.wrong_recording(); } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_undo_recording(move || { if let Some(s) = weak.upgrade() {
        if let Some((id, _)) = s.recording.borrow().as_ref() {
            s.request(Job::UndoRecording, "DELETE", format!("/api/recording-feedback/{id}"), None);
        }
    } });
    let weak = Rc::downgrade(&state);
    tools.on_recommendations_retry_recording(move || { if let Some(s) = weak.upgrade() {
        let same = s.recording.borrow().as_ref().is_some_and(|(_, reference)|
            s.ctx.queue.borrow().current().is_some_and(|item| item.listen_ref == *reference));
        if same { s.ctx.play_current(crate::queue::Start::Manual); }
        else { s.status("Текущая песня изменилась. Выберите сообщённый трек в очереди."); }
    } });
    if let Some(ui) = ctx.ui.upgrade() {
        let weak = Rc::downgrade(&state);
        ui.global::<crate::WaveSteering>().on_steer(move |index| { if let Some(s) = weak.upgrade() { s.steer(index); } });
        let weak = Rc::downgrade(&state);
        ui.on_album_download(move || { if let Some(s) = weak.upgrade() { s.download_album(); } });
        let weak = Rc::downgrade(&state);
        ui.on_release_notice_action(move |open| { if let Some(s) = weak.upgrade() { s.dismiss_notice(open); } });
    }
    let weak = Rc::downgrade(&state);
    state.timer.start(slint::TimerMode::Repeated, Duration::from_millis(250), move || {
        if let Some(s) = weak.upgrade() { s.tick(); }
    });
    // A saved queue may predate a block made on another device.
    state.check_upcoming();
    state
}

impl State {
    fn status(&self, text: &str) {
        if let Some(t) = self.tools.upgrade() { t.set_recommendations_status(text.into()); }
    }
    fn wrong_recording(&self) {
        if self.requests.get() != 0 { return; }
        let q = self.ctx.queue.borrow();
        let Some(item) = q.current() else { self.status("Нет текущего трека"); return };
        if item.listen_ref.is_empty() || !item.id.is_empty() {
            self.status("Сообщение доступно для полной записи из источника, не для локального файла.");
            return;
        }
        let reference = item.listen_ref.clone();
        let job = Job::Recording { token: q.current_token(), instance: q.instance(), reference: reference.clone() };
        drop(q);
        self.requests.set(self.requests.get() + 1);
        if let Some(t) = self.tools.upgrade() { t.set_recommendations_busy(true); }
        self.status("Проверяю привязку текущей записи…");
        let client = self.ctx.hub.hub.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let result = client.send("GET", &format!("/api/recording-feedback/current?ref={}", encode(&reference)), None)
                .and_then(|binding| client.send("POST", "/api/recording-feedback",
                    Some(json!({"ref": reference, "binding": binding["binding"]}))));
            let _ = tx.send(Reply { job, result });
        });
    }
    fn request(&self, job: Job, method: &'static str, path: String, mut body: Option<Value>) {
        if let (Job::Wave { .. }, Some(payload)) = (&job, &mut body) {
            if let Some(device) = crate::atmosphere::device(&self.ctx.hub) {
                payload["atmosphere"] = Value::String(device);
            }
        }
        if !matches!(&job, Job::Claim) {
            self.requests.set(self.requests.get() + 1);
            if let Some(t) = self.tools.upgrade() { t.set_recommendations_busy(true); }
            match &job {
                Job::Prune { .. } => {},
                Job::Wave { .. } => self.status("Обновляем следующие песни…"),
                _ => self.status("Загрузка…"),
            }
        }
        let client = self.ctx.hub.hub.clone();
        let tx = self.tx.clone();
        std::thread::spawn(move || { let result = client.send(method, &path, body); let _ = tx.send(Reply { job, result }); });
    }
    fn view_key(t: &ToolsWindow) -> String {
        match t.get_recommendations_page() {
            1 => format!("/api/recommendations/quality?days={}", [7, 30, 90][t.get_recommendations_days().clamp(0, 2) as usize]),
            2 => "/api/recommendations/pauses".into(),
            3 => format!("/api/releases?period={}&unseen={}", if t.get_recommendations_period() == 0 { "week" } else { "month" }, t.get_recommendations_unseen()),
            4 => "/api/releases/subscriptions".into(),
            5 => "/api/releases/notifications".into(),
            _ => String::new(),
        }
    }
    fn refresh(&self) {
        let Some(t) = self.tools.upgrade() else { return };
        let key = Self::view_key(&t);
        let generation = self.view_generation.get().wrapping_add(1);
        self.view_generation.set(generation);
        if !key.is_empty() {
            match t.get_recommendations_page() {
                1 => t.set_recommendations_quality("".into()),
                2 => t.set_recommendations_pauses(ModelRc::default()),
                3 | 5 => t.set_recommendations_releases(ModelRc::default()),
                4 => {
                    t.set_recommendations_subscriptions(ModelRc::default());
                    t.set_recommendations_artist_results(ModelRc::default());
                }
                _ => {},
            }
            self.request(Job::View { page: t.get_recommendations_page(), key: key.clone(), generation }, "GET", key, None);
        }
        else { self.status(""); }
    }
    fn start_wave(&self) {
        let (Some(t), Some(ui)) = (self.tools.upgrade(), self.ctx.ui.upgrade()) else { return };
        if self.ctx.hub.wave_busy.get() || self.ctx.hub.wave.borrow().asking { self.status("Дождитесь ответа текущей волны"); return; }
        *self.ctx.hub.wave_start_preferences.borrow_mut() = Self::preferences(&t);
        crate::begin_wave(&ui, &self.ctx.hub, None, "home_card");
        self.status("Подготовка полных записей новой волны…");
        self.starting.set(true);
    }
    fn target(&self) -> Option<(String, crate::queue::Item, String)> {
        let t = self.tools.upgrade()?;
        let q = self.ctx.queue.borrow();
        let i = if t.get_recommendations_target() <= 0 {
            if self.displayed_current.get() != q.current_token() { return None; }
            q.index()?
        } else { let row = *self.selected.borrow().get(t.get_recommendations_target() as usize - 1)?; q.row_index(row)? };
        let row = q.row_token(i)?;
        Some((format!("{}:{row}", q.instance()), q.items()[i].clone(), crate::listening_events::context(&q, &self.ctx.hub, i)))
    }
    fn clear_artists(&self, t: &ToolsWindow) {
        self.artist_target.borrow_mut().clear();
        t.set_recommendations_artists(ModelRc::default());
    }
    fn pause(&self, action: &str, artist: &str) {
        let Some((target, item, _)) = self.target() else { self.status("Выберите песню из очереди"); return };
        if item.id.is_empty() && item.listen_ref.is_empty() { self.status("Локальный файл не имеет подтверждённой личности в каталоге"); return; }
        let mut body = json!({"action": action, "ref": optional(&item.listen_ref), "nd_song_id": optional(&item.id)});
        if action == "block_artist" {
            if artist.is_empty() {
                let mut query = url::form_urlencoded::Serializer::new(String::new());
                if !item.id.is_empty() { query.append_pair("nd_song_id", &item.id); }
                if !item.listen_ref.is_empty() { query.append_pair("ref", &item.listen_ref); }
                self.request(Job::Artists { target }, "GET",
                    format!("/api/recommendations/pauses/artists?{}", query.finish()), None);
                return;
            }
            if *self.artist_target.borrow() != target {
                self.status("Песня изменилась. Выберите исполнителя заново.");
                return;
            }
            body["artist"] = json!(artist);
        }
        self.request(Job::Pause, "POST", "/api/recommendations/pauses".into(), Some(body));
    }
    fn policy_changed(&self, pause: Option<&Value>) {
        crate::fetch_mix(&self.ctx.hub);
        let generation = self.policy_generation.get().wrapping_add(1);
        self.policy_generation.set(generation);
        let mut q = self.ctx.queue.borrow_mut();
        if self.ctx.hub.wave.borrow().on() { self.policy_refresh.set(Some(q.instance())); }
        if let Some(modes) = self.ctx.hub.modes.borrow().upgrade() { modes.policy_changed(); }
        let Some(pause) = pause else { return };
        let changed = prune_track(&mut q, pause);
        drop(q);
        if changed { self.ctx.refresh_queue(); }
        if matches!(text(pause, "action"), "block_track" | "block_artist") { self.check_upcoming(); }
    }
    // Match verified aliases and collaboration credits on the Hub, never by
    // splitting artist display strings. Row tokens survive queue reordering.
    fn check_upcoming(&self) {
        let q = self.ctx.queue.borrow();
        let generation = self.policy_generation.get();
        let mut rows = Vec::new();
        let mut items = Vec::new();
        for (i, item) in q.items().iter().enumerate().skip(q.index().map_or(0, |i| i + 1)) {
            if !q.suggested(i) { continue; }
            rows.push(q.row_token(i).unwrap());
            items.push(json!({"ref": optional(&item.listen_ref), "nd_song_id": optional(&item.id),
                "artist": optional(&item.artist), "title": optional(&item.title)}));
            if rows.len() == 1000 {
                self.check_rows(generation, std::mem::take(&mut rows), std::mem::take(&mut items));
            }
        }
        if !rows.is_empty() { self.check_rows(generation, rows, items); }
    }
    fn check_rows(&self, generation: u64, rows: Vec<u64>, items: Vec<Value>) {
        let mut body = json!({});
        body["items"] = Value::Array(items);
        self.request(Job::Prune { generation, rows }, "POST", "/api/recommendations/pauses/blocked".into(), Some(body));
    }
    fn explain(&self) {
        let Some((target, item, context)) = self.target() else { self.status("Выберите песню из очереди"); return };
        if !["wave:", "mix:", "smart:"].iter().any(|p| context.starts_with(p)) {
            if let Some(t) = self.tools.upgrade() { t.set_recommendations_explanation("Для ручного выбора нет сохранённого решения рекомендателя.".into()); }
            return;
        }
        self.request(Job::Explain { target }, "GET", format!("/api/recommendations/explain?context={}&ref={}&nd_song_id={}", encode(&context), encode(&item.listen_ref), encode(&item.id)), None);
    }
    fn open_album(&self, reference: &str) {
        if let Some(ui) = self.ctx.ui.upgrade() { crate::reveal(&ui); }
        crate::show_explore_album(&self.ctx, reference, true, "Загрузка релиза…", "");
        if let Some(t) = self.tools.upgrade() { let _ = t.hide(); }
    }
    fn download_album(&self) {
        let reference = self.ctx.hub.album_preview.borrow().as_ref().map(|a| a.catalog_ref.clone()).unwrap_or_default();
        if reference.is_empty() { return; }
        if let Some(ui) = self.ctx.ui.upgrade() { ui.set_album_note("Отправка задания загрузки…".into()); }
        self.request(Job::Download { ticket: self.ctx.hub.album_generation.get() }, "POST", "/api/downloads".into(), Some(json!({"album_ref": reference})));
    }
    fn tick(&self) {
        let Some(t) = self.tools.upgrade() else { return };
        let active = t.window().is_visible() && t.get_active_panel() == 8;
        if self.active.replace(active) != active && active { self.refresh(); }
        self.poll_notices();
        if self.starting.get() && !self.ctx.hub.wave_busy.get() {
            self.starting.set(false);
            self.status(&self.ctx.hub.hub_note.borrow());
        }
        self.poll_mood();
        let q = self.ctx.queue.borrow();
        if self.revision.replace(q.revision()) != q.revision() {
            self.refresh_steering(&q);
            self.displayed_current.set(q.current_token());
            let mut targets = vec![q.current().map(|item| SharedString::from(format!("Сейчас: {} — {}", item.artist, item.title)))
                .unwrap_or_else(|| SharedString::from("Выберите песню"))];
            let previous = if t.get_recommendations_target() > 0 { self.selected.borrow().get(t.get_recommendations_target() as usize - 1).copied() } else { None };
            let mut rows = self.selected.borrow_mut(); rows.clear();
            for (i, item) in q.items().iter().enumerate() {
                targets.push(format!("{}. {} — {}", i + 1, item.artist, item.title).into());
                rows.push(q.row_token(i).unwrap());
            }
            t.set_recommendations_targets(ModelRc::new(VecModel::from(targets)));
            t.set_recommendations_target(previous.and_then(|row| rows.iter().position(|r| *r == row)).map_or(0, |i| i as i32 + 1));
            t.set_recommendations_explanation("".into());
            drop(rows);
            if !self.artist_target.borrow().is_empty() && self.target().is_none_or(|(target, _, _)| *self.artist_target.borrow() != target) {
                self.clear_artists(&t);
            }
        }
        drop(q);
        let wave = self.ctx.hub.wave.borrow();
        t.set_recommendations_wave_active(wave.on());
        if t.get_recommendations_wave_status().as_str() != wave.notice {
            t.set_recommendations_wave_status(wave.notice.as_str().into());
        }
        drop(wave);
        while let Ok(reply) = self.rx.try_recv() {
            if !matches!(reply.job, Job::Claim) { self.requests.set(self.requests.get() - 1); }
            self.apply(reply, &t);
        }
        self.poll_preview(&t, active && t.get_recommendations_page() == 0);
        self.update_steering(&self.ctx.hub.wave.borrow());
        t.set_recommendations_busy(self.requests.get() != 0 || self.ctx.hub.wave_busy.get() || self.mood.borrow().waiting());
    }
    fn apply(&self, reply: Reply, t: &ToolsWindow) {
        match reply.job {
            Job::Recording { token, instance, reference } => match reply.result {
                Err(error) => self.status(&error),
                Ok(value) => {
                    if let Some(id) = value["id"].as_u64() {
                        *self.recording.borrow_mut() = Some((id, reference));
                        t.set_recommendations_recording_reported(true);
                    }
                    let current = self.ctx.queue.borrow();
                    if current.instance() == instance && current.current_token() == token {
                        let snapshot = self.ctx.player.borrow().snapshot();
                        self.ctx.hub.listening.borrow_mut().interrupted(&snapshot, &self.ctx.hub);
                        self.ctx.player.borrow_mut().set_paused(true);
                    }
                    self.status(text(&value, "message"));
                }
            },
            Job::UndoRecording => match reply.result {
                Err(error) => self.status(&error),
                Ok(_) => {
                    *self.recording.borrow_mut() = None;
                    t.set_recommendations_recording_reported(false);
                    self.status("Сообщение отменено. Запись снова разрешена.");
                }
            },
            Job::View { page, key, generation } => {
                if generation != self.view_generation.get() || page != t.get_recommendations_page() || key != Self::view_key(t) { return; }
                match reply.result {
                    Err(error) => self.status(&error),
                    Ok(value) => match page {
                        1 => { t.set_recommendations_quality(quality_text(&value).into()); self.status(""); },
                        2 => {
                            let rows: Vec<_> = value["items"].as_array().into_iter().flatten().map(|row| RecommendationRow {
                                key: identity(&row["id"]).into(), title: text(row, "label").into(),
                                detail: restriction_label(row).into(), flag: row["expires_at"].is_null(),
                            }).collect();
                            self.status(if rows.is_empty() { "Нет ограничений" } else { "" });
                            t.set_recommendations_pauses(ModelRc::new(VecModel::from(rows)));
                        }
                        3 | 5 => self.show_releases(t, &value, page == 5),
                        4 => self.show_subscriptions(t, &value),
                        _ => {},
                    }
                }
            }
            Job::Artists { target } => {
                if self.target().is_none_or(|(current, _, _)| current != target) {
                    self.status("Песня изменилась. Выберите исполнителя заново.");
                    return;
                }
                match reply.result {
                    Err(error) => self.status(&error),
                    Ok(value) => {
                        let names: Vec<_> = strings(&value["artists"]).into_iter().filter(|name| !name.trim().is_empty()).map(SharedString::from).collect();
                        self.status(if names.is_empty() { "Не удалось определить исполнителей" } else { "Выберите участника записи" });
                        *self.artist_target.borrow_mut() = target;
                        t.set_recommendations_artists(ModelRc::new(VecModel::from(names)));
                    }
                }
            }
            Job::Prune { generation, rows } => {
                if self.policy_generation.get() != generation { return; }
                match reply.result {
                    Err(error) => self.status(&format!("Не удалось проверить рекомендации в очереди: {error}")),
                    Ok(value) => {
                        if prune_blocked(&mut self.ctx.queue.borrow_mut(), &rows, &value) { self.ctx.refresh_queue(); }
                    }
                }
            }
            Job::Pause => match reply.result {
                Err(error) => self.status(&error),
                Ok(value) => {
                    self.clear_artists(t);
                    self.policy_changed(Some(&value));
                    if t.get_recommendations_page() == 2 { self.refresh(); }
                    else { self.status("Ограничение сохранено. Текущая песня не остановлена."); }
                }
            },
            Job::Undo => match reply.result {
                Err(error) => self.status(&error),
                Ok(_) => { self.policy_changed(None); self.refresh(); }
            },
            Job::Claim => self.receive_notices(reply.result, t),
            Job::ArtistSearch { generation } => {
                if generation != self.view_generation.get() || t.get_recommendations_page() != 4 { return; }
                match reply.result {
                    Err(error) => self.status(&error),
                    Ok(value) => self.show_artist_results(t, &value),
                }
            }
            Job::Subscription => match reply.result {
                Err(error) => self.status(&error),
                Ok(_) if t.get_recommendations_page() >= 3 => self.refresh(),
                Ok(_) => self.status("Подписки обновлены"),
            },
            Job::Seen => match reply.result {
                Err(error) => self.status(&error),
                Ok(_) => { self.status("Сохранено на сервере"); if t.get_recommendations_page() != 0 { self.refresh(); } }
            },
            Job::Explain { target } => {
                if self.target().is_none_or(|(current, _, _)| target != current) { return; }
                match reply.result {
                    Err(error) => { t.set_recommendations_explanation("".into()); self.status(&error); },
                    Ok(value) => {
                        let reasons = strings(&value["reasons"]);
                        t.set_recommendations_explanation(if reasons.is_empty() { "Нет сохранённых причин для этой песни.".into() } else { reasons.join("\n").into() });
                        self.status("");
                    }
                }
            }
            Job::Wave { session, instance, current, mut played, steering } => {
                if self.ctx.hub.wave.borrow().id != session || self.ctx.queue.borrow().instance() != instance { return; }
                self.ctx.hub.wave.borrow_mut().asking = false;
                match reply.result.and_then(|value| {
                    let batch = hub::parse_wave(&value);
                    if batch.session_id != session {
                        return Err("Сервер вернул другую сессию; очередь не изменена".into());
                    }
                    if value["tracks"].as_array().is_none_or(|rows| rows.len() != batch.tracks.len()) {
                        return Err("Хаб вернул неполный список песен. Очередь не изменена.".into());
                    }
                    if let Some(action) = steering { self.steering_result(action, &value, &batch)?; }
                    Ok(batch)
                }) {
                    Err(error) => {
                        let mut wave = self.ctx.hub.wave.borrow_mut();
                        played.append(&mut wave.pending);
                        crate::listening_events::trim_feedback(&mut played);
                        wave.pending = played;
                        if steering.is_some() { self.steering_error(&error); }
                        if !self.mood.borrow().waiting() { self.status(&error); }
                    },
                    Ok(batch) => {
                        if self.mood.borrow_mut().superseded(&batch.preferences) { return; }
                        if steering.is_some() {
                            self.ctx.hub.wave.borrow_mut().preferences.clone_from(&batch.preferences);
                            self.load_wave();
                        }
                        if self.ctx.queue.borrow().current_token() != current || self.policy_refresh.get() == Some(instance) {
                            // The old anchor or policy is stale. Include new playback events before replacing any rows.
                            self.mood.borrow_mut().schedule(batch.preferences);
                            self.ctx.hub.wave.borrow_mut().retuning = true;
                            return;
                        }
                        let unsupported = batch.preferences.get("diversity").is_none();
                        {
                            let mut wave = self.ctx.hub.wave.borrow_mut();
                            wave.preferences = batch.preferences; wave.notice = batch.notice;
                            wave.retuning = false;
                            wave.exhausted = batch.tracks.is_empty() && !batch.pending;
                            wave.retry_at = Some(std::time::Instant::now() + Duration::from_secs(3));
                        }
                        let at_end = replace_upcoming(&self.ctx.queue, &batch.tracks);
                        self.ctx.refresh_queue();
                        if at_end && self.ctx.player.borrow().snapshot().phase == crate::player::PlaybackPhase::Ended {
                            let moved = {
                                let mut q = self.ctx.queue.borrow_mut();
                                q.index().is_some_and(|i| i + 1 < q.items().len()) && q.next()
                            };
                            if moved { self.ctx.play_current(crate::queue::Start::Auto); }
                        }
                        if let Some(ui) = self.ctx.ui.upgrade() { crate::record_playback(&ui, &self.ctx.hub, &self.ctx.queue.borrow(), &self.ctx.player.borrow().snapshot(), true); }
                        self.status(if unsupported {
                            "Этот Хаб не поддерживает настройку разнообразия."
                        } else if !batch.tracks.is_empty() {
                            "Настройки применены к следующим песням; текущая не перезапущена."
                        } else if batch.pending {
                            "Настройки применены. Полные записи ещё готовятся; текущая песня сохранена."
                        } else {
                            "Настройки применены. Нет доступных полных записей; текущая песня сохранена."
                        });
                    }
                }
            }
            Job::Download { ticket } => {
                let Some(ui) = self.ctx.ui.upgrade() else { return };
                if ticket != self.ctx.hub.album_generation.get() { return; }
                ui.set_album_note(match reply.result { Ok(value) => hub::download_summary(&value), Err(error) => error }.into());
            }
        }
    }
}

fn restriction_label(row: &Value) -> String {
    let label = match text(row, "action") {
        "block_artist" => return "Никогда не рекомендовать исполнителя".into(),
        "block_track" => return "Никогда не рекомендовать трек".into(),
        "today" => "Не сегодня",
        "week" => "Пауза на неделю",
        "less_artist" => "Реже исполнителя (30 дней)",
        _ => "Ограничение",
    };
    format!("{label} · до {}", text(row, "expires_at"))
}

fn prune_track(q: &mut crate::queue::Queue, pause: &Value) -> bool {
    if !matches!(text(pause, "action"), "today" | "week" | "block_track" | "block_artist") { return false; }
    let start = q.index().map_or(0, |i| i + 1);
    let mut changed = false;
    for i in (start..q.items().len()).rev() {
        let item = &q.items()[i];
        if q.suggested(i) && ((!item.listen_ref.is_empty() && item.listen_ref == text(pause, "ref"))
            || (!item.id.is_empty() && item.id == text(pause, "nd_song_id"))) { changed |= q.remove(i); }
    }
    changed
}

fn prune_blocked(q: &mut crate::queue::Queue, rows: &[u64], result: &Value) -> bool {
    let blocked: std::collections::HashSet<_> = result["blocked"].as_array().into_iter().flatten()
        .filter_map(|n| rows.get(usize::try_from(n.as_u64()?).ok()?).copied()).collect();
    if blocked.is_empty() { return false; }
    let mut changed = false;
    let start = q.index().map_or(0, |i| i + 1);
    for i in (start..q.items().len()).rev() {
        if q.suggested(i) && q.row_token(i).is_some_and(|row| blocked.contains(&row)) { changed |= q.remove(i); }
    }
    changed
}

fn replace_upcoming(queue: &RefCell<crate::queue::Queue>, tracks: &[hub::Playable]) -> bool {
    let mut q = queue.borrow_mut();
    let start = q.index().map_or(0, |i| i + 1);
    let at_end = start == q.items().len();
    let pins = q.fixed_slots();
    // Remove in one pass: a pin may temporarily shift while the queue is shorter.
    let slots: Vec<_> = (start..q.items().len())
        .filter(|&i| q.row_source(i).is_none() && !q.pinned(i)).collect();
    let outgoing = slots.iter().filter_map(|&i| q.row_token(i)).collect();
    q.remove_rows(&outgoing, false);
    let first_new = q.items().len();
    drop(q);
    crate::append_playables(queue, tracks);
    let mut q = queue.borrow_mut();
    let replacements: Vec<_> = (first_new..q.items().len()).filter_map(|i| q.row_token(i)).collect();
    q.refit_pins(pins);
    for (row, to) in replacements.into_iter().zip(slots) {
        if let Some(from) = q.row_index(row) {
            if from != to { q.move_item(from, to); }
        }
    }
    at_end
}
fn optional(value: &str) -> Option<&str> { (!value.is_empty()).then_some(value) }
fn text<'a>(value: &'a Value, key: &str) -> &'a str { value[key].as_str().unwrap_or("") }
fn identity(value: &Value) -> String { value.as_str().map(str::to_owned).or_else(|| value.as_i64().map(|n| n.to_string())).unwrap_or_default() }
fn strings(value: &Value) -> Vec<&str> { value.as_array().into_iter().flatten().filter_map(Value::as_str).collect() }
fn encode(value: &str) -> String {
    value.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}
fn rate(value: &Value) -> String { value.as_f64().map(|n| format!("{:.1}%", n * 100.0)).unwrap_or_else(|| "нет данных".into()) }
fn quality_text(v: &Value) -> String {
    let count = |key: &str| v[key].as_u64().unwrap_or(0);
    let mut out = format!("Попытки: {} · старты: {} · пригодны для оценки: {}\nДослушано: {} ({})\nРанние пропуски: {} ({})\nОшибки воспроизведения: {} · прервано: {}\nНовые песни: {} · лайки новых: {} ({})\nПовторы: {} ({})\n",
        count("attempts"), count("starts"), count("eligible_plays"), count("completed"), rate(&v["completion_rate"]), count("early_skips"), rate(&v["early_skip_rate"]), count("playback_errors"), count("interrupted"), count("new_track_plays"), count("new_track_likes"), rate(&v["new_track_like_rate"]), count("repeats"), rate(&v["repeat_rate"]));
    if let Some(r) = v.get("offer_repeats") {
        out.push_str("\nПовторы в подборках\n");
        if let Some(n) = r["per_50"].as_f64() {
            let _ = writeln!(out, "{n:.1} на 50 рекомендаций · повторных выдач {} из {}. Трек уже предлагался за предыдущие {} дней.", r["repeats"], r["offers"], r["lookback_days"]);
        } else {
            out.push_str("Нет выдач за период.\n");
        }
        for note in r["limitations"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let _ = writeln!(out, "{note}");
        }
    }
    if let Some(a) = v.get("discovery_adoption") {
        let _ = writeln!(out, "\nКакие открытия прижились за {} дней\nЛайк или хотя бы два самостоятельных прослушивания после открытия. У каждого трека одинаковый срок наблюдения.", a["window_days"]);
        if a["mature"].as_u64() == Some(0) {
            out.push_str("Пока нет треков с полным сроком наблюдения.\n");
        } else {
            let _ = writeln!(out, "Прижились: {} из {} ({})", a["adopted"], a["mature"], rate(&a["rate"]));
        }
        let _ = writeln!(out, "Период открытий заканчивается 14 дней назад. Более свежих треков: {} — они ещё не входят в процент.", a["pending"]);
        if let Some(rows) = a["subtypes"].as_array() {
            out.push_str("\nК каким открытиям вы возвращаетесь\n");
            for s in rows {
                if s["mature"].as_u64() == Some(0) {
                    let _ = writeln!(out, "{}: пока нет данных", text(s, "title"));
                } else {
                    let _ = writeln!(out, "{}: {} из {} ({})", text(s, "title"), s["adopted"], s["mature"], rate(&s["rate"]));
                }
            }
        }
        if let Some(n) = a["unknown_return_tracks"].as_u64().filter(|&n| n > 0) {
            let _ = writeln!(out, "У {n} треков есть возвраты без записи о том, как их включили. Эти запуски не считаются ручным выбором.");
        }
        if let Some(b) = v.get("discovery_balance") {
            let _ = writeln!(out, "\nБаланс режима «Незнакомое»\n{}", text(b, "reason"));
            if b["known_artist_share"].is_number() {
                let _ = writeln!(out, "Ориентир для новых песен знакомых исполнителей: {} среди открытий.", rate(&b["known_artist_share"]));
            }
        }
        if a["sources"].as_array().is_some_and(|s| !s.is_empty()) {
            out.push_str("\nПо источникам\n");
        }
        for s in a["sources"].as_array().into_iter().flatten() {
            let _ = writeln!(out, "{}: {} · вклад {:.2} из {:.2}", text(s, "title"), rate(&s["rate"]),
                s["adopted"].as_f64().unwrap_or_default(), s["mature"].as_f64().unwrap_or_default());
        }
        for note in a["limitations"].as_array().into_iter().flatten().filter_map(Value::as_str) {
            let _ = writeln!(out, "{note}");
        }
    } else {
        out.push_str("\nДля отчёта о прижившихся открытиях обновите Хаб.\n");
    }
    out.push_str("\nИсточники рекомендаций\n");
    if v.get("discovery_adoption").is_some() {
        out.push_str("Одна попытка делится между источниками по их вкладу. Без сохранённых долей её получает записанный лидер. Множитель обучается за 90 дней.\n");
    }
    for source in v["sources"].as_array().into_iter().flatten() {
        if let Some(samples) = source["effective_learning_samples"].as_f64() {
            let _ = writeln!(out, "{}: ×{:.2} · эффективных примеров {:.2} · при учёте только лидера ×{:.2}",
                text(source, "title"), source["multiplier"].as_f64().unwrap_or(1.0), samples,
                source["winner_only_multiplier"].as_f64().unwrap_or(1.0));
            let _ = writeln!(out, "   За период: вклад в попытки {:.2} · дослушивания {:.2} · ранние пропуски {:.2}",
                source["effective_attempts"].as_f64().unwrap_or_default(), source["effective_completed"].as_f64().unwrap_or_default(),
                source["effective_early_skips"].as_f64().unwrap_or_default());
        } else {
            let _ = writeln!(out, "{}: ×{:.2} · примеров {}", text(source, "title"),
                source["multiplier"].as_f64().unwrap_or(1.0), source["learning_samples"]);
        }
    }
    let recordings = &v["recordings"];
    out.push_str(&format!("\nПолные записи: {} · полных {} / проверено {} · неизвестно {} / наблюдений {}\n{}\n",
        rate(&recordings["rate"]), recordings["full"], recordings["known"], recordings["unknown"],
        recordings["observations"], strings(&recordings["limitations"]).join("\n")));
    out.push_str(&format!("\n{} · {}\n", text(v, "metric_version"), text(v, "provenance")));
    for (key, label) in [("current", "Текущий период"), ("previous", "Предыдущий период")] {
        let window = &v["comparison"][key];
        out.push_str(&format!("{}: {} — {}\nN={} · попыток {} · дослушано {} ({}) · ранних пропусков {} ({})\n",
            label, text(window, "since"), text(window, "until"), window["eligible_plays"], window["attempts"],
            window["completed"], rate(&window["completion_rate"]), window["early_skips"], rate(&window["early_skip_rate"])));
        for cohort in window["policy_cohorts"].as_array().into_iter().flatten() {
            out.push_str(&format!("Политика {} · N={} · дослушивания {} · ранние пропуски {}\n",
                text(cohort, "policy_version"), cohort["eligible_plays"], rate(&cohort["completion_rate"]), rate(&cohort["early_skip_rate"])));
        }
    }
    out.push_str(&strings(&v["comparison"]["limitations"]).join("\n"));
    out.push('\n');
    out.push_str(&strings(&v["limitations"]).join("\n"));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn absent_quality_is_not_zero_percent_and_pause_ids_accept_integers() {
        assert_eq!(rate(&Value::Null), "нет данных");
        assert_eq!(rate(&json!(0.25)), "25.0%");
        assert_eq!(identity(&json!(12)), "12");
        assert_eq!(identity(&json!("12")), "12");
    }
    #[test]
    fn blocked_replies_follow_reorders_and_leave_played_manual_and_replaced_rows_alone() {
        use crate::queue::{Item, Queue};
        let mut q = Queue::from_tracks("mix", vec![Item::file("", "Same"); 5]);
        q.set_context("mix:7");
        q.select(0);
        let rows: Vec<_> = (1..5).map(|i| q.row_token(i).unwrap()).collect();
        q.set_source(3..4, "search");
        q.select(1);
        let selected = q.current_token();
        q.move_item(2, 4);
        let result = json!({"blocked":[0,1,2,99]});
        assert!(prune_blocked(&mut q, &rows, &result));
        assert_eq!(q.current_token(), selected);
        assert_eq!(q.row_token(2), Some(rows[2]));
        assert_eq!(q.row_token(3), Some(rows[3]));
        assert_eq!(q.row_index(rows[1]), None);
        assert!(!prune_blocked(&mut q, &rows, &result));
        let mut other = Queue::from_tracks("mix", q.items().to_vec());
        other.set_context("mix:7");
        assert!(!prune_blocked(&mut other, &rows, &result));
    }
    #[test]
    fn reranking_fills_only_wave_slots_between_manual_rows() {
        use crate::queue::{Item, Queue};
        let mut q = Queue::from_tracks("wave", vec![Item::file("old", "Прежняя"); 5]);
        q.set_context("wave:s");
        q.select(0);
        q.set_source(2..3, "search");
        q.set_source(4..5, "search");
        let manual = [q.row_token(2), q.row_token(4)];
        let playing = q.current_token();
        let queue = RefCell::new(q);
        let fresh = ["dz:1", "dz:2", "dz:3"].map(|reference| hub::Playable {
            reference: reference.into(), nd_song_id: String::new(), title: "Новая".into(),
            album: String::new(), artist: "Артист".into(), duration_s: 200,
        });
        assert!(!replace_upcoming(&queue, &fresh));
        let q = queue.borrow();
        assert_eq!(q.current_token(), playing);
        assert_eq!(manual, [q.row_token(2), q.row_token(4)]);
        assert_eq!([1, 3, 5].map(|i| q.items()[i].listen_ref.as_str()), ["dz:1", "dz:2", "dz:3"]);
    }
    #[test]
    fn reranking_keeps_manual_and_pinned_tail_in_place() {
        use crate::queue::{Item, Queue};
        let mut q = Queue::from_tracks("wave", vec![Item::file("old", "Прежняя"); 5]);
        q.select(0);
        q.set_source(3..4, "search");
        let manual = q.row_token(3);
        let pin = q.row_token(4).unwrap();
        q.pin_rows(&[pin].into(), true);
        let queue = RefCell::new(q);
        let fresh = ["dz:1", "dz:2"].map(|reference| hub::Playable {
            reference: reference.into(), nd_song_id: String::new(), title: "Новая".into(),
            album: String::new(), artist: "Артист".into(), duration_s: 200,
        });
        replace_upcoming(&queue, &fresh);
        let q = queue.borrow();
        assert_eq!(manual, q.row_token(3));
        assert_eq!(Some(pin), q.row_token(4));
        assert!(q.pinned(4));
        assert_eq!(q.items()[2].listen_ref, "dz:2");
    }
    #[test]
    fn reranking_preserves_current_occurrence_and_history() {
        let mut q = crate::queue::Queue::from_tracks("wave", vec![crate::queue::Item::file("a", "A"), crate::queue::Item::file("b", "B"), crate::queue::Item::file("c", "C")]);
        q.select(1); let token = q.current_token(); let instance = q.instance();
        q.insert_next(crate::queue::Item::file("d", "Вручную"));
        q.set_source(2..3, "search");
        let manual = q.row_token(2);
        let queue = RefCell::new(q);
        replace_upcoming(&queue, &[]);
        let q = queue.borrow();
        assert_eq!(q.current_token(), token); assert_eq!(q.instance(), instance);
        assert_eq!(q.index(), Some(1)); assert_eq!(q.items().len(), 3); assert_eq!(q.current().unwrap().title, "B");
        assert_eq!(q.row_token(2), manual);
    }
}
