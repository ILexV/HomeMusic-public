//! A draft has its own reply channel. Discarding it drops any late worker reply;
//! neither preparing nor polling a draft touches WaveLive or its listening events.
use std::borrow::Cow;
use std::fmt::Write;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{encode, State, ToolsWindow};
use crate::{hub, queue, recordings};

const STALE: &str = "Очередь или настройки изменились. Запросите другой вариант (F5).";
type Response = Receiver<Result<hub::WaveBatch, String>>;

enum Phase {
    Loading { reply: Response, id: Option<String> },
    Preparing { id: String, poll_at: Instant },
    Ready(hub::WaveBatch),
    Accepting { shown: hub::WaveBatch, reply: Response },
}

struct Source {
    revision: u64,
    load: u64,
    policy: u64,
    session: String,
    preferences: Value,
}

impl Source {
    fn capture(q: &queue::Queue, wave: &hub::WaveLive, load: u64, policy: u64) -> Self {
        Self { revision: q.revision(), load, policy, session: wave.id.clone(), preferences: wave.preferences.clone() }
    }

    fn matches(&self, q: &queue::Queue, wave: &hub::WaveLive, load: u64, policy: u64) -> bool {
        self.revision == q.revision() && self.load == load && self.policy == policy
            && self.session == wave.id && self.preferences == wave.preferences
    }
}

pub(super) struct Draft {
    source: Source,
    phase: Phase,
    deadline: Instant,
}

fn preview_body(q: &queue::Queue, wave: &hub::WaveLive, previous: &[hub::Playable], preferences: impl FnOnce() -> Value) -> Value {
    // Reserve room for the last variant even if the user has a very long queue.
    let current = q.current().and_then(recordings::reference);
    let upcoming = q.items().iter().skip(q.index().map_or(0, |n| n + 1)).filter_map(recordings::reference);
    let mut avoid = Vec::new();
    for reference in current.into_iter().chain(previous.iter().map(|s| Cow::Borrowed(s.reference.as_str()))).chain(upcoming) {
        if reference.chars().count() <= 128 && !avoid.contains(&reference) { avoid.push(reference); }
        if avoid.len() == 50 { break; }
    }
    if wave.on() {
        json!({"session_id": wave.id, "client": "desktop", "avoid": avoid})
    } else {
        json!({"preferences": preferences(), "origin": "home_card", "client": "desktop", "avoid": avoid})
    }
}

fn matches_shown(shown: &hub::WaveBatch, accepted: &hub::WaveBatch) -> bool {
    !shown.tracks.is_empty() && shown.session_id == accepted.session_id
        && shown.tracks.iter().map(|s| &s.reference).eq(accepted.tracks.iter().map(|s| &s.reference))
}

fn clear(t: &ToolsWindow) {
    t.set_recommendations_preview_note("".into());
    t.set_recommendations_preview_tracks("".into());
    t.set_recommendations_preview_busy(false);
    t.set_recommendations_accepting(false);
}

