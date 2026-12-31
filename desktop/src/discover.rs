//! Fast discovery has its own cursor and audition lifetime; browsing never creates queue occurrences.
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Cursor, Read};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{feature_context::Context, hub, queue, remote_playback, CoverPixels, DiscoverAction, DiscoverRow,
    ExploreWindow, QuickDiscover, SimilarBrowser, SoundProfiles, StudioWindow, ToolsWindow};

const INVALID: &str = "Хаб вернул некорректный ответ. Обновите Хаб и повторите запрос.";
const INTERRUPTED: &str = "Воспроизведение изменилось. Запустите фрагмент ещё раз.";
const BUSY: &str = "Дождитесь завершения сравнения или передачи на другое устройство.";
const PAGE: i32 = 8;

type Job<T> = Receiver<Result<T, String>>;

fn run<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Job<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || { let _ = tx.send(f()); });
    rx
}

fn reply<T>(job: &Job<T>) -> Option<Result<T, String>> {
    match job.try_recv() {
        Ok(value) => Some(value),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err("Запрос к Хабу прерван.".into())),
    }
}

struct Card {
    song: hub::Playable,
    reason: String,
}

impl Card {
    fn row(&self) -> DiscoverRow {
        let song = &self.song;
        DiscoverRow {
            title: song.title.as_str().into(), artist: song.artist.as_str().into(), album: song.album.as_str().into(),
            duration: queue::total_clock(song.duration_s.into()).into(), reason: self.reason.as_str().into(),
            catalog: song.nd_song_id.is_empty(),
        }
    }
}

