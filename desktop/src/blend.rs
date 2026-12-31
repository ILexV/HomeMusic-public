//! A preview never changes playback. A live blend keeps its own immutable seed set.
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::thread::JoinHandle;
use std::time::Duration;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

use crate::{feature_context::Context, hub, queue, remote_playback, BlendHit, BlendSeed, MusicBlend, StudioWindow};

const INVALID: &str = "Неполный ответ Хаба. Подбор не изменён.";
const PAGE: i32 = 13;

pub(crate) fn start_wave(ctx: &Context, window: &StudioWindow, ids: Vec<String>) {
    start_tuned(ctx, window, ids, Value::Null);
}

pub(crate) fn start_tuned(_ctx: &Context, window: &StudioWindow, ids: Vec<String>, axes: Value) {
    window.set_page(PAGE);
    let ids: Vec<SharedString> = ids.into_iter().map(Into::into).collect();
    window.global::<MusicBlend>().invoke_launch(ModelRc::new(VecModel::from(ids)), axes.to_string().into());
}

struct Batch {
    seeds: Vec<BlendSeed>,
    items: Vec<queue::Item>,
    rows: Vec<BlendHit>,
    note: String,
    more: bool,
}

struct Radio {
    instance: u64,
    request: Value,
    sent: Vec<String>,
}

enum Action { Preview, Start(u64, u64, Option<u64>), Extend(u64) }

struct Pending {
    action: Action,
    request: Value,
    job: JoinHandle<Result<Value, String>>,
}

pub(crate) struct State {
    ctx: Context,
    remote: Rc<remote_playback::State>,
    tuning: Value,
    items: Vec<queue::Item>,
    radio: Option<Radio>,
    pending: Option<Pending>,
    timer: Timer,
}

fn label(artist: &str, title: &str) -> SharedString {
    if artist.is_empty() { title.into() } else { format!("{artist} — {title}").into() }
}

fn parse(data: &Value, body: &Value) -> Option<Batch> {
    let inputs = body["examples"].as_array()?;
    let examples = data["examples"].as_array()?;
    if examples.len() != inputs.len() { return None; }
    let mut seen = HashSet::new();
    let mut seeds = Vec::new();
    for (row, input) in examples.iter().zip(inputs) {
        let id = row["nd_song_id"].as_str()?;
        if id != input["nd_song_id"].as_str()? || !seen.insert(id) { return None; }
        let weight = input["weight"].as_i64()? as i32;
        seeds.push(BlendSeed { id: id.into(), label: label(row["artist"].as_str()?, row["title"].as_str()?),
            negative: weight < 0, weight: weight.abs() });
    }
    for excluded in body["exclude"].as_array()? { seen.insert(excluded.as_str()?); }
    let mut rows = Vec::new();
    let mut items = Vec::new();
    let tracks = data["tracks"].as_array()?;
    if tracks.len() > 24 { return None; }
    for row in tracks {
        let id = row["nd_song_id"].as_str()?;
        let song = hub::playable(row)?;
        let scores = row["similarities"].as_array()?;
        if scores.len() != inputs.len() || id.is_empty() || id != song.nd_song_id || !seen.insert(id)
            || song.title.is_empty() || song.duration_s == 0 { return None; }
        let mut evidence = Vec::new();
        for (i, score) in scores.iter().enumerate() {
            let value = score.as_f64().filter(|v| (-1.0..=1.0).contains(v))?;
            evidence.push(format!("{}: {value:.2}", i + 1).replace('.', ","));
        }
        rows.push(BlendHit { id: id.into(), label: label(&song.artist, &song.title), detail: evidence.join("   ").into() });
        items.push(queue::Item { listen_ref: format!("nd:{id}"), ..crate::playable_item(&song) });
    }
    let note = data["notes"].as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join(" ");
    Some(Batch { seeds, items, rows, note, more: data["more"].as_bool()? })
}

impl State {
    fn invalidate(&mut self, panel: &MusicBlend<'_>) {
        self.items.clear();
        if !panel.get_searching() { panel.set_rows(ModelRc::default()); }
        panel.set_status(Default::default());
    }

