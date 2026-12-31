//! Administrator-only maintenance. Network requests leave both the UI and playback threads free.
use std::time::Duration;

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::{feature_context::Context, ServerUpkeep, StudioWindow, UpkeepRow};

const API: &str = "/api/admin/upkeep";
const INVALID: &str = "Хаб вернул неполные данные обслуживания. Обновите Хаб и повторите.";

type Rows = Vec<UpkeepRow>;

fn bytes(n: u64) -> String {
    let mut value = n as f64;
    for unit in ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ"] {
        if value < 1024.0 || unit == "ТиБ" {
            return if value.fract() == 0.0 { format!("{value:.0} {unit}") } else { format!("{value:.1} {unit}").replace('.', ",") };
        }
        value /= 1024.0;
    }
    unreachable!()
}

fn growth(rate: &Value) -> String {
    match rate["daily_bytes"].as_i64() {
        None => "Копим замеры · нужно 6 ч".into(),
        Some(0) => "Без изменений".into(),
        Some(n) => format!("{}{} в сутки", if n < 0 { "−" } else { "+" }, bytes(n.unsigned_abs())),
    }
}

fn row(name: &str, amount: String, detail: String, warning: bool) -> UpkeepRow {
    UpkeepRow { title: name.into(), amount: amount.into(), detail: detail.into(), warning, fraction: 0.0 }
}

fn disk(name: &str, data: &Value, rate: &Value) -> Option<UpkeepRow> {
    if data["status"] == "unavailable" {
        return Some(row(name, "Том недоступен".into(), "Проверьте подключение диска".into(), true));
    }
    let free = data["free_bytes"].as_u64()?;
    let total = data["total_bytes"].as_u64().filter(|&n| n > 0 && n >= free)?;
    let mut detail = growth(rate);
    let eta = rate["days_left"].as_f64().filter(|v| v.is_finite() && *v >= 0.0);
    if free == 0 {
        detail = "Диск заполнен".into();
    } else if let Some(days) = eta {
        detail += &if days < 1.0 { " · меньше суток".to_owned() }
            else if days > 3650.0 { " · более 10 лет".to_owned() }
            else { format!(" · осталось ≈ {:.0} дн.", days.round()) };
    }
    let mut result = row(name, format!("Свободно {} из {}", bytes(free), bytes(total)), detail,
        data["status"] == "low" || eta.is_some_and(|v| v <= 7.0));
    result.fraction = 1.0 - free as f32 / total as f32;
    Some(result)
}

fn categories(data: &Value) -> Option<(Rows, Rows)> {
    let limits = &data["limits"];
    let mut usage = Vec::new();
    let mut caches = Vec::new();
    for (key, title) in [("library", "Библиотека"), ("database", "База Хаба"), ("downloads", "Скачивания"),
            ("uploads", "Загрузки слушателей"), ("trash", "Корзина"), ("backups", "Резервные копии"),
            ("stream", "Поток"), ("light", "Мобильный Opus"), ("moments", "Фрагменты"),
            ("rhythm", "Ритм"), ("catalog", "Каталог · в базе"), ("ytdlp", "Загрузчик yt-dlp")] {
        let entry = &data["usage"][key];
        if key == "ytdlp" && entry.is_null() { continue; }
        let n = entry["bytes"].as_u64()?;
        let partial = entry["partial"].as_bool()?;
        let amount = if partial { format!("≥ {}", bytes(n)) } else { bytes(n) };
        let rate = if partial { "Неполный замер".to_owned() } else { growth(&data["rates"][key]) };
        let limit = match key {
            "stream" => format!("До {} · {} ч без обращений", bytes(limits[key].as_u64()?), limits["stream_ttl_s"].as_u64()? / 3600),
            "light" => format!("До {}", bytes(limits[key].as_u64()?)),
            "moments" => format!("До {} индексов", limits["moments_files"].as_u64()?),
            "rhythm" | "ytdlp" => "Нет лимита размера".to_owned(),
            "catalog" => match entry["max_ttl_s"].as_u64() {
                Some(s) => format!("Записей: {} · срок до {} ч", entry["entries"].as_u64()?, s.div_ceil(3600)),
                None => "По сроку хранения записей".into(),
            },
            _ => String::new(),
        };
        if !limit.is_empty() {
            let over = limits[key].as_u64().is_some_and(|cap| n > cap);
            caches.push(row(title, amount.clone(), if over { format!("Превышен лимит · {limit}") } else { limit }, partial || over));
        }
        usage.push(row(title, amount, rate, partial));
    }
    Some((usage, caches))
}

