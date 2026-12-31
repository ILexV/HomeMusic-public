//! Studio musical DNA. Measurement, pending edits and saved ranking settings are distinct.
use std::rc::Rc;
use std::sync::Arc;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{feature_context::Context, hub::Hub, DnaRow, MusicDna, StudioWindow};

pub(crate) const AXES: [(&str, &str, &str, &str); 8] = [
    ("bass", "Бас", "Глубокий", "Ударный"),
    ("vocals", "Вокал", "Мягкий", "Агрессивный"),
    ("melody", "Мелодия", "Фоновая", "Выраженная"),
    ("rhythm", "Ритм", "Свободный", "Чёткий"),
    ("timbre", "Звучание", "Акустика", "Электроника"),
    ("mood", "Настроение", "Мрачное", "Светлое"),
    ("tempo", "Темп", "Медленный", "Быстрый"),
    ("density", "Инструменты", "Мало слоёв", "Много слоёв"),
];
const INVALID: &str = "Хаб вернул неполные данные ДНК. Проверьте версию Хаба и обновите данные.";

pub(crate) struct State {
    client: Arc<Hub>,
    window: slint::Weak<StudioWindow>,
}

#[derive(Clone, Copy)]
enum Action { Load, Measure, Save, Reset }

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { client: ctx.hub.hub.clone(), window: window.as_weak() });
    let ui = window.global::<MusicDna>();
    let weak = Rc::downgrade(&state);
    ui.on_load(move || {
        if let Some(state) = weak.upgrade() { state.request(Action::Load); }
    });
    let weak = Rc::downgrade(&state);
    ui.on_measure(move || {
        if let Some(state) = weak.upgrade() { state.request(Action::Measure); }
    });
    let weak = Rc::downgrade(&state);
    ui.on_save(move |reset| {
        if let Some(state) = weak.upgrade() { state.request(if reset { Action::Reset } else { Action::Save }); }
    });
    let weak = window.as_weak();
    ui.on_adjust(move |index, high, strength| {
        let Some(window) = weak.upgrade() else { return };
        let ui = window.global::<MusicDna>();
        if ui.get_busy() { return; }
        let rows = ui.get_rows();
        if let Some(mut row) = rows.row_data(index as usize) {
            if (row.high, row.strength) == (high, strength) { return; }
            row.high = high;
            row.strength = strength;
            rows.set_row_data(index as usize, row);
            ui.set_dirty(true);
            ui.set_status("Изменения ещё не сохранены".into());
        }
    });
    state
}

impl Hub {
    fn dna(&self, action: Action, body: Option<Value>) -> Result<Value, String> {
        match action {
            Action::Load => self.send("GET", "/api/dna", None),
            Action::Measure => self.send("POST", "/api/dna/profile", None),
            Action::Save => self.send("PUT", "/api/dna", body),
            Action::Reset => self.send("DELETE", "/api/dna", None),
        }
    }
}

impl State {
    fn request(&self, action: Action) {
        let Some(window) = self.window.upgrade() else { return };
        let ui = window.global::<MusicDna>();
        if ui.get_busy() { return; }
        let body = matches!(action, Action::Save).then(|| settings_body(&ui.get_rows()));
        ui.set_busy(true);
        ui.set_status(match action {
            Action::Measure => "Сравниваем звучание и измеряем темп…",
            Action::Load => "Загружаем настройки…",
            Action::Save => "Сохраняем настройки…",
            Action::Reset => "Сбрасываем настройки…",
        }.into());
        let weak = self.window.clone();
        let client = self.client.clone();
        std::thread::spawn(move || {
            let reply = client.dna(action, body);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let ui = window.global::<MusicDna>();
                ui.set_status(match reply {
                    Ok(value) => show(&ui, &value, action).unwrap_or(INVALID).into(),
                    Err(error) => format!("Запрос ДНК не выполнен. {error}").into(),
                });
                ui.set_busy(false);
            });
        });
    }
}

fn settings_body(rows: &ModelRc<DnaRow>) -> Value {
    let mut body = json!({"axes": {}});
    for (row, (axis, ..)) in rows.iter().zip(AXES) {
        body["axes"][axis] = json!({"high": row.high, "strength": row.strength});
    }
    body
}

fn settings(rows: &ModelRc<DnaRow>, data: &Value) -> Option<Vec<DnaRow>> {
    let axes = data.get("axes")?.as_object()?;
    if axes.keys().any(|key| !AXES.iter().any(|(axis, ..)| key.as_str() == *axis)) { return None; }
    let mut output = Vec::with_capacity(AXES.len());
    for (i, (axis, title, low, high)) in AXES.into_iter().enumerate() {
        let mut row = rows.row_data(i).unwrap_or_else(|| DnaRow {
            title: title.into(), low_label: low.into(), high_label: high.into(),
            reading: "Нет замера".into(), ..Default::default()
        });
        (row.high, row.strength) = if let Some(setting) = axes.get(axis) {
            let strength = setting["strength"].as_u64()?;
            if strength > 100 { return None; }
            (setting["high"].as_bool()?, strength as i32)
        } else { (false, 0) };
        output.push(row);
    }
    Some(output)
}

