//! Only a fresh, unambiguous comparison may arm a recording change.
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{feature_context::Context, queue, AuditRow, FidelityCheck, StudioWindow};

const INVALID: &str = "Хаб вернул неполный результат. Повторите проверку.";

#[derive(Clone, Copy)]
enum Action {
    Scan,
    Compare(i64),
    Apply(i64, bool),
}
type Reply = (Action, Result<Value, String>);

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
    send: mpsc::Sender<Reply>,
    cursor: RefCell<String>,
    token: RefCell<String>,
    rows: RefCell<Vec<AuditRow>>,
    visible: Rc<VecModel<AuditRow>>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let (send, replies) = mpsc::channel();
    let state = Rc::new(State {
        ctx: ctx.clone(), window: window.as_weak(), send, cursor: RefCell::default(), token: RefCell::default(),
        rows: RefCell::default(), visible: Rc::default(),
    });
    let p = window.global::<FidelityCheck>();
    p.set_rows(ModelRc::from(state.visible.clone()));
    let weak = Rc::downgrade(&state);
    p.on_scan(move |resume| {
        let Some(s) = weak.upgrade() else { return };
        let Some(w) = s.window.upgrade() else { return };
        let p = w.global::<FidelityCheck>();
        if p.get_busy() || p.get_comparing() { return; }
        if !resume { s.clear(&p); }
        p.set_scanning(true);
        s.request(&p, Action::Scan, json!({"cursor": s.cursor.borrow().as_str()}));
    });
    let weak = Rc::downgrade(&state);
    p.on_filter(move || {
        let Some(s) = weak.upgrade() else { return };
        if let Some(w) = s.window.upgrade() { s.filter(&w.global::<FidelityCheck>()); }
    });
    let weak = Rc::downgrade(&state);
    p.on_compare(move |row| {
        let Some(s) = weak.upgrade() else { return };
        let Some(w) = s.window.upgrade() else { return };
        let p = w.global::<FidelityCheck>();
        if p.get_busy() { return; }
        if let Ok(id) = row.key.parse::<i64>() {
            s.token.borrow_mut().clear();
            s.request(&p, Action::Compare(id), json!({"id": id, "duplicate": row.duplicate.parse::<i64>().ok()}));
        }
    });
    let weak = Rc::downgrade(&state);
    p.on_apply(move || {
        let Some(s) = weak.upgrade() else { return };
        let Some(w) = s.window.upgrade() else { return };
        let p = w.global::<FidelityCheck>();
        if p.get_busy() || !p.get_comparing() { return; }
        let Ok(id) = p.get_target().key.parse::<i64>() else { return };
        let token = s.token.take();
        let restore = p.get_restore();
        if token.is_empty() || (!restore && p.get_proposed().is_empty()) { return; }
        p.set_restore(false);
        p.set_proposed(Default::default());
        s.request(&p, Action::Apply(id, restore), json!({"token": token, "confirm": if restore { "restore" } else { "replace" }}));
    });
    let weak = Rc::downgrade(&state);
    p.on_play(move |row| {
        let Some(s) = weak.upgrade() else { return };
        let Some(w) = s.window.upgrade() else { return };
        let p = w.global::<FidelityCheck>();
        if p.get_busy() || row.nd.is_empty() || row.seconds <= p.get_offset() { return; }
        let item = queue::Item {
            id: row.nd.to_string(), listen_ref: format!("nd:{}", row.nd), title: row.title.to_string(),
            artist: row.artist.to_string(), album: row.album.to_string(), duration_s: row.seconds as u32,
            ..Default::default()
        };
        if s.ctx.hub.recordings.borrow().selected(&item).is_some() {
            p.set_status("Выбрана другая версия. Сначала верните запись из библиотеки.".into());
            return;
        }
        if s.ctx.hub.offline.local_path(&item, Some(&s.ctx.hub.recordings.borrow())).is_some() {
            p.set_status("В плеере приоритет у офлайн-копии. Для сравнения нужна запись с Хаба.".into());
            return;
        }
        let mut q = queue::Queue::from_tracks("Сравнение записей", vec![item]);
        q.set_context("library");
        q.set_smart_enabled(s.ctx.queue.borrow().smart_enabled());
        q.select(0);
        s.ctx.replace_queue(q, None);
        match s.ctx.play_current_at(p.get_offset() as f32, false) {
            Ok(()) => p.set_status(format!("В плеере: {} · {}", row.label, row.summary).into()),
            Err(err) => p.set_status(err.into()),
        }
    });
    let ui = ctx.ui.clone();
    let studio = window.as_weak();
    p.on_catalog(move |query| {
        let (Some(ui), Some(w)) = (ui.upgrade(), studio.upgrade()) else { return };
        ui.invoke_set_mode(2);
        ui.set_search(query.clone());
        if ui.get_catalog_open() { ui.invoke_search_edited(query); } else { ui.invoke_toggle_catalog(); }
        w.invoke_dismiss();
    });
    let weak = Rc::downgrade(&state);
    p.on_received(move || {
        let (Some(s), Ok((action, result))) = (weak.upgrade(), replies.try_recv()) else { return };
        let Some(w) = s.window.upgrade() else { return };
        let p = w.global::<FidelityCheck>();
        p.set_busy(false);
        if let Err(err) = result.and_then(|v| s.receive(&w, action, &v).ok_or_else(|| INVALID.to_owned())) {
            p.set_scanning(false);
            if matches!(action, Action::Scan) { p.set_resumable(false); }
            if err.contains("администратора") || err.contains("вход") { s.clear(&p); }
            p.set_status(err.into());
        }
    });
    state
}

