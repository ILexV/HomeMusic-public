//! Select seconds on the player's own waveform. Searching never changes the current queue.
use std::cell::RefCell;
use std::rc::Rc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel};

use crate::{feature_context::Context, queue, MomentRow, Moments, StudioWindow};

const INVALID: &str = "Некорректный ответ о фрагментах. Обновите Хаб и повторите.";
const LIMIT: usize = 256;

struct Selection {
    id: String,
    start: i32,
    end: i32,
}

impl Selection {
    fn body(&self) -> Value {
        json!({"nd_song_id": self.id, "start_s": self.start, "end_s": self.end})
    }
}

struct Radio {
    instance: u64,
    seed: Selection,
    before: Option<u64>,
    seen: Vec<String>,
    empty_pages: u8,
    next_request: Instant,
}

#[derive(Clone, Copy)]
enum Action {
    Find,
    Remember,
    Start(u64),
    Extend(u64),
    Saved,
    Remove,
}

struct Job {
    action: Action,
    handle: JoinHandle<Result<Value, String>>,
}

struct State {
    ctx: Context,
    source: Option<u64>,
    id: String,
    visible: bool,
    page: Option<u64>,
    before: Option<u64>,
    job: Option<Job>,
    radio: Option<Radio>,
}

pub(crate) struct Binding {
    _state: Rc<RefCell<State>>,
    _tick: Timer,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Binding {
    let state = Rc::new(RefCell::new(State {
        ctx: ctx.clone(), source: None, id: String::new(), visible: false,
        page: None, before: None, job: None, radio: None,
    }));
    let panel = window.global::<Moments>();
    let weak = Rc::downgrade(&state);
    let target = window.as_weak();
    panel.on_current(move || {
        if let (Some(state), Some(w)) = (weak.upgrade(), target.upgrade()) {
            state.borrow_mut().current(&w.global::<Moments>());
        }
    });
    let weak = Rc::downgrade(&state);
    let target = window.as_weak();
    panel.on_pick(move |anchor, edge| {
        if let (Some(state), Some(w)) = (weak.upgrade(), target.upgrade()) {
            state.borrow_mut().pick(&w.global::<Moments>(), anchor, edge);
        }
    });
    let weak = Rc::downgrade(&state);
    let target = window.as_weak();
    panel.on_request(move |kind| {
        if let (Some(state), Some(w)) = (weak.upgrade(), target.upgrade()) {
            state.borrow_mut().request(&w.global::<Moments>(), kind.as_str());
        }
    });
    let weak = Rc::downgrade(&state);
    let target = window.as_weak();
    panel.on_choose(move |index, operation| {
        if let (Some(state), Some(w)) = (weak.upgrade(), target.upgrade()) {
            state.borrow_mut().choose(&w.global::<Moments>(), index as usize, operation.as_str());
        }
    });
    let tick = Timer::default();
    let weak = Rc::downgrade(&state);
    let target = window.as_weak();
    tick.start(TimerMode::Repeated, Duration::from_millis(350), move || {
        if let (Some(state), Some(w)) = (weak.upgrade(), target.upgrade()) {
            state.borrow_mut().tick(&w);
        }
    });
    Binding { _state: state, _tick: tick }
}

fn bounds(duration: i32, anchor: i32, edge: i32) -> (i32, i32) {
    let anchor = anchor.clamp(0, duration);
    let edge = edge.clamp(0, duration);
    let length = if anchor == edge { 15 } else { (anchor - edge).abs().clamp(4, 30) }.min(duration);
    let start = if edge < anchor { anchor - length } else { anchor }.clamp(0, duration - length);
    (start, start + length)
}

fn stamp(start: i32, end: i32) -> String {
    format!("{} – {}", crate::clock(start as f32), crate::clock(end as f32))
}

impl State {
    fn clear_results(&mut self, p: &Moments<'_>) {
        self.page = None;
        self.before = None;
        p.set_more(false);
        p.set_saved(false);
        p.set_rows(ModelRc::default());
        p.set_status(Default::default());
    }

