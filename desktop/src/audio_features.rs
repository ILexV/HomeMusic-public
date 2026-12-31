//! Audio settings and bounded background album resolution. Playback stays in Player.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};
use slint::ComponentHandle;
use crate::feature_context::Context;
use crate::player::{AudioTrack, Normalization, Processing};
use crate::AudioModes;

struct AlbumJob {
    token: u64, next: bool, revision: u64, prefs: Arc<crate::recordings::Preferences>,
    item: crate::queue::Item, track: AudioTrack,
}
struct AlbumResult { token: u64, next: bool, revision: u64, track: AudioTrack, tracks: Vec<AudioTrack> }

pub(crate) struct State {
    ctx: Context,
    tools: slint::Weak<crate::ToolsWindow>,
    timer: slint::Timer,
    frame_timer: slint::Timer,
    frame_ms: Cell<u64>,
    tick: Cell<u32>,
    meter: RefCell<crate::visualizer::Meter>,
    token: Cell<Option<u64>>,
    revision: Cell<u64>,
    album_requested: Cell<bool>,
    next_requested: Cell<Option<u64>>,
    jobs: mpsc::SyncSender<AlbumJob>,
    results: RefCell<mpsc::Receiver<AlbumResult>>,
    settings: Arc<Mutex<Option<String>>>,
    save_signal: mpsc::SyncSender<()>,
    crossfade: Cell<f64>,
    overlap: Cell<bool>,
}

