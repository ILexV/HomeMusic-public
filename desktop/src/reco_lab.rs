//! Private, read-only recommendation outcomes. Opting in changes diagnostics, never the player.
use std::rc::Rc;
use std::sync::Arc;

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{feature_context::Context, hub::Hub, RecoLab, RecoLabGroup, RecoLabReturn, RecoLabTrend, StudioWindow};

const PATH: &str = "/api/recommendations/lab";
const INVALID: &str = "Хаб вернул неполный отчёт. Проверьте версию Хаба.";

pub(crate) struct State {
    hub: Arc<Hub>,
    window: slint::Weak<StudioWindow>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { hub: ctx.hub.hub.clone(), window: window.as_weak() });
    let weak = Rc::downgrade(&state);
    window.global::<RecoLab>().on_refresh(move || {
        if let Some(state) = weak.upgrade() { state.request(None); }
    });
    let weak = Rc::downgrade(&state);
    window.global::<RecoLab>().on_compare(move |enabled| {
        if let Some(state) = weak.upgrade() { state.request(Some(enabled)); }
    });
    state
}

impl Hub {
    fn recommendation_lab(&self, setting: Option<bool>) -> Result<Value, String> {
        if let Some(enabled) = setting {
            let saved = self.send("PUT", PATH, Some(json!({"enabled": enabled})))
                .map_err(|e| format!("Не удалось подтвердить изменение. Обновите отчёт. {e}"))?;
            if saved["enabled"].as_bool() != setting { return Err(INVALID.into()); }
        }
        self.send("GET", PATH, None).map_err(|e| match setting {
            None => format!("Не удалось загрузить отчёт. {e}"),
            Some(true) => format!("Сравнение включено, но отчёт недоступен. {e}"),
            Some(false) => format!("Сравнение выключено и очищено. Отчёт недоступен. {e}"),
        })
    }
}

impl State {
    fn request(&self, setting: Option<bool>) {
        let Some(window) = self.window.upgrade() else { return };
        let ui = window.global::<RecoLab>();
        if ui.get_busy() { return; }
        ui.set_busy(true);
        ui.set_error("".into());
        let client = self.hub.clone();
        let weak = self.window.clone();
        std::thread::spawn(move || {
            let result = client.recommendation_lab(setting);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let ui = window.global::<RecoLab>();
                let status = result.and_then(|data| show(&ui, &data).ok_or_else(|| INVALID.to_string()));
                ui.set_loaded(status.is_ok());
                if let Err(error) = status { ui.set_error(error.into()); }
                ui.set_busy(false);
            });
        });
    }
}

fn model<T: Clone + 'static>(rows: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows))
}

fn count(n: f64) -> String {
    if n > 0. && n < 0.05 { return "<0,1".into(); }
    format!("{n:.1}").trim_end_matches(".0").replace('.', ",")
}

fn rate(n: f64, total: f64) -> Option<f64> {
    (total > 0.).then(|| n / total)
}

fn percent(value: Option<f64>) -> String {
    value.map(|v| format!("{} %", count(v * 100.))).unwrap_or_else(|| "—".into())
}

fn group(data: &Value) -> Option<RecoLabGroup> {
    let both = |key: &str, base: &str| {
        let line = |row: &Value| {
            let value = row[key].as_f64()?;
            if base.is_empty() { return Some(count(value)); }
            let total = row[base].as_f64()?;
            if base == "plays" { return Some(percent(rate(value, total))); }
            Some(if total > 0. { format!("{}/{}", count(value), count(total)) } else { "—".into() })
        };
        Some(format!("{}\n{}", line(&data["current"])?, line(&data["previous"])?).into())
    };
    Some(RecoLabGroup {
        title: data["title"].as_str()?.into(), count: both("plays", "")?,
        finish: both("completed", "plays")?, skip: both("early", "plays")?,
        liked: both("liked", "mature")?, adopted: both("adopted", "discoveries")?,
        returned: both("returned", "mature")?,
    })
}

