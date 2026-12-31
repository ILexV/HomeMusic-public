//! Separate, measured directions. Only explicit play or wave actions change the queue.
use std::collections::HashSet;
use std::rc::Rc;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{dna::AXES, feature_context::Context, hub, queue, MusicWorlds, StudioWindow, WorldAxis, WorldRow, WorldSong};

const INVALID: &str = "Хаб вернул неполные данные. Обновите направления.";

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { ctx: ctx.clone(), window: window.as_weak() });
    let panel = window.global::<MusicWorlds>();
    let weak = Rc::downgrade(&state);
    panel.on_request(move |save| {
        if let Some(state) = weak.upgrade() { state.request(save); }
    });
    let weak = window.as_weak();
    panel.on_choose(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let panel = window.global::<MusicWorlds>();
        if panel.get_dirty() || panel.get_busy() { return; }
        if let Some(world) = panel.get_worlds().row_data(index as usize) { select(&panel, world); }
    });
    let weak = window.as_weak();
    panel.on_adjust(move |index, value| {
        let Some(window) = weak.upgrade() else { return };
        let panel = window.global::<MusicWorlds>();
        if panel.get_busy() || !(-100..=100).contains(&value) { return; }
        let rows = panel.get_draft();
        if let Some(mut row) = rows.row_data(index as usize) {
            if row.bias == value { return; }
            row.bias = value;
            rows.set_row_data(index as usize, row);
            mark_draft(&panel);
        }
    });
    let weak = window.as_weak();
    panel.on_restore(move |clear| {
        let Some(window) = weak.upgrade() else { return };
        let panel = window.global::<MusicWorlds>();
        if panel.get_busy() { return; }
        panel.set_draft(draft(&panel.get_current(), clear));
        mark_draft(&panel);
    });
    let weak = Rc::downgrade(&state);
    panel.on_play(move |sources, index| {
        if let Some(state) = weak.upgrade() { state.play(sources, index); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_wave(move || {
        let Some(state) = weak.upgrade() else { return };
        let Some(window) = state.window.upgrade() else { return };
        let panel = window.global::<MusicWorlds>();
        let world = panel.get_current();
        if panel.get_busy() || panel.get_dirty() || world.sources.row_count() < 3 { return; }
        let ids = world.sources.iter().take(12).map(|s| s.song_id.to_string()).collect();
        // An empty object deliberately suppresses the global DNA preferences too.
        crate::blend::start_tuned(&state.ctx, &window, ids, axes_value(&world.axes));
    });
    state
}

fn draft(world: &WorldRow, clear: bool) -> ModelRc<WorldAxis> {
    let rows: Vec<_> = world.axes.iter().map(|mut row| {
        if clear { row.bias = 0; }
        row
    }).collect();
    ModelRc::new(VecModel::from(rows))
}

fn mark_draft(panel: &MusicWorlds<'_>) {
    let current = panel.get_current();
    let changed = panel.get_draft().iter().zip(current.axes.iter()).any(|(a, b)| a.bias != b.bias);
    panel.set_dirty(changed);
    panel.set_status(if changed { "Сохраните поправки или отмените их перед переключением и запуском.".into() }
                     else { Default::default() });
}

fn select(panel: &MusicWorlds<'_>, world: WorldRow) {
    panel.set_draft(draft(&world, false));
    panel.set_current(world);
    panel.set_dirty(false);
    panel.set_status(Default::default());
}

fn axes_value(rows: &ModelRc<WorldAxis>) -> Value {
    let mut axes = json!({});
    for (row, (key, ..)) in rows.iter().zip(AXES) {
        if row.bias != 0 {
            axes[key] = json!({"high": row.bias > 0, "strength": row.bias.abs()});
        }
    }
    axes
}

impl State {
    fn request(&self, save: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicWorlds>();
        if panel.get_busy() || save != panel.get_dirty() { return; }
        let selected = panel.get_current().id.to_string();
        let axes = save.then(|| axes_value(&panel.get_draft()));
        panel.set_busy(true);
        panel.set_status(if save { "Сохраняем ДНК направления и обновляем рекомендации…" }
                         else { "Сравниваем звучание любимых песен из библиотеки…" }.into());
        let weak = self.window.clone();
        let client = self.ctx.hub.hub.clone();
        std::thread::spawn(move || {
            let reply = match &axes {
                Some(value) => client.send("PUT", &format!("/api/worlds/{selected}"), Some(json!({"axes": value}))),
                None => client.send("POST", "/api/worlds", None),
            };
            let _ = weak.upgrade_in_event_loop(move |window| {
                let panel = window.global::<MusicWorlds>();
                panel.set_busy(false);
                match reply.and_then(|body| parse(&body, &selected, axes.as_ref()).ok_or_else(|| INVALID.to_owned())) {
                    Ok((worlds, active, summary, note)) => {
                        panel.set_worlds(ModelRc::new(VecModel::from(worlds)));
                        select(&panel, active);
                        panel.set_summary(summary.into());
                        panel.set_note(note.into());
                        if save { panel.set_status("ДНК сохранена только для этого направления.".into()); }
                    }
                    Err(error) => {
                        if !save {
                            panel.set_worlds(ModelRc::default());
                            panel.set_summary(Default::default());
                            panel.set_note(Default::default());
                            select(&panel, WorldRow::default());
                        }
                        panel.set_status(error.into());
                    }
                }
            });
        });
    }

    fn play(&self, sources: bool, index: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicWorlds>();
        if panel.get_busy() || panel.get_dirty() { return; }
        let world = panel.get_current();
        let songs = if sources { world.sources } else { world.recommendations };
        if index as usize >= songs.row_count() { return; }
        let items = songs.iter().map(|s| queue::Item {
            id: s.song_id.to_string(), listen_ref: format!("nd:{}", s.song_id),
            title: s.title.to_string(), artist: s.artist.to_string(), album: s.album.to_string(),
            duration_s: s.seconds as u32, path: String::new(), meta: String::new(),
        }).collect();
        let mut queue = queue::Queue::from_tracks(format!("Направление · {}", world.name), items);
        queue.set_context("library");
        queue.set_smart_enabled(self.ctx.queue.borrow().smart_enabled());
        queue.select(index as usize);
        self.ctx.replace_queue(queue, Some(queue::Start::Manual));
        panel.set_status("Выбранный список открыт в плеере.".into());
    }
}

fn songs<'a>(rows: &'a [Value], seen: &mut HashSet<&'a str>, sources: bool) -> Option<ModelRc<WorldSong>> {
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let id = row["nd_song_id"].as_str()?;
        if id.is_empty() || id.chars().count() > 64 || id.chars().any(|c| c.is_whitespace() || matches!(c, '/' | '\\' | ':' | '\0'))
            || !seen.insert(id) { return None; }
        let track = hub::playable(row)?;
        let cosine = row["cosine"].as_f64()?;
        let liked = row["liked"].as_bool()?;
        if track.nd_song_id != id || track.title.is_empty() || !(1..=i32::MAX as u32).contains(&track.duration_s)
            || !(0.0..=1.0).contains(&cosine) || liked && !sources { return None; }
        let evidence = if liked { "Лайк" } else if sources { "Из истории" } else { "Новое" };
        result.push(WorldSong {
            song_id: id.into(), title: track.title.into(), artist: track.artist.into(), album: track.album.into(),
            seconds: track.duration_s as i32,
            detail: format!("{evidence} · сходство {cosine:.2}").replace('.', ",").into(),
        });
    }
    Some(ModelRc::new(VecModel::from(result)))
}