impl State {
    fn post_draft(&self, path: String, body: Value) -> Response {
        let client = self.ctx.hub.hub.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let result = client.send("POST", &path, Some(body)).and_then(|v| {
                let batch = hub::parse_wave(&v);
                if batch.session_id.is_empty() || v["tracks"].as_array().is_none_or(|rows| rows.len() != batch.tracks.len()) {
                    Err("Хаб вернул неполный вариант волны".into())
                } else { Ok(batch) }
            });
            let _ = tx.send(result);
        });
        rx
    }

    pub(super) fn preview_wave(&self) {
        let (Some(ui), Some(t)) = (self.ctx.ui.upgrade(), self.tools.upgrade()) else { return };
        t.set_active_panel(8);
        t.set_recommendations_page(0);
        if crate::show_centered(&ui, &t).is_err() { return; }
        if !self.active.replace(true) { self.refresh(); }
        let hub = &self.ctx.hub;
        if hub.wave_busy.get() || hub.wave.borrow().asking || self.mood.borrow().waiting() || ui.get_queue_busy() {
            self.status("Дождитесь загрузки очереди и нажмите F5 ещё раз.");
            return;
        }
        let q = self.ctx.queue.borrow();
        let wave = hub.wave.borrow();
        let mut slot = self.preview.borrow_mut();
        let previous = match slot.as_ref().map(|draft| &draft.phase) {
            Some(Phase::Loading { .. } | Phase::Accepting { .. }) => return,
            Some(Phase::Ready(batch)) => batch.tracks.as_slice(),
            _ => &[],
        };
        let body = preview_body(&q, &wave, previous, || Self::preferences(&t));
        let reply = self.post_draft("/api/wave/preview".into(), body);
        *slot = Some(Draft {
            source: Source::capture(&q, &wave, hub.queue_generation.get(), self.policy_generation.get()),
            phase: Phase::Loading { reply, id: None },
            deadline: Instant::now() + Duration::from_secs(30),
        });
        self.status("");
        t.set_recommendations_preview_busy(true);
        t.set_recommendations_preview_tracks("".into());
        t.set_recommendations_preview_note("Подбираем другой вариант…".into());
    }

    fn current_source(&self, source: &Source) -> bool {
        let hub = &self.ctx.hub;
        source.matches(&self.ctx.queue.borrow(), &hub.wave.borrow(), hub.queue_generation.get(), self.policy_generation.get())
    }

    pub(super) fn accept_wave(&self) {
        let Some(t) = self.tools.upgrade() else { return };
        let Some(mut draft) = self.preview.take() else { return };
        if !self.current_source(&draft.source) { clear(&t); self.status(STALE); return; }
        if let Phase::Ready(shown) = draft.phase {
            let reply = self.post_draft(format!("/api/wave/{}/accept", encode(&shown.session_id)), json!({}));
            draft.phase = Phase::Accepting { shown, reply };
            t.set_recommendations_preview_busy(true);
            t.set_recommendations_accepting(true);
            t.set_recommendations_preview_note("Проверяем доступность выбранного варианта…".into());
        }
        self.preview.replace(Some(draft));
    }

    pub(super) fn discard_wave(&self) {
        let Some(t) = self.tools.upgrade() else { return };
        if t.get_recommendations_accepting() { return; }
        self.preview.take();
        clear(&t);
    }

    pub(super) fn poll_preview(&self, t: &ToolsWindow, visible: bool) {
        let mut slot = self.preview.borrow_mut();
        let Some(draft) = slot.as_mut() else { return };
        if !visible && !matches!(draft.phase, Phase::Accepting { .. }) {
            *slot = None;
            clear(t);
            return;
        }
        let outcome = if self.current_source(&draft.source) {
            self.update_draft(t, draft)
        } else { Err(STALE.into()) };
        if matches!(outcome, Ok(None)) { return; }
        *slot = None;
        drop(slot);
        clear(t);
        match outcome {
            Err(error) => self.status(&error),
            Ok(Some(batch)) => {
                let Some(ui) = self.ctx.ui.upgrade() else { return };
                let hub = &self.ctx.hub;
                let (personal, origin) = {
                    let wave = hub.wave.borrow();
                    if wave.on() { (wave.personal, wave.origin.clone()) } else { (true, "home_card".into()) }
                };
                if crate::install_wave(&ui, hub, &self.ctx.queue, batch, personal, origin) {
                    self.ctx.play_current(queue::Start::Auto);
                    crate::refresh_home(&ui, hub, self.ctx.player.borrow().snapshot().playing);
                    self.status("Выбранный вариант волны включён.");
                }
            }
            Ok(None) => unreachable!(),
        }
    }

    // Only the successful reply to an explicit accept can return a playable batch.
    fn update_draft(&self, t: &ToolsWindow, draft: &mut Draft) -> Result<Option<hub::WaveBatch>, String> {
        let reply = match &draft.phase {
            Phase::Ready(_) => return Ok(None),
            Phase::Preparing { id, poll_at } => {
                if Instant::now() >= *poll_at {
                    let reply = self.post_draft(format!("/api/wave/{}/preview", encode(id)), json!({}));
                    draft.phase = Phase::Loading { reply, id: Some(id.clone()) };
                    t.set_recommendations_preview_busy(true);
                }
                return Ok(None);
            }
            Phase::Loading { reply, .. } | Phase::Accepting { reply, .. } => reply,
        };
        let batch = match reply.try_recv() {
            Ok(result) => result.map_err(|e| format!("{e}. Очередь не изменена. Другой вариант — F5."))?,
            Err(TryRecvError::Empty) => return Ok(None),
            Err(TryRecvError::Disconnected) => return Err("Запрос варианта волны прерван.".into()),
        };
        if let Phase::Accepting { shown, .. } = &draft.phase {
            return if matches_shown(shown, &batch) { Ok(Some(batch)) } else { Err(STALE.into()) };
        }
        if batch.session_id == draft.source.session || matches!(&draft.phase,
            Phase::Loading { id: Some(id), .. } if *id != batch.session_id) { return Err(STALE.into()); }
        t.set_recommendations_preview_busy(false);
        if batch.tracks.is_empty() {
            if !batch.pending || Instant::now() >= draft.deadline {
                return Err("Нет готовых полных записей. Попробуйте другой вариант (F5).".into());
            }
            t.set_recommendations_preview_note("Записи ещё готовятся. Проверим готовность через несколько секунд…".into());
            draft.phase = Phase::Preparing { id: batch.session_id, poll_at: Instant::now() + Duration::from_secs(2) };
        } else {
            let mut list = String::new();
            for (index, track) in batch.tracks.iter().enumerate() {
                let _ = writeln!(list, "{}. {} — {}", index + 1, track.artist, track.title);
            }
            t.set_recommendations_preview_note(batch.notice.as_str().into());
            t.set_recommendations_preview_tracks(list.into());
            draft.phase = Phase::Ready(batch);
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browsing_avoids_current_previous_variant_and_upcoming_without_draining_wave() {
        let mut q = queue::Queue::from_tracks("wave", (0..80).map(|id| queue::Item {
            id: id.to_string(), ..queue::Item::file("", "track")
        }).collect());
        q.select(3);
        let wave = hub::WaveLive { id: "playing".into(), pending: vec![json!({"kind":"start"})], ..Default::default() };
        let prior = hub::parse_wave(&json!({"tracks":[{"ref":"dz:10", "title":"other"}]}));
        let body = preview_body(&q, &wave, &prior.tracks, hub::neutral_preferences);
        assert_eq!(body["session_id"], "playing");
        assert!(body.get("played").is_none() && body.get("preferences").is_none());
        assert_eq!(body["avoid"][0], "nd:3");
        assert_eq!(body["avoid"][1], "dz:10");
        assert_eq!(body["avoid"][2], "nd:4");
        assert_eq!(body["avoid"].as_array().unwrap().len(), 50);
    }

    #[test]
    fn stale_preview_cannot_replace_a_new_occurrence_or_policy() {
        let mut q = queue::Queue::from_tracks("wave", vec![queue::Item::file("a", "A"); 2]);
        q.select(0);
        let mut wave = hub::WaveLive { id: "current".into(), ..Default::default() };
        let source = Source::capture(&q, &wave, 1, 0);
        assert!(source.matches(&q, &wave, 1, 0));
        assert!(!source.matches(&q, &wave, 2, 0));
        assert!(!source.matches(&q, &wave, 1, 1));
        wave.preferences = json!({"energy":"calm"});
        assert!(!source.matches(&q, &wave, 1, 0));
        wave.preferences = Value::Null;
        q.select(0);
        assert!(!source.matches(&q, &wave, 1, 0));
        let source = Source::capture(&q, &wave, 1, 0);
        q.move_item(0, 1);
        assert!(!source.matches(&q, &wave, 1, 0));
    }

    #[test]
    fn acceptance_rejects_substitution_or_reordering_even_for_identical_titles() {
        let shown = hub::parse_wave(&json!({"session_id":"draft", "tracks":[
            {"ref":"dz:1", "title":"song"}, {"ref":"dz:2", "title":"song"}]}));
        let mut accepted = shown.clone();
        accepted.tracks[0].nd_song_id = "new-library-copy".into();
        assert!(matches_shown(&shown, &accepted));
        accepted.tracks.reverse();
        assert!(!matches_shown(&shown, &accepted));
        accepted.tracks.reverse();
        accepted.session_id = "unrelated".into();
        assert!(!matches_shown(&shown, &accepted));
    }
}
