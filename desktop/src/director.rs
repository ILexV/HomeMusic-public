//! Read-only assistant preview. Only the explicit queue actions touch playback.
use std::rc::Rc;

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{feature_context::Context, hub, queue, DirectorRow, MusicDirector, StudioWindow};

const INVALID: &str = "Хаб вернул некорректную подборку. Обновите Хаб и повторите запрос.";

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { ctx: ctx.clone(), window: window.as_weak() });
    let weak = Rc::downgrade(&state);
    window.global::<MusicDirector>().on_compose(move || {
        if let Some(state) = weak.upgrade() { state.compose(); }
    });
    let weak = Rc::downgrade(&state);
    window.global::<MusicDirector>().on_place(move |play| {
        if let Some(state) = weak.upgrade() { state.place(play); }
    });
    state
}

impl State {
    fn compose(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicDirector>();
        if panel.get_busy() { return; }
        let prompt = panel.get_prompt();
        if prompt.trim().is_empty() || prompt.chars().count() > 5000 {
            panel.set_status("Опишите подборку, используя от 1 до 5000 символов.".into());
            return;
        }
        panel.set_submitted(prompt.clone());
        panel.set_busy(true);
        panel.set_rows(ModelRc::default());
        panel.set_status(Default::default());
        panel.set_notes(Default::default());
        panel.set_summary(Default::default());
        let weak = self.window.clone();
        let client = self.ctx.hub.hub.clone();
        let text = prompt.trim().to_string();
        std::thread::spawn(move || {
            let result = client.director(&text);
            let _ = weak.upgrade_in_event_loop(move |window| {
                let panel = window.global::<MusicDirector>();
                panel.set_busy(false);
                match result {
                    Ok(preview) => {
                        panel.set_summary(preview.summary.into());
                        panel.set_notes(preview.notes.into());
                        let rows: Vec<_> = preview.tracks.into_iter().map(DirectorRow::from).collect();
                        panel.set_rows(ModelRc::new(VecModel::from(rows)));
                    }
                    Err(error) => panel.set_status(error.into()),
                }
            });
        });
    }

    fn place(&self, play: bool) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<MusicDirector>();
        let rows = panel.get_rows();
        if panel.get_busy() || rows.row_count() == 0 || panel.get_prompt() != panel.get_submitted() { return; }
        let items = rows.iter().map(|row| queue::Item {
            id: row.song_id.to_string(), listen_ref: row.track_ref.to_string(), title: row.title.to_string(),
            artist: row.artist.to_string(), album: row.album.to_string(), duration_s: row.seconds as u32,
            path: String::new(), meta: String::new(),
        });
        if play {
            let mut ordered = queue::Queue::from_tracks("Музыкальный режиссёр", items.collect());
            ordered.set_context("library");
            // A progression must not inherit a previous queue's shuffle or repeat-one.
            ordered.set_smart_enabled(self.ctx.queue.borrow().smart_enabled());
            ordered.select(0);
            self.ctx.replace_queue(ordered, Some(queue::Start::Manual));
            panel.set_status("Подборка открыта в плеере.".into());
        } else if let Some(ui) = self.ctx.ui.upgrade() {
            crate::cancel_queue_load(&ui, &self.ctx.hub);
            append(&mut self.ctx.queue.borrow_mut(), items);
            self.ctx.hub.album_id.borrow_mut().clear();
            self.ctx.refresh_queue();
            panel.set_status(format!("Добавлено в конец очереди: {}", rows.row_count()).into());
        }
    }
}

fn append(queue: &mut queue::Queue, items: impl Iterator<Item = queue::Item>) {
    let first = queue.items().len();
    queue.extend(items);
    queue.set_source(first..queue.items().len(), "library");
    if first == 0 { queue.select(0); }
}

struct Preview {
    summary: String,
    notes: String,
    tracks: Vec<Track>,
}

struct Track {
    playable: hub::Playable,
    phase: String,
    reason: String,
}

impl From<Track> for DirectorRow {
    fn from(track: Track) -> Self {
        let song = track.playable;
        Self {
            song_id: song.nd_song_id.into(), track_ref: song.reference.into(), title: song.title.into(),
            artist: song.artist.into(), album: song.album.into(), seconds: song.duration_s as i32,
            duration: queue::total_clock(song.duration_s.into()).into(),
            phase: track.phase.into(), reason: track.reason.into(),
        }
    }
}

impl hub::Hub {
    fn director(&self, prompt: &str) -> Result<Preview, String> {
        let body = self.send("POST", "/api/assistant/director", Some(json!({ "text": prompt })))?;
        preview(&body).ok_or_else(|| INVALID.to_string())
    }
}

fn preview(body: &Value) -> Option<Preview> {
    let summary = body["summary"].as_str()?.to_owned();
    let notes = body["notes"].as_array()?.iter().map(Value::as_str).collect::<Option<Vec<_>>>()?.join("\n");
    let mut tracks = Vec::new();
    // Reject the whole response rather than silently changing the duration/order or playing a preview.
    for row in body["tracks"].as_array()? {
        let playable = hub::playable(row)?;
        if playable.nd_song_id.is_empty() || playable.title.is_empty() || !(1..=i32::MAX as u32).contains(&playable.duration_s) {
            return None;
        }
        tracks.push(Track { playable, phase: row["phase"].as_str()?.to_owned(), reason: row["reason"].as_str()?.to_owned() });
    }
    Some(Preview { summary, notes, tracks })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_catalog_only_result_never_silently_substitutes_a_preview() {
        let track = json!({"title":"Бит", "nd_song_id":"one", "ref":"dz:1", "duration_s":120,
                           "phase":"Вступление", "reason":"Ритм"});
        let mut response = json!({"summary":"2 трека", "notes":[], "tracks":[track, track]});
        response["tracks"][1]["nd_song_id"] = Value::Null;
        assert!(preview(&response).is_none());
    }

    #[test]
    fn appending_preserves_the_current_occurrence_and_the_requested_order() {
        let mut queue = queue::Queue::from_tracks("Сейчас", Vec::new());
        append(&mut queue, [queue::Item::file("a", "A")].into_iter());
        assert_eq!(queue.current().unwrap().title, "A");
        let playing = queue.current_token();
        append(&mut queue, [queue::Item::file("b", "B"), queue::Item::file("c", "C")].into_iter());
        assert_eq!(queue.current_token(), playing);
        assert_eq!(queue.items().iter().map(|t| &*t.title).collect::<Vec<_>>(), ["A", "B", "C"]);
    }
}