fn axes(row: &Value, count: usize) -> Option<ModelRc<WorldAxis>> {
    let settings = row["settings"]["axes"].as_object()?;
    if settings.keys().any(|k| !AXES.iter().any(|(name, ..)| *name == k)) { return None; }
    let mut rows = Vec::with_capacity(AXES.len());
    for (key, title, low, high) in AXES {
        let measurement = &row["measured"][key];
        let n = measurement["count"].as_u64()?;
        if n > count as u64 { return None; }
        let label = match measurement.get("value")? {
            Value::Null if n < 3 => "Мало данных",
            v => {
                let tilt = v.as_f64()?;
                if n < 3 || !(-1.00001..=1.00001).contains(&tilt) { return None; }
                if tilt.abs() < 0.08 { "Без уклона" } else if tilt > 0.0 { high } else { low }
            }
        };
        let bias = if let Some(setting) = settings.get(key) {
            let amount = setting["strength"].as_u64()?;
            if amount > 100 { return None; }
            if setting["high"].as_bool()? { amount as i32 } else { -(amount as i32) }
        } else { 0 };
        rows.push(WorldAxis { title: title.into(), low_label: low.into(), high_label: high.into(),
                              reading: format!("{label} · {n}").into(), bias });
    }
    Some(ModelRc::new(VecModel::from(rows)))
}

