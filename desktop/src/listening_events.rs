//! One playback attempt across native errors, manual departures, and gapless promotion.
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc::{self, Receiver, SyncSender}};
use std::thread;
use std::time::{Duration, Instant};
use serde_json::{json, Value};
use crate::{hub, player::{PlaybackPhase, PlaybackState}, queue::{Item, Queue, Start}, HubState};

struct Attempt {
    token: Option<u64>, id: String, item: Item, context: String, origin: String,
    start: Start,
    listened_ms: u64, previous: Option<(Instant, PlaybackState)>, started: bool, terminal: bool,
    checkpoint: Instant,
    private: bool, measure: bool, cues: Cues,
}

impl Attempt {
    fn from_queue(queue: &Queue, wave: &hub::WaveLive, start: Start) -> Option<Self> {
        let index = queue.index()?;
        let context = context_at(queue, wave, index);
        let source = queue.row_source(index).unwrap_or(queue.context());
        let origin = if context.strip_prefix("wave:") == Some(wave.id.as_str()) { wave.origin.as_str() }
            else if source.starts_with("mix:") { "mix_page" }
            else if source.starts_with("playlist:") { "playlist_page" }
            else if source == "liked" { "liked_page" }
            else if matches!(source, "album" | "library" | "search") { source }
            else { "" };
        Some(Self {
            token: queue.current_token(), id: hub::event_id(), item: queue.current()?.clone(),
            start, context, origin: origin.into(), listened_ms: 0, previous: None,
            started: false, terminal: false, checkpoint: Instant::now(),
            private: false, measure: false, cues: Cues::default(),
        })
    }

    fn event(&self, kind: &str, snapshot: Option<&PlaybackState>, device: &str) -> Option<Value> {
        if self.private { return None; }
        let snapshot = snapshot.or_else(|| self.previous.as_ref().map(|(_, s)| s));
        let position = snapshot.map_or(0.0, |s| s.position_s);
        let duration = snapshot.map_or(self.item.duration_s as f32, |s| s.duration_s);
        let mut event = hub::wave_event(kind, &self.item.id, &self.item.listen_ref, position, duration, "", &self.origin)?;
        event["context"] = if self.context.is_empty() { Value::Null } else { json!(self.context) };
        // Bare contexts identify a surface, not a launch of a list.
        event["launch_id"] = if (self.context == "liked" || self.context.contains(':')) && self.context.len() <= 64 {
            json!(self.context)
        } else { Value::Null };
        if self.origin.is_empty() { event["launch_origin"] = Value::Null; }
        if let Some(trigger) = self.start.trigger() { event["play_trigger"] = json!(trigger); }
        event["playback_id"] = json!(self.id);
        event["device_id"] = json!(device);
        event["listened_ms"] = json!(self.listened_ms);
        event["position_s"] = json!(position.max(0.0).min(86400.0));
        event["duration_s"] = json!(duration.max(0.0).min(86400.0));
        if matches!(kind, "skip" | "finish") {
            if self.measure {
                self.cues.attach(&mut event, duration.min(86400.0));
            } else {
                event["no_behavior"] = json!(true);
            }
        }
        Some(event)
    }
}

/// Only UI gestures arm these detectors. Restores, silence trimming, normalization and
/// automatic repeat never call them. A gesture must actually land and be listened to.
#[derive(Default)]
struct Cues {
    seek: Option<(f32, f32, u64)>, // from, requested position, heard after landing
    rewind: Option<u32>,
    intro: Option<u32>,
    raise: Option<(f32, u64)>, // baseline and heard at increased level
    louder: bool,
}

impl Cues {
    fn seek(&mut self, snapshot: &PlaybackState, to: f32) {
        if !snapshot.seekable || !to.is_finite() || !(0.0..snapshot.duration_s).contains(&to) { return; }
        let from = self.seek.filter(|(_, _, ms)| *ms < 1000).map_or(snapshot.position_s, |x| x.0);
        self.seek = Some((from, to, 0));
    }