fn trend(title: &str, detail: String, current: Option<f64>, previous: Option<f64>) -> RecoLabTrend {
    let change = current.zip(previous).map(|(a, b)| format!("{:+.1} п. п.", (a - b) * 100.).replace('.', ","));
    RecoLabTrend {
        title: title.into(), detail: detail.into(), current: percent(current).into(), previous: percent(previous).into(),
        change: change.unwrap_or_else(|| "—".into()).into(), ratio: current.unwrap_or(-1.) as f32,
        prior: previous.unwrap_or(-1.) as f32, warning: false,
    }
}

fn spread(title: &str, key: &str, current: &Value, previous: &Value) -> Option<RecoLabTrend> {
    let sample = |row: &Value| {
        let domain = &row[key];
        let known = domain["known"].as_u64()?;
        let labels = domain["distinct"].as_u64()?;
        let plays = row["plays"].as_u64()?;
        let diversity = if known >= 2 { Some(domain["diversity"].as_f64()?) } else { None };
        Some((diversity, known >= 20 && known * 2 >= plays, format!("{labels} меток · {known}/{plays}")))
    };
    let (a, robust, now) = sample(current)?;
    let (b, prior, before) = sample(previous)?;
    let narrowing = robust && prior && a.zip(b).is_some_and(|(x, y)| y - x >= 0.1);
    let note = if narrowing { "Сужение · " } else if !robust || !prior { "Мало данных · " } else { "" };
    let mut row = trend(title, format!("{note}{now}  /  {before}"), a, b);
    row.warning = narrowing;
    Some(row)
}

fn trends(current: &Value, previous: &Value, gap: u64) -> Option<Vec<RecoLabTrend>> {
    let mut rows = Vec::with_capacity(8);
    for (title, numerator, denominator) in [
        ("Дослушали до конца", "completed", "plays"),
        ("Пропустили до 30 секунд", "early", "plays"),
        ("Вернулись самостоятельно", "returned", "mature"),
        ("Рекомендации с новым лайком", "liked", "mature"),
        ("Прижились среди открытий", "adopted", "discoveries"),
        ("Повтор исполнителя", "repeats", "artists"),
    ] {
        let a = current[numerator].as_f64()?;
        let b = previous[numerator].as_f64()?;
        let n = current[denominator].as_f64()?;
        let m = previous[denominator].as_f64()?;
        let detail = format!("{} из {}  /  {} из {}", count(a), count(n), count(b), count(m));
        let detail = if numerator == "repeats" { format!("Среди {gap} предыдущих · {detail}") } else { detail };
        rows.push(trend(title, detail, rate(a, n), rate(b, m)));
    }
    rows.push(spread("Разнообразие звучания", "directions", current, previous)?);
    rows.push(spread("Разнообразие жанров", "genres", current, previous)?);
    Some(rows)
}

fn shadow(data: &Value) -> Option<(String, Vec<RecoLabTrend>)> {
    if !data["enabled"].as_bool()? { return Some((String::new(), Vec::new())); }
    let n = |field: &str| data[field].as_u64();
    let samples = n("labels")?;
    let completed = n("completed")?;
    let missing = n("missed")?;
    let top = n("top")?;
    let mut text = format!("Выдач: {} · со звуком: {} из {} кандидатов · урезано списков: {}. \
        Исходы: {} из {} выбранных. Для AUC: {} дослушиваний, {} ранних пропусков.",
        n("batches")?, n("measured")?, n("candidates")?, n("truncated")?, n("played")?, n("selected")?,
        completed, samples.checked_sub(completed)?);
    if missing > 0 { text.push_str(&format!(" Не удалось сохранить выдач: {missing}.")); }
    if n("batches")? == 0 { text.push_str(" Ждём новой волны или микса."); }
    else if n("measured")? == 0 { text.push_str(" Нет аудиоизмерений для сравнения."); }
    else if samples < 20 { text.push_str(" Мало наблюдений для выводов."); }
    let mut rows = Vec::new();
    for entry in data["variants"].as_array()? {
        let auc = entry["auc"].as_f64();
        let ci = &entry["ci95"];
        let interval = if ci.is_null() { "—".into() } else {
            format!("{:.2}–{:.2}", ci[0].as_f64()?, ci[1].as_f64()?).replace('.', ",")
        };
        let detail = if auc.is_none() { "Нужны дослушивания и ранние пропуски" }
            else if ci.is_null() { "Мало разных дней для интервала" } else { "Интервал по дням прослушивания" };
        rows.push(RecoLabTrend {
            title: entry["title"].as_str()?.into(), detail: detail.into(),
            current: auc.map(|v| format!("{v:.2}").replace('.', ",")).unwrap_or_else(|| "—".into()).into(),
            previous: interval.into(), change: format!("{} из {top}", entry["changes"].as_u64()?).into(),
            ..Default::default()
        });
    }
    Some((text, rows))
}

