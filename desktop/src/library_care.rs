//! Administrator's Hub storage and read-only recording checks. At most one bounded page in flight.
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::{mpsc, Arc};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{feature_context::Context, hub::Hub, CareFinding, LibraryCare, StudioWindow};

const INVALID: &str = "Хаб: неполные данные проверки. Обновите Хаб и повторите.";

#[derive(Clone, Copy)]
enum Action { Refresh, Save, Scan }
type Reply = (Action, Result<Value, String>);

struct Finding {
    categories: u8,
    row: CareFinding,
}

impl Finding {
    fn visible(&self, filter: i32) -> bool {
        filter == 0 || ((1..=6).contains(&filter) && self.categories & (1 << filter) != 0)
    }
}

pub(crate) struct State {
    window: slint::Weak<StudioWindow>,
    hub: Arc<Hub>,
    send: mpsc::Sender<Reply>,
    cursor: RefCell<String>,
    findings: RefCell<Vec<Finding>>,
    visible: Rc<VecModel<CareFinding>>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let (send, replies) = mpsc::channel();
    let state = Rc::new(State {
        window: window.as_weak(), hub: ctx.hub.hub.clone(), send,
        cursor: RefCell::default(), findings: RefCell::default(), visible: Rc::default(),
    });
    let panel = window.global::<LibraryCare>();
    panel.set_rows(ModelRc::from(state.visible.clone()));
    let weak = Rc::downgrade(&state);
    panel.on_refresh(move || {
        if let Some(state) = weak.upgrade() { state.request(Action::Refresh); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_save(move || {
        if let Some(state) = weak.upgrade() { state.request(Action::Save); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_scan(move |resume| {
        let Some(state) = weak.upgrade() else { return };
        let Some(window) = state.window.upgrade() else { return };
        let panel = window.global::<LibraryCare>();
        if panel.get_busy() || !panel.get_ready() { return; }
        if !resume {
            state.reset(&window);
        }
        panel.set_scanning(true);
        state.request(Action::Scan);
    });
    let weak = Rc::downgrade(&state);
    panel.on_choose_filter(move |filter| {
        let Some(state) = weak.upgrade() else { return };
        let Some(window) = state.window.upgrade() else { return };
        window.global::<LibraryCare>().set_filter(filter);
        state.visible.set_vec(state.findings.borrow().iter().filter(|entry| entry.visible(filter))
            .map(|entry| entry.row.clone()).collect::<Vec<_>>());
    });
    let weak = Rc::downgrade(&state);
    panel.on_received(move || {
        let (Some(state), Ok((action, result))) = (weak.upgrade(), replies.try_recv()) else { return };
        state.receive(action, result);
    });
    let ui = ctx.ui.clone();
    let studio = window.as_weak();
    panel.on_search(move |query| {
        let (Some(ui), Some(studio)) = (ui.upgrade(), studio.upgrade()) else { return };
        if query.is_empty() { return; }
        studio.global::<LibraryCare>().set_scanning(false);
        ui.invoke_set_mode(2);
        ui.set_search(query.clone());
        if ui.get_catalog_open() { ui.invoke_search_edited(query); } else { ui.invoke_toggle_catalog(); }
        studio.invoke_dismiss();
    });
    state
}

impl State {
    fn reset(&self, window: &StudioWindow) {
        let panel = window.global::<LibraryCare>();
        panel.set_progress(Default::default());
        panel.set_resumable(false);
        self.visible.set_vec(Vec::new());
        self.findings.borrow_mut().clear();
        self.cursor.borrow_mut().clear();
    }

    fn request(&self, action: Action) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<LibraryCare>();
        if panel.get_busy() { return; }
        let (method, path, body, message) = match action {
            Action::Refresh => ("GET", "/api/admin/library-care/disk", None, "Считаем занятое место…"),
            Action::Save => ("POST", "/api/admin/library-care/limits", Some(json!({
                "confirm": "apply-retention",
                "previous": {"stream_mib": panel.get_old_stream(), "light_mib": panel.get_old_light(), "trash_days": panel.get_old_days()},
                "limits": {"stream_mib": panel.get_stream_limit(), "light_mib": panel.get_light_limit(), "trash_days": panel.get_days()}
            })), "Сохраняем настройки…"),
            Action::Scan => ("POST", "/api/admin/library-care/scan", Some(json!({"cursor": self.cursor.borrow().as_str()})),
                             "Проверяем записи на Хабе…"),
        };
        panel.set_status(message.into());
        panel.set_busy(true);
        let (hub, weak, send) = (self.hub.clone(), self.window.clone(), self.send.clone());
        std::thread::spawn(move || {
            if send.send((action, hub.send(method, path, body))).is_ok() {
                let _ = weak.upgrade_in_event_loop(|window| window.global::<LibraryCare>().invoke_received());
            }
        });
    }

    fn receive(&self, action: Action, result: Result<Value, String>) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<LibraryCare>();
        panel.set_busy(false);
        panel.set_status(Default::default());
        let applied = result.and_then(|data| match action {
            Action::Refresh | Action::Save => {
                if matches!(action, Action::Refresh) {
                    show_disk(&window, &data)?;
                } else {
                    panel.set_status("Настройки сохранены. Очистка пройдёт по расписанию.".into());
                }
                let limits = &data["limits"];
                let number = |key: &str, min, max| limits[key].as_i64().filter(|n| (min..=max).contains(n))
                    .map(|n| n as i32).ok_or(INVALID);
                let stream = number("stream_mib", 64, 65536)?;
                let light = number("light_mib", 64, 65536)?;
                let days = number("trash_days", 1, 3650)?;
                panel.set_stream_limit(stream);
                panel.set_old_stream(stream);
                panel.set_light_limit(light);
                panel.set_old_light(light);
                panel.set_days(days);
                panel.set_old_days(days);
                panel.set_ready(true);
                Ok(())
            }
            Action::Scan => self.append(&window, &data).map_err(String::from),
        });
        if let Err(message) = applied {
            panel.set_scanning(false);
            // Fail closed on lost admin privileges. A scan cursor cannot be replayed after a lost response.
            if matches!(action, Action::Refresh) || message.contains("администратора") || message.contains("вход") {
                panel.set_ready(false);
                panel.set_warning(Default::default());
                self.reset(&window);
            } else if matches!(action, Action::Scan) {
                panel.set_resumable(false);
            }
            panel.set_status(message.into());
        }
    }

    fn append(&self, window: &StudioWindow, data: &Value) -> Result<(), &'static str> {
        let panel = window.global::<LibraryCare>();
        let cursor = data["cursor"].as_str().ok_or(INVALID)?;
        let processed = data["processed"].as_u64().ok_or(INVALID)?;
        let total = data["total"].as_u64().ok_or(INVALID)?;
        let comparison = data["comparison_window"].as_u64().ok_or(INVALID)?;
        let filter = panel.get_filter();
        let mut findings = self.findings.borrow_mut();
        for item in data["findings"].as_array().ok_or(INVALID)? {
            let entry = finding(item).ok_or(INVALID)?;
            if entry.visible(filter) { self.visible.push(entry.row.clone()); }
            findings.push(entry);
        }
        let mut progress = format!("Проверено: {processed} из {total} · С замечаниями: {}", findings.len());
        if processed > comparison { progress.push_str(&format!(" · Сравнение с предыдущими {comparison}")); }
        panel.set_progress(progress.into());
        panel.set_resumable(!cursor.is_empty());
        *self.cursor.borrow_mut() = cursor.to_owned();
        if !cursor.is_empty() && panel.get_scanning() && window.window().is_visible() && window.get_page() == 3 {
            self.request(Action::Scan);
        } else {
            panel.set_scanning(false);
            panel.set_status(if cursor.is_empty() { "Проверка завершена." } else { "Проверка приостановлена." }.into());
        }
        Ok(())
    }
}

fn size(bytes: u64) -> String {
    match bytes {
        0 => "0 Б".into(),
        1..=1023 => format!("{bytes} Б"),
        1024..=1_048_575 => format!("{:.1} КиБ", bytes as f64 / 1024.),
        1_048_576..=1_073_741_823 => format!("{:.1} МиБ", bytes as f64 / 1_048_576.),
        _ => format!("{:.2} ГиБ", bytes as f64 / 1_073_741_824.),
    }
}

fn show_disk(window: &StudioWindow, data: &Value) -> Result<(), &'static str> {
    let panel = window.global::<LibraryCare>();
    let mut volumes = Vec::new();
    let mut warnings = Vec::new();
    for (key, title) in [("music", "Диск музыки"), ("data", "Диск базы")] {
        let volume = &data["disk"][key];
        let status = volume["status"].as_str().ok_or(INVALID)?;
        if status == "unavailable" {
            warnings.push(format!("{title} недоступен"));
            if key == "music" { panel.set_used(0.); }
            continue;
        }
        if status == "low" { warnings.push(format!("{title}: заканчивается место")); }
        let total = volume["total_bytes"].as_u64().ok_or(INVALID)?;
        let free = volume["free_bytes"].as_u64().ok_or(INVALID)?;
        if key == "music" { panel.set_used(total.saturating_sub(free) as f32 / total.max(1) as f32); }
        volumes.push(format!("{title}: свободно {} из {}", size(free), size(total)));
    }
    let mut usage = |key: &str| {
        let item = &data["usage"][key];
        let bytes = item["bytes"].as_u64().ok_or(INVALID)?;
        if item["partial"].as_bool().ok_or(INVALID)? {
            if !warnings.iter().any(|text| text.contains('≥')) { warnings.push("≥ — подсчёт неполный".into()); }
            Ok::<_, &'static str>(format!("≥ {}", size(bytes)).into())
        } else { Ok(size(bytes).into()) }
    };
    panel.set_stream(usage("stream")?);
    panel.set_light(usage("light")?);
    panel.set_library(usage("library")?);
    panel.set_trash(usage("trash")?);
    panel.set_backups(usage("backups")?);
    panel.set_disk(volumes.join("    ·    ").into());
    panel.set_warning(warnings.join("    ·    ").into());
    Ok(())
}

fn finding(item: &Value) -> Option<Finding> {
    let label = item["label"].as_str()?;
    let id = item["id"].as_u64()?;
    let mut categories = 0;
    let mut issues = Vec::new();
    let mut advice = String::new();
    for issue in item["issues"].as_array()? {
        let (category, note) = match issue.as_str()? {
            "duplicate" => {
                let other = &item["duplicate"];
                let other_id = other["id"].as_u64()?;
                let suggested = item["suggestion"].as_u64();
                let reason = match suggested {
                    Some(best) if best == id => {
                        // The lower-quality counterpart may have been reported on a previous page.
                        // Keep the newly discovered alternative visible in the same filter.
                        categories |= 1 << 2;
                        format!("Вариант получше: #{id} вместо")
                    }
                    Some(best) if best == other_id => "Лучше по параметрам:".into(),
                    _ => "Сравните с".into(),
                };
                advice = format!("{reason} #{other_id} {} · {}", other["label"].as_str()?, other["quality"].as_str()?);
                (1, if other["exact"].as_bool()? { "Совпадает звук" } else { "Возможный дубль" })
            }
            "low" => (2, "Низкое качество"),
            "unavailable" => (3, "Файл недоступен"),
            "damaged" => (3, "Ошибка декодирования"),
            "truncated" => (3, "Возможно, обрезан"),
            "cover" => (4, "Нет обложки"),
            "lyrics" => (5, "Нет текста"),
            "skipped" => (6, "Превышен лимит проверки"),
            _ => continue,
        };
        categories |= 1 << category;
        issues.push(note);
    }
    if let Some(duration) = item["duration"].as_str() { issues.push(duration); }
    if let Some(quality) = item["quality"].as_str() { issues.push(quality); }
    let search = categories & ((1 << 2) | (1 << 3)) != 0 && item["suggestion"].as_u64() != Some(id);
    if search && advice.is_empty() { advice = "Сравните с полной версией без потерь или с более высоким битрейтом.".into(); }
    Some(Finding { categories, row: CareFinding {
        title: format!("#{id}  {label}").into(), issue: issues.join(" · ").into(), advice: advice.into(),
        query: if search { label.replace(" — ", " ").into() } else { Default::default() },
    } })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mixed_findings_stay_searchable_under_each_filter_and_preserve_better_recording() {
        let row = finding(&json!({"id": 1, "label": "Артист — Трек", "issues": ["duplicate", "low", "lyrics"],
            "duplicate": {"id": 21, "label": "Другая подпись", "quality": "FLAC", "exact": false}, "suggestion": 21})).unwrap();
        assert!(row.visible(1) && row.visible(2) && row.visible(5));
        assert!(!row.visible(3));
        assert!(row.row.advice.contains("#21") && row.row.advice.contains("FLAC"));
        assert_eq!(row.row.query.as_str(), "Артист Трек");
        let better = finding(&json!({"id": 21, "label": "Другая подпись", "issues": ["duplicate"],
            "duplicate": {"id": 1, "label": "Артист — Трек", "quality": "MP3", "exact": false}, "suggestion": 21})).unwrap();
        assert!(better.visible(2) && better.row.query.is_empty());
        let tags = finding(&json!({"id": 2, "label": "Артист — Трек", "issues": ["lyrics", "cover"]})).unwrap();
        assert!(tags.row.query.is_empty());
    }
}