impl State {
    fn clear(&self, p: &FidelityCheck<'_>) {
        self.token.borrow_mut().clear();
        self.cursor.borrow_mut().clear();
        self.rows.borrow_mut().clear();
        self.visible.set_vec(Vec::new());
        p.set_progress(Default::default());
        p.set_comparing(false);
        p.set_resumable(false);
        p.set_target(Default::default());
        p.set_versions(ModelRc::default());
        p.set_query(Default::default());
        p.set_category(0);
    }

    fn filter(&self, p: &FidelityCheck<'_>) {
        let query = p.get_query().trim().to_lowercase();
        let category = p.get_category();
        self.visible.set_vec(self.rows.borrow().iter().filter(|r| visible(r, category, &query)).cloned().collect::<Vec<_>>());
    }

    fn request(&self, p: &FidelityCheck<'_>, action: Action, body: Value) {
        let (name, message) = match action {
            Action::Scan => ("scan", "Анализируем звук на Хабе…"),
            Action::Compare(_) => ("compare", "Ищем версии и сверяем звучание…"),
            Action::Apply(_, _) => ("apply", "Проверяем файлы и сохраняем резервную копию…"),
        };
        p.set_busy(true);
        p.set_status(message.into());
        let (hub, weak, send) = (self.ctx.hub.hub.clone(), self.window.clone(), self.send.clone());
        std::thread::spawn(move || {
            let reply = hub.send("POST", &format!("/api/admin/fidelity-check/{name}"), Some(body));
            if send.send((action, reply)).is_ok() {
                let _ = weak.upgrade_in_event_loop(|w| w.global::<FidelityCheck>().invoke_received());
            }
        });
    }

    fn receive(&self, w: &StudioWindow, action: Action, v: &Value) -> Option<()> {
        let p = w.global::<FidelityCheck>();
        match action {
            Action::Scan => {
                let cursor = v["cursor"].as_str()?;
                let processed = v["processed"].as_u64()?;
                let total = v["total"].as_u64()?;
                let limit = v["comparison_window"].as_u64()?;
                let query = p.get_query().trim().to_lowercase();
                let category = p.get_category();
                let rows = v["rows"].as_array()?;
                if rows.is_empty() && !cursor.is_empty() { return None; }
                for item in rows {
                    let row = parse(item)?;
                    if visible(&row, category, &query) { self.visible.push(row.clone()); }
                    self.rows.borrow_mut().push(row);
                }
                *self.cursor.borrow_mut() = cursor.to_owned();
                p.set_resumable(!cursor.is_empty());
                let mut progress = format!("Проверено: {processed} из {total}");
                if processed > limit { progress.push_str(&format!(" · Сверка с последними {limit}")); }
                p.set_progress(progress.into());
                if !cursor.is_empty() && p.get_scanning() && w.window().is_visible() && w.get_page() == 19 {
                    self.request(&p, Action::Scan, json!({"cursor": cursor}));
                } else {
                    p.set_scanning(false);
                    p.set_status(if cursor.is_empty() { "Проверка завершена." } else { "Проверка приостановлена." }.into());
                }
            }
            Action::Compare(id) => {
                let (target, rows, token, proposed, restore, note) = comparison(v, id)?;
                p.set_target(target);
                p.set_versions(ModelRc::new(VecModel::from(rows)));
                p.set_restore(restore);
                p.set_proposed(proposed.into());
                p.set_note(note.into());
                p.set_offset(0);
                p.set_status("Сравнивайте с одной позиции. Подтверждение действует пять минут.".into());
                *self.token.borrow_mut() = token;
                p.set_comparing(true);
            }
            Action::Apply(id, restored) => {
                if v["id"] != id || v["restored"] != restored || v["nd"].as_str()? != p.get_target().nd.as_str() { return None; }
                let target = p.get_target();
                if let Some(row) = self.rows.borrow_mut().iter_mut().find(|r| r.key == target.key) {
                    row.backup = !restored;
                    row.problem = !row.gap.is_empty();
                    row.duplicate = Default::default();
                    row.summary = "Запись изменена · проверьте звук заново".into();
                    let message = if restored { "Восстановлена исходная запись" } else { "Есть резервная копия · доступен откат" };
                    row.detail = if row.gap.is_empty() { message.into() } else { format!("{message} · {}", row.gap).into() };
                }
                self.filter(&p);
                p.set_comparing(false);
                p.set_status(if restored { "Исходная запись восстановлена." } else {
                    "Запись заменена. Для возврата выберите «Резервные копии» и «К откату»."
                }.into());
            }
        }
        Some(())
    }
}

