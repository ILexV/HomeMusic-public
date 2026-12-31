//! The native decks stay at 1×. Alignment may shorten the overlap, never the music.
use std::sync::{mpsc, Arc, OnceLock, Weak};
use crate::{hub::Hub, queue::{Item, Queue, Repeat, Shuffle}, recordings::Preferences};

pub(super) fn eligible(queue: &Queue, wave: bool, next: usize) -> bool {
    let Some(current) = queue.index() else { return false; };
    if current == next || queue.repeat() == Repeat::One || queue.context() == "album" { return false; }
    let sources = [queue.row_source(current), queue.row_source(next)];
    if sources.contains(&Some("album")) { return false; }
    if queue.shuffle() == Shuffle::Off && (!wave || sources != [None, None]) { return false; }
    // Compilation tracks may not share an artist. Keep the ordinary album
    // transition even when the listener explicitly permits album crossfades.
    let a = &queue.items()[current].album;
    a.is_empty() || a != &queue.items()[next].album
}

fn reference(item: &Item, prefs: &Preferences) -> Option<String> {
    // Pin explicit versions. For auto-selection use the same identity as the
    // stream, including catalog references that also carry a library ID.
    if let Some(file) = prefs.selected(item) { return Some(file.to_owned()); }
    if !item.id.is_empty() && (item.listen_ref.is_empty() || item.listen_ref.starts_with("nd:")) {
        return Some(format!("nd:{}", item.id));
    }
    match item.listen_ref.split_once(':') {
        Some(("nd" | "dz" | "hm" | "file", id)) if !id.is_empty() => Some(item.listen_ref.clone()),
        _ => None, // Never transmit a local path or stream URL to the Hub.
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) struct Window {
    pub outgoing: f64,
    pub incoming: f64,
    pub overlap: f64,
    /// Physical timestamps at the two trimmed edges; the grids stay in file time.
    pub end: f64,
    pub start: f64,
}

struct Grid {
    bpm: f64,
    beats: Vec<f64>,
}

impl Grid {
    fn parse(body: &serde_json::Value, duration: f64) -> Option<Self> {
        let bpm = body["bpm"].as_f64()?;
        let offsets = body["beats"].as_array()?;
        // Hub analyses cover at most 30 minutes. A preview, malformed grid
        // or different-length version isn't a usable clock for this deck.
        if !(50.0..=210.0).contains(&bpm) || !(2..=7200).contains(&offsets.len()) { return None; }
        let mut beats = Vec::with_capacity(offsets.len());
        for offset in offsets {
            let seconds = offset.as_f64()?;
            if !(0.0..=duration + 0.05).contains(&seconds) { return None; }
            if let Some(&previous) = beats.last() {
                let interval = (seconds - previous) * bpm / 60.0;
                if !(0.75..=1.25).contains(&interval) { return None; }
            }
            beats.push(seconds);
        }
        Some(Self { bpm, beats })
    }
}

fn align(window: Window, outgoing: &Grid, incoming: &Grid) -> Option<f64> {
    if (outgoing.bpm - incoming.bpm).abs() > 0.025 * outgoing.bpm.min(incoming.bpm) { return None; }
    let earliest = window.end - window.overlap;
    let head = &incoming.beats[incoming.beats.partition_point(|beat| *beat < window.start)..];
    let intro = head.first()? - window.start;
    let index = outgoing.beats.partition_point(|beat| *beat < earliest + intro);
    let tail = &outgoing.beats[index..];
    let start = tail.first()? - intro;
    let overlap = window.end - start;
    // Don't wait through an unmetered outro, or promote a track that ends
    // before the fade does. At least two attacks must coincide audibly.
    if start - earliest > 60.0 / outgoing.bpm || overlap > window.incoming - window.start { return None; }
    let mut pairs = 0;
    for (&out, &input) in tail.iter().zip(head) {
        let input = input - window.start;
        if input >= overlap { break; }
        if (out - start - input).abs() > 0.060 { return None; }
        pairs += 1;
    }
    (pairs >= 2).then_some(start)
}

// The prepared deck owns the only strong reference. Cancelling, seeking or
// replacing even an identical track retires its reply and queued requests.
type Reply = OnceLock<f64>;
pub(crate) struct Plan {
    current: u64,
    next: u64,
    recording_revision: u64,
    window: Window,
    result: Arc<Reply>,
    armed: Option<f64>,
}

impl Plan {
    pub(crate) fn new(current: u64, next: u64, recording_revision: u64, window: Window) -> (Self, Weak<Reply>) {
        let result = Arc::new(OnceLock::new());
        let reply = Arc::downgrade(&result);
        (Self { current, next, recording_revision, window, result, armed: None }, reply)
    }

    pub(super) fn matches(&self, queue: &Queue, attempt: Option<u64>, recording_revision: u64, wave: bool) -> bool {
        attempt == Some(self.current) && queue.current_token() == attempt
            && queue.peek_next_token() == Some(self.next) && self.recording_revision == recording_revision
            && queue.repeat() != Repeat::One && (wave || queue.shuffle() != Shuffle::Off)
    }

    pub(crate) fn applies(&self, window: Option<Window>) -> bool {
        window == Some(self.window)
    }

    pub(crate) fn waiting(&mut self, duration: f64, position: f64) -> bool {
        // Latch only *before* the ordinary transition. Network completion
        // cannot change the deadline once the fade window has been reached.
        if self.armed.is_none() && self.window.end - position > self.window.overlap {
            self.armed = self.result.get().copied();
        }
        (duration - self.window.outgoing).abs() <= 0.030 && self.armed.is_some_and(|at| position < at)
    }
}

struct Job {
    outgoing: String,
    incoming: String,
    window: Window,
    reply: Weak<Reply>,
}

impl Job {
    fn run(&self, hub: &Hub) -> Option<f64> {
        let fetch = |reference: &str, duration| {
            if self.reply.strong_count() == 0 { return None; }
            let path = format!("/api/mixes/rhythm?ref={}", crate::hub::encode(reference));
            Grid::parse(&hub.send("GET", &path, None).ok()?, duration)
        };
        let outgoing = fetch(&self.outgoing, self.window.outgoing)?;
        let incoming = fetch(&self.incoming, self.window.incoming)?;
        align(self.window, &outgoing, &incoming)
    }
}

#[derive(Default)]
pub(super) struct Worker(Option<mpsc::SyncSender<Job>>);

impl Worker {
    pub(super) fn request(&mut self, hub: &crate::HubState, queue: &Queue, window: Window) -> Option<Plan> {
        let prefs = hub.recordings.borrow();
        if !prefs.known { return None; }
        let current = queue.current_token()?;
        if hub.listening.borrow().attempt_token() != Some(current) { return None; }
        let outgoing = reference(queue.current()?, &prefs)?;
        let incoming = reference(queue.peek_next()?, &prefs)?;
        let (plan, reply) = Plan::new(current, queue.peek_next_token()?, hub.recording_revision.get(), window);
        let jobs = self.0.get_or_insert_with(|| {
            let (jobs, input) = mpsc::sync_channel::<Job>(1);
            let client = hub.hub.clone();
            std::thread::spawn(move || {
                while let Ok(job) = input.recv() {
                    if let Some(at) = job.run(&client) {
                        if let Some(reply) = job.reply.upgrade() { let _ = reply.set(at); }
                    }
                }
            });
            jobs
        });
        jobs.try_send(Job { outgoing, incoming, window, reply }).ok()?;
        Some(plan)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const WINDOW: Window = Window { outgoing: 10.0, incoming: 8.0, overlap: 3.0, end: 10., start: 0. };

    #[test]
    fn beat_alignment_keeps_file_coordinates_across_trimmed_edges() {
        let window = Window { end: 8.0, start: 1.0, ..WINDOW };
        let tail = Grid { bpm: 120., beats: vec![5.4, 5.9, 6.4, 6.9, 7.4, 7.9] };
        let head = Grid { bpm: 120., beats: vec![0.2, 0.7, 1.2, 1.7, 2.2] };
        assert!((align(window, &tail, &head).unwrap() - 5.2).abs() < 1e-6);
    }

    #[test]
    fn beat_mix_accounts_for_intro_and_uses_the_local_tail_not_a_bpm_grid() {
        let tail = Grid::parse(&json!({"bpm":120, "beats":[6.9, 7.42, 7.94, 8.44, 8.92, 9.42, 9.92]}), 10.0).unwrap();
        let head = Grid::parse(&json!({"bpm":120, "beats":[0.24, 0.75, 1.25, 1.75, 2.25, 2.75]}), 8.0).unwrap();
        let start = align(WINDOW, &tail, &head).unwrap();
        assert!((start - 7.18).abs() < 1e-6);
        assert!((start + head.beats[0] - tail.beats[1]).abs() < 1e-6);
    }

    #[test]
    fn beat_mix_keeps_ordinary_fade_on_unusable_grids_mismatch_or_local_drift() {
        for body in [
            json!({}), json!({"bpm":120,"beats":[]}), json!({"bpm":120,"beats":[0.1,0.1]}),
            json!({"bpm":120,"beats":[0.1,0.6,1.1,1.6,2.1]}),
        ] {
            assert!(Grid::parse(&body, 2.0).is_none());
        }
        let tail = Grid { bpm: 120.0, beats: vec![7.4, 7.9, 8.4, 8.9, 9.4, 9.9] };
        for head in [
            Grid { bpm: 100.0, beats: vec![0.2, 0.8, 1.4] },
            Grid { bpm: 120.0, beats: vec![0.2, 0.74, 1.28, 1.82] },
            Grid { bpm: 120.0, beats: vec![2.8, 3.3, 3.8] },
        ] {
            assert!(align(WINDOW, &tail, &head).is_none());
        }
    }

    #[test]
    fn beat_mix_excludes_album_rows_sequential_playback_and_repeat_one() {
        let mut q = Queue::from_tracks("radio", vec![Item::file("duplicate", "duplicate"); 2]);
        q.select(0);
        assert!(!eligible(&q, false, 1));
        q.set_context("wave:session");
        assert!(eligible(&q, true, 1));
        q.set_repeat(Repeat::One);
        assert!(!eligible(&q, true, 0));
        q.set_repeat(Repeat::Off);
        q.set_context("playlist:list");
        for shuffle in [Shuffle::Ordinary, Shuffle::Smart] {
            q.set_shuffle(shuffle);
            assert!(eligible(&q, false, 1));
        }
        q.set_source(1..2, "album");
        assert!(!eligible(&q, false, 1));
        let mut q = Queue::from_tracks("album", vec![Item::file("a", "a"), Item::file("b", "b")]);
        q.select(0);
        q.set_context("album");
        q.set_shuffle(Shuffle::Ordinary);
        assert!(!eligible(&q, false, 1));
    }

    #[test]
    fn beat_mix_binds_the_stream_version_and_never_sends_local_paths() {
        let prefs = Preferences::parse(&json!({"items":[{"ref":"dz:23","file_ref":"file:source:take2"}]})).unwrap();
        let mut item = Item::file("/user/private.wav", "name");
        assert_eq!(reference(&item, &prefs), None);
        item.id = "13".into();
        assert_eq!(reference(&item, &prefs).as_deref(), Some("nd:13"));
        item.listen_ref = "dz:23".into();
        assert_eq!(reference(&item, &prefs).as_deref(), Some("file:source:take2"));
        assert_eq!(reference(&item, &Preferences::default()).as_deref(), Some("dz:23"));
    }

    #[test]
    fn beat_mix_refuses_late_results_edits_new_preferences_and_reselected_duplicates() {
        let mut q = Queue::from_tracks("wave", vec![Item::file("same", "same"); 3]);
        q.select(0);
        let current = q.current_token().unwrap();
        let (mut plan, reply) = Plan::new(current, q.peek_next_token().unwrap(), 3, WINDOW);
        assert!(plan.matches(&q, Some(current), 3, true));
        assert!(!plan.matches(&q, Some(current), 4, true));
        assert!(!plan.waiting(10.0, 6.98));
        reply.upgrade().unwrap().set(7.25).unwrap();
        assert!(!plan.waiting(10.0, 7.01));
        q.move_item(1, 2);
        assert!(!plan.matches(&q, Some(current), 3, true));
        q.move_item(2, 1);
        q.select(0);
        assert!(!plan.matches(&q, q.current_token(), 3, true));
    }
}