type Parsed = (Vec<WorldRow>, WorldRow, String, String);

fn parse(body: &Value, selected: &str, saved: Option<&Value>) -> Option<Parsed> {
    let sampled = body["sampled"].as_u64()?;
    let embedded = body["embedded"].as_u64()?;
    let raw = body["worlds"].as_array()?;
    if !(15..=160).contains(&sampled) || !(15..=sampled).contains(&embedded) || !(2..=5).contains(&raw.len()) { return None; }
    let mut worlds = Vec::with_capacity(raw.len());
    let mut ids = HashSet::new();
    let mut seen = HashSet::new();
    let mut total = 0;
    for row in raw {
        let id = row["id"].as_str()?;
        let name = row["name"].as_str()?.trim();
        let core = row["sources"].as_array()?;
        let recommendations = row["recommendations"].as_array()?;
        total += core.len();
        if id.len() != 20 || !id.bytes().all(|b| b.is_ascii_hexdigit()) || !ids.insert(id) || name.is_empty()
            || core.len() < 3 || total > embedded as usize || recommendations.len() > 12 { return None; }
        worlds.push(WorldRow {
            id: id.into(), name: name.into(), note: row["note"].as_str()?.into(),
            sources: songs(core, &mut seen, true)?, recommendations: songs(recommendations, &mut seen, false)?,
            axes: axes(row, core.len())?,
        });
    }
    let active = worlds.iter().find(|w| w.id.as_str() == selected);
    if let Some(expected) = saved {
        if &axes_value(&active?.axes) != expected { return None; }
    }
    let active = active.unwrap_or(&worlds[0]).clone();
    let summary = format!("Аудиоанализ: {embedded} из {sampled} · в ядрах: {total}");
    Some((worlds, active, summary, body["note"].as_str()?.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changing_a_draft_does_not_change_the_wave_or_another_direction() {
        let mut row = json!({"measured":{},"settings":{"axes":{"bass":{"high":false,"strength":70}}}});
        for (name, ..) in AXES { row["measured"][name] = json!({"count":1,"value":null}); }
        let world = WorldRow { axes: axes(&row, 4).unwrap(), ..Default::default() };
        let pending = draft(&world, false);
        let mut first = pending.row_data(0).unwrap();
        assert_eq!(first.bias, -70);
        assert!(first.reading.as_str().starts_with("Мало данных"));
        first.bias = 50;
        pending.set_row_data(0, first);
        assert_eq!(axes_value(&world.axes), row["settings"]["axes"]);
        assert_eq!(axes_value(&pending), json!({"bass":{"high":true,"strength":50}}));
        assert_eq!(axes_value(&draft(&world, true)), json!({}));
        row["measured"]["vocals"]["value"] = json!(0.8);
        assert!(axes(&row, 4).is_none());
    }

    #[test]
    fn a_library_recording_cannot_cross_groups_or_become_its_own_recommendation() {
        let mut seen = HashSet::new();
        let rows = [json!({"title":"A", "duration_s":150,"nd_song_id":"a","cosine":0.9,"liked":false})];
        let core = songs(&rows, &mut seen, true).unwrap();
        assert_eq!(core.row_data(0).unwrap().song_id.as_str(), "a");
        assert!(songs(&rows, &mut seen, false).is_none());
        let mut invalid = rows.clone();
        invalid[0]["nd_song_id"] = json!("nd:other");
        assert!(songs(&invalid, &mut seen, true).is_none());
    }
}