fn visible(row: &AuditRow, category: i32, query: &str) -> bool {
    let matches = match category {
        0 => true, 1 => row.problem, 2 => !row.duplicate.is_empty(), 3 => !row.gap.is_empty(), 4 => row.backup, _ => false,
    };
    matches && (query.is_empty() || row.label.to_lowercase().contains(query) || row.album.to_lowercase().contains(query))
}

fn parse(v: &Value) -> Option<AuditRow> {
    let id = v["id"].as_i64().filter(|&n| n > 0)?;
    let seconds = i32::try_from(v["seconds"].as_u64()?).ok()?;
    let album = v["album"].as_str()?;
    let gap = v["missing"].as_str().unwrap_or_default();
    let backup = v["backup"].as_bool().unwrap_or(false);
    let mut details = vec![v["detail"].as_str()?, gap, v["match"].as_str().unwrap_or_default(), v["reason"].as_str().unwrap_or_default()];
    details.retain(|s| !s.is_empty());
    let problem = !details.is_empty();
    if backup { details.insert(0, "Есть резервная копия"); }
    if details.is_empty() { details.push("Замечаний нет"); }
    let duration = format!("{}:{:02}", seconds / 60, seconds % 60);
    let summary = [v["edition"].as_str()?, v["quality"].as_str()?, &duration, album].into_iter()
        .filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
    Some(AuditRow {
        key: id.to_string().into(), nd: v["nd"].as_str()?.into(), title: v["title"].as_str()?.into(), artist: v["artist"].as_str()?.into(),
        label: v["label"].as_str()?.into(), album: album.into(), seconds, summary: summary.into(), detail: details.join(" · ").into(),
        duplicate: v["duplicate"].as_u64().map(|n| n.to_string()).unwrap_or_default().into(), problem, gap: gap.into(), backup,
    })
}

type Comparison = (AuditRow, Vec<AuditRow>, String, String, bool, String);

fn comparison(v: &Value, id: i64) -> Option<Comparison> {
    let target = parse(&v["target"])?;
    let token = v["token"].as_str()?;
    let restore = v["restore"].as_bool()?;
    let proposed = v["replace_with"].as_i64().map(|n| n.to_string()).unwrap_or_default();
    let mut note = v["warning"].as_str()?.to_owned();
    let rows = v["rows"].as_array()?.iter().map(parse).collect::<Option<Vec<_>>>()?;
    if v["target"]["id"] != id || (!token.is_empty() && (token.len() != 48 || !token.bytes().all(|b| b.is_ascii_hexdigit())))
        || (restore && !proposed.is_empty()) || token.is_empty() != (!restore && proposed.is_empty()) { return None; }
    if !proposed.is_empty() {
        let mut matches = rows.iter().enumerate().filter(|(_, r)| r.key.as_str() == proposed);
        let (i, candidate) = matches.next()?;
        if matches.next().is_some() || candidate.key == target.key || candidate.nd.is_empty() || target.nd.is_empty() || candidate.nd == target.nd { return None; }
        note = format!("Заменить на вариант {} · {}", i + 1, candidate.summary);
    }
    Some((target, rows, token.to_owned(), proposed, restore, note))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_or_ambiguous_comparison_cannot_arm_replace() {
        let row = |id: i64| json!({"id": id, "nd": format!("n{id}"), "title":"Песня", "artist":"Группа", "label":"Группа — Песня",
                                   "album":"Зима", "seconds": 95, "detail":"", "quality":"FLAC", "edition":"Концерт"});
        let mut reply = json!({"target":row(8), "rows":[row(9)], "warning":"", "token":"a".repeat(48), "replace_with":9, "restore":false});
        assert!(comparison(&reply, 7).is_none());
        let (target, _, _, proposed, _, _) = comparison(&reply, 8).unwrap();
        assert_eq!(proposed, "9");
        assert!(visible(&target, 0, "зима") && !visible(&target, 4, "зима"));
        reply["rows"] = json!([row(9), row(9)]);
        assert!(comparison(&reply, 8).is_none());
        reply["rows"] = json!([row(10)]);
        assert!(comparison(&reply, 8).is_none());
        reply["restore"] = json!(true);
        assert!(comparison(&reply, 8).is_none());
    }
}