    fn volume(&mut self, snapshot: &PlaybackState, to: f32) {
        if self.louder || !snapshot.playing || !to.is_finite() { return; }
        let base = self.raise.map_or(snapshot.volume, |x| x.0);
        if base <= 0.0 || to <= base {
            self.raise = None;
        } else if self.raise.is_none() {
            self.raise = Some((base, 0));
        }
    }

    fn observe(&mut self, snapshot: &PlaybackState, delta: u64) {
        if delta == 0 { return; }
        if let Some((from, to, heard)) = &mut self.seek {
            let expected = *to + (*heard + delta) as f32 / 1000.0;
            if (snapshot.position_s - expected).abs() > 1.5 {
                self.seek = None;
            } else {
                *heard += delta;
                if *from - *to >= 4.0 && *heard >= 5000 {
                    self.rewind = Some(*to as u32);
                    self.seek = None;
                } else if *from <= 15.0 && *to - *from >= 5.0 && *to <= 60.0
                    && *to <= snapshot.duration_s / 3.0 && *heard >= 15000 {
                    self.intro = Some(*to as u32);
                    self.seek = None;
                }
            }
        }
        if let Some((base, heard)) = &mut self.raise {
            if snapshot.volume - *base >= 0.049 {
                *heard += delta;
                if *heard >= 5000 {
                    self.louder = true;
                    self.raise = None;
                }
            } else {
                *heard = 0;
            }
        }
    }

    fn attach(&self, event: &mut Value, duration: f32) {
        if let Some(at) = self.rewind.filter(|n| (*n as f32) < duration) {
            event["behavior"]["rewind_s"] = json!(at);
        }
        if let Some(to) = self.intro.filter(|n| (*n as f32) <= duration / 3.0) {
            event["behavior"]["intro_to_s"] = json!(to);
        }
        if self.louder { event["behavior"]["volume_up"] = json!(true); }
    }
}

pub(crate) struct State {
    attempt: Option<Attempt>, device: String, measure: Option<bool>, outbox: Outbox,
}

pub(crate) fn context(queue: &Queue, hub: &HubState, index: usize) -> String {
    context_at(queue, &hub.wave.borrow(), index)
}

fn context_at(queue: &Queue, wave: &hub::WaveLive, index: usize) -> String {
    if let Some(rec) = queue.recommendation(index) { return format!("smart:{}", rec.session); }
    if let Some(source) = queue.row_source(index) { return source.to_owned(); }
    if wave.on() { return format!("wave:{}", wave.id); }
    queue.context().to_owned()
}

impl State {
    pub fn new(config: &crate::navidrome::ServerConfig) -> Self {
        let account = crate::playback_session::account_key(config);
        let path = crate::paths::dir().join("listening-data").join(&account).join("events.json");
        Self { attempt: None, device: format!("desktop-{}", hub::event_id()), measure: None,
               outbox: Outbox::open(path, account) }
    }

    pub fn set_behavior(&mut self, enabled: bool) {
        let initial = self.measure.replace(enabled).is_none();
        if let Some(a) = &mut self.attempt {
            if !enabled {
                a.measure = false;
                a.cues = Cues::default();
            } else if initial && !a.private {
                // Playback can start before the first authenticated preferences reply.
                a.measure = true;
            }
        }
    }

    pub fn sync_status(&self) -> String {
        let status = self.outbox.status.lock().unwrap_or_else(|e| e.into_inner());
        format!("К отправке: {}. {} {}", status.count, status.note, status.warning)
    }

    pub fn enter_private(&mut self) {
        // Latch until the next real load, including gapless promotion. Toggling off
        // mid-song must not report a finish, progress, skip, or cache popularity.
        if let Some(a) = &mut self.attempt {
            a.private = true;
            a.cues = Cues::default();
            a.previous = None;
        }
    }

    pub(crate) fn device(&self) -> &str { &self.device }