    fn current(&mut self, p: &Moments<'_>) {
        if self.job.is_some() { return; }
        let Some(ui) = self.ctx.ui.upgrade() else { return };
        self.clear_results(p);
        self.id.clear();
        p.set_title("Включите трек из библиотеки Хаба".into());
        p.set_available(false);
        p.set_source_changed(false);
        p.set_range_label(Default::default());
        p.set_wave(ModelRc::default());
        p.set_wave_note(Default::default());
        p.set_seconds(0);
        let queue = self.ctx.queue.borrow();
        self.source = queue.current_token();
        let Some(item) = queue.current() else { return };
        p.set_title(format!("{} — {}", item.artist, item.title).into());
        let id = item.listen_ref.strip_prefix("nd:").unwrap_or(&item.id);
        if id.is_empty() || !item.path.is_empty() || self.ctx.hub.recordings.borrow().selected(item).is_some() {
            p.set_status("Нужна запись из библиотеки Хаба, без замены файла. Превью и локальные файлы не отправляются.".into());
            return;
        }
        let mut seconds = ui.get_duration().floor() as i32;
        if seconds == 0 { seconds = item.duration_s as i32; }
        if item.duration_s > 0 {
            if seconds.abs_diff(item.duration_s as i32) > 3 {
                p.set_status("Длительность отличается от версии в библиотеке. Выберите полную запись.".into());
                return;
            }
            seconds = seconds.min(item.duration_s as i32);
        }
        if !(4..=86400).contains(&seconds) {
            p.set_status("Нужна известная длительность от 4 секунд до суток.".into());
            return;
        }
        self.id = id.to_owned();
        drop(queue);
        p.set_available(true);
        p.set_seconds(seconds);
        p.set_wave(ui.get_wave());
        p.set_wave_note(ui.get_wave_message());
        let position = ui.get_position() as i32;
        self.pick(p, position, position);
    }

    fn pick(&mut self, p: &Moments<'_>, anchor: i32, edge: i32) {
        if self.job.is_some() || !p.get_available() { return; }
        let (start, end) = bounds(p.get_seconds(), anchor, edge);
        if start == p.get_start() && end == p.get_end() && !p.get_range_label().is_empty() { return; }
        self.clear_results(p);
        p.set_start(start);
        p.set_end(end);
        p.set_range_label(format!("{}  ·  {} с", stamp(start, end), end - start).into());
    }

    fn selection(&self, p: &Moments<'_>) -> Selection {
        Selection { id: self.id.clone(), start: p.get_start(), end: p.get_end() }
    }

    fn request(&mut self, p: &Moments<'_>, kind: &str) {
        if kind == "stop" {
            self.radio = None;
            p.set_active(false);
            p.set_radio_note("Автопродление выключено. Очередь сохранена.".into());
            return;
        }
        if self.job.is_some() { return; }
        if kind == "saved" {
            self.spawn(p, Action::Saved, None);
            return;
        }
        if !p.get_available() { return; }
        let action = match kind {
            "find" | "more" => Action::Find,
            "save" if !self.ctx.hub.private_mode.get() => Action::Remember,
            "wave" => Action::Start(self.ctx.queue.borrow().revision()),
            _ => return,
        };
        let mut body = self.selection(p).body();
        self.page = match kind { "more" => self.before, "find" => None, _ => self.page };
        body["before_id"] = json!(self.page);
        body["remember"] = json!(matches!(action, Action::Remember));
        self.spawn(p, action, Some(body));
    }

    fn spawn(&mut self, p: &Moments<'_>, action: Action, body: Option<Value>) {
        let method = match action { Action::Saved => "GET", Action::Remove => "DELETE", _ => "POST" };
        let client = self.ctx.hub.hub.clone();
        p.set_busy(true);
        self.job = Some(Job {
            action,
            handle: std::thread::spawn(move || client.send(method, "/api/moments", body)),
        });
    }