fn source_rows(data: &Value) -> Option<Rows> {
    let status = &data["sources"]["status"];
    let mut rows = Vec::new();
    if status.is_null() { return Some(rows); }
    let at = data["sources"]["at"].as_str()?;
    for (key, name) in [("hitmoz", "Hitmoz"), ("hitmos_fm", "Hitmos FM"), ("ytdlp", "YouTube Music"),
            ("yt_reupload", "YouTube"), ("soundcloud", "SoundCloud")] {
        let Some(state) = status.get(key) else { continue };
        let text = match state.as_str()? {
            "ok" => "Работает", "timeout" => "Нет ответа", "empty" => "Не нашёл трек", "error" => "Сбой поиска", _ => return None,
        };
        rows.push(row(name, text.into(), at.into(), state != "ok"));
    }
    rows.sort_by_key(|r| !r.warning);
    Some(rows)
}

fn model(rows: Rows) -> ModelRc<UpkeepRow> {
    ModelRc::new(VecModel::from(rows))
}

fn render(panel: &ServerUpkeep<'_>, data: &Value) -> Option<()> {
    let mut volumes = Vec::new();
    let mut warnings = Vec::new();
    for (key, title) in [("music", "Музыка"), ("data", "Данные Хаба")] {
        let volume = disk(title, &data["disk"][key], &data["rates"][key])?;
        if volume.warning { warnings.push(format!("Проверьте том «{title}»")); }
        volumes.push(volume);
    }
    let p = &data["pressure"];
    let memory = p["available_bytes"].as_u64().map(bytes).unwrap_or_else(|| "нет замера".into());
    let mode = if p["downloads_paused"].as_bool()? { "Автозагрузки на паузе из-за диска" }
        else if p["background_slots"] == 0 { "Фоновые задачи на паузе" }
        else if p["playback_active"].as_bool()? { "Приоритет воспроизведения" } else { "Автозагрузки разрешены" };
    let pressure = format!("Доступная память: {memory}   ·   Фоновых задач: до {} из {}   ·   {mode}",
        p["background_slots"].as_u64()?, p["workers"].as_u64()?);
    let (usage, caches) = categories(data)?;
    let sources = source_rows(data)?;
    let failed = sources.iter().filter(|r| r.warning).map(|r| r.title.as_str()).collect::<Vec<_>>();
    if !failed.is_empty() { warnings.insert(0, format!("Ошибки источников: {}", failed.join(", "))); }
    if caches.iter().any(|r| r.warning) { warnings.push("Проверьте кэши".into()); }
    let mut history = Vec::new();
    for event in data["history"].as_array()?.iter().take(100) {
        let title = match event["category"].as_str()? {
            "parts" => "Временные файлы", "stream" => "Кэш потока", "light" => "Кэш Opus", _ => return None,
        };
        history.push(row(title, bytes(event["bytes"].as_u64()?), event["at"].as_str()?.to_owned(), false));
    }
    panel.set_measured(format!("Замер: {}", data["measured"].as_str()?).into());
    panel.set_warning(warnings.join(" · ").into());
    panel.set_pressure(pressure.into());
    panel.set_volumes(model(volumes));
    panel.set_usage(model(usage));
    panel.set_caches(model(caches));
    panel.set_sources(model(sources));
    panel.set_history(model(history));
    panel.set_ready(true);
    Some(())
}