    pub fn private_attempt(&self) -> bool {
        self.attempt.as_ref().is_some_and(|a| a.private)
    }

    pub fn seek(&mut self, snapshot: &PlaybackState, to: f32) {
        if let Some(a) = self.attempt.as_mut().filter(|a| !a.private && a.measure && !a.terminal && a.started) {
            a.cues.seek(snapshot, to);
            a.previous = None; // never charge seek distance, even during short slider drags
        }
    }

    pub fn volume(&mut self, snapshot: &PlaybackState, to: f32) {
        if let Some(a) = self.attempt.as_mut().filter(|a| !a.private && a.measure && !a.terminal && a.started) {
            a.cues.volume(snapshot, to);
        }
    }

    pub fn attempt_token(&self) -> Option<u64> {
        self.attempt.as_ref().and_then(|attempt| attempt.token)
    }

    pub fn failed(&mut self, hub: &HubState) {
        self.emit("error", None, hub);
    }

    pub fn interrupted(&mut self, snapshot: &PlaybackState, hub: &HubState) {
        self.observe(snapshot);
        self.emit("interrupted", Some(snapshot), hub);
    }

    pub fn begin(&mut self, queue: &Queue, hub: &HubState, start: Start) {
        if self.attempt.as_ref().is_some_and(|a| !a.terminal) { self.emit("interrupted", None, hub); }
        self.attempt = Attempt::from_queue(queue, &hub.wave.borrow(), start);
        if let Some(a) = &mut self.attempt {
            a.private = hub.private_mode.get();
            a.measure = self.measure == Some(true) && !a.private;
        }
    }

    fn observe(&mut self, snapshot: &PlaybackState) {
        if let Some(a) = &mut self.attempt {
            if a.private { return; }
            let now = Instant::now();
            if let Some((at, previous)) = &a.previous {
                let delta = listened_delta(previous, snapshot, now.duration_since(*at));
                a.listened_ms = (a.listened_ms + delta).min(604800000);
                if a.measure { a.cues.observe(snapshot, delta); }
            }
            a.previous = Some((now, snapshot.clone()));
        }
    }

    fn emit(&mut self, kind: &str, snapshot: Option<&PlaybackState>, hub: &HubState) {
        let Some(a) = &mut self.attempt else { return };
        if a.terminal { return; }
        if hub.private_mode.get() { a.private = true; }
        if !a.private && kind != "start" {
            hub.offline.listened(&a.item, &a.id, a.listened_ms);
        }
        if let Some(event) = a.event(kind, snapshot, &self.device) {
            if !safe_event(&event) {
                self.outbox.warn("История не отправлена: некорректный идентификатор.");
            } else {
                // The durable journal owns all checkpoints. Live ranking only needs starts and
                // outcomes; copying progress into it would also wake smart shuffle every 15 s.
                if kind != "progress" {
                    if a.context.strip_prefix("wave:").is_some_and(|id| !id.is_empty() && id == hub.wave.borrow().id) {
                        let mut wave = hub.wave.borrow_mut();
                        wave.pending.push(event.clone());
                        trim_feedback(&mut wave.pending);
                    } else if a.context.starts_with("smart:") {
                        if let Some(modes) = hub.modes.borrow().upgrade() { modes.queue_event(event.clone()); }
                    }
                }
                self.outbox.send(Command::Append(event));
            }
        }
        if matches!(kind, "skip" | "finish" | "error" | "interrupted") { a.terminal = true; }
        if kind == "start" { a.started = true; }
        a.checkpoint = Instant::now();
    }

    pub fn depart(&mut self, snapshot: &PlaybackState, item: &Item, hub: &HubState, natural: bool) {
        let Some(a) = &self.attempt else { return };
        if a.item != *item || a.terminal { return; }
        self.observe(snapshot);
        let listened_ms = self.attempt.as_ref().unwrap().listened_ms;
        self.emit(departure_kind(snapshot, natural, listened_ms), Some(snapshot), hub);
    }