pub(crate) fn bind(ctx: &Context, tools: &crate::ToolsWindow) -> Rc<State> {
    let settings_pending = Arc::new(Mutex::new(None::<String>));
    let pending = settings_pending.clone();
    let (save_signal, saves) = mpsc::sync_channel::<()>(1);
    std::thread::spawn(move || {
        while saves.recv().is_ok() {
            let Some(value) = pending.lock().ok().and_then(|mut value| value.take()) else { continue; };
            let path = crate::paths::dir().join("audio-settings.json");
            let temporary = path.with_extension("json.tmp");
            if std::fs::write(&temporary, value).is_ok() { let _ = std::fs::rename(temporary, path); }
        }
    });
    let (jobs, input) = mpsc::sync_channel::<AlbumJob>(1);
    let (output, results) = mpsc::sync_channel::<AlbumResult>(2);
    let config = ctx.config.as_ref().clone();
    let hub = ctx.hub.hub.clone();
    std::thread::spawn(move || {
        let mut cache = VecDeque::<(String, Vec<AudioTrack>)>::new();
        let mut revision = 0;
        while let Ok(mut job) = input.recv() {
            if revision != job.revision {
                revision = job.revision;
                cache.clear();
            }
            let cached = cache.iter().find(|(_, tracks)| tracks.iter().any(|t| t.key == job.track.key));
            let tracks = if let Some((album, tracks)) = cached {
                job.track.album = album.clone();
                // Session headers/stream URLs are deliberately kept only in memory.
                tracks.clone()
            } else {
                resolve_album(&config, &hub, &job.item, &mut job.track, &job.prefs, revision).unwrap_or_default()
            };
            if !tracks.is_empty() && !cache.iter().any(|(key, _)| key == &job.track.album) {
                if cache.len() == 16 { cache.pop_front(); }
                cache.push_back((job.track.album.clone(), tracks.clone()));
            }
            if output.send(AlbumResult { token: job.token, next: job.next, revision, track: job.track, tracks }).is_err() { break; }
        }
    });
    let settings = std::fs::read(crate::paths::dir().join("audio-settings.json")).ok()
        .and_then(|data| serde_json::from_slice::<serde_json::Value>(&data).ok()).unwrap_or_default();
    let crossfade = settings["crossfade"].as_f64().filter(|v| v.is_finite()).unwrap_or(0.0).clamp(0.0, 12.0);
    let overlap = settings["overlap_album"].as_bool().unwrap_or(false);
    let beat_mix = settings["beat_mix"].as_bool().unwrap_or(false);
    let mode = mode_from_index(settings["normalization"].as_i64().unwrap_or(0) as i32);
    let processing = Processing {
        pure: settings["pure"].as_bool().unwrap_or(false),
        night: settings["night"].as_bool().unwrap_or(false),
        automatic: settings["automatic"].as_bool().unwrap_or(false),
        trim: settings["trim"].as_bool().unwrap_or(false),
    };
    set_modes(tools, processing);
    ctx.player.borrow_mut().set_processing(processing);
    tools.set_audio_crossfade(crossfade as f32);
    tools.set_audio_overlap_album(overlap);
    tools.set_audio_beat_mix(beat_mix);
    tools.set_audio_normalization(mode_index(mode));
    ctx.player.borrow_mut().set_crossfade(crossfade, overlap);
    ctx.player.borrow_mut().set_beat_mix(beat_mix);
    ctx.player.borrow_mut().set_normalization(mode);
    let state = Rc::new(State {
        ctx: ctx.clone(), tools: tools.as_weak(), timer: slint::Timer::default(),
        tick: Cell::new(0), token: Cell::new(None), revision: Cell::new(0), album_requested: Cell::new(false),
        next_requested: Cell::new(None),
        meter: RefCell::default(), frame_timer: slint::Timer::default(), frame_ms: Cell::new(16),
        jobs, results: RefCell::new(results), crossfade: Cell::new(crossfade), overlap: Cell::new(overlap),
        settings: settings_pending, save_signal,
    });
    let weak = Rc::downgrade(&state);
    tools.global::<AudioModes>().on_change(move |pure, night, automatic, trim| {
        let Some(state) = weak.upgrade() else { return; };
        let modes = Processing { pure, night, automatic, trim };
        state.ctx.player.borrow_mut().set_processing(modes);
        if let Some(tools) = state.tools.upgrade() { set_modes(&tools, modes); }
        state.save();
    });
    let weak = Rc::downgrade(&state);
    tools.on_audio_set_crossfade(move |seconds| {
        let Some(state) = weak.upgrade() else { return; };
        let seconds = if seconds.is_finite() { f64::from(seconds).clamp(0.0, 12.0) } else { 0.0 };
        state.crossfade.set(seconds);
        state.ctx.player.borrow_mut().set_crossfade(seconds, state.overlap.get());
        if let Some(tools) = state.tools.upgrade() { tools.set_audio_crossfade(seconds as f32); }
        state.save();
    });
    let weak = Rc::downgrade(&state);
    tools.on_audio_set_overlap_album(move |enabled| {
        let Some(state) = weak.upgrade() else { return; };
        state.overlap.set(enabled);
        state.ctx.player.borrow_mut().set_crossfade(state.crossfade.get(), enabled);
        if let Some(tools) = state.tools.upgrade() { tools.set_audio_overlap_album(enabled); }
        state.save();
    });
    let weak = Rc::downgrade(&state);
    tools.on_audio_set_beat_mix(move |enabled| {
        let Some(state) = weak.upgrade() else { return; };
        state.ctx.player.borrow_mut().set_beat_mix(enabled);
        if let Some(tools) = state.tools.upgrade() { tools.set_audio_beat_mix(enabled); }
        state.save();
    });
    let weak = Rc::downgrade(&state);
    tools.on_audio_set_normalization(move |index| {
        let Some(state) = weak.upgrade() else { return; };
        state.ctx.player.borrow_mut().set_normalization(mode_from_index(index));
        state.album_requested.set(false);
        if let Some(tools) = state.tools.upgrade() { tools.set_audio_normalization(mode_index(mode_from_index(index))); }
        state.save();
    });
    let weak = Rc::downgrade(&state);
    let mut cost_ms = 0.;
    state.frame_timer.start(slint::TimerMode::Repeated, Duration::from_millis(16), move || {
        let Some(state) = weak.upgrade() else { return };
        if let Some(ui) = state.ctx.ui.upgrade() {
            let started = Instant::now();
            state.meter.borrow_mut().update(&ui, &state.ctx.player.borrow());
            cost_ms = 0.85 * cost_ms + 150. * started.elapsed().as_secs_f64();
            let period = frame_period(ui.get_mode(), ui.get_music_mode(), ui.get_playing(), cost_ms);
            if state.frame_ms.replace(period) != period {
                state.frame_timer.set_interval(Duration::from_millis(period));
            }
        }
    });
    state.frame_timer.stop();
    let weak = Rc::downgrade(&state);
    state.timer.start(slint::TimerMode::Repeated, Duration::from_millis(20), move || {
        if let Some(state) = weak.upgrade() { state.poll(); }
    });
    state
}