fn preview(data: &Value) -> Option<(&str, String)> {
    let count = data["count"].as_u64().filter(|&n| n <= 256)?;
    let token = data["token"].as_str()?;
    let partial = if data["partial"].as_bool()? { "Проверена часть файлов. " } else { "" };
    if count == 0 && token.is_empty() {
        return Some(("", format!("{partial}Брошенных временных файлов старше суток не найдено.")));
    }
    if count == 0 || token.len() != 32 || !token.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) { return None; }
    Some((token, format!("{partial}Удалить незавершённые копии старше суток: {count} шт., {}? Активные и изменённые файлы будут пропущены.", bytes(data["bytes"].as_u64()?))))
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Timer {
    let panel = window.global::<ServerUpkeep>();
    let weak = window.as_weak();
    panel.on_limits(move || {
        if let Some(w) = weak.upgrade() { w.set_page(3); }
    });
    let weak = window.as_weak();
    let hub = ctx.hub.hub.clone();
    panel.on_request(move |action| {
        let Some(w) = weak.upgrade() else { return };
        let panel = w.global::<ServerUpkeep>();
        if panel.get_busy() || (action != 0 && !panel.get_ready()) { return; }
        let (suffix, body, status) = match action {
            0 => ("", None, "Получаем сводку Хаба…"),
            1 => ("/preview", None, "Ищем брошенные временные файлы…"),
            2 if panel.get_confirmation() == 2 && !panel.get_token().is_empty() => ("/clean",
                Some(json!({"token": panel.get_token().as_str(), "confirm": "remove-abandoned-parts"})), "Перепроверяем и удаляем остатки…"),
            3 if panel.get_confirmation() == 3 => ("/sources", Some(json!({"confirm": "check-sources"})), "Проверяем источники…"),
            _ => return,
        };
        panel.set_busy(true);
        panel.set_confirmation(0);
        panel.set_token(Default::default());
        panel.set_status(status.into());
        let hub = hub.clone();
        let weak = weak.clone();
        std::thread::spawn(move || {
            let result = hub.send(if action == 0 { "GET" } else { "POST" }, &format!("{API}{suffix}"), body);
            let refreshed = if action >= 2 && result.is_ok() { Some(hub.send("GET", API, None)) } else { None };
            let _ = weak.upgrade_in_event_loop(move |w| {
                let panel = w.global::<ServerUpkeep>();
                panel.set_busy(false);
                let message = match result {
                    Ok(data) if action == 0 => render(&panel, &data).map(|_| String::new()),
                    Ok(data) if action == 1 => preview(&data).map(|(token, text)| {
                        if !token.is_empty() && w.get_page() == 23 && w.window().is_visible() {
                            panel.set_token(token.into());
                            panel.set_confirmation(2);
                        }
                        text
                    }),
                    Ok(data) => {
                        let summary = if action == 2 {
                            match (data["removed"].as_u64(), data["bytes"].as_u64(), data["skipped"].as_u64()) {
                                (Some(n), Some(size), Some(k)) => format!("Удалено: {n} шт. · {} · пропущено: {k}.", bytes(size)),
                                _ => INVALID.to_owned(),
                            }
                        } else { "Проверка источников завершена.".to_owned() };
                        if refreshed.is_some_and(|result| result.is_ok_and(|info| render(&panel, &info).is_some())) { Some(summary) }
                        else {
                            panel.set_ready(false);
                            Some(format!("{summary} Обновите сводку Хаба."))
                        }
                    }
                    Err(error) => {
                        if action == 0 || error.contains("администратора") || error.contains("вход") { panel.set_ready(false); }
                        Some(error)
                    }
                };
                if message.is_none() { panel.set_ready(false); }
                panel.set_status(message.unwrap_or_else(|| INVALID.into()).into());
            });
        });
    });
    let weak = window.as_weak();
    let timer = Timer::default();
    timer.start(TimerMode::Repeated, Duration::from_secs(60), move || {
        let Some(w) = weak.upgrade() else { return };
        let panel = w.global::<ServerUpkeep>();
        if w.get_page() == 23 && w.window().is_visible() && !w.window().is_minimized()
            && panel.get_ready() && !panel.get_busy() && panel.get_confirmation() == 0 {
            panel.invoke_request(0);
        }
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_confirmation_for_an_empty_or_malformed_cleanup_plan() {
        let mut data = json!({"count":0, "bytes":0, "partial":true, "token":""});
        assert_eq!(preview(&data).unwrap().0, "");
        data["count"] = json!(1);
        assert!(preview(&data).is_none());
        data["token"] = json!("a".repeat(32));
        assert!(preview(&data).unwrap().1.contains("часть"));
        data["count"] = json!(257);
        assert!(preview(&data).is_none());
    }

    #[test]
    fn cannot_report_a_healthy_volume_with_more_free_than_total() {
        let mut data = json!({"status":"ok", "free_bytes":105, "total_bytes":100});
        assert!(disk("Музыка", &data, &Value::Null).is_none());
        data["free_bytes"] = json!(10);
        let rate = json!({"daily_bytes":16, "days_left":0.625});
        let result = disk("Музыка", &data, &rate).unwrap();
        assert!(result.warning && result.detail.contains("меньше суток"));
        assert_eq!(growth(&json!({"daily_bytes": -1024})), "−1 КиБ в сутки");
    }
}
