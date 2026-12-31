//! Library-only journey preview. Search and planning never mutate the playing queue.
use std::collections::HashSet;
use std::rc::Rc;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{feature_context::Context, hub, queue, JourneySong, JourneyStep, MusicJourney, StudioWindow};

const INVALID: &str = "Хаб вернул неполный маршрут. Обновите Хаб и постройте маршрут заново.";

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { ctx: ctx.clone(), window: window.as_weak() });
    let panel = window.global::<MusicJourney>();
    let weak = Rc::downgrade(&state);
    panel.on_search(move || {
        if let Some(state) = weak.upgrade() { state.search(); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_pick(move |first, index| {
        if let Some(state) = weak.upgrade() { state.pick(first, index); }
    });
    let weak = window.as_weak();
    panel.on_swap(move || {
        let Some(window) = weak.upgrade() else { return };
        let panel = window.global::<MusicJourney>();
        if panel.get_busy() { return; }
        let first = panel.get_first();
        panel.set_first(panel.get_last());
        panel.set_last(first);
        clear(&panel);
    });
    let weak = Rc::downgrade(&state);
    panel.on_build(move || {
        if let Some(state) = weak.upgrade() { state.build(); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_place(move |play| {
        if let Some(state) = weak.upgrade() { state.place(play); }
    });
    state
}

fn clear(panel: &MusicJourney<'_>) {
    panel.set_rows(ModelRc::default());
    panel.set_summary(Default::default());
    panel.set_notes(Default::default());
    panel.set_status(Default::default());
}

fn song(id: &str, title: &str, artist: &str, album: &str, seconds: u32) -> JourneySong {
    JourneySong {
        song_id: id.into(), title: title.into(), artist: artist.into(), album: album.into(),
        seconds: seconds as i32,
        duration: if seconds == 0 { Default::default() } else { queue::total_clock(seconds.into()).into() },
    }
}

impl State {
    fn search(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicJourney>();
        if panel.get_busy() { return; }
        let query = panel.get_query().trim().to_owned();
        panel.set_searching(true);
        panel.set_matches(ModelRc::default());
        if query.is_empty() || query.chars().count() > 512 {
            panel.set_status("Введите от 1 до 512 символов для поиска.".into());
            return;
        }
        panel.set_busy(true);
        panel.set_status(Default::default());
        let weak = self.window.clone();
        let client = self.ctx.hub.hub.clone();
        std::thread::spawn(move || {
            let result = client.search(&query, true);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let panel = window.global::<MusicJourney>();
                panel.set_busy(false);
                match result {
                    Ok(hits) => {
                        let rows: Vec<_> = hits.iter().filter(|h| !h.nd_song_id.is_empty() && h.duration_s > 0)
                            .map(|h| song(&h.nd_song_id, &h.title, &h.artist, &h.album, h.duration_s)).collect();
                        if rows.is_empty() {
                            panel.set_status("Нет подходящих песен с известной длительностью. Измените запрос.".into());
                        }
                        panel.set_matches(ModelRc::new(VecModel::from(rows)));
                    }
                    Err(error) => panel.set_status(error.into()),
                }
            });
        });
    }

    fn pick(&self, first: bool, index: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicJourney>();
        if panel.get_busy() { return; }
        let point = if index < 0 {
            let queue = self.ctx.queue.borrow();
            let Some(item) = queue.current() else {
                panel.set_status("В очереди нет текущей песни. Найдите её в библиотеке.".into());
                return;
            };
            let id = if item.id.is_empty() { item.listen_ref.strip_prefix("nd:").unwrap_or("") } else { &item.id };
            if id.is_empty() {
                panel.set_status("Текущая песня не связана с библиотекой. Найдите библиотечную версию.".into());
                return;
            }
            song(id, &item.title, &item.artist, &item.album, item.duration_s)
        } else {
            let Some(hit) = panel.get_matches().row_data(index as usize) else { return };
            hit
        };
        let other = if first { panel.get_last() } else { panel.get_first() };
        if other.song_id == point.song_id {
            panel.set_status("Выберите разные песни для начала и конца.".into());
            return;
        }
        clear(&panel);
        if first { panel.set_first(point); } else { panel.set_last(point); }
    }

    fn build(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicJourney>();
        if panel.get_busy() { return; }
        let start = panel.get_first().song_id.to_string();
        let end = panel.get_last().song_id.to_string();
        if start.is_empty() || end.is_empty() || start == end { return; }
        let minutes = panel.get_minutes();
        let smoothness = panel.get_smoothness();
        let unfamiliar = panel.get_unfamiliar();
        clear(&panel);
        panel.set_searching(false);
        panel.set_matches(ModelRc::default());
        panel.set_busy(true);
        let client = self.ctx.hub.hub.clone();
        let weak = self.window.clone();
        std::thread::spawn(move || {
            let result = client.journey(&start, &end, minutes, smoothness, unfamiliar);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let panel = window.global::<MusicJourney>();
                panel.set_busy(false);
                match result {
                    Ok(preview) => {
                        panel.set_built_minutes(minutes);
                        panel.set_built_smoothness(smoothness);
                        panel.set_built_unfamiliar(unfamiliar);
                        panel.set_summary(preview.summary.into());
                        panel.set_notes(preview.notes.into());
                        let rows: Vec<_> = preview.steps.into_iter().map(JourneyStep::from).collect();
                        panel.set_rows(ModelRc::new(VecModel::from(rows)));
                    }
                    Err(error) => panel.set_status(error.into()),
                }
            });
        });
    }

    fn place(&self, play: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicJourney>();
        let rows = panel.get_rows();
        if panel.get_busy() || panel.get_searching() || panel.get_stale() || rows.row_count() == 0 { return; }
        // Play the exact library versions whose vectors were compared, not catalog previews.
        let items = rows.iter().map(|step| queue::Item {
            id: step.song.song_id.to_string(), listen_ref: format!("nd:{}", step.song.song_id),
            title: step.song.title.to_string(), artist: step.song.artist.to_string(), album: step.song.album.to_string(),
            duration_s: step.song.seconds as u32, path: String::new(), meta: String::new(),
        });
        if play {
            let mut ordered = queue::Queue::from_tracks("Музыкальный маршрут", items.collect());
            ordered.set_context("library");
            ordered.set_smart_enabled(self.ctx.queue.borrow().smart_enabled());
            ordered.select(0);
            self.ctx.replace_queue(ordered, Some(queue::Start::Manual));
            panel.set_status("Маршрут открыт в плеере.".into());
        } else if let Some(ui) = self.ctx.ui.upgrade() {
            crate::cancel_queue_load(&ui, &self.ctx.hub);
            let mut queue = self.ctx.queue.borrow_mut();
            let start = queue.items().len();
            queue.extend(items);
            let end = queue.items().len();
            queue.set_source(start..end, "library");
            if start == 0 { queue.select(0); }
            drop(queue);
            self.ctx.hub.album_id.borrow_mut().clear();
            self.ctx.refresh_queue();
            panel.set_status(format!("В конец очереди добавлено: {}.", rows.row_count()).into());
        }
    }
}

struct Preview {
    summary: String,
    notes: String,
    steps: Vec<Step>,
}

struct Step {
    track: hub::Playable,
    familiar: bool,
    cosine: Option<f64>,
}

impl From<Step> for JourneyStep {
    fn from(step: Step) -> Self {
        let t = step.track;
        Self {
            song: song(&t.nd_song_id, &t.title, &t.artist, &t.album, t.duration_s),
            evidence: match step.cosine {
                None => "Исходное звучание".into(),
                Some(cos) => format!("Сходство с предыдущей: {cos:.3}").replace('.', ",").into(),
            },
            familiar: step.familiar,
        }
    }
}

impl hub::Hub {
    fn journey(&self, start: &str, end: &str, minutes: i32, smoothness: i32, unfamiliar: i32) -> Result<Preview, String> {
        let body = self.send("POST", "/api/journey", Some(json!({
            "start": start, "end": end, "minutes": minutes, "smoothness": smoothness, "unfamiliar": unfamiliar,
        })))?;
        parse(&body, start, end, minutes).ok_or_else(|| INVALID.to_owned())
    }
}

fn parse(body: &Value, start: &str, end: &str, minutes: i32) -> Option<Preview> {
    let rows = body["tracks"].as_array()?;
    if !(3..=50).contains(&rows.len()) || rows.first()?["nd_song_id"] != start || rows.last()?["nd_song_id"] != end
        || body["target_s"].as_i64()? != i64::from(minutes) * 60 { return None; }
    let mut steps = Vec::with_capacity(rows.len());
    let mut seen = HashSet::with_capacity(rows.len());
    let mut total = 0_u64;
    let mut new = 0_usize;
    for (i, row) in rows.iter().enumerate() {
        let id = row["nd_song_id"].as_str()?;
        let track = hub::playable(row)?;
        if id.is_empty() || id != track.nd_song_id || !seen.insert(id) || track.title.is_empty()
            || !(1..=i32::MAX as u32).contains(&track.duration_s) { return None; }
        let cosine = if i == 0 {
            if !row["cosine"].is_null() { return None; }
            None
        } else {
            Some(row["cosine"].as_f64().filter(|v| (-1.0..=1.0).contains(v))?)
        };
        let familiar = row["familiar"].as_bool()?;
        if i > 0 && i + 1 < rows.len() && !familiar { new += 1; }
        total += u64::from(track.duration_s);
        steps.push(Step { track, familiar, cosine });
    }
    if body["duration_s"].as_u64()? != total || body["unfamiliar_count"].as_u64()? != new as u64 { return None; }
    let notes = body["notes"].as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join("\n");
    let summary = format!("{} · песен: {} · незнакомых: {}/{}", queue::total_clock(total), rows.len(), new, rows.len() - 2);
    Some(Preview { summary, notes, steps })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_substitutions_repetitions_and_missing_transition_evidence() {
        let result = json!({"target_s":600, "duration_s":600, "unfamiliar_count":1, "notes":[], "tracks":[
            {"nd_song_id":"a", "title":"A", "duration_s":200, "familiar":false, "cosine":null},
            {"nd_song_id":"b", "title":"B", "duration_s":200, "familiar":false, "cosine":-0.35},
            {"nd_song_id":"c", "title":"C", "duration_s":200, "familiar":true, "cosine":0.0}
        ]});
        let route = parse(&result, "a", "c", 10).unwrap();
        assert_eq!(route.steps[1].cosine, Some(-0.35));
        assert_eq!(route.steps[2].cosine, Some(0.0));
        assert!(parse(&result, "a", "b", 10).is_none());
        for (field, value) in [("nd_song_id", json!("c")), ("cosine", Value::Null), ("cosine", json!(1.1)), ("duration_s", json!(100))] {
            let mut invalid = result.clone();
            invalid["tracks"][1][field] = value;
            assert!(parse(&invalid, "a", "c", 10).is_none());
        }
    }
}