    pub fn tick(&mut self, snapshot: &PlaybackState, queue: &Queue, hub: &HubState) {
        // Selecting/undoing/enqueuing a row without loading it is not a playback attempt.
        if self.attempt.as_ref().is_some_and(|a| !a.terminal && a.token == queue.current_token()) {
            self.observe(snapshot);
            if snapshot.phase == PlaybackPhase::Error { self.emit("error", Some(snapshot), hub); }
            else if snapshot.phase == PlaybackPhase::Stopped { self.emit("interrupted", Some(snapshot), hub); }
            else if snapshot.phase == PlaybackPhase::Playing {
                if self.attempt.as_ref().is_some_and(|a| !a.started) { self.emit("start", Some(snapshot), hub); }
                else if self.attempt.as_ref().is_some_and(|a| a.checkpoint.elapsed() >= Duration::from_secs(15)) { self.emit("progress", Some(snapshot), hub); }
            }
        }
        if !self.outbox.attached {
            self.outbox.send(Command::Connect(hub.hub.clone()));
            self.outbox.attached = true;
        }
    }
}

/// Session feedback is a second delivery of journal IDs, never the durable copy.
pub(crate) fn trim_feedback(events: &mut Vec<Value>) {
    if events.len() > 500 { events.drain(..events.len() - 500); }
}

const CAPACITY: usize = 2048;
const BATCH: usize = 64;

// Never serialize Queue, Item or raw stream fields. Check records again on restore.
fn safe_event(event: &Value) -> bool {
    let Some(fields) = event.as_object() else { return false };
    event["client"] == "desktop" && event["target_type"] == "track"
        && (event["nd_song_id"].is_string() || event["ref"].is_string())
        && event["event_id"].is_string() && event["device_id"].is_string() && event["playback_id"].is_string()
        && matches!(event["kind"].as_str(), Some("start" | "progress" | "finish" | "skip" | "interrupted" | "error"))
        && fields.iter().all(|(key, value)| match key.as_str() {
            "event_id" | "device_id" | "playback_id" | "ref" | "nd_song_id" | "context" |
            "launch_id" | "launch_origin" | "play_trigger" | "kind" | "target_type" | "client" | "ts" =>
                value.is_null() || value.as_str().is_some_and(|s| !s.is_empty()
                    && s.len() <= (if key == "context" { 128 } else { 64 })
                    && s.bytes().all(|c| c.is_ascii_alphanumeric() || b":._-+".contains(&c))),
            "position_s" | "duration_s" | "listened_ms" => value.is_number(),
            "no_behavior" => value.is_boolean(),
            "behavior" => value.as_object().is_some_and(|cues| cues.iter().all(|(k, v)| match k.as_str() {
                "intro_to_s" | "rewind_s" => v.is_u64(),
                "volume_up" => v.is_boolean(),
                _ => false,
            })),
            _ => false,
        })
}

struct Journal {
    path: PathBuf,
    account: String,
    owner: Option<u64>,
    events: VecDeque<Value>,
}