    fn choose(&mut self, p: &Moments<'_>, index: usize, op: &str) {
        let Some(row) = p.get_rows().row_data(index) else { return };
        if op == "remove" {
            if self.job.is_none() && p.get_saved() {
                let span = Selection { id: row.song_id.to_string(), start: row.start, end: row.end };
                self.spawn(p, Action::Remove, Some(span.body()));
            }
            return;
        }
        let start = if op == "match" { row.start } else { 0 };
        if let Err(message) = self.play("Фрагмент", vec![item(&row)], start) {
            p.set_status(message.into());
        }
    }

    fn play(&self, name: &str, items: Vec<queue::Item>, start: i32) -> Result<(), String> {
        if items.iter().any(|item| self.ctx.hub.recordings.borrow().selected(item).is_some()) {
            return Err("Для трека выбрана другая версия. Верните запись из библиотеки.".into());
        }
        let mut q = queue::Queue::from_tracks(name, items);
        q.set_context("library");
        q.set_smart_enabled(self.ctx.queue.borrow().smart_enabled());
        q.select(0);
        self.ctx.replace_queue(q, None);
        self.ctx.play_current_at(start as f32, false)
    }

    fn finish(&mut self, p: &Moments<'_>, action: Action, result: Result<Value, String>) -> Result<(), String> {
        if let Action::Extend(instance) = action {
            if !self.radio.as_ref().is_some_and(|r| r.instance == instance) || self.ctx.queue.borrow().instance() != instance {
                return Ok(());
            }
        }
        let data = result?;
        if matches!(action, Action::Saved | Action::Remove) {
            let rows = parse(&data["items"], true).ok_or(INVALID)?;
            self.clear_results(p);
            p.set_saved(true);
            p.set_status(if rows.is_empty() { "Нет сохранённых фрагментов." } else {
                "Эти фрагменты влияют на рекомендации. Удаление отменяет их вклад."
            }.into());
            p.set_rows(ModelRc::new(VecModel::from(rows)));
            return Ok(());
        }
        let rows = parse(&data["tracks"], false).ok_or(INVALID)?;
        let before = data["before_id"].as_u64();
        let more_hits = data["more_hits"].as_bool().ok_or(INVALID)?;
        let compared = data["compared"].as_u64().ok_or(INVALID)?;
        let unavailable = data["unavailable"].as_u64().ok_or(INVALID)?;
        if let Action::Extend(instance) = action {
            let radio = self.radio.as_mut().unwrap();
            let mut q = self.ctx.queue.borrow_mut();
            let count = append(&mut q, instance, &rows, &mut radio.seen);
            drop(q);
            if count > 0 { self.ctx.refresh_queue(); }
            if !more_hits { radio.before = before; }
            radio.empty_pages = if count == 0 { radio.empty_pages + 1 } else { 0 };
            if radio.empty_pages >= 3 || radio.seen.len() >= LIMIT || (!more_hits && before.is_none()) {
                let reason = if radio.seen.len() >= LIMIT {
                    "Достигнут лимит волны: 256 треков."
                } else if count == 0 && before.is_some() {
                    "Продление остановлено: в трёх частях библиотеки нет новых совпадений."
                } else { "Волна собрана. Оставшиеся треки — в очереди." };
                self.radio = None;
                p.set_active(false);
                p.set_radio_note(reason.into());
            } else if count == 0 {
                p.set_radio_note("Нет новых совпадений · ищем дальше…".into());
            } else {
                p.set_radio_note(format!("Волна по фрагменту · добавлено {} · всего {}", count, radio.seen.len()).into());
            }
            return Ok(());
        }
        if matches!(action, Action::Remember) && data["remembered"] != true { return Err(INVALID.into()); }
        self.before = before;
        p.set_more(before.is_some());
        p.set_saved(false);
        let note = if rows.is_empty() { "Нет совпадений. " } else if matches!(action, Action::Remember) {
            "Предпочтение сохранено. "
        } else { "" };
        p.set_status(format!("{note}Сравнено записей: {compared} · недоступно: {unavailable} · поиск по первым 8 мин каждой записи.").into());
        let mut launch = Ok(());
        if let Action::Start(revision) = action {
            if let Some(first) = rows.first() {
                if self.ctx.queue.borrow().revision() != revision || self.ctx.ui.upgrade().is_some_and(|ui| ui.get_queue_busy()) {
                    launch = Err("Очередь изменилась. Волна не запущена.".into());
                } else {
                    launch = self.play("Волна по фрагменту", rows.iter().map(item).collect(), first.start);
                    if launch.is_ok() {
                        let continuous = before.is_some() || more_hits;
                        self.radio = continuous.then(|| Radio {
                            instance: self.ctx.queue.borrow().instance(), seed: self.selection(p),
                            before: if more_hits { self.page } else { before },
                            seen: rows.iter().map(|r| r.song_id.to_string()).collect(),
                            empty_pages: 0, next_request: Instant::now(),
                        });
                        p.set_active(continuous);
                        p.set_radio_note(if continuous { "Волна играет · очередь будет пополняться" }
                                         else { "Волна собрана · все найденные записи уже в очереди" }.into());
                    }
                }
            }
        }
        p.set_rows(ModelRc::new(VecModel::from(rows)));
        launch
    }