// Spend at most about a quarter core on the visualizer; never slow the transport clock.
fn frame_period(mode: crate::Mode, stage: bool, playing: bool, cost_ms: f64) -> u64 {
    if !playing { return 66; }
    let base = if stage { 16 } else {
        match mode { crate::Mode::Ultra => 40, crate::Mode::Mini => 32, _ => 16 }
    };
    base.max(if cost_ms > 11. { 66 } else if cost_ms > 7. { 48 } else if cost_ms > 4. { 32 } else { 16 })
}

fn set_modes(tools: &crate::ToolsWindow, modes: Processing) {
    let audio = tools.global::<AudioModes>();
    audio.set_pure(modes.pure);
    audio.set_night(modes.night);
    audio.set_automatic(modes.automatic);
    audio.set_trim(modes.trim);
}

impl State {
    fn save(&self) {
        if self.ctx.player.borrow().prepared_audio().is_none() { self.next_requested.set(None); }
        let modes = self.ctx.player.borrow().processing();
        let value = serde_json::json!({
            "pure": modes.pure, "night": modes.night, "automatic": modes.automatic, "trim": modes.trim,
            "crossfade": self.crossfade.get(), "overlap_album": self.overlap.get(),
            "beat_mix": self.ctx.player.borrow().beat_mix(),
            "normalization": mode_index(self.ctx.player.borrow().normalization()),
        });
        // Coalesce slider changes; no file I/O on the UI thread.
        if let Ok(mut pending) = self.settings.lock() { *pending = Some(value.to_string()); }
        let _ = self.save_signal.try_send(());
    }

    fn poll(&self) {
        {
            let mut player = self.ctx.player.borrow_mut();
            crate::playback_flow::guard_transition(&self.ctx, &mut player);
            player.audio_tick();
        }
        let tick = self.tick.get().wrapping_add(1);
        self.tick.set(tick);
        if let Some(ui) = self.ctx.ui.upgrade() {
            if let Some(update) = self.ctx.waves.poll() {
                crate::show_wave(&ui, update);
            }
            let active = self.meter.borrow_mut().sync_mode(&ui, &mut self.ctx.player.borrow_mut());
            if active != self.frame_timer.running() {
                if active { self.frame_timer.restart(); } else { self.frame_timer.stop(); }
            }
        }
        if tick % 10 != 0 || self.ctx.player.borrow().promotion_pending() { return; }
        let token = self.ctx.queue.borrow().current_token();
        let revision = self.ctx.hub.recording_revision.get();
        let prefs = self.ctx.hub.recordings.borrow();
        let changed = self.revision.replace(revision) != revision;
        if changed { self.ctx.player.borrow_mut().invalidate_audio_analysis(); }
        if changed || self.token.get() != token || self.ctx.player.borrow().needs_audio_context() {
            self.token.set(token);
            self.album_requested.set(false);
            self.next_requested.set(None);
            if let (Some(item), Some((target, cookie))) = (self.ctx.queue.borrow().current().cloned(), self.ctx.current_target()) {
                self.ctx.player.borrow_mut().set_audio_context(AudioTrack {
                    key: media_key(&item, &prefs), target, cookie, album: String::new(),
                }, Vec::new());
            }
        }
        while let Ok(result) = self.results.borrow_mut().try_recv() {
            if result.revision != revision { continue; }
            if result.next && Some(result.token) == self.ctx.queue.borrow().peek_next_token() {
                self.ctx.player.borrow_mut().prepared_album(result.track, result.tracks);
            } else if !result.next && Some(result.token) == token {
                self.ctx.player.borrow_mut().set_audio_context(result.track, result.tracks);
            }
        }
        let album = self.ctx.player.borrow().analyzes_album();
        if album && !self.album_requested.get() {
            if let (Some(token), Some(item), Some((target, cookie))) =
                (token, self.ctx.queue.borrow().current().cloned(), self.ctx.current_target()) {
                let track = AudioTrack { key: media_key(&item, &prefs), target, cookie, album: String::new() };
                if self.jobs.try_send(AlbumJob { token, next: false, revision, prefs: prefs.clone(), item, track }).is_ok() {
                    self.album_requested.set(true);
                }
            }
        }
        let mut player = self.ctx.player.borrow_mut();
        if album {
            let queue = self.ctx.queue.borrow();
            if let (Some(token), Some(item), Some(track)) = (queue.peek_next_token(), queue.peek_next(), player.prepared_audio()) {
                if self.next_requested.get() != Some(token) {
                    let job = AlbumJob { token, next: true, revision, prefs: prefs.clone(), item: item.clone(), track: track.clone() };
                    if self.jobs.try_send(job).is_ok() { self.next_requested.set(Some(token)); }
                }
            } else { self.next_requested.set(None); }
        }
        player.poll_normalization();
        if let Some(tools) = self.tools.upgrade() {
            tools.set_audio_status(player.normalization_status().into());
            tools.global::<AudioModes>().set_detail(player.transition_status().into());
        }
    }
}