impl Journal {
    fn load(path: PathBuf, account: String) -> Result<Self, &'static str> {
        const ERROR: &str = "Очередь истории недоступна или относится к другой учётной записи.";
        let mut journal = Self { path, account, owner: None, events: VecDeque::new() };
        let file = match std::fs::File::open(&journal.path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(journal),
            Err(_) => return Err(ERROR),
            Ok(file) => file,
        };
        if file.metadata().map_err(|_| ERROR)?.len() > 4 * 1024 * 1024 { return Err(ERROR); }
        let (version, account, owner, events): (u32, String, Option<u64>, VecDeque<Value>) =
            serde_json::from_reader(std::io::BufReader::new(file)).map_err(|_| ERROR)?;
        if version != 1 || account != journal.account || events.len() > CAPACITY || !events.iter().all(safe_event) {
            return Err(ERROR);
        }
        journal.owner = owner;
        journal.events = events;
        Ok(journal)
    }

    fn save(&self) -> std::io::Result<()> {
        let bytes = serde_json::to_vec(&(1, &self.account, self.owner, &self.events))?;
        crate::playback_session::atomic_write(&self.path, &bytes)
    }

    fn push(&mut self, event: Value, in_flight: usize) -> bool {
        // Cumulative checkpoints supersede one another, but an in-flight prefix is immutable.
        if self.events.len() > in_flight && self.events.back().is_some_and(|old|
            old["kind"] == "progress" && old["playback_id"] == event["playback_id"]
                && old["device_id"] == event["device_id"]) {
            self.events.pop_back();
        }
        let full = self.events.len() == CAPACITY;
        if full {
            let victim = self.events.iter().enumerate().skip(in_flight)
                .find(|(_, e)| e["kind"] == "progress").map_or(in_flight, |(i, _)| i);
            self.events.remove(victim);
        }
        self.events.push_back(event);
        full
    }

    fn acknowledge(&mut self, n: usize, response: &Value) -> Result<usize, String> {
        let accepted = response["accepted"].as_u64();
        let duplicates = response["duplicates"].as_u64();
        let rejected = response["rejected"].as_array();
        if let (Some(a), Some(d), Some(r)) = (accepted, duplicates, rejected) {
            if a <= n as u64 && d <= n as u64 && a + d + r.len() as u64 == n as u64 {
                self.events.drain(..n);
                return Ok(r.len());
            }
        }
        Err("Хаб не подтвердил весь пакет истории".into())
    }
}

enum Command {
    Connect(Arc<hub::Hub>),
    Append(Value),
    Delivered(Result<Value, String>),
    Stop,
}

#[derive(Default)]
struct SyncStatus { count: usize, note: String, warning: &'static str }

struct Outbox {
    tx: SyncSender<Command>,
    status: Arc<Mutex<SyncStatus>>,
    attached: bool,
    worker: Option<thread::JoinHandle<()>>,
}

impl Outbox {
    fn open(path: PathBuf, account: String) -> Self {
        let (tx, rx) = mpsc::sync_channel(64);
        let status = Arc::new(Mutex::new(SyncStatus::default()));
        let (reply, report) = (tx.clone(), status.clone());
        let worker = thread::spawn(move || match Journal::load(path, account) {
            Ok(journal) => run_outbox(journal, rx, reply, &report),
            Err(error) => report.lock().unwrap_or_else(|e| e.into_inner()).warning = error,
        });
        Self { tx, status, attached: false, worker: Some(worker) }
    }

    fn warn(&self, message: &'static str) {
        self.status.lock().unwrap_or_else(|e| e.into_inner()).warning = message;
    }