    fn request(&mut self, w: &StudioWindow, start: bool) {
        let panel = w.global::<MusicBlend>();
        if panel.get_busy() { return; }
        let inputs: Vec<_> = panel.get_seeds().iter().map(|s| json!({
            "nd_song_id":s.id.as_str(), "weight": if s.negative { -s.weight } else { s.weight }
        })).collect();
        if !inputs.iter().any(|v| v["weight"].as_i64().is_some_and(|n| n > 0)) {
            panel.set_status("Оставьте хотя бы один пример «Похоже».".into());
            return;
        }
        let action = if start {
            let q = self.ctx.queue.borrow();
            Action::Start(q.instance(), self.ctx.hub.queue_generation.get(), q.current_token())
        } else { Action::Preview };
        let body = json!({"examples": inputs, "exclude": [], "tuning": self.tuning, "less_voice": panel.get_less_voice()});
        panel.set_searching(false);
        self.invalidate(&panel);
        self.spawn(&panel, action, body);
    }

    fn spawn(&mut self, panel: &MusicBlend<'_>, action: Action, request: Value) {
        let client = self.ctx.hub.hub.clone();
        let body = request.clone();
        panel.set_busy(true);
        let job = std::thread::spawn(move || client.send("POST", "/api/blend", Some(body)));
        self.timer.restart();
        self.pending = Some(Pending { action, request, job });
    }

    fn play(&mut self, w: &StudioWindow, index: usize, request: Option<Value>) {
        let panel = w.global::<MusicBlend>();
        if index >= self.items.len() { return; }
        if !self.remote.can_compare() {
            panel.set_status("Идёт передача управления. Дождитесь её завершения.".into());
            return;
        }
        let mut q = queue::Queue::from_tracks("Общее звучание", Vec::new());
        q.set_context("library");
        q.extend_wave(self.items.iter().cloned());
        q.select(index);
        self.radio = request.filter(|_| panel.get_more()).map(|request| Radio {
            instance: q.instance(), request, sent: self.items.iter().map(|s| s.id.clone()).collect(),
        });
        panel.set_active(self.radio.is_some());
        self.ctx.replace_queue(q, Some(queue::Start::Manual));
    }

    fn finish(&mut self, w: &StudioWindow, pending: Pending) {
        let panel = w.global::<MusicBlend>();
        panel.set_busy(false);
        let result = pending.job.join().unwrap_or_else(|_| Err("Подбор прерван.".into()))
            .and_then(|response| parse(&response, &pending.request).ok_or_else(|| INVALID.to_string()));
        if let Action::Extend(instance) = pending.action {
            let Some(radio) = &mut self.radio else { return };
            let mut q = self.ctx.queue.borrow_mut();
            if instance != q.instance() || instance != radio.instance { return; }
            match result {
                Ok(batch) => {
                    let have: HashSet<_> = q.items().iter().map(|item| item.id.as_str()).collect();
                    radio.sent.extend(batch.items.iter().map(|song| song.id.clone()));
                    let items: Vec<_> = batch.items.into_iter().filter(|song| !have.contains(song.id.as_str())).collect();
                    let done = !batch.more || radio.sent.len() >= 2000 || items.is_empty();
                    if !items.is_empty() {
                        q.extend_wave(items);
                        drop(q);
                        self.ctx.refresh_queue();
                    }
                    if !done { return; }
                    panel.set_status("Подходящие записи добавлены. Продолжение завершено.".into());
                }
                Err(e) => panel.set_status(format!("Пополнение остановлено: {e}").into()),
            }
            self.radio = None;
            panel.set_active(false);
            return;
        }
        let batch = match result { Ok(batch) => batch, Err(e) => { panel.set_status(e.into()); return; } };
        self.items = batch.items;
        panel.set_seeds(ModelRc::new(VecModel::from(batch.seeds)));
        panel.set_rows(ModelRc::new(VecModel::from(batch.rows)));
        panel.set_more(batch.more);
        panel.set_status(batch.note.into());
        if let Action::Start(instance, generation, token) = pending.action {
            let q = self.ctx.queue.borrow();
            if w.get_page() != PAGE || !w.window().is_visible() || q.instance() != instance
                || generation != self.ctx.hub.queue_generation.get() || q.current_token() != token {
                panel.set_status("Подбор готов. Плеер изменился — запустите вручную.".into());
                return;
            }
            drop(q);
            self.play(w, 0, Some(pending.request));
        }
    }