fn mode_from_index(index: i32) -> Normalization {
    match index { 1 => Normalization::Track, 2 => Normalization::Album, _ => Normalization::Off }
}
fn mode_index(mode: Normalization) -> i32 {
    match mode { Normalization::Off => 0, Normalization::Track => 1, Normalization::Album => 2 }
}
pub(crate) fn media_key(item: &crate::queue::Item, prefs: &crate::recordings::Preferences) -> String {
    if let Some(file) = prefs.selected(item) { return file.into(); }
    if !item.listen_ref.is_empty() { item.listen_ref.clone() }
    else if !item.id.is_empty() { format!("nd:{}", item.id) }
    else { format!("file:{}", item.path) }
}

fn resolve_album(config: &crate::navidrome::ServerConfig, hub: &Arc<crate::hub::Hub>, item: &crate::queue::Item,
                 track: &mut AudioTrack, prefs: &crate::recordings::Preferences, revision: u64) -> Option<Vec<AudioTrack>> {
    if !item.id.is_empty() && (item.listen_ref.is_empty() || item.listen_ref.starts_with("nd:")) {
        let (id, album) = crate::navidrome::song_album(config, &item.id).ok()?;
        if !album.tracks.iter().any(|song| song.id == item.id) { return None; }
        track.album = format!("nd:{id}:{revision}");
        return Some(album.tracks.into_iter().map(|song| {
            let reference = format!("nd:{}", song.id);
            if let Some(file) = prefs.library_file(&song.id) {
                AudioTrack { key: file.into(), target: hub.listen_url(&reference, true),
                    cookie: hub.session_token(), album: track.album.clone() }
            } else {
                AudioTrack { key: reference, target: crate::navidrome::stream_url(config, &song.id),
                    cookie: String::new(), album: track.album.clone() }
            }
        }).collect());
    }
    if item.listen_ref.is_empty() { return None; } // Embedded album gain is read by Player.
    let query = format!("{} {}", item.artist, item.title);
    let encoded: String = query.bytes().map(|b| {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() }
        else { format!("%{b:02X}") }
    }).collect();
    let search = hub.send("GET", &format!("/api/search?q={encoded}"), None).ok()?;
    let row = search["tracks"].as_array()?.iter().find(|row| row["ref"].as_str() == Some(&item.listen_ref))?;
    let album_ref = row["album_ref"].as_str()?;
    // Only canonical catalog references enter path segments; never resolved URLs.
    if !album_ref.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_:".contains(&b)) { return None; }
    let album = hub.send("GET", &format!("/api/catalog/album/{album_ref}"), None).ok()?;
    let rows = album["tracks"].as_array()?;
    let count = album["nb_tracks"].as_u64()? as usize;
    if count == 0 || rows.len() != count { return None; }
    track.album = format!("{album_ref}:{revision}");
    let cookie = hub.session_token();
    let tracks: Option<Vec<_>> = rows.iter().map(|row| {
        let reference = row["ref"].as_str()?;
        Some(AudioTrack { key: prefs.catalog_file(reference).unwrap_or(reference).into(), target: hub.listen_url(reference, true), cookie: cookie.clone(), album: track.album.clone() })
    }).collect();
    tracks.filter(|tracks| tracks.iter().any(|member| member.key == track.key))
}