    fn send(&self, command: Command) {
        if self.tx.send(command).is_err() {
            self.warn("Не удалось открыть очередь истории. Отправка остановлена.");
        }
    }
}

impl Drop for Outbox {
    fn drop(&mut self) {
        // Wait for local writes only. A lost network acknowledgement is safe to replay.
        let _ = self.tx.send(Command::Stop);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

fn run_outbox(mut journal: Journal, rx: Receiver<Command>, reply: SyncSender<Command>, status: &Mutex<SyncStatus>) {
    let mut client = None;
    let mut in_flight = None;
    let mut next = Instant::now();
    let mut delay = 15;
    let mut dirty = false;
    let mut note = String::new();
    let mut warning = "";
    loop {
        if dirty {
            dirty = journal.save().is_err();
        }
        {
            let mut report = status.lock().unwrap_or_else(|e| e.into_inner());
            report.count = journal.events.len();
            report.note.clone_from(&note);
            report.warning = if dirty { "Не удалось сохранить историю на диске." } else { warning };
        }
        let ready = client.is_some() && in_flight.is_none() && !journal.events.is_empty();
        let command = if ready || dirty {
            let wait = if ready { next.saturating_duration_since(Instant::now()) } else { Duration::from_secs(15) };
            match rx.recv_timeout(wait) {
                Ok(cmd) => cmd,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if !ready { continue; }
                    let client: Arc<hub::Hub> = Arc::clone(client.as_ref().unwrap());
                    let reply = reply.clone();
                    // Establish and persist ownership before the first upload. Every retry also
                    // carries the original account id, checked by /plays/events after login.
                    let count = journal.owner.map_or(0, |_| journal.events.len().min(BATCH));
                    in_flight = Some(count);
                    let payload = journal.owner.map(|owner| {
                        let batch = journal.events.iter().take(count).cloned().collect();
                        let mut body = json!({"expected_user_id": owner});
                        body["events"] = Value::Array(batch);
                        body
                    });
                    thread::spawn(move || {
                        let result = match payload {
                            Some(body) => client.send("POST", "/api/plays/events", Some(body)),
                            None => client.send("GET", "/api/auth/me", None),
                        };
                        let _ = reply.send(Command::Delivered(result));
                    });
                    continue;
                }
            }
        } else {
            let Ok(cmd) = rx.recv() else { break };
            cmd
        };
        match command {
            Command::Stop => break,
            Command::Connect(hub) => client = Some(hub),
            Command::Append(event) => {
                if journal.push(event, in_flight.unwrap_or(0)) {
                    warning = "Очередь заполнена: часть старых событий удалена.";
                }
                dirty = true;
            }
            Command::Delivered(result) => {
                let n = in_flight.take().unwrap();
                let acknowledged = result.and_then(|value| {
                    if n > 0 { return journal.acknowledge(n, &value); }
                    let Some(id) = value["id"].as_u64().filter(|id| *id > 0) else {
                        return Err("Хаб не подтвердил владельца истории".into());
                    };
                    journal.owner = Some(id);
                    Ok(0)
                });
                match acknowledged {
                    Ok(rejected) => {
                        if rejected > 0 { warning = "Хаб отклонил часть событий истории."; }
                        dirty = true;
                        note.clear();
                        delay = 15;
                        next = Instant::now() + Duration::from_millis(if n == 0 { 0 } else { 500 });
                    }
                    Err(error) => {
                        note = format!("{error}. Повтор через {delay} с.");
                        next = Instant::now() + Duration::from_secs(delay);
                        delay = (delay * 2).min(120);
                    }
                }
            }
        }
    }
}

fn departure_kind(snapshot: &PlaybackState, natural: bool, listened_ms: u64) -> &'static str {
    if snapshot.phase == PlaybackPhase::Error { "error" }
    else if natural || snapshot.duration_s > 0.5 && listened_ms as f64 >= f64::from(snapshot.duration_s) * 900.0 { "finish" }
    else { "skip" }
}
fn listened_delta(previous: &PlaybackState, current: &PlaybackState, elapsed: Duration) -> u64 {
    if previous.phase != PlaybackPhase::Playing { return 0; }
    let advanced = current.position_s - previous.position_s;
    let wall = elapsed.as_secs_f32();
    // A seek is not listening. Native end/error may reset position; never invent the tail.
    if !advanced.is_finite() || advanced < 0.0 || advanced > wall + 1.0 { return 0; }
    (advanced.min(wall).max(0.0) * 1000.0) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn play_trigger_follows_attempt_not_row_or_surrounding_queue() {
        let track = |id: &str| Item { id: id.into(), ..Item::file("", "song") };
        let wave = hub::WaveLive { id: "s".into(), origin: "home_card".into(), ..Default::default() };
        let mut queue = Queue::from_tracks("wave", vec![track("first"), track("next")]);
        queue.set_context("wave:s");
        queue.select(0);
        queue.play_inserted(track("searched"), "search");
        let selected = Attempt::from_queue(&queue, &wave, Start::Manual).unwrap();
        for kind in ["start", "progress", "finish", "skip", "interrupted", "error"] {
            let event = selected.event(kind, None, "device").unwrap();
            assert_eq!(event["context"], "search");
            assert_eq!(event["play_trigger"], "manual");
            assert_eq!(event["playback_id"], selected.id);
        }

        // Disk restoration creates a new attempt: row provenance survives, intent does not.
        let mut restored = Queue::from_tracks("wave", queue.items().to_vec());
        restored.select(queue.index().unwrap());
        restored.restore_modes(&queue.modes_snapshot());
        let resume = Attempt::from_queue(&restored, &wave, Start::Unknown).unwrap();
        let payload = resume.event("start", None, "device").unwrap();
        assert_eq!(payload["context"], "search");
        assert!(payload.get("play_trigger").is_none());
        assert_ne!(resume.id, selected.id);

        restored.set_repeat(crate::queue::Repeat::One);
        let start = restored.advance().unwrap();
        let replay = Attempt::from_queue(&restored, &wave, start).unwrap();
        assert_eq!(replay.event("start", None, "device").unwrap()["play_trigger"], "repeat");
        assert_eq!(replay.context, "search");
        restored.set_repeat(crate::queue::Repeat::Off);
        let start = restored.advance().unwrap();
        let next = Attempt::from_queue(&restored, &wave, start).unwrap();
        let event = next.event("error", None, "device").unwrap();
        assert_eq!(event["play_trigger"], "auto");
        assert_eq!(event["context"], "wave:s");
        assert_eq!(event["launch_origin"], "home_card");
    }
    fn snapshot(phase: PlaybackPhase, position_s: f32) -> PlaybackState {
        PlaybackState { phase, resolving_source: false, position_s, duration_s: 100.0, seekable: true, playing: phase == PlaybackPhase::Playing, volume: 1.0 }
    }
    fn attempt() -> Attempt {
        let mut queue = Queue::from_tracks("album", vec![Item {
            id: "song-1".into(), listen_ref: "dz:1".into(),
            ..Item::file("/not-for-disk?credential=secret", "private title")
        }]);
        queue.set_context("album");
        queue.select(0);
        let mut attempt = Attempt::from_queue(&queue, &hub::WaveLive::default(), Start::Manual).unwrap();
        attempt.measure = true;
        attempt.started = true;
        attempt
    }

    #[test]
    fn gestures_require_landing_and_sustained_playback_not_just_seek_or_volume_commands() {
        let mut a = attempt();
        let mut start = snapshot(PlaybackPhase::Playing, 55.0);
        start.volume = 0.4;
        a.cues.seek(&start, 21.0);
        a.cues.volume(&start, 0.49);
        let mut heard = snapshot(PlaybackPhase::Playing, 26.0);
        heard.volume = 0.49;
        a.cues.observe(&heard, 5000);
        a.listened_ms = 35000;
        assert!(a.event("progress", Some(&heard), "device").unwrap().get("behavior").is_none());
        let e = a.event("finish", Some(&heard), "device").unwrap();
        assert_eq!(e["behavior"], json!({"rewind_s":21,"volume_up":true}));
        assert!(safe_event(&e));
        a.cues = Cues::default();
        a.cues.seek(&start, 10.0);
        a.cues.volume(&start, 0.42);
        a.cues.observe(&snapshot(PlaybackPhase::Playing, 60.0), 5000);
        assert!(a.cues.rewind.is_none()); // seek command was ignored
        a.cues.seek(&snapshot(PlaybackPhase::Playing, 3.0), 18.0);
        a.cues.observe(&snapshot(PlaybackPhase::Playing, 31.0), 13000);
        assert!(a.cues.intro.is_none());
        a.cues.observe(&snapshot(PlaybackPhase::Playing, 33.0), 2000);
        assert_eq!(a.cues.intro, Some(18));
    }

    #[test]
    fn private_latch_survives_toggle_off_and_never_replays_the_old_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.json");
        let mut state = State { attempt: Some(attempt()), device: "device".into(), measure: Some(true),
            outbox: Outbox::open(path.clone(), "alice".into()) };
        state.enter_private();
        state.set_behavior(true);
        state.observe(&snapshot(PlaybackPhase::Playing, 95.0));
        let private = state.attempt.as_ref().unwrap();
        for kind in ["start", "progress", "finish", "skip", "error", "interrupted"] {
            assert!(private.event(kind, None, "device").is_none());
        }
        assert!(private.previous.is_none());
        state.attempt = Some(attempt());
        assert!(!state.private_attempt());
        let event = state.attempt.as_ref().unwrap().event("start", None, "device").unwrap();
        state.outbox.send(Command::Append(event.clone()));
        drop(state);
        assert_eq!(Journal::load(path, "alice".into()).unwrap().events, [event]);
    }