    fn tick(&mut self, window: &StudioWindow) {
        let visible = window.window().is_visible() && window.get_page() == 4;
        if !visible && self.job.is_none() && self.radio.is_none() { self.visible = false; return; }
        let p = window.global::<Moments>();
        if self.job.as_ref().is_some_and(|job| job.handle.is_finished()) {
            let job = self.job.take().unwrap();
            p.set_busy(false);
            let result = job.handle.join().unwrap_or_else(|_| Err("Запрос прерван.".into()));
            if let Err(message) = self.finish(&p, job.action, result) {
                if matches!(job.action, Action::Extend(_)) {
                    self.radio = None;
                    p.set_active(false);
                    p.set_radio_note(format!("Волна остановлена: {message}").into());
                } else { p.set_status(message.into()); }
            }
        }
        let Some(ui) = self.ctx.ui.upgrade() else { return };
        if visible {
            let same = self.source == self.ctx.queue.borrow().current_token();
            if !self.visible && (!same || self.source.is_none()) && self.job.is_none() && !p.get_saved() {
                self.current(&p);
            } else {
                p.set_source_changed(!same);
                if same && p.get_available() && p.get_wave().row_count() == 0 {
                    p.set_wave(ui.get_wave());
                    p.set_wave_note(ui.get_wave_message());
                }
            }
            p.set_private_mode(self.ctx.hub.private_mode.get());
        }
        self.visible = visible;
        let Some(radio) = &mut self.radio else { return };
        let q = self.ctx.queue.borrow();
        if q.instance() != radio.instance {
            self.radio = None;
            p.set_active(false);
            p.set_radio_note(Default::default());
            return;
        }
        if self.job.is_some() || !ui.get_playing() || ui.get_queue_busy() || Instant::now() < radio.next_request
            || q.index().is_none_or(|i| i + 3 < q.items().len()) { return; }
        drop(q);
        let mut body = radio.seed.body();
        body["exclude"] = json!(radio.seen);
        body["before_id"] = json!(radio.before);
        radio.next_request = Instant::now() + Duration::from_secs(6);
        let instance = radio.instance;
        self.spawn(&p, Action::Extend(instance), Some(body));
    }
}

fn item(row: &MomentRow) -> queue::Item {
    // Force the measured library recording, not a catalog preview or another version.
    queue::Item {
        id: row.song_id.to_string(), listen_ref: format!("nd:{}", row.song_id),
        title: row.title.to_string(), artist: row.artist.to_string(), album: row.album.to_string(),
        duration_s: row.seconds as u32, path: String::new(), meta: String::new(),
    }
}

fn append(q: &mut queue::Queue, instance: u64, rows: &[MomentRow], seen: &mut Vec<String>) -> usize {
    if q.instance() != instance { return 0; }
    let start = q.items().len();
    for row in rows {
        if seen.len() == LIMIT { break; }
        let id = row.song_id.as_str();
        if seen.iter().any(|s| s == id) || q.items().iter().any(|i| i.id == id) { continue; }
        seen.push(id.to_owned());
        q.extend([item(row)]);
    }
    q.items().len() - start
}

fn parse(data: &Value, saved: bool) -> Option<Vec<MomentRow>> {
    let tracks = data.as_array()?;
    if tracks.len() > if saved { 32 } else { 12 } { return None; }
    tracks.iter().map(|row| {
        let track = crate::hub::playable(row)?;
        let start = i32::try_from(row["start_s"].as_u64()?).ok()?;
        let end = i32::try_from(row["end_s"].as_u64()?).ok()?;
        let seconds = i32::try_from(track.duration_s).ok()?;
        if track.nd_song_id.is_empty() || track.title.is_empty() || !(4..=30).contains(&(end - start)) || end > seconds {
            return None;
        }
        let mut label = stamp(start, end);
        if !saved {
            let score = row["similarity"].as_f64().filter(|x| (0.0..=1.0).contains(x))?;
            label.push_str(&format!("  ·  сходство {:.0}%", 100. * score));
        }
        Some(MomentRow {
            song_id: track.nd_song_id.into(), title: track.title.into(), artist: track.artist.into(),
            album: track.album.into(), seconds, start, end, label: label.into(),
        })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_drag_and_click_at_the_end_keep_a_complete_selection() {
        assert_eq!(bounds(180, 120, 10), (90, 120));
        assert_eq!(bounds(180, 20, 32), (20, 32));
        assert_eq!(bounds(180, 180, 180), (165, 180));
        assert_eq!(bounds(6, 1, 0), (0, 4));
        assert_eq!(bounds(6, 5, 5), (0, 6));
    }

    #[test]
    fn continuation_never_replaces_playback_or_crosses_queues() {
        let rows = parse(&json!([
            {"nd_song_id":"one","title":"A","duration_s":30,"similarity":0.9,"start_s":8,"end_s":18},
            {"nd_song_id":"two","title":"B","duration_s":60,"similarity":0.8,"start_s":0,"end_s":10}
        ]), false).unwrap();
        let mut q = queue::Queue::from_tracks("Волна", vec![item(&rows[0])]);
        q.select(0);
        let mut seen = vec!["one".into()];
        let token = q.current_token();
        let instance = q.instance();
        assert_eq!(append(&mut q, instance, &rows, &mut seen), 1);
        assert_eq!(q.current_token(), token);
        assert_eq!(q.peek_next().unwrap().listen_ref, "nd:two");
        q.remove(1);
        assert_eq!(append(&mut q, instance, &rows, &mut seen), 0);
        let mut other = queue::Queue::from_tracks("Волна", vec![item(&rows[0])]);
        assert_eq!(append(&mut other, instance, &rows, &mut Vec::new()), 0);
        assert_eq!(other.items().len(), 1);
    }

    #[test]
    fn reject_unplayable_or_out_of_bounds_matches() {
        let mut data = json!([{"ref":"dz:1", "title":"A", "start_s":75, "end_s":90,
                               "duration_s":90, "similarity":0.7}]);
        assert!(parse(&data, false).is_none());
        data[0]["nd_song_id"] = json!("one");
        data[0]["end_s"] = json!(91);
        assert!(parse(&data, false).is_none());
    }
}
