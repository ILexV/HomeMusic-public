//! On-demand, account-scoped music archive. No local journal or background polling.
use std::rc::Rc;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{feature_context::Context, hub, queue, MemoryEntry, MemoryList, MemoryPeriod, MusicMemories, StudioWindow};

const INVALID: &str = "Хаб вернул неполный архив. Проверьте версию Хаба.";
const MONTHS: [&str; 12] = ["Январь", "Февраль", "Март", "Апрель", "Май", "Июнь", "Июль", "Август", "Сентябрь", "Октябрь", "Ноябрь", "Декабрь"];

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
}

enum Request {
    Overview,
    Range(Value, String),
    Add(Value),
    Remove(String),
    Playlist(Value, usize),
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { ctx: ctx.clone(), window: window.as_weak() });
    let ui = window.global::<MusicMemories>();
    let weak = Rc::downgrade(&state);
    ui.on_refresh(move || {
        if let Some(state) = weak.upgrade() { state.run(Request::Overview); }
    });
    let weak = window.as_weak();
    ui.on_choose(move |i| {
        if let Some(window) = weak.upgrade() {
            let ui = window.global::<MusicMemories>();
            if let Some(list) = ui.get_cards().row_data(i as usize) {
                select(&ui, list, i);
            }
        }
    });
    let weak = Rc::downgrade(&state);
    ui.on_range(move |start, end, title| {
        if let Some(state) = weak.upgrade() {
            state.period(&start, &end, &title, false);
        }
    });
    let weak = Rc::downgrade(&state);
    ui.on_save_period(move || {
        if let Some(state) = weak.upgrade() {
            if let Some(window) = state.window.upgrade() {
                let ui = window.global::<MusicMemories>();
                state.period(&ui.get_start(), &ui.get_end(), &ui.get_name(), true);
            }
        }
    });
    let weak = Rc::downgrade(&state);
    ui.on_forget(move |id| {
        if let Some(state) = weak.upgrade() { state.run(Request::Remove(id.to_string())); }
    });
    let weak = Rc::downgrade(&state);
    ui.on_play(move |index| {
        if let Some(state) = weak.upgrade() { state.play(index); }
    });
    let weak = Rc::downgrade(&state);
    ui.on_save_playlist(move || {
        if let Some(state) = weak.upgrade() { state.save_playlist(); }
    });
    state
}

impl hub::Hub {
    fn archive(&self, request: &mut Request) -> Result<Value, String> {
        match request {
            Request::Overview => self.send("GET", "/api/memories", None),
            Request::Range(data, _) => self.send("POST", "/api/memories/range", Some(data.take())),
            Request::Add(data) => self.send("POST", "/api/memories/periods", Some(data.take())),
            Request::Remove(id) => self.send("DELETE", &format!("/api/memories/periods/{}", hub::encode(id)), None),
            Request::Playlist(data, _) => self.send("POST", "/api/memories/playlist", Some(data.take())),
        }
    }
}

impl State {
    fn run(&self, mut request: Request) {
        let Some(window) = self.window.upgrade() else { return };
        let ui = window.global::<MusicMemories>();
        if ui.get_busy() { return; }
        ui.set_busy(true);
        ui.set_status(Default::default());
        let weak = self.window.clone();
        let client = self.ctx.hub.hub.clone();
        std::thread::spawn(move || {
            let result = client.archive(&mut request);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let ui = window.global::<MusicMemories>();
                ui.set_busy(false);
                match result {
                    Ok(body) => {
                        if apply(&ui, request, &body).is_none() { ui.set_status(INVALID.into()); }
                    }
                    Err(e) => ui.set_status(e.into()),
                }
            });
        });
    }

    fn period(&self, start: &str, end: &str, title: &str, save: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let ui = window.global::<MusicMemories>();
        let (Some(from), Some(to)) = (iso(start), iso(end)) else {
            ui.set_status("Введите существующие даты в формате ДД.ММ.ГГГГ.".into());
            return;
        };
        if from > to {
            ui.set_status("Начало периода не может быть позже окончания.".into());
        } else if save {
            if !valid_name(title) {
                ui.set_status("Назовите период: от 1 до 64 символов.".into());
                return;
            }
            self.run(Request::Add(json!({"start":from,"end":to,"name":title.trim()})));
        } else {
            ui.set_start(start.into());
            ui.set_end(end.into());
            self.run(Request::Range(json!({"start":from,"end":to}), title.into()));
        }
    }

    fn play(&self, index: i32) {
        let Some(window) = self.window.upgrade() else { return };
        let ui = window.global::<MusicMemories>();
        let list = ui.get_selection();
        if ui.get_busy() || list.playable == 0 { return; }
        let mut selected = (index == -1).then_some(0);
        let mut tracks = Vec::with_capacity(list.playable as usize);
        for (i, row) in list.rows.iter().enumerate() {
            if row.song_id.is_empty() { continue; }
            if index == i as i32 { selected = Some(tracks.len()); }
            tracks.push(queue::Item {
                id: row.song_id.to_string(), listen_ref: row.track_ref.to_string(), title: row.title.to_string(),
                artist: row.artist.to_string(), album: row.album.to_string(), duration_s: row.seconds as u32,
                path: String::new(), meta: String::new(),
            });
        }
        let Some(position) = selected else { return };
        // The persisted queue title need not disclose a private name of a life period.
        let mut queue = queue::Queue::from_tracks("Мой архив", tracks);
        queue.set_context("library");
        queue.set_smart_enabled(self.ctx.queue.borrow().smart_enabled());
        queue.select(position);
        self.ctx.replace_queue(queue, Some(queue::Start::Manual));
        ui.set_status(format!("Открыто в плеере · треков: {}", list.playable).into());
    }

    fn save_playlist(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let ui = window.global::<MusicMemories>();
        let name = ui.get_playlist_name();
        if !valid_name(&name) {
            ui.set_status("Введите название плейлиста: от 1 до 64 символов.".into());
            return;
        }
        let ids: Vec<String> = ui.get_selection().rows.iter().filter(|r| !r.song_id.is_empty())
            .map(|r| r.song_id.to_string()).collect();
        if !ids.is_empty() {
            self.run(Request::Playlist(json!({"name":name.trim(),"song_ids":ids}), ids.len()));
        }
    }
}

