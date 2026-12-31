//! Coalesce slider changes while the Hub prepares a batch. The editor belongs to the displayed
//! wave and queue instance, not the current song: playback can advance during a request.
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{hub, Job, State, ToolsWindow};

const ENERGY: [&str; 3] = ["calm", "any", "energetic"];
const DISCOVERY: [&str; 3] = ["new", "balanced", "familiar"];
const DIVERSITY: [&str; 3] = ["focused", "balanced", "varied"];
const VOCALS: [&str; 3] = ["any", "vocal", "instrumental"];

fn level(value: f32) -> usize { value.round().clamp(0.0, 2.0) as usize }

fn position(options: &[&str], value: &Value, neutral: usize) -> usize {
    options.iter().position(|&option| value.as_str() == Some(option)).unwrap_or(neutral)
}

#[derive(Default)]
pub(super) struct Editor {
    session: String,
    instance: u64,
    pending: Option<(Instant, Value)>,
}

impl Editor {
    pub(super) fn matches(&self, wave: &hub::WaveLive, instance: u64) -> bool {
        self.session == wave.id && (!wave.on() || self.instance == instance)
    }

    fn attach(&mut self, wave: &hub::WaveLive, instance: u64) -> bool {
        if self.matches(wave, instance) { return false; }
        self.session.clone_from(&wave.id);
        self.instance = instance;
        self.pending = None;
        true
    }

    pub(super) fn waiting(&self) -> bool { self.pending.is_some() }

    pub(super) fn schedule(&mut self, preferences: Value) {
        self.pending = Some((Instant::now() + Duration::from_millis(200), preferences));
    }

    pub(super) fn superseded(&mut self, response: &Value) -> bool {
        if let Some((_, next)) = &self.pending {
            if next != response { return true; }
            self.pending = None;
        }
        false
    }
}

impl State {
    pub(super) fn preferences(t: &ToolsWindow) -> Value {
        json!({
            "energy": ENERGY[level(t.get_recommendations_energy())],
            "discovery": DISCOVERY[level(t.get_recommendations_discovery())],
            "diversity": DIVERSITY[level(t.get_recommendations_diversity())],
            "vocals": VOCALS[t.get_recommendations_vocals().clamp(0, 2) as usize],
        })
    }

    pub(super) fn load_wave(&self) {
        let Some(t) = self.tools.upgrade() else { return };
        let wave = self.ctx.hub.wave.borrow();
        let p = &wave.preferences;
        t.set_recommendations_energy(position(&ENERGY, &p["energy"], 1) as f32);
        t.set_recommendations_discovery(position(&DISCOVERY, &p["discovery"], 1) as f32);
        t.set_recommendations_diversity(position(&DIVERSITY, &p["diversity"], 1) as f32);
        t.set_recommendations_vocals(position(&VOCALS, &p["vocals"], 0) as i32);
    }

    pub(super) fn apply_wave(&self) {
        let Some(t) = self.tools.upgrade() else { return };
        let mut wave = self.ctx.hub.wave.borrow_mut();
        let mut editor = self.mood.borrow_mut();
        if !wave.on() || !editor.matches(&wave, self.ctx.queue.borrow().instance()) { return; }
        if self.ctx.hub.wave_busy.get() {
            drop(wave);
            self.load_wave();
            self.status("Дождитесь запуска новой волны.");
            return;
        }
        let preferences = Self::preferences(&t);
        if !wave.asking && !editor.waiting() && preferences == wave.preferences {
            self.status("Эти настройки уже действуют.");
            return;
        }
        editor.schedule(preferences);
        wave.retuning = true;
        t.set_recommendations_busy(true);
        self.status("Обновляем следующие песни…");
    }

    pub(super) fn poll_mood(&self) {
        let q = self.ctx.queue.borrow();
        let instance = q.instance();
        let mut editor = self.mood.borrow_mut();
        let mut wave = self.ctx.hub.wave.borrow_mut();
        if editor.attach(&wave, instance) {
            wave.retuning = false;
            drop(wave);
            self.reset_steering();
            self.load_wave();
            return;
        }
        if self.policy_refresh.get().is_some_and(|i| i != instance || !wave.on()) {
            self.policy_refresh.set(None);
        }
        if !wave.on() || wave.asking || self.ctx.hub.wave_busy.get() { return; }
        let preferences = match &editor.pending {
            Some((due, _)) if Instant::now() < *due => return,
            Some(_) => editor.pending.take().unwrap().1,
            None if self.policy_refresh.get().is_some() => wave.preferences.clone(),
            None => return,
        };
        self.policy_refresh.set(None);
        self.request_wave(&q, &mut wave, Some(preferences), None);
    }

    pub(super) fn request_wave(&self, q: &crate::queue::Queue, wave: &mut hub::WaveLive,
                               preferences: Option<Value>, command: Option<(&'static str, Value)>) {
        let session = wave.id.clone();
        wave.asking = true;
        wave.retuning = false;
        let played = std::mem::take(&mut wave.pending);
        let queued: Vec<_> = q.items().iter().enumerate().skip(q.index().map_or(0, |i| i + 1))
            .filter(|(i, item)| q.row_source(*i).is_none() && !item.listen_ref.is_empty())
            .take(50).map(|(_, item)| item.listen_ref.as_str()).collect();
        let mut body = json!({"played": &played, "queued": queued});
        if let Some(preferences) = preferences { body["preferences"] = preferences; }
        let steering = command.map(|(action, value)| { body["steer"] = value; action });
        let path = format!("/api/wave/{}/next", hub::encode(&session));
        let job = Job::Wave { session, instance: q.instance(), current: q.current_token(), played, steering };
        self.request(job, "POST", path, Some(body));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rapid_changes_supersede_inflight_batches_but_never_follow_a_replaced_queue() {
        let wave = hub::WaveLive { id: "s".into(), ..Default::default() };
        let mut editor = Editor::default();
        assert!(editor.attach(&wave, 1));
        editor.schedule(json!({"energy": "calm"}));
        editor.schedule(json!({"energy": "energetic"}));
        assert!(editor.superseded(&json!({"energy": "calm"})));
        assert!(!editor.attach(&wave, 1));
        assert!(editor.waiting());
        assert!(!editor.superseded(&json!({"energy": "energetic"})));
        assert!(!editor.waiting());
        editor.schedule(json!({"diversity": "focused"}));
        assert!(editor.attach(&wave, 2));
        assert!(!editor.waiting());
    }
}