    fn tick(&mut self, w: &StudioWindow) {
        if let Some(job) = &self.pending {
            if job.job.is_finished() {
                let pending = self.pending.take().unwrap();
                self.finish(w, pending);
            }
            return;
        }
        let Some(radio) = &self.radio else { self.timer.stop(); return };
        let panel = w.global::<MusicBlend>();
        let q = self.ctx.queue.borrow();
        if radio.instance != q.instance() {
            self.radio = None;
            panel.set_active(false);
            return;
        }
        if panel.get_busy() || self.ctx.hub.private_mode.get() || self.ctx.hub.listening.borrow().private_attempt()
            || !self.remote.can_compare() || !q.index().is_some_and(|index| index + 4 >= q.items().len()) { return; }
        let mut request = radio.request.clone();
        request["exclude"] = json!(radio.sent);
        let instance = radio.instance;
        drop(q);
        self.spawn(&panel, Action::Extend(instance), request);
    }
}

pub(crate) fn bind(ctx: &Context, w: &StudioWindow, remote: Rc<remote_playback::State>) -> Rc<RefCell<State>> {
    let state = Rc::new(RefCell::new(State { ctx: ctx.clone(), remote, tuning: Value::Null, items: Vec::new(),
        radio: None, pending: None, timer: Timer::default() }));
    let panel = w.global::<MusicBlend>();
    let window = w.as_weak();
    let client = ctx.hub.hub.clone();
    panel.on_search(move || {
        let Some(w) = window.upgrade() else { return };
        let p = w.global::<MusicBlend>();
        let query = p.get_query().trim().to_string();
        if query.is_empty() || p.get_busy() { return; }
        p.set_searching(true);
        p.set_rows(ModelRc::default());
        p.set_busy(true);
        p.set_status(Default::default());
        let client = client.clone();
        let weak = window.clone();
        std::thread::spawn(move || {
            let result = client.search(&query, true);
            let _ = weak.upgrade_in_event_loop(move |w| {
                let p = w.global::<MusicBlend>();
                p.set_busy(false);
                match result {
                    Err(e) => p.set_status(e.into()),
                    Ok(hits) => {
                        let rows: Vec<_> = hits.into_iter().filter(|s| !s.nd_song_id.is_empty() && s.duration_s > 0)
                            .map(|s| BlendHit { id: s.nd_song_id.into(), label: label(&s.artist, &s.title), detail: s.album.into() }).collect();
                        if rows.is_empty() { p.set_status("В библиотеке нет подходящих записей.".into()); }
                        p.set_rows(ModelRc::new(VecModel::from(rows)));
                    }
                }
            });
        });
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_add(move |i| {
        let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) else { return };
        let p = w.global::<MusicBlend>();
        let mut s = s.borrow_mut();
        let seeds = p.get_seeds();
        if p.get_busy() || seeds.row_count() >= 12 { return; }
        let (id, title) = if i < 0 {
            let q = s.ctx.queue.borrow();
            let Some(song) = q.current().filter(|item| item.path.is_empty() && (!item.id.is_empty() || item.listen_ref.starts_with("nd:"))) else {
                p.set_status("Нужна текущая запись из библиотеки Хаба.".into()); return;
            };
            (SharedString::from(song.listen_ref.strip_prefix("nd:").unwrap_or(&song.id)), label(&song.artist, &song.title))
        } else {
            let Some(hit) = p.get_rows().row_data(i as usize) else { return };
            (hit.id, hit.label)
        };
        if seeds.iter().any(|v| v.id == id) { p.set_status("Этот пример уже выбран.".into()); return; }
        let mut values: Vec<_> = seeds.iter().collect();
        values.push(BlendSeed { id, label: title, weight: 100, negative: false });
        p.set_seeds(ModelRc::new(VecModel::from(values)));
        s.tuning = Value::Null;
        s.invalidate(&p);
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_change(move |i, weight, negative| {
        let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) else { return };
        let p = w.global::<MusicBlend>();
        let seeds = p.get_seeds();
        let Some(row) = seeds.row_data(i as usize) else { return };
        if p.get_busy() { return; }
        if weight == 0 {
            let mut values: Vec<_> = seeds.iter().collect();
            values.remove(i as usize);
            p.set_seeds(ModelRc::new(VecModel::from(values)));
        } else { seeds.set_row_data(i as usize, BlendSeed { negative, weight, ..row }); }
        let mut state = s.borrow_mut();
        state.tuning = Value::Null;
        state.invalidate(&p);
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_launch(move |ids, axes| {
        let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) else { return };
        let p = w.global::<MusicBlend>();
        if p.get_busy() { p.set_status("Уже идёт подбор. Дождитесь ответа и повторите.".into()); return; }
        let mut state = s.borrow_mut();
        let seeds: Vec<_> = ids.iter().map(|id| BlendSeed { label: id.clone(), id, weight: 100, negative: false }).collect();
        p.set_seeds(ModelRc::new(VecModel::from(seeds)));
        p.set_less_voice(false);
        let axes: Value = serde_json::from_str(axes.as_str()).unwrap_or_default();
        state.tuning = if axes.is_null() { Value::Null } else { json!({"axes": axes}) };
        state.request(&w, true);
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_invalidate(move || {
        if let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) { s.borrow_mut().invalidate(&w.global()); }
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_match(move || {
        if let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) { s.borrow_mut().request(&w, false); }
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_play(move |i| {
        if let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) { s.borrow_mut().play(&w, i as usize, None); }
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_compare(move |i| {
        let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) else { return };
        let p = w.global::<MusicBlend>();
        let Some(seed) = p.get_seeds().iter().filter(|s| !s.negative).max_by_key(|s| s.weight) else { return };
        if let Some(song) = p.get_rows().row_data(i as usize) {
            crate::compare::open(&s.borrow().ctx, &w, &format!("nd:{}", seed.id), &format!("nd:{}", song.id));
        }
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    panel.on_radio(move |start| {
        let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) else { return };
        if start { s.borrow_mut().request(&w, true); }
        else { s.borrow_mut().radio = None; w.global::<MusicBlend>().set_active(false); }
    });
    let (weak, window) = (Rc::downgrade(&state), w.as_weak());
    state.borrow().timer.start(TimerMode::Repeated, Duration::from_millis(250), move || {
        if let (Some(s), Some(w)) = (weak.upgrade(), window.upgrade()) { s.borrow_mut().tick(&w); }
    });
    state.borrow().timer.stop();
    state
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_play_a_seed_or_an_unmeasured_substitute_on_refill() {
        let body = json!({"examples":[{"nd_song_id":"a","weight":60},{"nd_song_id":"b","weight":-10}],"exclude":["c"]});
        let mut data = json!({"examples":[{"nd_song_id":"a","artist":"A","title":"A"},{"nd_song_id":"b","artist":"B","title":"B"}],
            "tracks":[{"nd_song_id":"d","title":"D","artist":"artist","duration_s":120,"similarities":[0.91,-0.2]}],"notes":[],"more":false});
        assert_eq!(parse(&data, &body).unwrap().items[0].listen_ref, "nd:d");
        for id in ["a", "b", "c"] {
            data["tracks"][0]["nd_song_id"] = json!(id);
            assert!(parse(&data, &body).is_none());
        }
        data["tracks"][0]["nd_song_id"] = json!("d");
        data["tracks"][0]["similarities"] = json!([0.91]);
        assert!(parse(&data, &body).is_none());
    }
}