    #[test]
    fn restart_preserves_order_ids_and_owner_until_complete_acknowledgment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.json");
        let mut journal = Journal::load(path.clone(), "alice".into()).unwrap();
        journal.owner = Some(5);
        let a = attempt();
        let start = a.event("start", None, "device").unwrap();
        let end = a.event("finish", None, "device").unwrap();
        journal.push(start.clone(), 0);
        journal.push(a.event("progress", None, "device").unwrap(), 1);
        journal.push(end.clone(), 1);
        journal.save().unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("secret") && !raw.contains("private title"));
        assert!(Journal::load(path.clone(), "bob".into()).is_err());
        let mut recovered = Journal::load(path.clone(), "alice".into()).unwrap();
        assert_eq!(recovered.owner, Some(5));
        assert!(recovered.acknowledge(2, &json!({"accepted":1,"duplicates":0,"rejected":[]})).is_err());
        assert_eq!(recovered.events, [start, end.clone()]);
        recovered.acknowledge(1, &json!({"accepted":0,"duplicates":1,"rejected":[]})).unwrap();
        recovered.save().unwrap();
        assert_eq!(Journal::load(path, "alice".into()).unwrap().events, [end]);
    }

    #[test]
    fn overflow_does_not_shift_an_in_flight_batch_or_store_a_path_in_an_identifier() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::load(dir.path().join("events.json"), "alice".into()).unwrap();
        let mut e = attempt().event("start", None, "device").unwrap();
        e["ref"] = json!("https://example.invalid/?token=secret");
        assert!(!safe_event(&e));
        e["ref"] = json!("dz:1");
        e["context"] = json!("C:\\\\private\\\\folder");
        assert!(!safe_event(&e));
        e["context"] = json!("library");
        for i in 0..=CAPACITY {
            e["event_id"] = json!(i.to_string());
            journal.push(e.clone(), BATCH);
        }
        assert_eq!(journal.events.len(), CAPACITY);
        assert_eq!(journal.events[BATCH-1]["event_id"], (BATCH-1).to_string());
        assert_eq!(journal.events[BATCH]["event_id"], (BATCH+1).to_string());
    }

    #[test]
    fn departures_use_heard_time_not_seek_position() {
        assert_eq!(departure_kind(&snapshot(PlaybackPhase::Error, 99.0), false, 99_000), "error");
        assert_eq!(departure_kind(&snapshot(PlaybackPhase::Playing, 99.0), false, 10_000), "skip");
        assert_eq!(departure_kind(&snapshot(PlaybackPhase::Playing, 99.0), false, 90_000), "finish");
        assert_eq!(departure_kind(&snapshot(PlaybackPhase::Playing, 100.0), true, 28_000), "finish");
    }
    #[test]
    fn seeking_and_buffering_do_not_inflate_listening() {
        let before = snapshot(PlaybackPhase::Playing, 5.0);
        assert_eq!(listened_delta(&before, &snapshot(PlaybackPhase::Playing, 90.0), Duration::from_secs(1)), 0);
        assert_eq!(listened_delta(&snapshot(PlaybackPhase::Buffering, 5.0), &snapshot(PlaybackPhase::Playing, 6.0), Duration::from_secs(1)), 0);
        assert_eq!(listened_delta(&before, &snapshot(PlaybackPhase::Playing, 6.0), Duration::from_secs(1)), 1000);
    }
}