fn valid_name(name: &str) -> bool {
    (1..=64).contains(&name.trim().chars().count()) && !name.chars().any(char::is_control)
}

fn iso(local: &str) -> Option<String> {
    let (day, rest) = local.trim().split_once('.')?;
    let (month, year) = rest.split_once('.')?;
    if year.len() != 4 || day.len() > 2 || month.len() > 2 ||
        [day, month, year].iter().any(|s| !s.bytes().all(|b| b.is_ascii_digit())) { return None; }
    let (d, m, y) = (day.parse::<u32>().ok()?, month.parse::<u32>().ok()?, year.parse::<u32>().ok()?);
    let days = match m {
        2 if y % 400 == 0 || (y % 4 == 0 && y % 100 != 0) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        1..=12 => 31,
        _ => return None,
    };
    (y >= 1900 && d > 0 && d <= days).then(|| format!("{y:04}-{m:02}-{d:02}"))
}

fn date(field: &Value) -> Option<String> {
    let (year, rest) = field.as_str()?.split_once('-')?;
    let (month, day) = rest.split_once('-')?;
    Some(format!("{day}.{month}.{year}"))
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn periods(body: &Value) -> Option<ModelRc<MemoryPeriod>> {
    let mut periods = Vec::new();
    for p in body["periods"].as_array()? {
        let (start, end) = (date(&p["start"])?, date(&p["end"])?);
        periods.push(MemoryPeriod {
            title: p["name"].as_str()?.into(), token: p["id"].as_str()?.into(),
            detail: format!("{start} — {end}").into(), start: start.into(), end: end.into(), ..Default::default()
        });
    }
    Some(model(periods))
}

fn months(body: &Value) -> Option<ModelRc<MemoryPeriod>> {
    let months = body["months"].as_array()?;
    let max = months.iter().filter_map(|m| m["heard"].as_u64()).max().unwrap_or(1).max(1);
    let mut rows = Vec::with_capacity(months.len());
    for m in months {
        let (year, rest) = m["start"].as_str()?.split_once('-')?;
        let index = rest.split_once('-')?.0.parse::<usize>().ok()?.checked_sub(1)?;
        let n = m["heard"].as_u64()?;
        rows.push(MemoryPeriod {
            title: format!("{} {year}", MONTHS.get(index)?).into(), detail: format!("Прослушиваний: {n}").into(),
            intensity: n as f32 / max as f32, start: date(&m["start"])?.into(), end: date(&m["end"])?.into(),
            ..Default::default()
        });
    }
    Some(model(rows))
}

fn collection(data: &Value, kind: &str, title: &str) -> Option<MemoryList> {
    let hint = match kind {
        "day" if data["start"].is_null() => "Год назад не было 29 февраля. Выберите другую дату вручную.".into(),
        "day" => format!("{} · Чаще всего в этот день", date(&data["start"])?),
        "artists" => "От 5 прослушиваний за 3 разных дня и более, затем 90 дней тишины. По одной песне на исполнителя.".into(),
        "genres" => "Первая песня каждого жанра в доступной истории. Только записи с жанром в метаданных.".into(),
        _ => format!("{} — {} · По числу прослушиваний", date(&data["start"])?, date(&data["end"])?),
    };
    let mut rows = Vec::new();
    let mut playable = 0;
    for row in data["items"].as_array()? {
        let day = date(&row["date"])?;
        let count = row["count"].as_u64()?;
        let id = row["nd_song_id"].as_str()?;
        let title = row["title"].as_str()?;
        if !id.is_empty() {
            if title.is_empty() || row["blocked"].as_bool()? { return None; }
            playable += 1;
        }
        let detail = match kind {
            "artists" => format!("Прослушиваний артиста: {count} · последнее {day}"),
            "genres" => format!("{} · {day}", row["label"].as_str()?),
            _ => format!("{day} · прослушиваний: {count}"),
        };
        rows.push(MemoryEntry {
            song_id: id.into(), track_ref: row["ref"].as_str()?.into(), title: title.into(),
            artist: row["artist"].as_str()?.into(), album: row["album_title"].as_str()?.into(),
            seconds: i32::try_from(row["duration_s"].as_u64()?).ok()?, detail: detail.into(),
            unavailable: if row["blocked"].as_bool()? { "Исключено" } else { "Вне библиотеки" }.into(),
        });
    }
    let total = data["total"].as_u64()?;
    let available = data["playable"].as_u64()?;
    if available < playable as u64 || total < available || total < rows.len() as u64 { return None; }
    let summary = match kind {
        "artists" if total == 0 => "Пока нет исполнителей, подходящих под эти условия.".into(),
        "genres" if total == 0 => "В истории пока нет треков с известным жанром.".into(),
        _ if total == 0 => "За этот период в архиве нет прослушиваний.".into(),
        _ => format!("Показано: {} из {total} · в подборке: {playable} из {available} доступных", rows.len()),
    };
    Some(MemoryList { title: title.into(), hint: hint.into(), summary: summary.into(), playable, rows: model(rows) })
}

fn select(ui: &MusicMemories<'_>, list: MemoryList, view: i32) {
    ui.set_view(view);
    ui.set_selection(list);
    ui.set_playlist_name(Default::default());
    ui.set_status(Default::default());
}

fn apply(ui: &MusicMemories<'_>, request: Request, body: &Value) -> Option<()> {
    match request {
        Request::Overview => {
            let cards = vec![collection(&body["day"], "day", "Год назад")?,
                             collection(&body["winter"], "winter", "Прошлая зима")?,
                             collection(&body["artists"], "artists", "Давно не слушал")?,
                             collection(&body["genres"], "genres", "Первые жанры")?];
            let periods = periods(body)?;
            let months = months(body)?;
            let today = date(&body["today"])?;
            let zone = body["timezone"].as_str()?;
            let heard = body["heard"].as_u64()?;
            let coverage = if heard == 0 { format!("Пока нет прослушиваний · {zone}") } else {
                format!("С {} · прослушиваний: {heard} · {zone}", date(&body["first"])?)
            };
            let mut warning = String::new();
            if !body["since"].is_null() {
                warning = format!("В обзоре только события с {}. Для более ранних дат соберите период вручную.", date(&body["since"])?);
            }
            if body["month_count"].as_u64()? > months.row_count() as u64 {
                warning.push_str(" На шкале — последние 120 активных месяцев.");
            }
            if ui.get_start().is_empty() && ui.get_end().is_empty() {
                ui.set_start(months.row_data(0).map(|m| m.start).unwrap_or_else(|| today.as_str().into()));
                ui.set_end(today.into());
            }
            ui.set_warning(warning.into());
            ui.set_coverage(coverage.into());
            ui.set_months(months);
            ui.set_periods(periods);
            let i = cards.iter().position(|c| c.playable > 0)
                .or_else(|| cards.iter().position(|c| c.rows.row_count() > 0)).unwrap_or(0);
            select(ui, cards[i].clone(), i as i32);
            ui.set_cards(model(cards));
        }
        Request::Range(_, title) => {
            let title = if title.is_empty() { "Мой период" } else { &title };
            select(ui, collection(body, "range", title)?, -1);
        }
        Request::Add(_) => {
            ui.set_periods(periods(body)?);
            ui.set_name(Default::default());
            ui.set_status("Период сохранён. Выберите его в списке, чтобы собрать песни.".into());
        }
        Request::Remove(_) => {
            ui.set_periods(periods(body)?);
            ui.set_status("Период удалён. История и плейлисты не изменены.".into());
        }
        Request::Playlist(_, expected) => {
            let count = body["count"].as_u64()?;
            if count != expected as u64 || body["id"].as_str()?.is_empty() { return None; }
            ui.set_playlist_name(Default::default());
            ui.set_status(format!("Плейлист создан в Navidrome · треков: {count}").into());
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_respect_calendar_and_reject_invalid_input() {
        assert_eq!(iso("29.2.2000").as_deref(), Some("2000-02-29"));
        for bad in ["29.02.1900", "31.04.2026", "00.12.2026", "1.1.24", "1.+1.2026"] {
            assert!(iso(bad).is_none());
        }
    }

    #[test]
    fn no_preview_or_blocked_song_in_the_playable_count() {
        let entry = json!({"nd_song_id":"", "ref":"dz:17", "title":"Ночь", "artist":"Кино", "count":1,
                           "album_title":"", "blocked":false, "date":"2025-12-31", "duration_s":0});
        let mut data = json!({"items":[entry], "playable":0, "total":1});
        let card = collection(&data, "artists", "Раньше").unwrap();
        assert_eq!(card.playable, 0);
        assert!(card.rows.row_data(0).unwrap().song_id.is_empty());
        data["items"][0]["nd_song_id"] = json!("real");
        data["items"][0]["blocked"] = json!(true);
        data["playable"] = json!(1);
        assert!(collection(&data, "artists", "Раньше").is_none());
    }
}