fn cards(value: &Value) -> Result<Vec<Card>, String> {
    let mut out = Vec::new();
    for row in value.as_array().ok_or(INVALID)? {
        let song = hub::playable(row).ok_or(INVALID)?;
        let reason = row["reason"].as_str().filter(|text| !text.is_empty()).ok_or(INVALID)?;
        let reference = row["ref"].as_str().ok_or(INVALID)?;
        let valid = if let Some(id) = reference.strip_prefix("nd:") {
            !id.is_empty() && song.nd_song_id == id
        } else {
            song.nd_song_id.is_empty() && reference.strip_prefix("dz:").is_some_and(|id|
                !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        };
        if !valid || song.title.is_empty() || song.artist.is_empty() || !(30..=480).contains(&song.duration_s) {
            return Err(INVALID.into());
        }
        out.push(Card { song, reason: reason.to_owned() });
    }
    Ok(out)
}

struct Deck {
    tracks: Vec<Card>,
    later: Vec<Card>,
    notice: String,
}

enum ResultSet { Deck(Deck), Later(Vec<Card>) }
struct Save {
    reference: String,
    title: String,
    job: Job<Vec<Card>>,
}

fn excerpt_start(v: &Value, reference: &str, seconds: u32, duration: u32) -> Option<u32> {
    let start = u32::try_from(v["start_s"].as_u64()?).ok()?;
    (v["ref"].as_str()? == reference && v["seconds"].as_u64()? == u64::from(seconds)
        && (15..=30).contains(&seconds) && start.checked_add(seconds)? <= duration).then_some(start)
}

impl hub::Hub {
    fn deck(&self, avoid: VecDeque<String>, private_mode: bool, turn: u32) -> Result<ResultSet, String> {
        let body = self.send("POST", "/api/discover", Some(json!({"avoid": avoid, "private_mode": private_mode, "turn": turn})))?;
        Ok(ResultSet::Deck(Deck {
            tracks: cards(&body["tracks"])?, later: cards(&body["later"])?,
            notice: body["notice"].as_str().ok_or(INVALID)?.to_owned(),
        }))
    }

    fn excerpt(&self, reference: &str, seconds: u32, duration: u32) -> Result<u32, String> {
        let value = self.send("POST", "/api/discover/excerpt", Some(json!({"ref":reference, "seconds":seconds})))?;
        excerpt_start(&value, reference, seconds, duration).ok_or_else(|| INVALID.to_string())
    }

    fn discovery_cover(&self, base: &str, id: &str) -> Option<CoverPixels> {
        let token = self.session_token();
        if token.is_empty() || base.is_empty() { return None; }
        let response = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(7)).build()
            .get(&format!("{base}/api/discover/cover/{id}"))
            .set("Cookie", &format!("hm_session={token}")).call().ok()?;
        if response.status() != 200 { return None; }
        let mut bytes = Vec::new();
        response.into_reader().take(2_000_001).read_to_end(&mut bytes).ok()?;
        if bytes.len() > 2_000_000 || !crate::navidrome::is_cover_image(&bytes) { return None; }
        let (w, h) = image::ImageReader::new(Cursor::new(&bytes)).with_guessed_format().ok()?.into_dimensions().ok()?;
        if w > 2048 || h > 2048 { return None; }
        crate::decode_cover(&bytes)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Guard {
    queue: u64,
    load: u64,
    generation: u64,
    recording: u64,
    playing: bool,
}

#[derive(Clone, Copy)]
struct Intent {
    ticket: u64,
    guard: Guard,
    seconds: u32,
}

struct State {
    ctx: Context,
    tools: slint::Weak<ToolsWindow>,
    explore: slint::Weak<ExploreWindow>,
    remote: Rc<remote_playback::State>,
    deck: Vec<Card>,
    later: Vec<Card>,
    cursor: usize,
    saved_cursor: Option<usize>,
    shown: VecDeque<String>,
    turn: u32,
    loading: Option<Job<ResultSet>>,
    change: Option<Save>,
    cover: Option<(String, Job<Option<CoverPixels>>)>,
    need_cover: bool,
    ticket: u64,
    intent: Option<Intent>,
    analysis: Option<(u64, Job<u32>)>,
    playing: Option<(u64, Instant)>,
    reload: bool,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow, tools: &ToolsWindow, explore: &ExploreWindow,
                   remote: Rc<remote_playback::State>) -> Rc<slint::Timer> {
    let state = Rc::new(RefCell::new(State {
        ctx: ctx.clone(), tools: tools.as_weak(), explore: explore.as_weak(), remote,
        deck: Vec::new(), later: Vec::new(), cursor: 0, saved_cursor: None,
        shown: VecDeque::new(), turn: 0, loading: None, change: None, cover: None, need_cover: false,
        ticket: 0, intent: None, analysis: None, playing: None, reload: false,
    }));
    let timer = Rc::new(slint::Timer::default());
    let periodic = Rc::downgrade(&timer);
    let weak = window.as_weak();
    let actions = state.clone();
    window.global::<QuickDiscover>().on_action(move |action| {
        let (Some(w), Some(timer)) = (weak.upgrade(), periodic.upgrade()) else { return };
        actions.borrow_mut().action(&w.global::<QuickDiscover>(), action);
        if !timer.running() {
            let window = weak.clone();
            let owner = periodic.clone();
            let state = actions.clone();
            timer.start(slint::TimerMode::Repeated, Duration::from_millis(120), move || {
                let (Some(w), Some(timer)) = (window.upgrade(), owner.upgrade()) else { return };
                let mounted = w.get_page() == PAGE;
                let mut state = state.borrow_mut();
                state.tick(&w.global::<QuickDiscover>(), mounted && w.window().is_visible());
                if !mounted && state.change.is_none() && state.loading.is_none() { timer.stop(); }
            });
        }
    });
    let weak = window.as_weak();
    let choices = state.clone();
    window.global::<QuickDiscover>().on_choose(move |i, remove| {
        let Some(w) = weak.upgrade() else { return };
        let ui = w.global::<QuickDiscover>();
        let mut state = choices.borrow_mut();
        let index = i as usize;
        if !ui.get_listing() || ui.get_editing() || ui.get_loading() || index >= state.later.len() { return; }
        if remove {
            state.save(&ui, Some(index), false);
        } else {
            state.saved_cursor = Some(index);
            ui.set_listing(false);
            state.show(&ui);
            state.request(&ui);
        }
    });
    timer
}

impl State {
    fn current(&self) -> Option<&Card> {
        match self.saved_cursor {
            Some(i) => self.later.get(i),
            None => self.deck.get(self.cursor),
        }
    }

    fn action(&mut self, ui: &QuickDiscover<'_>, action: DiscoverAction) {
        use DiscoverAction as A;
        let idle = self.loading.is_none() && self.change.is_none();
        match action {
            A::Enter => {
                self.stop(ui);
                if self.deck.is_empty() && self.loading.is_none() && !ui.get_listing() { self.reload = true; }
            }
            A::Refresh if idle => self.load(ui, false),
            A::Later if idle => self.load(ui, true),
            A::Back if idle => {
                self.stop(ui);
                ui.set_listing(false);
                self.saved_cursor = None;
                self.show(ui);
            }
            A::Stop => self.stop(ui),
            A::Skip | A::Previous if ui.get_ready() => self.step(ui, action == A::Skip),
            A::Replay if ui.get_ready() => self.request(ui),
            A::Like if ui.get_ready() && idle && !self.ctx.hub.private_mode.get() => {
                let Some(card) = self.current() else { return };
                // The account journal persists the decision first. Unlike the
                // library shortcut this never downloads or marks an active wave.
                let note = crate::offline::toggle_discovery(&self.ctx.hub, &crate::playable_item(&card.song));
                self.marks(ui);
                if let Some(main) = self.ctx.ui.upgrade() {
                    crate::refresh_track_likes(&main, &self.ctx.queue.borrow(), &self.ctx.hub);
                }
                ui.set_status(note.into());
            }
            A::Save if ui.get_ready() && idle => self.save(ui, None, !ui.get_saved()),
            A::Full if ui.get_ready() => {
                self.stop(ui);
                if !self.available() { ui.set_status(BUSY.into()); return; }
                let Some(card) = self.current() else { return };
                let mut queue = queue::Queue::from_tracks("Быстрые открытия", vec![crate::playable_item(&card.song)]);
                queue.set_context("discover");
                queue.select(0);
                self.ctx.launch_queue(queue, queue::Start::Manual);
                if let Some(main) = self.ctx.ui.upgrade() {
                    let error = main.get_queue_error();
                    ui.set_status(if error.is_empty() { "Трек открыт в плеере.".into() } else { error });
                }
            }
            _ => (),
        }
    }

    fn load(&mut self, ui: &QuickDiscover<'_>, later: bool) {
        self.stop(ui);
        self.reload = false;
        ui.set_loading(true);
        ui.set_status(Default::default());
        ui.set_listing(later);
        let client = self.ctx.hub.hub.clone();
        self.loading = Some(if later {
            run(move || Ok(ResultSet::Later(cards(&client.send("GET", "/api/discover/later", None)?)?)))
        } else {
            let private = self.ctx.hub.private_mode.get();
            let turn = self.turn;
            self.turn = self.turn.wrapping_add(1);
            let avoid = self.shown.clone();
            run(move || client.deck(avoid, private, turn))
        });
    }

    fn loaded(&mut self, ui: &QuickDiscover<'_>, result: Result<ResultSet, String>) {
        self.loading = None;
        ui.set_loading(false);
        if self.reload { return; }
        match result {
            Ok(ResultSet::Deck(deck)) => {
                self.deck = deck.tracks;
                self.cursor = 0;
                self.saved_cursor = None;
                self.update_later(ui, deck.later);
                ui.set_notice(deck.notice.into());
                if self.deck.is_empty() { self.shown.clear(); }
                self.show(ui);
            }
            Ok(ResultSet::Later(list)) => {
                self.saved_cursor = None;
                self.update_later(ui, list);
            }
            Err(e) => ui.set_status(e.into()),
        }
    }

    fn update_later(&mut self, ui: &QuickDiscover<'_>, list: Vec<Card>) {
        if let Some(index) = self.saved_cursor {
            let previous = &self.later[index].song.reference;
            self.saved_cursor = list.iter().position(|card| &card.song.reference == previous);
            if self.saved_cursor.is_none() {
                self.stop(ui);
                ui.set_listing(true);
            }
        }
        self.later = list;
        let rows: Vec<_> = self.later.iter().map(Card::row).collect();
        ui.set_later(ModelRc::new(VecModel::from(rows)));
        if let Some(index) = self.saved_cursor {
            ui.set_index(index as i32);
            ui.set_count(self.later.len() as i32);
        }
        self.marks(ui);
    }

    fn show(&mut self, ui: &QuickDiscover<'_>) {
        ui.set_section(Default::default());
        ui.set_status(Default::default());
        ui.set_artwork(Default::default());
        ui.set_elapsed(0.);
        ui.set_from_later(self.saved_cursor.is_some());
        ui.set_index(self.saved_cursor.unwrap_or(self.cursor) as i32);
        ui.set_count(if self.saved_cursor.is_some() { self.later.len() } else { self.deck.len() } as i32);
        self.need_cover = self.current().is_some();
        if let Some(card) = self.current() {
            ui.set_card(card.row());
            if self.saved_cursor.is_none() && !self.shown.contains(&card.song.reference) {
                let reference = card.song.reference.clone();
                if self.shown.len() == 200 { self.shown.pop_front(); }
                self.shown.push_back(reference);
            }
        } else { ui.set_card(Default::default()); }
        self.marks(ui);
    }

    fn marks(&self, ui: &QuickDiscover<'_>) {
        let Some(card) = self.current() else { ui.set_liked(false); ui.set_saved(false); return };
        let song = &card.song;
        self.heart(ui, song);
        ui.set_saved(self.later.iter().any(|c| c.song.reference == song.reference));
    }

    fn heart(&self, ui: &QuickDiscover<'_>, song: &hub::Playable) {
        let marks = self.ctx.hub.marks.borrow();
        let liked = if song.nd_song_id.is_empty() {
            marks.refs.contains(&song.reference)
        } else {
            marks.songs.contains(&song.nd_song_id)
        };
        if ui.get_liked() != liked { ui.set_liked(liked); }
    }

    fn art(&mut self, ui: &QuickDiscover<'_>) {
        if let Some((reference, job)) = &self.cover {
            if let Some(result) = reply(job) {
                if self.current().is_some_and(|c| &c.song.reference == reference) {
                    if let Ok(Some(pixels)) = result { ui.set_artwork(crate::image_from_pixels(pixels)); }
                    self.need_cover = false;
                }
                self.cover = None;
            }
        }
        if !self.need_cover { return; }
        let Some(card) = self.current() else { return };
        if let Some(id) = card.song.reference.strip_prefix("dz:") {
            if self.cover.is_some() { return; }
            let client = self.ctx.hub.hub.clone();
            let base = hub::hub_base(&self.ctx.config.server, &self.ctx.config.hub);
            let id = id.to_owned();
            self.cover = Some((card.song.reference.clone(), run(move || Ok(client.discovery_cover(&base, &id)))));
        } else {
            let id = &card.song.nd_song_id;
            let hub = &self.ctx.hub;
            if let Some(image) = crate::request_cover(hub, id) { ui.set_artwork(image); }
            self.need_cover = hub.covers.borrow().pending.contains(id);
        }
    }

    fn save(&mut self, ui: &QuickDiscover<'_>, row: Option<usize>, saved: bool) {
        if self.ctx.hub.private_mode.get() { return; }
        let card = match row { Some(i) => self.later.get(i), None => self.current() };
        let Some(card) = card else { return };
        let client = self.ctx.hub.hub.clone();
        let body = json!({"ref":card.song.reference, "saved":saved});
        self.change = Some(Save {
            reference: card.song.reference.clone(), title: card.song.title.clone(),
            job: run(move || cards(&client.send("PUT", "/api/discover/later", Some(body))?)),
        });
        ui.set_editing(true);
        ui.set_status("Сохраняем…".into());
    }

    fn edited(&mut self, ui: &QuickDiscover<'_>, result: Result<Vec<Card>, String>) {
        let Some(save) = self.change.take() else { return };
        ui.set_editing(false);
        match result {
            Ok(list) => {
                let saved = list.iter().any(|c| c.song.reference == save.reference);
                self.update_later(ui, list);
                if ui.get_listing() || self.current().is_some_and(|c| c.song.reference == save.reference) {
                    let message = if saved { "Отложено" } else { "Убрано из списка" };
                    ui.set_status(format!("{message} · {}", save.title).into());
                }
            }
            Err(e) => ui.set_status(format!("{}: {e}", save.title).into()),
        }
    }

    fn step(&mut self, ui: &QuickDiscover<'_>, forward: bool) {
        let cursor = self.saved_cursor.as_mut().unwrap_or(&mut self.cursor);
        let Some(next) = cursor.checked_add_signed(if forward { 1 } else { -1 }) else { return };
        if next >= ui.get_count() as usize { return; }
        *cursor = next;
        self.stop(ui);
        self.show(ui);
        self.request(ui);
    }

    fn available(&self) -> bool {
        self.remote.can_compare() && self.ctx.player.borrow().sample_position().is_none()
            && !self.tools.upgrade().is_some_and(|w| !w.get_recording_audition().is_empty()
                || w.global::<SoundProfiles>().get_playing() != 0)
            && !self.explore.upgrade().is_some_and(|w| !w.global::<SimilarBrowser>().get_sample_id().is_empty())
    }

    fn guard(&self) -> Guard {
        let player = self.ctx.player.borrow();
        Guard {
            queue: self.ctx.queue.borrow().revision(), load: self.ctx.hub.queue_generation.get(),
            generation: player.audition_generation(), recording: self.ctx.hub.recording_revision.get(),
            playing: player.snapshot().playing,
        }
    }

    fn stop(&mut self, ui: &QuickDiscover<'_>) {
        self.intent = None;
        if let Some((generation, _)) = self.playing.take() {
            let mut player = self.ctx.player.borrow_mut();
            if player.audition_generation() == generation { player.stop_audition(); }
        }
        ui.set_playing(false);
        ui.set_analyzing(false);
    }

    fn request(&mut self, ui: &QuickDiscover<'_>) {
        self.stop(ui);
        if !self.available() { ui.set_status(BUSY.into()); return; }
        self.ticket = self.ticket.wrapping_add(1);
        self.intent = Some(Intent { ticket: self.ticket, guard: self.guard(), seconds: ui.get_seconds() as u32 });
        ui.set_status(Default::default());
        ui.set_analyzing(true);
        ui.set_elapsed(0.);
    }

    // One decoder request at a time. Repeated navigation coalesces to the last
    // intent, including going back to the very same recording before its reply.
    fn analyze(&mut self, ui: &QuickDiscover<'_>) {
        if let Some((ticket, job)) = &self.analysis {
            let Some(result) = reply(job) else { return };
            let pending = self.intent.filter(|intent| intent.ticket == *ticket);
            self.analysis = None;
            if let Some(intent) = pending {
                self.intent = None;
                ui.set_analyzing(false);
                if let Err(e) = result.and_then(|start| self.start(ui, intent, start)) { ui.set_status(e.into()); }
            }
        }
        let Some(intent) = self.intent else { return };
        let Some(card) = self.current() else { return };
        let client = self.ctx.hub.hub.clone();
        let reference = card.song.reference.clone();
        let duration = card.song.duration_s;
        self.analysis = Some((intent.ticket, run(move || client.excerpt(&reference, intent.seconds, duration))));
    }

    fn start(&mut self, ui: &QuickDiscover<'_>, intent: Intent, start: u32) -> Result<(), String> {
        if self.guard() != intent.guard { return Err(INTERRUPTED.into()); }
        if !self.available() { return Err(BUSY.into()); }
        let card = self.current().ok_or(INVALID)?;
        let client = &self.ctx.hub.hub;
        // Never route auditions through Navidrome, normal listen resolution,
        // the library download path, the main deck or a playback queue.
        let mut url = client.listen_url(&card.song.reference, true);
        let token = client.session_token();
        if url.is_empty() || token.is_empty() { return Err("Нет сеанса Хаба. Обновите подборку.".into()); }
        url.push_str("&sample=1");
        if self.ctx.hub.private_mode.get() { url.push_str("&private=1"); }
        let mut player = self.ctx.player.borrow_mut();
        player.audition_excerpt(&url, &token, start as f32, intent.seconds as f32)?;
        self.playing = Some((player.audition_generation(), Instant::now()));
        ui.set_section(format!("{} – {}", queue::total_clock(start.into()), queue::total_clock((start + intent.seconds).into())).into());
        ui.set_playing(true);
        Ok(())
    }

    fn poll(&mut self, ui: &QuickDiscover<'_>) {
        let Some((generation, since)) = self.playing else { return };
        if !self.remote.can_compare() || since.elapsed() > Duration::from_secs(55) {
            self.stop(ui);
            ui.set_status(if self.remote.can_compare() { "Истекло время ожидания фрагмента." } else { BUSY }.into());
            return;
        }
        let mut player = self.ctx.player.borrow_mut();
        let outcome = if player.audition_generation() != generation {
            Err(INTERRUPTED.into())
        } else if let Some(elapsed) = player.sample_position() {
            ui.set_elapsed(elapsed.max(ui.get_elapsed()));
            player.poll_audition()
        } else { Err(INTERRUPTED.into()) };
        drop(player);
        if matches!(outcome, Ok(true)) { return; }
        self.playing = None;
        ui.set_playing(false);
        if let Err(e) = outcome { ui.set_status(e.into()); return; }
        if ui.get_elapsed() + 1. < ui.get_seconds() as f32 {
            ui.set_status("Фрагмент прервался раньше времени. Повторите или пропустите трек.".into());
            return;
        }
        ui.set_elapsed(ui.get_seconds() as f32);
        if ui.get_advance() {
            if ui.get_index() + 1 < ui.get_count() { self.step(ui, true); }
            else { ui.set_status("Подборка закончилась.".into()); }
        }
    }

    fn tick(&mut self, ui: &QuickDiscover<'_>, visible: bool) {
        if !visible && self.intent.is_none() && self.playing.is_none() && self.loading.is_none() && self.change.is_none() {
            return;
        }
        let private = self.ctx.hub.private_mode.get();
        if private != ui.get_private_mode() {
            ui.set_private_mode(private);
            self.stop(ui);
            self.deck.clear();
            self.shown.clear();
            self.saved_cursor = None;
            self.cursor = 0;
            self.show(ui);
            self.reload = true;
        }
        if !visible && (self.intent.is_some() || self.playing.is_some()) { self.stop(ui); }
        if let Some(result) = self.loading.as_ref().and_then(reply) { self.loaded(ui, result); }
        if let Some(result) = self.change.as_ref().and_then(|save| reply(&save.job)) { self.edited(ui, result); }
        if !visible { return; }
        if self.reload && self.loading.is_none() && self.change.is_none() { self.load(ui, false); }
        if ui.get_listing() { return; }
        if self.need_cover || self.cover.is_some() { self.art(ui); }
        if self.intent.is_some() || self.analysis.is_some() { self.analyze(ui); }
        if self.playing.is_some() { self.poll(ui); }
        if let Some(card) = self.current() { self.heart(ui, &card.song); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_wrong_length_or_out_of_bounds_excerpt_does_not_play() {
        let response = json!({"ref":"dz:1", "seconds":25, "start_s":155});
        assert_eq!(excerpt_start(&response, "dz:1", 25, 180), Some(155));
        assert_eq!(excerpt_start(&response, "dz:2", 25, 180), None);
        assert_eq!(excerpt_start(&response, "dz:1", 30, 180), None);
        assert_eq!(excerpt_start(&response, "dz:1", 25, 179), None);
        let invalid = json!({"ref":"dz:1", "seconds":25, "start_s":u32::MAX});
        assert_eq!(excerpt_start(&invalid, "dz:1", 25, 180), None);
    }

    #[test]
    fn malformed_card_cannot_substitute_a_different_recording_or_shift_saved_indices() {
        let local = json!({"ref":"nd:abc", "title":"Песня", "artist":"А", "duration_s":120, "reason":"Тест"});
        let mut catalog = local.clone();
        catalog["ref"] = json!("dz:9");
        let rows = cards(&json!([local, catalog])).unwrap();
        assert_eq!(rows[0].song.nd_song_id, "abc");
        assert_eq!(rows[1].song.reference, "dz:9");
        catalog["nd_song_id"] = json!("abc");
        assert!(cards(&json!([local, catalog])).is_err());
        assert!(cards(&json!([{}, local])).is_err());
    }
}
