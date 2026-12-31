//! Overlay only the current recording. No local paths, catalog previews, or
//! private attempts go into a marks request; no marker data is persisted here.
use std::{cell::Cell, rc::Rc, thread::JoinHandle, time::{Duration, Instant}};

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};
use crate::{feature_context::Context, AppWindow, ListeningPrivacy, SignalWave, StudioWindow, WaveMark, WavePart};

#[derive(PartialEq)]
struct Source {
    token: Option<u64>,
    revision: u64,
    seconds: u32,
    private: bool,
    cues: bool,
}

#[derive(Default)]
pub(super) struct Marks {
    refresh: Rc<Cell<bool>>,
    source: Option<Source>,
    due: Option<Instant>,
    pending: Option<JoinHandle<Result<Value, String>>>,
}

fn caption(at: f32, radius: f32, annotated: bool, parts: ModelRc<WavePart>, marks: ModelRc<WaveMark>) -> SharedString {
    let mut text = SharedString::default();
    if annotated {
        if let Some(p) = parts.iter().find(|p| p.start <= at && at < p.end) {
            text.push_str(" · ≈ ");
            text.push_str(p.label.as_str());
        }
    }
    if let Some(m) = marks.iter().filter(|m| (at - m.at).abs() <= radius)
        .min_by(|a, b| (a.at - at).abs().total_cmp(&(b.at - at).abs())) {
        text.push_str(if m.replay { " · Возврат" } else { " · Любимый момент" });
    }
    text
}

fn markers(local: impl Iterator<Item = f32>, data: Option<&Value>, duration: f32, cues: bool) -> Vec<WaveMark> {
    let mut points = Vec::<WaveMark>::new();
    let mut add = |time: f32, replay| {
        if !(0.0..duration).contains(&time) { return; }
        let at = time / duration;
        // Adjacent points would cover one another even in the largest layout.
        if !points.iter().any(|m| m.replay == replay && (m.at - at).abs() < 0.015) {
            points.push(WaveMark { at, replay });
        }
    };
    for time in local.take(32) { add(time, false); }
    if let Some(data) = data.filter(|d| d["duration_s"].as_u64().is_some_and(|n| (n as f32 - duration).abs() <= 3.)) {
        for (name, replay) in [("saved", false), ("returns", true)] {
            if replay && !cues { continue; }
            let Some(rows) = data[name].as_array().filter(|r| r.len() <= 32) else { continue };
            for time in rows.iter().filter_map(Value::as_u64) { add(time as f32, replay); }
        }
    }
    points.sort_unstable_by(|a, b| a.at.total_cmp(&b.at));
    points
}

impl Marks {
    pub(super) fn bind(&self, ui: &AppWindow) {
        let wave = ui.global::<SignalWave>();
        wave.on_caption(caption);
        let dirty = self.refresh.clone();
        wave.on_refresh_marks(move || dirty.set(true));
    }

    pub(super) fn invalidate(&self) { self.refresh.set(true); }

    pub(super) fn tick(&mut self, ctx: &Context, ui: &AppWindow, window: &StudioWindow) {
        let hub = &ctx.hub;
        let privacy = window.global::<ListeningPrivacy>();
        let source = Source {
            token: ctx.queue.borrow().current_token(), revision: hub.recording_revision.get(),
            seconds: ui.get_duration().round() as u32,
            private: hub.private_mode.get() || hub.listening.borrow().private_attempt(),
            cues: privacy.get_loaded() && privacy.get_cues() && !privacy.get_busy(),
        };
        let wave = ui.global::<SignalWave>();
        let changed = self.refresh.replace(false) || self.source.as_ref() != Some(&source);
        let ready = self.pending.as_ref().is_some_and(JoinHandle::is_finished);
        // A queued refresh invalidates the in-flight result, even if we returned
        // to the same recording. Let the old request drain before starting one.
        if changed { self.due = Some(Instant::now() + Duration::from_millis(700)); }
        let result = if ready { self.pending.take().unwrap().join().ok().and_then(Result::ok) } else { None };
        if changed || (ready && self.due.is_none()) {
            if source.private || source.seconds == 0 || source.token.is_none() {
                wave.set_marks(ModelRc::default());
            } else {
                let remote = if self.due.is_none() { result.as_ref() } else { None };
                let points = markers(wave.invoke_bookmarks().iter(), remote, ui.get_duration(), source.cues);
                wave.set_marks(ModelRc::new(VecModel::from(points)));
            }
        }
        let can_fetch = !source.private && source.seconds > 0 && source.token.is_some();
        self.source = Some(source);
        if self.pending.is_some() || !self.due.is_some_and(|at| Instant::now() >= at) { return; }
        self.due = None;
        if !can_fetch { return; }
        let q = ctx.queue.borrow();
        let Some(item) = q.current() else { return };
        let Some(id) = super::library_id(ctx, item, ui.get_duration().floor() as i32) else { return };
        let body = json!({"nd_song_id": id});
        let client = hub.hub.clone();
        self.pending = Some(std::thread::spawn(move || client.send("POST", "/api/moments/marks", Some(body))));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlays_ignore_out_of_bounds_returns_disabled_cues_and_mismatched_recordings() {
        let data = json!({"duration_s": 120, "saved": [6, 120], "returns": [12, 13, -1, 999, null]});
        let marks = |duration, cues| markers([6., 30., f32::NAN].into_iter(), Some(&data), duration, cues);
        let points = marks(120., true);
        let times = |rows: Vec<WaveMark>| rows.into_iter().map(|m| (m.at, m.replay)).collect::<Vec<_>>();
        assert_eq!(times(points), [(0.05, false), (0.1, true), (0.25, false)]);
        assert_eq!(times(marks(120., false)), [(0.05, false), (0.25, false)]);
        assert_eq!(times(marks(60., true)), [(0.1, false), (0.5, false)]);
    }
}
