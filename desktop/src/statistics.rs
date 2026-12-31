//! Studio statistics are private to the authenticated Hub session. The projection is fetched on demand.
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use serde_json::Value;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::{feature_context::Context, hub::Hub, ListeningStats, StatDay, StatPoint, StatRow, StudioWindow};

const PERIODS: [&str; 4] = ["today", "week", "month", "year"];
const INVALID: &str = "Хаб вернул неполные данные статистики. Проверьте версию Хаба.";

pub(crate) struct State {
    client: Arc<Hub>,
    window: slint::Weak<StudioWindow>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { client: ctx.hub.hub.clone(), window: window.as_weak() });
    let panel = window.global::<ListeningStats>();
    let weak = Rc::downgrade(&state);
    panel.on_refresh(move || {
        if let Some(state) = weak.upgrade() { state.request(false); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_refresh_map(move || {
        if let Some(state) = weak.upgrade() { state.request(true); }
    });
    state
}

impl Hub {
    fn statistics(&self, period: &str, offset: i32) -> Result<Value, String> {
        self.send("GET", &format!("/api/statistics?period={period}&offset={offset}"), None)
    }

    fn sound_map(&self) -> Result<Value, String> {
        self.send("GET", "/api/statistics/map", None)
    }
}

impl State {
    fn request(&self, map: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<ListeningStats>();
        let period = panel.get_period() as usize;
        let offset = panel.get_period_offset();
        // Separate in-flight slots: waiting for the embedder never locks the calendar.
        if map {
            if panel.get_map_busy() { return; }
            panel.set_map_busy(true);
        } else {
            if panel.get_busy() { return; }
            panel.set_busy(true);
        }
        let client = self.client.clone();
        let weak = self.window.clone();
        std::thread::spawn(move || {
            let reply = if map { client.sound_map() } else { client.statistics(PERIODS[period], offset) };
            let _ = weak.upgrade_in_event_loop(move |window| {
                let ui = window.global::<ListeningStats>();
                let status = match reply {
                    Ok(body) if map => show_map(&ui, &body).unwrap_or_else(|| INVALID.into()),
                    Ok(body) => match show_report(&ui, &body) {
                        Some(()) => String::new(),
                        None => INVALID.into(),
                    },
                    Err(error) => format!("Не удалось загрузить статистику. {error}"),
                };
                if map {
                    ui.set_map_status(status.into());
                    ui.set_map_busy(false);
                } else {
                    ui.set_status(status.into());
                    ui.set_busy(false);
                }
            });
        });
    }
}

fn duration(ms: u64) -> String {
    match ms / 60_000 {
        0 if ms == 0 => "0 мин".into(),
        0 if ms < 1000 => "< 1 с".into(),
        0 => format!("{} с", ms / 1000),
        m if m < 60 => format!("{m} мин"),
        m => format!("{} ч {:02} мин", m / 60, m % 60),
    }
}

fn date(iso: &str) -> Option<String> {
    let (y, rest) = iso.split_once('-')?;
    let (m, d) = rest.split_once('-')?;
    Some(format!("{d}.{m}.{y}"))
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn row(title: &str, detail: &str, value: &str) -> StatRow {
    StatRow { title: title.into(), detail: detail.into(), value: value.into(), ..Default::default() }
}

fn ranking(data: &Value, field: &str) -> Option<Vec<StatRow>> {
    let rows = data[field].as_array()?;
    let mut output = Vec::with_capacity(rows.len());
    for item in rows {
        let artist = item["artist"].as_str()?;
        let line = match field {
            "changes" => {
                let before = item["before"].as_f64()? * 100.;
                let after = item["after"].as_f64()? * 100.;
                let mut line = row(artist, if before < after { "Чаще" } else { "Реже" },
                                   &format!("{before:.1} % → {after:.1} %").replace('.', ","));
                line.ratio = (after - before).abs() as f32 / 100.;
                line.tone = if before < after { 1 } else { 2 };
                line
            }
            "adopted" => {
                let source = match item["source"].as_str()? {
                    "mix" => "Микс дня", "wave" => "Моя волна", "smart" => "Умное перемешивание", _ => return None,
                };
                let reason = match item["reason"].as_str()? {
                    "like" => "Лайк", "returns" => "Выбрано повторно", _ => return None,
                };
                row(item["title"].as_str()?, &format!("{source}  ·  {artist}"), reason)
            }
            _ => {
                let artist_row = matches!(field, "top_artists" | "new");
                let count_key = if artist_row { "heard" } else { "count" };
                let count = item[count_key].as_u64()?;
                let mut line = if artist_row {
                    row(artist, &format!("Треков: {}", item["tracks"].as_u64()?), &count.to_string())
                } else {
                    row(item["title"].as_str()?, artist, &count.to_string())
                };
                line.ratio = count as f32 / rows[0][count_key].as_u64()?.max(1) as f32;
                line
            }
        };
        output.push(line);
    }
    Some(output)
}

fn show_report(ui: &ListeningStats<'_>, data: &Value) -> Option<()> {
    let times = PERIODS.iter().map(|key| Some(SharedString::from(duration(data["current_ms"][*key].as_u64()?))))
        .collect::<Option<Vec<_>>>()?;
    let days = data["by_day"].as_array()?;
    if days.is_empty() || days.len() > 366 { return None; }
    let first = date(days.first()?["date"].as_str()?)?;
    let last = date(days.last()?["date"].as_str()?)?;
    let range = if first == last { last } else { format!("{first} — {last}") };
    let zone = data["timezone"].as_str()?;
    let previous = date(data["previous_start"].as_str()?)?;
    let peak = days.iter().map(|d| d["listened_ms"].as_u64().unwrap_or(0)).max()?;
    let mut cells = Vec::with_capacity(days.len());
    let (mut total, mut heard, mut active, mut best) = (0u64, 0u64, 0, 0);
    for (i, d) in days.iter().enumerate() {
        let ms = d["listened_ms"].as_u64()?;
        let count = d["heard"].as_u64()?;
        let iso = d["date"].as_str()?;
        let number = iso.rsplit('-').next()?.parse::<i32>().ok()?;
        total = total.checked_add(ms)?;
        heard = heard.checked_add(count)?;
        if count > 0 { active += 1; }
        if (ms, count) > (days[best]["listened_ms"].as_u64()?, days[best]["heard"].as_u64()?) { best = i; }
        let intensity = if ms > 0 { (ms as f32 / peak as f32).sqrt() } else if count > 0 { 0.12 } else { 0. };
        cells.push(StatDay { number, intensity,
            caption: format!("{}    ·    {}    ·    Прослушиваний: {count}", date(iso)?, duration(ms)).into() });
    }
    let artists = ranking(data, "top_artists")?;
    let tracks = ranking(data, "top_tracks")?;
    let adopted = ranking(data, "adopted")?;
    let new = ranking(data, "new")?;
    let new_count = data["new_artists"].as_u64()?;
    let adopted_count = data["adopted_count"].as_u64()?;
    let artist_count = data["unique_artists"].as_u64()?;
    let track_count = data["unique_tracks"].as_u64()?;
    let mut stories = Vec::new();
    if total > 0 || heard > 0 {
        stories.push(row(&duration(total), &format!("Активных дней: {active}   ·   Прослушиваний: {heard}"), "Измеренное время с музыкой"));
        if let Some(a) = artists.first() {
            stories.push(row(&a.title, &format!("Прослушиваний: {}   ·   Всего исполнителей: {artist_count}", a.value), "Исполнитель № 1"));
        }
        if let Some(t) = tracks.first() {
            stories.push(row(&t.title, &format!("{}   ·   Прослушиваний: {}", t.detail, t.value), "На повторе"));
        }
        if let Some(a) = new.first() {
            stories.push(row(&a.title, &format!("Новых исполнителей за период: {new_count}"), "Открытие периода"));
        }
        if let Some(t) = adopted.first() {
            stories.push(row(&t.title, &format!("{}   ·   {}", t.detail, t.value), "Рекомендация, которая прижилась"));
        }
        stories.push(row(&date(days[best]["date"].as_str()?)?,
            &format!("{}   ·   Прослушиваний: {}", duration(peak), days[best]["heard"]), "Самый музыкальный день"));
    }
    ui.set_weekday(i32::try_from(data["first_weekday"].as_u64()?).ok()?);
    ui.set_earlier(data["has_earlier"].as_bool()?);
    ui.set_range_label(format!("{range}   ·   {zone}").into());
    ui.set_comparison(format!("Доля прослушиваний среди известных исполнителей: предыдущий период с {previous} → выбранный период. Дней в каждом: {}.", days.len()).into());
    ui.set_summary(format!("Прослушиваний: {heard}    ·    Треков: {track_count}    ·    Исполнителей: {artist_count}").into());
    ui.set_calendar_summary(format!("{}   ·   Активных дней: {active} из {}", duration(total), days.len()).into());
    ui.set_peak_day(best as i32);
    ui.set_times(model(times));
    ui.set_days(model(cells));
    ui.set_artists(model(artists));
    ui.set_tracks(model(tracks));
    ui.set_skipped(model(ranking(data, "skipped")?));
    ui.set_changes(model(ranking(data, "changes")?));
    ui.set_discoveries(model(new));
    ui.set_new_count(new_count.to_string().into());
    ui.set_adopted(model(adopted));
    ui.set_adopted_count(adopted_count.to_string().into());
    ui.set_stories(model(stories));
    Some(())
}

// Preserve distances, including a degenerate projection with identical or collinear songs.
fn scatter(data: &Value) -> Option<(Vec<StatPoint>, Vec<StatRow>)> {
    let mut groups = Vec::new();
    let mut ids = HashMap::new();
    for (i, facet) in data["facets"].as_array()?.iter().enumerate() {
        let artists = facet["artists"].as_array()?.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" · ");
        let title = if artists.is_empty() { format!("Группа {}", i + 1) } else { artists };
        ids.insert(facet["id"].as_str()?, i as i32);
        groups.push(row(&title, "", ""));
    }
    let rows = data["points"].as_array()?;
    let mut points = Vec::with_capacity(rows.len());
    let mut counts = vec![0usize; groups.len()];
    let (mut left, mut right, mut low, mut high) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
    for p in rows {
        let x = p["x"].as_f64()? as f32;
        let y = p["y"].as_f64()? as f32;
        let group = p["facet_id"].as_str().and_then(|id| ids.get(id)).copied().unwrap_or(-1);
        if group >= 0 { counts[group as usize] += 1; }
        left = left.min(x); right = right.max(x); low = low.min(y); high = high.max(y);
        let artist = p["artist"].as_str()?;
        let title = p["title"].as_str()?;
        let liked = p["liked"].as_bool()?;
        let mut caption = if artist.is_empty() { title.to_owned() } else { format!("{artist} — {title}") };
        if liked { caption.push_str("   ·   Лайк"); }
        points.push(StatPoint { x, y, group, liked, caption: caption.into(),
            fx: 0.5 + p["fx"].as_f64()? as f32 * 0.5, fy: 0.5 - p["fy"].as_f64()? as f32 * 0.5 });
    }
    let span = (right - left).max(high - low).max(f32::EPSILON);
    for p in &mut points {
        p.x = 0.5 + (p.x - (left + right) * 0.5) / span;
        p.y = 0.5 - (p.y - (low + high) * 0.5) / span;
    }
    for (group, count) in groups.iter_mut().zip(counts) { group.value = count.to_string().into(); }
    Some((points, groups))
}

fn show_map(ui: &ListeningStats<'_>, data: &Value) -> Option<String> {
    if !data["available"].as_bool()? {
        return Some(match data["reason"].as_str()? {
            "embedder_off" => "На Хабе отключён анализ звучания. Для карты нужен сервис аудиоанализа.",
            "model_v1" => "Для карты звучания нужна модель вкуса v2 на Хабе.",
            "embedder_timeout" => "Анализ звучания не успел ответить. Обновите карту позже.",
            _ => "Сервис анализа звучания временно недоступен. Попробуйте обновить карту позже.",
        }.into());
    }
    let (points, groups) = scatter(data)?;
    if points.is_empty() {
        return Some("Для ваших треков ещё нет анализа звучания. Карта появится после обработки на Хабе.".into());
    }
    let suffix = if data["truncated"].as_bool()? { "   ·   Выборка из профиля" } else { "" };
    let missing = data["missing"].as_u64()?;
    ui.set_map_summary(format!("На карте: {}   ·   Без анализа: {missing}{suffix}", points.len()).into());
    ui.set_points(model(points));
    ui.set_groups(model(groups));
    Some(String::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn personal_projection_preserves_aspect_and_inverts_vertical_axis() {
        let data = json!({"facets":[{"id":"b", "artists":["Би-2"]}], "points":[
            {"x":2, "y":-2, "fx":0, "fy":-1, "facet_id":null, "liked":false, "artist":"", "title":"А"},
            {"x":4, "y":2, "fx":0, "fy":1, "facet_id":"b", "liked":true, "artist":"Би-2", "title":"Б"}
        ]});
        let (points, groups) = scatter(&data).unwrap();
        assert_eq!((points[0].x, points[0].y, points[0].group), (0.25, 1., -1));
        assert_eq!((points[1].x, points[1].y, points[1].fy), (0.75, 0., 0.));
        assert_eq!(groups[0].value.as_str(), "1");
    }

    #[test]
    fn singleton_song_stays_centered_without_a_facet() {
        let data = json!({"facets":[], "points":[{"x":12, "y":-4, "fx":0, "fy":0,
            "facet_id":null, "liked":false, "artist":"", "title":"Трек"}]});
        let (points, _) = scatter(&data).unwrap();
        assert_eq!((points[0].x, points[0].y), (0.5, 0.5));
        assert_eq!(points[0].caption.as_str(), "Трек");
    }
}