fn returned(data: &Value) -> Option<RecoLabReturn> {
    let artist = data["artist"].as_str()?;
    let title = data["title"].as_str()?;
    let date = |key: &str| {
        let mut pieces = data[key].as_str()?.rsplit('-');
        Some(format!("{}.{}.{}", pieces.next()?, pieces.next()?, pieces.next()?))
    };
    let note = if data["pending"].as_bool()? { " · наблюдение продолжается" } else { "" };
    Some(RecoLabReturn {
        song: if artist.is_empty() { title.into() } else { format!("{artist} — {title}").into() },
        detail: format!("{} · впервые {}{note}", data["algorithm"].as_str()?, date("first")?).into(),
        latest: date("last")?.into(), count: data["manual"].as_u64()?.to_string().into(),
    })
}

fn show(ui: &RecoLab<'_>, body: &Value) -> Option<()> {
    let (current, previous) = (&body["current"], &body["previous"]);
    let (n, m) = (current["plays"].as_u64()?, previous["plays"].as_u64()?);
    let summary = if n + m == 0 { "Пока нет дослушиваний и пропусков с подтверждённым источником".into() }
        else { format!("Запусков с исходом за 28 дней: {n}  ·  до этого: {m}  ·  ждём возвратов: {}", body["pending"].as_u64()?) };
    let caveats = format!("Без подтверждённой выдачи исключено: {}. Самостоятельный возврат — ручной выбор песни, не автопереход. \
        Способ запуска неизвестен у {} возможных возвратов; они не засчитаны.",
        body["unverified"].as_u64()?, body["unknown_returns"].as_u64()?);
    let (trials, variants) = shadow(&body["shadow"])?;
    let groups = |key: &str| body[key].as_array()?.iter().map(group).collect::<Option<Vec<_>>>();
    ui.set_trends(model(trends(current, previous, body["artist_gap"].as_u64()?)?));
    ui.set_algorithms(model(groups("algorithms")?));
    ui.set_revisited(model(body["revisited"].as_array()?.iter().map(returned).collect::<Option<Vec<_>>>()?));
    ui.set_sources(model(groups("sources")?));
    ui.set_summary(summary.into());
    ui.set_caveats(caveats.into());
    ui.set_variants(model(variants));
    ui.set_trials(trials.into());
    ui.set_comparing(body["shadow"]["enabled"].as_bool()?);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn narrowing_requires_enough_known_labels_in_both_periods() {
        let rich = json!({"plays":30, "genres":{"known":20, "distinct":4, "diversity":0.7}});
        let mut narrow = json!({"plays":30, "genres":{"known":20, "distinct":1, "diversity":0.0}});
        assert!(spread("Жанры", "genres", &narrow, &rich).unwrap().warning);
        narrow["plays"] = json!(200);
        assert!(!spread("Жанры", "genres", &narrow, &rich).unwrap().warning);
        narrow["genres"]["known"] = json!(1);
        let sparse = spread("Жанры", "genres", &narrow, &rich).unwrap();
        assert_eq!(sparse.current, "—");
        assert_eq!(sparse.change, "—");
    }
}