fn measurement(rows: &ModelRc<DnaRow>, data: &Value) -> Option<(Vec<DnaRow>, String, String)> {
    let total = data["total"].as_u64()?;
    let sampled = data["sampled"].as_u64()?;
    let embedded = data["embedded"].as_u64()?;
    let bpm = data["bpm_count"].as_u64()?;
    if sampled > total || embedded > sampled || bpm > sampled { return None; }
    let tempo = match data.get("bpm_range")? {
        Value::Null => "недостаточно замеров".to_owned(),
        Value::Array(range) if range.len() == 2 && bpm >= 3 => {
            let (lo, hi) = (range[0].as_u64()?, range[1].as_u64()?);
            if lo == 0 || lo > hi { return None; }
            if lo == hi { format!("≈{lo} BPM") } else { format!("{lo}–{hi} BPM") }
        }
        _ => return None,
    };
    let mut output = Vec::with_capacity(AXES.len());
    for (i, (axis, ..)) in AXES.into_iter().enumerate() {
        let mut row = rows.row_data(i)?;
        let source = &data["axes"][axis];
        let count = source["count"].as_u64()?;
        if count > sampled { return None; }
        let value = source.get("value")?;
        row.measured = !value.is_null();
        row.tilt = if row.measured {
            let tilt = value.as_f64()?;
            if count < 3 || !(-1.00001..=1.00001).contains(&tilt) { return None; }
            tilt as f32
        } else { 0.0 };
        row.reading = if count == 0 { "Нет данных".into() }
            else if !row.measured { "Мало данных".into() }
            else if row.tilt.abs() < 0.08 { "Без уклона".into() }
            else if row.tilt > 0.0 { row.high_label.clone() }
            else { row.low_label.clone() };
        row.support = format!("Треков: {count}").into();
        output.push(row);
    }
    let notes = data["notes"].as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join(" ");
    let headline = format!("Из истории: {sampled} из {total}  ·  По модели: {embedded}  ·  Темп: {tempo}  ·  Замеров BPM: {bpm}");
    Some((output, headline, notes))
}

fn show(ui: &MusicDna<'_>, data: &Value, action: Action) -> Option<&'static str> {
    if matches!(action, Action::Measure) {
        let (rows, headline, notes) = measurement(&ui.get_rows(), data)?;
        ui.set_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_headline(headline.into());
        ui.set_notes(notes.into());
        return Some(if ui.get_dirty() { "Изменения ещё не сохранены" } else { "Замер не меняет настройки" });
    }
    let rows = settings(&ui.get_rows(), data)?;
    let active = rows.iter().any(|row| row.strength != 0);
    ui.set_rows(ModelRc::new(VecModel::from(rows)));
    ui.set_dirty(false);
    Some(if active { "Настройки действуют для новых подборок" } else { "Влияние ДНК отключено" })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn incomplete_or_out_of_range_preferences_do_not_become_a_reset() {
        let rows = ModelRc::default();
        assert!(settings(&rows, &json!({"axes":{"bass":{"high":true}}})).is_none());
        assert!(settings(&rows, &json!({"axes":{"tempo":{"high":false,"strength":101}}})).is_none());
        assert!(settings(&rows, &json!({"axes":{"new_axis":{"high":true,"strength":5}}})).is_none());
    }

    #[test]
    fn measuring_keeps_unsaved_choices_and_never_labels_a_missing_voice() {
        let draft = json!({"axes":{"vocals":{"high":false,"strength":80}}});
        let rows = ModelRc::new(VecModel::from(settings(&ModelRc::default(), &draft).unwrap()));
        let mut report = json!({"axes": {}, "total":5, "sampled":5, "embedded":4, "bpm_count":3,
                                "bpm_range":[87,116], "notes":[]});
        for (axis, ..) in AXES { report["axes"][axis] = json!({"count":4, "value":0.25}); }
        report["axes"]["vocals"] = json!({"count":0,"value":null});
        let (result, label, _) = measurement(&rows, &report).unwrap();
        assert!(label.contains("87–116 BPM"));
        assert!(!result[1].measured);
        assert_eq!(result[1].reading.as_str(), "Нет данных");
        assert_eq!(settings_body(&ModelRc::new(VecModel::from(result)))["axes"]["vocals"], draft["axes"]["vocals"]);
    }
}
