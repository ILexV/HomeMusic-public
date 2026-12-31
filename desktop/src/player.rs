//! Playback through libmpv, with native gapless prefetch and a second crossfade deck.

use std::ffi::c_char;

use libmpv2::Mpv;

use crate::eq::{self, Settings};
use crate::playback_flow::beat;

#[path = "audio_analysis.rs"]
pub(crate) mod analysis;
pub use analysis::{AudioTrack, Normalization};

mod segments;
mod sound_lab;
pub(crate) use sound_lab::Processing;
pub(crate) mod fidelity;
mod output;

#[path = "spectrum.rs"]
mod spectrum;
use spectrum::SpectrumTap;

#[path = "scope.rs"]
mod scope;
pub(crate) use scope::SCOPE_POINTS;

#[path = "pcm_tap.rs"]
mod pcm_tap;
pub(crate) use pcm_tap::VECTOR_RATE;

// 170 ms of stereo PCM at 6 kHz: tolerate decoder bursts without replaying them.
pub(crate) const VECTOR_SAMPLES: usize = 1024;

enum SideTap {
    Spectrum(Box<SpectrumTap>),
    Scope(Box<scope::ScopeTap>),
    Vectorscope(Box<pcm_tap::PcmTap<VECTOR_SAMPLES, 2>>),
    Chroma(Box<pcm_tap::PcmTap<4096, 1>>),
}

impl SideTap {
    fn clear(&self) {
        match self {
            Self::Spectrum(tap) => tap.clear(),
            Self::Scope(tap) => tap.clear(),
            Self::Vectorscope(tap) => tap.clear(),
            Self::Chroma(tap) => tap.clear(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum MeterMode { #[default] Off, Stereo, Spectrum, Scope, Vectorscope, Chroma }

// Use mpv's direct lavfi bridge so it rejects a missing astats even while idle.
// reset=1 measures the latest decoded frame, not the entire track.
const METER_FILTER: &str =
    "@meter:lavfi-astats=metadata=1:reset=1:measure_perchannel=RMS_level:measure_overall=none";

#[derive(Default)]
pub struct StreamDetails {
    pub codec: String,
    pub bitrate_kbps: Option<u32>,
    pub sample_rate: Option<u32>,
    pub high_resolution: bool,
    pub channels: Option<String>,
}

// The decoded stream before output resampling. A high rate alone is not proof of Hi-Res.
fn high_resolution(codec: &str, rate: Option<u32>, sample_format: impl FnOnce() -> String) -> bool {
    rate.is_some_and(|rate| rate >= 88_200) && match codec {
        "flac" | "alac" => matches!(sample_format().as_str(), "s32" | "s32p"),
        "pcm_s24le" | "pcm_s24be" | "pcm_s32le" | "pcm_s32be" | "pcm_f32le" | "pcm_f32be" => true,
        _ => false,
    }
}

struct Prepared {
    key: String,
    queue_identity: Option<(Option<u64>, u64, u64)>,
    deck: Option<Box<Player>>,
    beat: Option<beat::Plan>,
    duration: Option<f64>,
    same_album: bool,
    hub_source: bool,
}

struct Fade {
    outgoing: Box<Player>,
    seconds: f64,
    start: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackPhase {
    Idle,
    Loading,
    Buffering,
    Playing,
    Paused,
    Stopped,
    Ended,
    Error,
}

#[derive(Clone, Debug)]
pub struct PlaybackState {
    pub phase: PlaybackPhase,
    pub resolving_source: bool,
    pub seekable: bool,
    /// Active, unpaused playback intent, including loading and cache waits.
    pub playing: bool,
    pub position_s: f32,
    pub duration_s: f32,
    pub volume: f32,
}

pub struct PlayerOptions {
    /// Tests set this so the playhead moves without a sound card.
    /// The window leaves it false and uses the system output.
    pub null_audio: bool,
}

pub struct Player {
    mpv: Option<Mpv>,
    pub(crate) decoder: std::sync::Arc<crate::wave::Decoder>,
    fidelity: fidelity::Engine,
    output: output::Guard,
    volume: f32,
    sleep_gain: f64,
    processing: Processing,
    signal: sound_lab::Signal,
    night_active: bool,
    requested_meter: MeterMode,
    eq: Settings,
    eq_filter_active: bool,
    meter_mode: MeterMode,
    side_tap: Option<SideTap>,
    tap_pending: bool,
    notice: Option<String>,
    phase: PlaybackPhase,
    /// Ignore the replaced file's trailing events until the next StartFile.
    awaiting_start: bool,
    /// Expected while waiting for StartFile, then the accepted foreground entry.
    entry_id: Option<i64>,
    hub_source: bool,
    /// Set by stop and by a natural end that was already handled.
    /// A following end-of-file event must not advance the queue.
    user_stopped: bool,
    /// One foreground media failure with unpaused playback intent.
    skip_failed_media: bool,
    null_audio: bool,
    prepared: Option<Prepared>,
    audition: Option<Box<Player>>,
    segment: Option<(f64, f64)>,
    calibration: bool,
    audition_generation: u64,
    sample_start: f32,
    sample_limit: f32,
    promoted: Option<String>,
    native_ending: bool,
    fade: Option<Fade>,
    fade_factor: f64,
    crossfade_s: f64,
    overlap_album: bool,
    beat_mix: bool,
    normalization: Normalization,
    gain_db: f64,
    audio_track: Option<AudioTrack>,
    album_tracks: Vec<AudioTrack>,
    analyzer: Option<analysis::Analyzer>,
    normalization_status: String,
}

fn volume_setting(user_volume: f32, gain_db: f64, fade: f64) -> f64 {
    // mpv applies (volume / 100)^3 to PCM. Preserve the user's existing curve,
    // but convert our physical dB gain and linear-amplitude fade into that curve.
    f64::from(user_volume) * 100.0 * 10f64.powf(gain_db / 60.0) * fade.cbrt()
}

fn open_mpv(null_audio: bool) -> Result<Mpv, libmpv2::Error> {
    Mpv::with_initializer(|init| {
        init.set_option("idle", "yes")?;
        init.set_option("vid", "no")?;
        init.set_option("audio-display", "no")?;
        init.set_option("ytdl", "no")?;
        // Receive only WASAPI's format negotiation, never HTTP or file logs.
        init.set_option("msg-level", if cfg!(windows) && !null_audio {
            "all=no,ao/wasapi=v"
        } else { "all=no" })?;
        init.set_option("gapless-audio", "yes")?;
        init.set_option("prefetch-playlist", "yes")?;
        init.set_option("network-timeout", "15")?;
        init.set_option("volume-max", "1000")?;
        if null_audio { init.set_option("ao", "null")?; }
        Ok(())
    })
}

fn append_file(mpv: &Mpv, target: &str, cookie: &str) -> Result<(), libmpv2::Error> {
    let header = cookie_header(cookie).unwrap_or_default();
    let options = format!("http-header-fields=%{}%{},start=0", header.len(), header);
    let version = mpv.get_property::<String>("mpv-version").unwrap_or_default();
    let minor = version.trim_start_matches("mpv ").split('.').nth(1)
        .and_then(|s| s.parse::<u32>().ok()).unwrap_or(38);
    if minor >= 38 {
        mpv.command("loadfile", &[target, "append", "-1", &options])
    } else {
        mpv.command("loadfile", &[target, "append", &options])
    }
}

enum PlaybackEvent {
    #[cfg(windows)]
    Endpoint(Option<crate::audio_output::WasapiFormat>),
    StartFile(i64),
    EndFile(libmpv2::EndFileReason, libmpv2::MpvError, i64),
    FileLoaded,
    Shutdown,
    QueueOverflow,
}

/// libmpv2 drops the StartFile entry ID and conflates EndFile.error with
/// unrelated command/property errors. Keep the native boundary identity.
fn playback_event(mpv: &Mpv) -> Option<PlaybackEvent> {
    use libmpv2::events::mpv_event_id as id;
    loop {
        // SAFETY: this is the only reader of this client during the drain. All
        // event data is copied before the next wait, using its documented type.
        unsafe {
            let event = &*libmpv2_sys::mpv_wait_event(mpv.ctx.as_ptr(), 0.0);
            let boundary = match event.event_id {
                id::None => return None,
                #[cfg(windows)]
                id::LogMessage => {
                    let msg = &*event.data.cast::<libmpv2_sys::mpv_event_log_message>();
                    if std::ffi::CStr::from_ptr(msg.prefix).to_bytes() != b"ao/wasapi" { continue; }
                    let Ok(line) = std::ffi::CStr::from_ptr(msg.text).to_str() else { continue };
                    if line.starts_with("Uninit wasapi") {
                        PlaybackEvent::Endpoint(None)
                    } else if let Some(format) = crate::audio_output::WasapiFormat::parse(line) {
                        PlaybackEvent::Endpoint(Some(format))
                    } else { continue; }
                }
                id::StartFile => {
                    let start = &*event.data.cast::<libmpv2_sys::mpv_event_start_file>();
                    PlaybackEvent::StartFile(start.playlist_entry_id)
                }
                id::EndFile => {
                    let end = &*event.data.cast::<libmpv2_sys::mpv_event_end_file>();
                    PlaybackEvent::EndFile(end.reason, end.error, end.playlist_entry_id)
                }
                id::FileLoaded => PlaybackEvent::FileLoaded,
                id::Shutdown => PlaybackEvent::Shutdown,
                id::QueueOverflow => PlaybackEvent::QueueOverflow,
                _ => continue,
            };
            return Some(boundary);
        }
    }
}

impl Player {
    pub fn open(options: PlayerOptions) -> Self {
        ensure_c_numeric();
        let opened = open_mpv(options.null_audio);
        match opened {
            Ok(mpv) => {
                let player = Self {
                    decoder: Default::default(),
                    fidelity: fidelity::Engine::open(&mpv, options.null_audio),
                    output: Default::default(),
                    audition_generation: 0, sample_start: 0., sample_limit: 30.,
                    mpv: Some(mpv),
                    volume: 0.8, sleep_gain: 1.0,
                    processing: Processing::default(), signal: sound_lab::Signal::default(),
                    night_active: false, requested_meter: MeterMode::Off,
                    eq: Settings::default(),
                    eq_filter_active: false, meter_mode: MeterMode::Off, side_tap: None, tap_pending: false,
                    notice: None,
                    phase: PlaybackPhase::Idle,
                    awaiting_start: false,
                    entry_id: None,
                    hub_source: false,
                    user_stopped: false,
                    skip_failed_media: false,
                    null_audio: options.null_audio,
                    prepared: None, audition: None, segment: None, calibration: false, promoted: None, native_ending: false, fade: None,
                    fade_factor: 1.0, crossfade_s: 0.0, overlap_album: false, beat_mix: false,
                    normalization: Normalization::Off, gain_db: 0.0,
                    audio_track: None, album_tracks: Vec::new(), analyzer: None,
                    normalization_status: "Нормализация выключена".into(),
                };
                player.apply_volume();
                player
            }
            Err(err) => Self {
                mpv: None,
                decoder: Default::default(),
                fidelity: fidelity::Engine::default(),
                output: Default::default(),
                audition_generation: 0, sample_start: 0., sample_limit: 30.,
                volume: 0.8, sleep_gain: 1.0,
                processing: Processing::default(), signal: sound_lab::Signal::default(),
                night_active: false, requested_meter: MeterMode::Off,
                eq: Settings::default(),
                eq_filter_active: false, meter_mode: MeterMode::Off, side_tap: None, tap_pending: false,
                notice: Some(open_error(&err)),
                phase: PlaybackPhase::Error,
                awaiting_start: false,
                entry_id: None,
                hub_source: false,
                user_stopped: false,
                skip_failed_media: false,
                null_audio: options.null_audio,
                prepared: None, audition: None, segment: None, calibration: false, promoted: None, native_ending: false, fade: None,
                fade_factor: 1.0, crossfade_s: 0.0, overlap_album: false, beat_mix: false,
                normalization: Normalization::Off, gain_db: 0.0,
                audio_track: None, album_tracks: Vec::new(), analyzer: None,
                normalization_status: "Нормализация выключена".into(),
            },
        }
    }

    // A comparison never becomes a queue occurrence. Only the foreground deck
    // publishes position, listening events, EOF, failures and session state.
    pub(crate) fn audition(&mut self, target: &str, cookie: &str) -> Result<(), String> {
        self.start_sample(target, cookie, false, 0., 30.)
    }

    pub(crate) fn audition_excerpt(&mut self, target: &str, cookie: &str, start_s: f32, duration_s: f32) -> Result<(), String> {
        if !start_s.is_finite() || start_s < 0. || !(0.001..=30.).contains(&duration_s)
            || start_s + duration_s <= start_s {
            return Err("Некорректные границы фрагмента (до 30 секунд)".into());
        }
        self.start_sample(target, cookie, false, start_s, duration_s)
    }

    pub(crate) fn audition_generation(&self) -> u64 { self.audition_generation }

    // The two calibration clips already contain the test curves and matched levels.
    pub(crate) fn audition_calibration(&mut self, path: &str) -> Result<(), String> {
        self.start_sample(path, "", true, 0., 30.)
    }

    pub(crate) fn sample_position(&self) -> Option<f32> {
        self.audition.as_ref().map(|deck| (deck.snapshot().position_s - deck.sample_start).clamp(0., deck.sample_limit))
    }

    fn start_sample(&mut self, target: &str, cookie: &str, calibration: bool, start: f32, limit: f32) -> Result<(), String> {
        if let Some(reason) = self.output.reason { return Err(reason.into()); }
        if self.audition.is_some() { self.stop_audition(); }
        self.pause_foreground(true);
        self.finish_fade();
        if self.snapshot().playing { return Err("Не удалось приостановить воспроизведение".into()); }
        let mut deck = Box::new(Self::open(PlayerOptions { null_audio: self.null_audio }));
        deck.inherit_output(self)?;
        deck.sleep_gain = self.sleep_gain;
        deck.calibration = calibration;
        deck.sample_start = start;
        deck.sample_limit = limit;
        if !calibration {
            deck.processing = self.processing;
            deck.inherit_fidelity(self);
            deck.restore_eq(self.eq);
        }
        deck.set_volume(self.volume);
        // Bound playback in mpv even if the UI timer is delayed or suspended.
        deck.mpv.as_ref().ok_or("Звук недоступен")?
            .set_property("end", format!("{:.6}", f64::from(start) + f64::from(limit)).as_str())
            .map_err(|_| "Не удалось ограничить фрагмент")?;
        self.suspend_exclusive()?;
        if let Err(error) = deck.load_cookie_at(target, cookie, start, false) {
            self.resume_exclusive();
            return Err(error);
        }
        self.audition = Some(deck);
        self.audition_generation = self.audition_generation.wrapping_add(1);
        Ok(())
    }

    pub(crate) fn stop_audition(&mut self) {
        self.audition_generation = self.audition_generation.wrapping_add(1);
        self.finish_sample();
    }

    fn finish_sample(&mut self) {
        if let Some(mut deck) = self.audition.take() {
            deck.stop();
            drop(deck); // Release the shared client before reopening Exclusive.
            self.resume_exclusive();
        }
    }

    pub(crate) fn poll_audition(&mut self) -> Result<bool, String> {
        let Some(deck) = &mut self.audition else { return Ok(false) };
        deck.take_natural_end();
        if !deck.is_idle() && deck.snapshot().position_s - deck.sample_start < deck.sample_limit { return Ok(true); }
        let error = deck.notice.take();
        self.finish_sample();
        error.map_or(Ok(false), Err)
    }

    pub fn stream_details(&self) -> StreamDetails {
        let Some(mpv) = self.mpv.as_ref().filter(|_| !self.is_idle() && self.phase != PlaybackPhase::Loading) else { return StreamDetails::default(); };
        let codec = mpv.get_property::<String>("audio-codec-name").unwrap_or_default();
        let sample_rate = prop_f64(mpv, "audio-params/samplerate").filter(|rate| *rate > 0.0).map(|rate| rate as u32);
        let high_resolution = high_resolution(&codec, sample_rate, ||
            mpv.get_property("audio-params/format").unwrap_or_default());
        let bitrate_kbps = prop_f64(mpv, "audio-bitrate").filter(|rate| *rate > 0.0)
            .or_else(|| prop_f64(mpv, "current-tracks/audio/demux-bitrate"))
            .map(|rate| (rate / 1000.0).round() as u32).filter(|rate| *rate > 0);
        StreamDetails {
            codec, bitrate_kbps, sample_rate, high_resolution,
            channels: mpv.get_property::<String>("audio-params/hr-channels").ok(),
        }
    }

    pub fn set_crossfade(&mut self, seconds: f64, overlap_album: bool) {
        let seconds = if seconds.is_finite() { seconds.clamp(0.0, 12.0) } else { 0.0 };
        if self.crossfade_s != seconds || self.overlap_album != overlap_album {
            self.cancel_preload();
            self.finish_fade();
            self.crossfade_s = seconds;
            self.overlap_album = overlap_album;
        }
    }

    pub(crate) fn beat_mix(&self) -> bool { self.beat_mix }

    pub(crate) fn set_beat_mix(&mut self, enabled: bool) {
        self.beat_mix = enabled;
        if !enabled {
            if let Some(prepared) = &mut self.prepared { prepared.beat = None; }
        }
    }

    pub(crate) fn beat_plan(&self) -> Option<&beat::Plan> {
        self.prepared.as_ref()?.beat.as_ref()
    }

    pub(crate) fn prepare_beat_mix(&mut self, state: &PlaybackState,
        request: impl FnOnce(beat::Window) -> Option<beat::Plan>) {
        if !self.beat_mix { return; }
        let Some(prepared) = &self.prepared else { return; };
        if prepared.same_album || prepared.beat.is_some() { return; }
        let Some(window) = self.window(state, prepared) else { return; };
        if window.end - f64::from(state.position_s) <= window.overlap { return; }
        self.prepared.as_mut().unwrap().beat = request(window);
    }

    /// Key identifies the predicted queue occurrence. Invalidate on queue changes.
    pub fn prepare_next(&mut self, target: &str, cookie: &str, key: &str, same_album: bool) -> Result<(), String> {
        if self.segment.is_some() { return Ok(()); }
        if self.output.reason.is_some() { return Ok(()); }
        if self.prepared.as_ref().is_some_and(|p| p.key == key) { return Ok(()); }
        self.cancel_preload();
        if self.is_idle() || self.promoted.is_some() { return Ok(()); }
        let deck = if self.needs_deck(same_album) {
            let mut next = Box::new(Self::open(PlayerOptions { null_audio: self.null_audio }));
            next.inherit_output(self)?;
            next.volume = self.volume;
            next.sleep_gain = self.sleep_gain;
            next.processing = self.processing;
            next.normalization = self.normalization;
            next.inherit_fidelity(self);
            next.restore_eq(self.eq);
            next.set_meter_mode(self.meter_mode);
            next.load_cookie_at(target, cookie, 0.0, true)?;
            if same_album && self.normalization == Normalization::Album {
                next.set_gain(self.gain_db);
            }
            Some(next)
        } else {
            let mpv = self.mpv.as_ref().ok_or("Звук недоступен")?;
            append_file(mpv, target, cookie).map_err(|_| "Не удалось подготовить следующий трек")?;
            None
        };
        self.prepared = Some(Prepared { key: key.to_owned(), queue_identity: None, deck, duration: None, beat: None,
            same_album, hub_source: !cookie.is_empty() });
        Ok(())
    }

    pub(crate) fn bind_prepared_queue(&mut self, current: Option<u64>, next: u64, revision: u64) {
        if let Some(prepared) = &mut self.prepared { prepared.queue_identity = Some((current, next, revision)); }
    }

    pub(crate) fn prepared_queue(&self) -> Option<(Option<u64>, u64, u64)> {
        self.prepared.as_ref()?.queue_identity
    }

    pub fn cancel_preload(&mut self) {
        self.prepared = None;
        self.native_ending = false;
        if let Some(mpv) = &self.mpv { let _ = mpv.command("playlist-clear", &[]); }
    }

    /// After take_natural_end, advance the queue but never reload promoted audio.
    pub fn take_promoted(&mut self) -> Option<String> { self.promoted.take() }

    pub fn take_failed_media(&mut self) -> bool {
        std::mem::take(&mut self.skip_failed_media)
    }

    pub(crate) fn invalidate_audio_analysis(&mut self) {
        self.analyzer = None;
        self.audio_track = None;
        self.album_tracks.clear();
        self.signal = sound_lab::Signal { head_checked: self.signal.head_checked, ..Default::default() };
        self.set_gain(0.);
    }

    pub fn set_audio_context(&mut self, track: AudioTrack, complete_album: Vec<AudioTrack>) {
        if self.audio_track.as_ref().is_some_and(|previous| previous.key != track.key) {
            self.invalidate_audio_analysis();
        }
        self.signal.album_done = false;
        self.audio_track = Some(track);
        self.album_tracks = complete_album;
        self.update_normalization();
    }

    pub fn set_normalization(&mut self, mode: Normalization) {
        if self.normalization != mode {
            self.cancel_preload();
            self.finish_fade();
            if let Some(analyzer) = &mut self.analyzer { analyzer.cancel(); }
            self.normalization = mode;
            self.signal.track_done = false;
            self.signal.album_done = false;
            self.set_gain(0.0);
            self.update_normalization();
        }
    }

    pub fn normalization(&self) -> Normalization { self.normalization }
    pub fn normalization_status(&self) -> &str { &self.normalization_status }
    pub fn needs_audio_context(&self) -> bool {
        self.audio_track.is_none() && self.promoted.is_none() && !self.is_idle()
    }

    fn set_gain(&mut self, gain: f64) {
        let was_ramping = self.signal.ramp.take().is_some();
        if !was_ramping && (self.gain_db - gain).abs() <= 0.001 { return; }
        let ceiling_changed = was_ramping || self.gain_db.max(0.) != gain.max(0.);
        let lowering = gain < self.gain_db;
        self.gain_db = gain;
        if lowering { self.apply_volume(); }
        if ceiling_changed && self.eq.enabled { self.apply_eq(); }
        if !lowering { self.apply_volume(); }
    }

    /// 20 ms envelope tick. Never consumes foreground EOF/promotion notifications.
    pub fn audio_tick(&mut self) {
        self.ease_gain();
        if self.fidelity.pending { self.install_fidelity(); }
        if self.tap_pending { self.attach_side_tap(); }
        if self.segment.is_some() { return; }
        if let Some(prepared) = &mut self.prepared {
            Self::refresh_duration(prepared);
        }
        if let Some(fade) = &mut self.fade {
            if fade.outgoing.tap_pending { fade.outgoing.attach_side_tap(); }
            let position = self.mpv.as_ref().and_then(|m| prop_f64(m, "time-pos")).unwrap_or(0.0);
            let progress = ((position - fade.start) / fade.seconds).clamp(0.0, 1.0);
            self.fade_factor = progress;
            fade.outgoing.fade_factor = 1.0 - progress;
            fade.outgoing.volume = self.volume;
            self.apply_volume();
            if progress >= 1.0 || self.is_idle() { self.finish_fade(); }
        } else if self.phase == PlaybackPhase::Playing && !self.processing.pure && (
            (self.wants_overlap() && self.prepared.as_ref().is_some_and(|p| p.deck.is_some()))
                || (self.processing.trim && self.signal.edges.is_some_and(|e| e.tail > 0.0) && !self.signal.tail_skipped)
        ) {
            let state = self.snapshot();
            let remaining = self.end_time(&state) - f64::from(state.position_s);
            let window = self.prepared.as_ref().and_then(|p| self.window(&state, p));
            if let Some(prepared) = &mut self.prepared {
                if prepared.beat.as_ref().is_some_and(|plan| !plan.applies(window)) {
                    prepared.beat = None;
                }
                if let Some(plan) = &mut prepared.beat {
                    if plan.waiting(f64::from(state.duration_s), f64::from(state.position_s)) { return; }
                }
            }
            if state.phase != PlaybackPhase::Playing || state.duration_s <= 0.0 { return; }
            if remaining <= 0.0 {
                self.skip_tail(&state);
            } else if window.is_some_and(|w| remaining <= w.overlap) {
                self.promote_deck(Some(remaining));
            }
        }
    }

    pub fn poll_normalization(&mut self) { self.update_normalization(); }

    fn finish_fade(&mut self) {
        if self.fade.take().is_some() {
            self.fade_factor = 1.0;
            self.apply_volume();
        }
    }

    fn promote_deck(&mut self, fade_seconds: Option<f64>) -> bool {
        let overlap = fade_seconds.is_some();
        let Some(prepared) = &self.prepared else { return false; };
        let Some(deck) = &prepared.deck else { return false; };
        if deck.phase != PlaybackPhase::Playing || (overlap && prepared.same_album && !self.overlap_album) {
            return false;
        }
        let prepared = self.prepared.take().unwrap();
        let mut next = prepared.deck.unwrap();
        let incoming_gain = next.gain_db;
        next.volume = self.volume;
        next.fade_factor = if overlap { 0.0 } else { 1.0 };
        next.apply_volume();
        next.set_paused(false);
        std::mem::swap(&mut self.mpv, &mut next.mpv);
        std::mem::swap(&mut self.fidelity, &mut next.fidelity);
        std::mem::swap(&mut self.eq_filter_active, &mut next.eq_filter_active);
        std::mem::swap(&mut self.night_active, &mut next.night_active);
        std::mem::swap(&mut self.signal, &mut next.signal);
        std::mem::swap(&mut self.audio_track, &mut next.audio_track);
        std::mem::swap(&mut self.album_tracks, &mut next.album_tracks);
        std::mem::swap(&mut self.normalization_status, &mut next.normalization_status);
        std::mem::swap(&mut self.side_tap, &mut next.side_tap);
        std::mem::swap(&mut self.tap_pending, &mut next.tap_pending);
        std::mem::swap(&mut self.entry_id, &mut next.entry_id);
        std::mem::swap(&mut self.hub_source, &mut next.hub_source);
        next.phase = PlaybackPhase::Playing;
        next.gain_db = self.gain_db;
        next.fade_factor = 1.0;
        self.phase = PlaybackPhase::Playing;
        self.awaiting_start = false;
        self.user_stopped = false;
        self.notice = None;
        self.gain_db = incoming_gain;
        self.fade_factor = if overlap { 0.0 } else { 1.0 };
        if let Some(seconds) = fade_seconds {
            self.signal.head_checked = true;
            self.fade = Some(Fade { outgoing: next, seconds: seconds.max(0.02), start: self.signal.offset });
        }
        self.promoted = Some(prepared.key);
        true
    }

    /// Status line for the window. The Navidrome line is used when mpv is quiet.
    pub fn status_or(&self, fallback: &str) -> String {
        self.notice().unwrap_or(fallback).to_owned()
    }

    pub fn notice(&self) -> Option<&str> {
        self.output.reason.or(self.notice.as_deref()).or_else(|| self.fidelity.warning())
    }

    pub fn load(&mut self, target: &str) -> Result<(), String> {
        self.load_cookie(target, "")
    }

    /// `cookie` is the Hub session for `/api/listen/stream`. It is sent as a header
    /// and never written into the URL or into an error.
    pub fn load_cookie(&mut self, target: &str, cookie: &str) -> Result<(), String> {
        self.load_cookie_at(target, cookie, 0.0, false)
    }

    /// Set pause before opening the file: a restored session must never emit audio.
    /// `start` is explicitly reset on every normal load as well.
    pub fn load_cookie_at(
        &mut self,
        target: &str,
        cookie: &str,
        position_s: f32,
        paused: bool,
    ) -> Result<(), String> {
        self.clear_segment();
        self.stop_audition();
        self.output.interrupted = None;
        self.output.failed = false;
        let paused = self.output.request(paused);
        self.skip_failed_media = false;
        self.cancel_preload();
        self.finish_fade();
        self.promoted = None;
        self.audio_track = None;
        self.album_tracks.clear();
        self.signal = sound_lab::Signal { head_checked: position_s > 0.0, ..Default::default() };
        if let Some(analyzer) = &mut self.analyzer { analyzer.cancel(); }
        self.gain_db = 0.0;
        self.apply_volume();
        if self.mpv.is_none() {
            let err = self
                .notice
                .clone()
                .unwrap_or_else(|| "Звук: libmpv недоступен".into());
            self.notice = Some(err.clone());
            self.phase = PlaybackPhase::Error;
            return Err(err);
        }
        if self.is_idle() { self.prime_fidelity(); }
        // Drop the previous file's end event before the new file starts.
        self.discard_events();
        self.user_stopped = false;
        self.awaiting_start = true;
        self.hub_source = !cookie.is_empty();
        self.phase = PlaybackPhase::Loading;
        self.fidelity.resume.set(position_s.max(0.));
        self.notice = None;
        let loaded = {
            let mpv = self.mpv.as_ref().unwrap();
            let start = if position_s.is_finite() {
                position_s.max(0.0)
            } else {
                0.0
            };
            let start = format!("{start:.3}");
            apply_cookie(mpv, cookie);
            mpv.set_property("pause", paused)
                .and_then(|_| mpv.set_property("start", start.as_str()))
                .and_then(|_| mpv.command("loadfile", &[target, "replace"]))
        };
        if let Some(tap) = &self.side_tap { tap.clear(); }
        if loaded.is_err() {
            let text = "Не удалось открыть файл".to_string();
            self.notice = Some(text.clone());
            self.phase = PlaybackPhase::Error;
            self.awaiting_start = false;
            self.user_stopped = true;
            return Err(text);
        }
        // loadfile only accepted the request. FileLoaded/EndFile tell us whether
        // the asynchronous open actually succeeded.
        self.entry_id = self.mpv.as_ref().and_then(|m| m.get_property("playlist/0/id").ok());
        self.apply_eq();
        Ok(())
    }

    pub fn is_idle(&self) -> bool {
        matches!(
            self.phase,
            PlaybackPhase::Idle
                | PlaybackPhase::Stopped
                | PlaybackPhase::Ended
                | PlaybackPhase::Error
        )
    }

    pub fn toggle(&mut self) {
        let Some(mpv) = self.mpv.as_ref() else {
            return;
        };
        let paused = flag(mpv, "pause").unwrap_or(true);
        self.set_paused(!paused);
    }

    /// Also works before FileLoaded, so loading does not swallow pause requests.
    pub fn set_paused(&mut self, paused: bool) {
        self.stop_audition();
        self.output.interrupted = None;
        let paused = self.output.request(paused);
        self.pause_foreground(paused);
    }

    fn pause_foreground(&mut self, paused: bool) {
        if self.is_idle() {
            return;
        }
        if let Some(mpv) = self.mpv.as_ref() {
            let _ = mpv.set_property("pause", paused);
        }
        if let Some(tap) = &self.side_tap { tap.clear(); }
        if let Some(fade) = &mut self.fade {
            fade.outgoing.set_paused(paused);
        }
    }

    pub fn stop(&mut self) {
        self.clear_segment();
        self.stop_audition();
        self.output.interrupted = None;
        self.output.failed = false;
        self.output.start = false;
        self.skip_failed_media = false;
        self.cancel_preload();
        self.finish_fade();
        self.promoted = None;
        if let Some(analyzer) = &mut self.analyzer { analyzer.cancel(); }
        // Mark this before the command, so an end event already in the queue is not a new track.
        self.user_stopped = true;
        self.awaiting_start = false;
        self.phase = PlaybackPhase::Stopped;
        self.notice = None;
        let Some(mpv) = self.mpv.as_ref() else {
            return;
        };
        let _ = mpv.command("stop", &[]);
        let _ = mpv.set_property("pause", true);
    }

    pub(crate) fn fail_to_open(&mut self, message: &str) {
        self.stop();
        self.phase = PlaybackPhase::Error;
        self.notice = Some(message.to_owned());
    }

    /// Drain asynchronous load and playback events before taking a snapshot.
    /// Return true exactly once for EOF, never for stop, replacement or errors.
    pub fn take_natural_end(&mut self) -> bool {
        self.audio_tick();
        use PlaybackEvent as Event;
        use libmpv2::mpv_end_file_reason as reason;

        let Some(mpv) = self.mpv.as_ref() else {
            return false;
        };
        let mut eof = false;
        let mut reset_ceiling = false;
        while let Some(event) = playback_event(mpv) {
            #[cfg(windows)]
            if let Event::Endpoint(format) = event {
                self.fidelity.endpoint = format;
                continue;
            }
            // Stop is authoritative even when StartFile/FileLoaded were queued.
            if self.user_stopped {
                continue;
            }
            match event {
                Event::StartFile(entry) => {
                    if self.awaiting_start && self.entry_id.is_some_and(|id| id != entry) {
                        continue;
                    }
                    if self.native_ending {
                        if let Some(prepared) = self.prepared.take() {
                            self.promoted = Some(prepared.key);
                            self.fidelity.resume.set(0.);
                            self.audio_track = None;
                            self.album_tracks.clear();
                            self.signal = sound_lab::Signal::default();
                            if !prepared.same_album || self.normalization != Normalization::Album {
                                reset_ceiling |= self.gain_db > 0.0;
                                self.gain_db = 0.0;
                            }
                            self.apply_volume();
                        }
                        self.native_ending = false;
                    }
                    self.entry_id = Some(entry);
                    if let Some(tap) = &self.side_tap { tap.clear(); }
                    self.awaiting_start = false;
                    self.phase = PlaybackPhase::Loading;
                    eof = false;
                }
                _ if self.awaiting_start => {}
                Event::EndFile(_, _, entry) if self.entry_id != Some(entry) => {}
                Event::FileLoaded => {
                    self.phase = PlaybackPhase::Playing;
                    self.notice = None;
                    self.fidelity.pending |= self.fidelity.choices.needs_filters();
                    eof = false;
                }
                Event::EndFile(reason::Eof, _, _) => {
                    self.phase = PlaybackPhase::Ended;
                    // Restoring an old position beyond a shortened file must not
                    // advance into an audible next track while pause is requested.
                    eof = !flag(mpv, "pause").unwrap_or(true);
                    if let Some(prepared) = self.prepared.as_ref().filter(|p| eof && p.deck.is_none()) {
                        self.hub_source = prepared.hub_source;
                        self.native_ending = true;
                        self.phase = PlaybackPhase::Loading;
                        eof = false;
                    }
                }
                Event::EndFile(reason::Stop | reason::Quit, _, _) => {
                    self.phase = PlaybackPhase::Stopped;
                    eof = false;
                }
                Event::EndFile(reason::Redirect, _, _) => {
                    self.entry_id = None;
                    self.phase = PlaybackPhase::Loading;
                    self.awaiting_start = true;
                    eof = false;
                }
                Event::EndFile(reason::Error, error, entry) => {
                    if error == libmpv2::mpv_error::AoInitFailed && self.fidelity.choices.exclusive {
                        eof = false;
                        if self.fidelity.recover_shared(mpv, entry) {
                            self.awaiting_start = true;
                            self.phase = PlaybackPhase::Loading;
                        } else {
                            self.phase = PlaybackPhase::Error;
                            self.user_stopped = true;
                            self.notice = Some("Сбой WASAPI Exclusive. Не удалось повторить трек в общем режиме.".into());
                        }
                        continue;
                    }
                    // A missing audio endpoint is not a broken track. In particular,
                    // never walk the queue (or play an appended file) on device loss.
                    let playing = !flag(mpv, "pause").unwrap_or(true);
                    if error == libmpv2::mpv_error::AoInitFailed {
                        let _ = mpv.set_property("pause", true);
                        if playing && self.phase == PlaybackPhase::Playing && self.fidelity.device.is_some() {
                            self.output.interrupted = Some(self.fidelity.resume.get());
                        }
                        self.output.failed = true;
                    } else {
                        self.skip_failed_media = playing;
                    }
                    // mpv may already have started the appended entry. Queue policy
                    // (not its native playlist) decides the successor after failure.
                    if self.prepared.as_ref().is_some_and(|p| p.deck.is_none()) {
                        let _ = mpv.command("stop", &[]);
                    }
                    self.user_stopped = true;
                    self.phase = PlaybackPhase::Error;
                    self.notice = Some(media_error(error));
                    eof = false;
                }
                Event::QueueOverflow => {
                    self.phase = PlaybackPhase::Error;
                    self.notice = Some("Переполнена очередь событий плеера".into());
                    eof = false;
                }
                Event::Shutdown => {
                    self.phase = PlaybackPhase::Stopped;
                    eof = false;
                }
                _ => {}
            }
        }
        #[cfg(windows)]
        if self.phase == PlaybackPhase::Playing && self.audition.is_none() {
            self.fidelity.verify_output(mpv);
        }
        if reset_ceiling && self.eq.enabled { self.apply_eq(); }
        if self.fidelity.pending { self.install_fidelity(); }
        if matches!(
            self.phase,
            PlaybackPhase::Ended | PlaybackPhase::Stopped | PlaybackPhase::Error
        ) {
            self.user_stopped = true;
        }
        if eof && self.promote_deck(None) {
            return false;
        }
        eof
    }

    pub fn seek_ratio(&mut self, ratio: f32) {
        if !ratio.is_finite() { return; }
        let Some(duration) = self.mpv.as_ref().and_then(|mpv| prop_f64(mpv, "duration")) else { return; };
        self.seek_seconds(f64::from(ratio.clamp(0.0, 1.0)) * duration);
    }

    /// Timestamp callers must not round-trip through the slider's f32 ratio.
    pub fn seek_seconds(&mut self, seconds: f64) {
        self.stop_audition();
        if !seconds.is_finite() || !self.snapshot().seekable { return; }
        if self.segment.is_some_and(|(a, b)| seconds < a || seconds >= b) { self.clear_segment(); }
        self.signal.head_checked = true;
        self.signal.tail_skipped = self.signal.edges.is_some_and(|e| seconds >= e.duration - e.tail);
        self.finish_fade();
        if let Some(prepared) = &mut self.prepared { prepared.beat = None; }
        let Some(mpv) = self.mpv.as_ref() else { return; };
        let Some(duration) = prop_f64(mpv, "duration").filter(|v| *v > 0.0) else { return; };
        let mut target = seconds.clamp(0.0, duration);
        if target > 0.0 && target < duration {
            if let Some(rate) = prop_f64(mpv, "audio-params/samplerate").filter(|v| *v > 0.0) {
                // mpv trims PCM by truncating to a whole sample. Request the next
                // sample, with a fractional-sample roundoff guard, rather than
                // landing just BEFORE an exact timestamp (e.g. 17.96 at 8 kHz).
                target = (target + 1.001 / rate).min(duration);
            }
        }
        if flag(mpv, "pause") == Some(true) {
            // mpv's push-output queue retains prepause_state.delay across seek.
            // Reset only the output to discard that stale hardware latency;
            // the file, decode context, filters and paused intent remain intact.
            let _ = mpv.command("ao-reload", &[]);
        }
        let target = format!("{target:.9}");
        let _ = mpv.command("seek", &[&target, "absolute+exact"]);
        if let Some(tap) = &self.side_tap { tap.clear(); }
    }

    fn audible_position(&self, mpv: &Mpv) -> Option<f64> {
        let Some((a, b)) = self.segment else { return prop_f64(mpv, "time-pos"); };
        // During gapless A–B playback mpv can be decoding the next iteration
        // while the output still drains the previous one. Its clock subtracts
        // that latency from A, even reporting negative time on short loops.
        let pos = mpv.get_property::<f64>("time-pos").ok().filter(|t| t.is_finite())?;
        Some(if pos < a || pos >= b { a + (pos - a).rem_euclid(b - a) } else { pos })
    }

    /// Native timestamp and seekability; unseekable streams still have a playhead.
    pub fn playback_position(&self) -> Option<(f64, bool)> {
        if self.is_idle() || self.phase == PlaybackPhase::Loading { return None; }
        let mpv = self.mpv.as_ref()?;
        let position = self.audible_position(mpv)?;
        let seekable = prop_f64(mpv, "duration").is_some_and(|duration| duration > 0.0)
            && flag(mpv, "seekable").unwrap_or(false);
        Some((position, seekable))
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = volume.clamp(0.0, 1.0);
        if let Some(deck) = &mut self.audition { deck.set_volume(self.volume); }
        if let Some(fade) = &mut self.fade { fade.outgoing.volume = self.volume; }
        self.apply_volume();
    }

    /// Sleep is local and transient. Never publish it as the user's volume.
    pub(crate) fn set_sleep_gain(&mut self, gain: f32) {
        if !gain.is_finite() { return; }
        self.sleep_gain = f64::from(gain.clamp(0.0, 1.0));
        if let Some(deck) = &mut self.audition { deck.set_sleep_gain(gain); }
        if let Some(deck) = self.prepared.as_mut().and_then(|p| p.deck.as_mut()) { deck.sleep_gain = self.sleep_gain; }
        if let Some(fade) = &mut self.fade { fade.outgoing.sleep_gain = self.sleep_gain; }
        self.apply_volume();
    }

    /// Attach/detach just our labeled tap without loading, seeking or changing gain.
    pub(crate) fn set_meter_mode(&mut self, mode: MeterMode) {
        self.requested_meter = mode;
        let mode = if self.processing.pure { MeterMode::Off } else { mode };
        if self.meter_mode == mode { return; }
        let previous = std::mem::replace(&mut self.meter_mode, mode);
        self.tap_pending = !matches!(mode, MeterMode::Off | MeterMode::Stereo);
        let attached = match mode {
            MeterMode::Off => false,
            MeterMode::Stereo => self.mpv.as_ref().is_some_and(|m| m.command("af", &["add", METER_FILTER]).is_ok()),
            _ => self.attach_side_tap(),
        };
        if !attached && previous != MeterMode::Off {
            if let Some(mpv) = &self.mpv { let _ = mpv.command("af", &["remove", "@meter"]); }
        }
        if !attached || matches!(mode, MeterMode::Off | MeterMode::Stereo) { self.side_tap = None; }
        if let Some(deck) = self.prepared.as_mut().and_then(|p| p.deck.as_mut()) {
            deck.set_meter_mode(mode);
        }
        if let Some(fade) = &mut self.fade { fade.outgoing.set_meter_mode(mode); }
    }

    fn attach_side_tap(&mut self) -> bool {
        // An idle mpv accepts even an invalid lavfi graph and can subsequently
        // fail the file open. On a live filter chain `af add` validates the
        // graph (including the UDP protocol) and rolls back an unsupported tap.
        let Some(mpv) = &self.mpv else { return false; };
        if self.phase != PlaybackPhase::Playing || mpv.get_property::<i64>("audio-out-params/channel-count").is_err() {
            return false;
        }
        self.tap_pending = false;
        let opened = match self.meter_mode {
            MeterMode::Spectrum => SpectrumTap::open().map(|(tap, graph)| (SideTap::Spectrum(Box::new(tap)), graph)),
            MeterMode::Scope => scope::ScopeTap::open().map(|(tap, graph)| (SideTap::Scope(Box::new(tap)), graph)),
            MeterMode::Vectorscope => pcm_tap::PcmTap::open().map(|(tap, graph)| (SideTap::Vectorscope(tap), graph)),
            MeterMode::Chroma => pcm_tap::PcmTap::open().map(|(tap, graph)| (SideTap::Chroma(tap), graph)),
            _ => return false,
        };
        let Ok((tap, filter)) = opened else { return false; };
        if mpv.command("af", &["add", &filter]).is_err() { return false; }
        self.side_tap = Some(tap);
        true
    }

    /// Post-EQ channel RMS on a shared -48..0 dBFS scale.
    pub fn meter_levels(&self) -> [f32; 2] {
        self.mixed_levels(MeterMode::Stereo, 48.0, |_, mpv| {
            let Ok(tags) = mpv.get_property::<analysis::Metadata>("af-metadata/meter") else {
                return [f64::NEG_INFINITY; 2];
            };
            let left = tags.raw_number("lavfi.astats.1.RMS_level").unwrap_or(f64::NEG_INFINITY);
            [left, tags.raw_number("lavfi.astats.2.RMS_level").unwrap_or(left)] // mono
        })
    }

    pub(crate) fn spectrum_levels(&self) -> [f32; 10] {
        self.mixed_levels(MeterMode::Spectrum, 60.0, |deck, _| {
            match &deck.side_tap {
                Some(SideTap::Spectrum(tap)) => tap.peaks(),
                _ => [f64::NEG_INFINITY; 10],
            }
        })
    }

    pub(crate) fn scope_samples(&self) -> [f32; SCOPE_POINTS] {
        if self.meter_mode != MeterMode::Scope { return [0.0; SCOPE_POINTS]; }
        let mut mixed = [0.0; scope::HISTORY];
        self.mix_scope_deck(&mut mixed);
        if let Some(fade) = &self.fade { fade.outgoing.mix_scope_deck(&mut mixed); }
        scope::triggered(&mixed)
    }

    fn mix_scope_deck(&self, mixed: &mut [f32; scope::HISTORY]) {
        let Some(SideTap::Scope(tap)) = &self.side_tap else { return; };
        if self.audible_mpv().is_some() {
            let gain = self.linear_volume() * 10f64.powf(self.gain_db / 20.0);
            tap.mix_into(mixed, gain as f32);
        }
    }

    pub(crate) fn vectorscope_samples<'a>(&self, out: &'a mut [[f32; 2]; VECTOR_SAMPLES]) -> &'a [[f32; 2]] {
        let mut first = VECTOR_SAMPLES;
        if self.meter_mode == MeterMode::Vectorscope {
            for deck in std::iter::once(self).chain(self.fade.as_ref().map(|f| f.outgoing.as_ref())) {
                if let Some(SideTap::Vectorscope(tap)) = &deck.side_tap {
                    if let Some(gain) = deck.pcm_gain() {
                        let n = tap.read_new(|i, [l, r]| {
                            if i < first { out[i] = [l * gain, r * gain]; }
                            else { out[i][0] += l * gain; out[i][1] += r * gain; }
                        });
                        first = first.min(VECTOR_SAMPLES - n);
                    }
                }
            }
        }
        &out[first..]
    }

    /// Latest contiguous 12 kHz mono window. Repeated polls without new audio
    /// do not advance the waterfall, and silence is not a pitch observation.
    pub(crate) fn chroma_samples(&self, out: &mut [f32; 4096]) -> bool {
        out.fill(0.0);
        if self.meter_mode != MeterMode::Chroma { return false; }
        let mut fresh = false;
        for deck in std::iter::once(self).chain(self.fade.as_ref().map(|f| f.outgoing.as_ref())) {
            if let Some(SideTap::Chroma(tap)) = &deck.side_tap {
                if let Some(gain) = deck.pcm_gain() {
                    fresh |= tap.read(|i, [s]| out[i] += s * gain);
                }
            }
        }
        fresh && out.iter().any(|s| s.abs() > 1e-6)
    }

    fn pcm_gain(&self) -> Option<f32> {
        self.audible_mpv()?;
        Some((self.linear_volume() * 10f64.powf(self.gain_db / 20.0)) as f32)
    }

    fn mixed_levels<const N: usize>(&self, mode: MeterMode, range_db: f64, read: fn(&Self, &Mpv) -> [f64; N]) -> [f32; N] {
        if self.meter_mode != mode { return [0.0; N]; }
        let mut db = self.deck_levels_db(read);
        if let Some(fade) = &self.fade {
            let outgoing = fade.outgoing.deck_levels_db(read);
            for (current, previous) in db.iter_mut().zip(outgoing) {
                // The decks do not expose phase-aligned PCM. Summing their weighted
                // amplitudes bounds the mixed RMS (stereo) or peak (spectrum).
                let sum = 10f64.powf(*current / 20.0) + 10f64.powf(previous / 20.0);
                *current = 20.0 * sum.log10();
            }
        }
        db.map(|value| ((value + range_db) / range_db).clamp(0.0, 1.0) as f32)
    }

    fn audible_mpv(&self) -> Option<&Mpv> {
        let audible = self.phase == PlaybackPhase::Playing && self.volume > 0.0 && self.fade_factor > 0.0;
        // core-idle includes explicit pause, cache underruns, seeking and EOF;
        // the last decoded measurement alone doesn't reflect those states.
        let mpv = self.mpv.as_ref().filter(|m| audible && flag(m, "core-idle") == Some(false));
        if mpv.is_none() {
            if let Some(tap) = &self.side_tap { tap.clear(); }
        }
        mpv
    }

    fn linear_volume(&self) -> f64 {
        // mpv applies its cubic volume curve, normalization and fade after user filters.
        f64::from(self.volume).powi(3) * self.fade_factor * self.sleep_gain
    }

    fn deck_levels_db<const N: usize>(&self, read: fn(&Self, &Mpv) -> [f64; N]) -> [f64; N] {
        let Some(mpv) = self.audible_mpv() else { return [f64::NEG_INFINITY; N]; };
        let gain_db = self.gain_db + 20.0 * self.linear_volume().log10();
        read(self, mpv).map(|db| if db.is_finite() { db + gain_db } else { f64::NEG_INFINITY })
    }

    pub fn eq(&self) -> Settings {
        self.eq
    }

    pub fn restore_eq(&mut self, settings: Settings) {
        self.eq.enabled = settings.enabled;
        self.eq.preamp = eq::clamp_db(settings.preamp);
        self.eq.bands = settings.bands.map(eq::clamp_db);
        self.apply_eq();
    }

    pub fn set_eq_enabled(&mut self, enabled: bool) {
        self.eq.enabled = enabled;
        self.apply_eq();
    }

    pub fn set_preamp(&mut self, db: f32) {
        self.eq.preamp = eq::clamp_db(db);
        self.apply_eq();
    }

    pub fn set_band(&mut self, index: usize, db: f32) {
        if let Some(band) = self.eq.bands.get_mut(index) {
            *band = eq::clamp_db(db);
            self.apply_eq();
        }
    }

    pub fn reset_eq(&mut self) {
        self.eq.preamp = 0.0;
        self.eq.bands = [0.0; 10];
        self.apply_eq();
    }

    pub fn snapshot(&self) -> PlaybackState {
        let mut state = PlaybackState {
            phase: self.phase,
            resolving_source: self.phase == PlaybackPhase::Loading && self.hub_source,
            seekable: false,
            playing: false,
            position_s: 0.0,
            duration_s: 0.0,
            volume: self.volume,
        };
        let Some(mpv) = self.mpv.as_ref() else {
            return state;
        };
        state.volume = self.volume;
        if self.is_idle() {
            return state;
        }
        let paused = flag(mpv, "pause").unwrap_or(true);
        state.playing = !paused;
        if self.phase == PlaybackPhase::Loading {
            return state;
        }
        state.phase = active_phase(paused, flag(mpv, "paused-for-cache").unwrap_or(false));
        state.duration_s = prop_f64(mpv, "duration").unwrap_or(0.0) as f32;
        // A live stream can have a real position without a known duration.
        state.position_s = self.audible_position(mpv).unwrap_or_else(|| self.segment.map_or(0., |(a, _)| a)) as f32;
        if (self.fidelity.choices.exclusive || self.fidelity.device.is_some()) && state.position_s > 0. {
            self.fidelity.resume.set(state.position_s);
        }
        state.seekable = state.duration_s > 0.0 && flag(mpv, "seekable").unwrap_or(false);
        state
    }

    fn discard_events(&mut self) {
        let Some(mpv) = self.mpv.as_ref() else { return; };
        // Gapless replacements can keep an existing WASAPI client. Discard
        // file boundaries, not the evidence of its negotiated wire format.
        while let Some(_event) = playback_event(mpv) {
            #[cfg(windows)]
            if let PlaybackEvent::Endpoint(format) = _event { self.fidelity.endpoint = format; }
        }
    }

    fn apply_volume(&self) {
        if let Some(mpv) = self.mpv.as_ref() {
            let _ = mpv.set_property("volume", volume_setting(self.volume, self.gain_db, self.fade_factor * self.sleep_gain));
        }
        if let Some(fade) = &self.fade {
            fade.outgoing.apply_volume();
        }
    }

    fn apply_eq(&mut self) {
        self.update_night_filter();
        if self.fidelity.bypassed != self.processing.pure {
            self.fidelity.bypassed = self.processing.pure;
            self.install_fidelity();
        }
        let Some(mpv) = self.mpv.as_ref() else {
            return;
        };
        let settings = if self.processing.pure { Settings::default() } else { self.eq };
        let ceiling = self.signal.ramp.as_ref().map_or(self.gain_db, |r| r.to.max(self.gain_db));
        match eq::chain(settings, ceiling) {
            Some(filter) => {
                // mpv replaces a matching label in place; a new EQ goes before
                // the optional meter so both see the same post-EQ signal.
                if mpv.command("af", &["pre", &format!("@eq:{filter}")]).is_ok() {
                    self.eq_filter_active = true;
                }
            }
            None if self.eq_filter_active => {
                if mpv.command("af", &["remove", "@eq"]).is_ok() {
                    self.eq_filter_active = false;
                }
            }
            None => {}
        }
        if let Some(prepared) = &mut self.prepared {
            if let Some(deck) = &mut prepared.deck {
                deck.processing = self.processing;
                deck.restore_eq(self.eq);
            }
        }
        if let Some(fade) = &mut self.fade {
            fade.outgoing.processing = self.processing;
            fade.outgoing.restore_eq(self.eq);
        }
        if let Some(sample) = self.audition.as_mut().filter(|deck| !deck.calibration) {
            sample.processing = self.processing;
            sample.restore_eq(self.eq);
        }
    }

    #[cfg(test)]
    fn audio_filter(&self) -> String {
        self.mpv
            .as_ref()
            .and_then(|mpv| mpv.get_property::<String>("af").ok())
            .unwrap_or_default()
    }
}

fn active_phase(paused: bool, paused_for_cache: bool) -> PlaybackPhase {
    if paused {
        PlaybackPhase::Paused
    } else if paused_for_cache {
        PlaybackPhase::Buffering
    } else {
        // Duration is deliberately irrelevant: live streams are still playing.
        PlaybackPhase::Playing
    }
}

fn ensure_c_numeric() {
    unsafe {
        libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr() as *const c_char);
    }
}

fn media_error(code: libmpv2::MpvError) -> String {
    use libmpv2::mpv_error as error;
    match code {
        error::LoadingFailed => "Не удалось загрузить файл или поток",
        error::UnknownFormat => "Не удалось распознать формат файла",
        error::NothingToPlay => "В файле нет дорожки для воспроизведения",
        error::AoInitFailed => "Не удалось открыть устройство вывода звука",
        error::VoInitFailed => "Не удалось открыть устройство вывода видео",
        error::Unsupported => "Система не поддерживает воспроизведение этого файла",
        error::NoMem => "Недостаточно памяти для воспроизведения",
        error::Success => "Не удалось воспроизвести файл",
        _ => return format!("Ошибка воспроизведения (код mpv: {code})"),
    }.into()
}

fn open_error(err: &libmpv2::Error) -> String {
    match err {
        libmpv2::Error::VersionMismatch { .. } => "Звук: версия libmpv не совпадает".into(),
        libmpv2::Error::Null => "Звук: libmpv не выделил плеер".into(),
        other => format!("Звук: {other}"),
    }
}

/// Header value for one Hub session. `None` clears the header.
/// A cookie with a quote or a line break is refused so it cannot break the command.
pub fn cookie_header(cookie: &str) -> Option<String> {
    if cookie.is_empty() {
        return None;
    }
    if cookie.bytes().any(|byte| matches!(byte, b'"' | b'\n' | b'\r')) {
        return None;
    }
    Some(format!("Cookie: hm_session={cookie}"))
}

fn apply_cookie(mpv: &Mpv, cookie: &str) {
    let _ = mpv.command("change-list", &["http-header-fields", "clr"]);
    let Some(header) = cookie_header(cookie) else {
        return;
    };
    let _ = mpv.command("change-list", &["http-header-fields", "append", &header]);
}

fn flag(mpv: &Mpv, name: &str) -> Option<bool> {
    match mpv.get_property::<String>(name) {
        Ok(value) => Some(value == "yes" || value == "true"),
        Err(_) => None,
    }
}

fn prop_f64(mpv: &Mpv, name: &str) -> Option<f64> {
    mpv.get_property::<f64>(name)
        .ok()
        .filter(|value| value.is_finite() && *value >= 0.0)
}

#[cfg(test)]
mod tests {
    #[test]
    fn normalization_and_fade_have_correct_physical_pcm_amplitude() {
        use libmpv2::{events::Event, mpv_end_file_reason};
        ensure_c_numeric();
        let root = std::env::temp_dir();
        let source = root.join(format!("hm-physical-gain-{}.wav", std::process::id()));
        let output = root.join(format!("hm-physical-gain-{}.raw", std::process::id()));
        std::fs::write(&source, tone_wav_at_rate(0.2, 8_000)).unwrap();
        let output_name = output.to_string_lossy();
        let mut rms = Vec::new();
        for (gain, fade) in [(0.0, 1.0), (-6.0, 1.0), (6.0, 1.0), (0.0, 0.5)] {
            let mpv = Mpv::with_initializer(|init| {
                init.set_option("vid", "no")?;
                init.set_option("audio-display", "no")?;
                init.set_option("msg-level", "all=no")?;
                init.set_option("ao", "pcm")?;
                init.set_option("ao-pcm-file", output_name.as_ref())?;
                init.set_option("ao-pcm-waveheader", "no")?;
                init.set_option("audio-format", "s16")?;
                init.set_option("volume-max", "1000")?;
                Ok(())
            }).unwrap();
            mpv.set_property("volume", volume_setting(0.8, gain, fade)).unwrap();
            mpv.command("loadfile", &[source.to_string_lossy().as_ref(), "replace"]).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                match mpv.wait_event(0.02) {
                    Some(Ok(Event::EndFile(mpv_end_file_reason::Eof))) => break,
                    Some(Err(error)) => panic!("PCM capture failed: {error}"),
                    _ => {}
                }
                assert!(Instant::now() < deadline, "PCM capture did not finish");
            }
            drop(mpv); // Flush and close the real native audio output.
            let bytes = std::fs::read(&output).unwrap();
            assert_eq!(bytes.len(), 3_200);
            let energy: f64 = bytes.chunks_exact(2).map(|sample| {
                f64::from(i16::from_le_bytes([sample[0], sample[1]])).powi(2)
            }).sum();
            rms.push((energy / 1_600.0).sqrt());
        }
        // Allow native s16 gain quantization, not a different volume law.
        assert!((20.0 * (rms[1] / rms[0]).log10() + 6.0).abs() < 0.08);
        assert!((20.0 * (rms[2] / rms[0]).log10() - 6.0).abs() < 0.08);
        assert!((rms[3] / rms[0] - 0.5).abs() < 0.005);
        let _ = std::fs::remove_file(source);
        let _ = std::fs::remove_file(output);
    }

    #[test]
    fn output_guard_keeps_replacements_and_samples_silent_and_honours_pause_during_probe() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("music.wav");
        std::fs::write(&path, tone_wav(3.)).unwrap();
        let path = path.to_string_lossy();
        let mut player = open_null();
        player.begin_output_probe();
        player.load(&path).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Paused);
        player.set_paused(true);
        assert!(!player.hold_output("Проверка"));
        player.release_output();
        assert!(!player.snapshot().playing);
        player.set_paused(false);
        wait_until(&mut player, |s| s.position_s > 0.);
        assert!(player.hold_output("Нет наушников"));
        assert!(!player.snapshot().playing);
        assert_eq!(player.audition(&path, ""), Err("Нет наушников".into()));
        player.set_paused(false);
        assert!(!player.snapshot().playing);
        player.load(&path).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Paused);
        player.release_output();
        assert!(!player.snapshot().playing);
        player.stop();
    }

    #[test]
    fn paused_timestamp_seek_lands_on_the_requested_lyric_not_before_it() {
        let path = std::env::temp_dir().join(format!("hm-precise-seek-{}.wav", std::process::id()));
        std::fs::write(&path, tone_wav_at_rate(20.0, 8_000)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        wait_until(&mut player, |state| state.position_s > 0.1);
        player.set_paused(true);
        wait_until(&mut player, |state| state.phase == PlaybackPhase::Paused);
        player.seek_seconds(17.96);
        let seeked = wait_until(&mut player, |state| {
            f64::from(state.position_s) >= 17.96 && f64::from(state.position_s) < 17.961
        });
        assert_eq!(seeked.phase, PlaybackPhase::Paused);
        assert!(!seeked.playing);
        assert!((seeked.duration_s - 20.0).abs() < 0.001);
        std::thread::sleep(Duration::from_millis(100));
        assert!((player.snapshot().position_s - seeked.position_s).abs() < 0.0002);
        player.set_paused(false);
        wait_until(&mut player, |state| state.playing && state.position_s > 18.0);
        player.stop();
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn prepared_native_next_promotes_once_without_reopening() {
        let root = std::env::temp_dir();
        let first = root.join(format!("hm-gap-first-{}.wav", std::process::id()));
        let second = root.join(format!("hm-gap-second-{}.wav", std::process::id()));
        std::fs::write(&first, tone_wav(0.8)).unwrap();
        std::fs::write(&second, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.load(&first.to_string_lossy()).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        player.prepare_next(&second.to_string_lossy(), "", "next-occurrence", true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(!player.take_natural_end(), "preloaded transition fell back to reload");
            if let Some(key) = player.take_promoted() {
                assert_eq!(key, "next-occurrence");
                break;
            }
            assert!(Instant::now() < deadline, "missing promotion: {}", player.status_or(""));
            std::thread::sleep(Duration::from_millis(10));
        }
        let position = wait_until(&mut player, |s| s.position_s > 0.15).position_s;
        assert!(player.take_promoted().is_none());
        assert!(player.snapshot().position_s >= position);
        assert!(player.snapshot().duration_s > 1.8);
        player.stop();
        let _ = std::fs::remove_file(first);
        let _ = std::fs::remove_file(second);
    }

    #[test]
    fn crossfade_promotes_the_open_deck_and_pause_holds_both() {
        let path = std::env::temp_dir().join(format!("hm-crossfade-{}.wav", std::process::id()));
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.set_crossfade(0.8, false);
        player.load(&path.to_string_lossy()).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        player.prepare_next(&path.to_string_lossy(), "", "second", false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while player.take_promoted().is_none() {
            assert!(!player.take_natural_end());
            assert!(Instant::now() < deadline, "crossfade never promoted");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(player.fade.is_some());
        assert!(player.snapshot().position_s < 0.5);
        player.set_paused(true);
        assert_eq!(flag(player.mpv.as_ref().unwrap(), "pause"), Some(true));
        assert_eq!(flag(player.fade.as_ref().unwrap().outgoing.mpv.as_ref().unwrap(), "pause"), Some(true));
        player.seek_ratio(0.5);
        assert!(player.fade.is_none(), "seek must silence the old track");
        player.stop();
        assert!(player.prepared.is_none());
        assert!(!player.take_natural_end());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn beat_mix_times_native_promotion_from_zero_and_opt_out_keeps_ordinary_fade() {
        let path = std::env::temp_dir().join(format!("hm-beat-fade-{}.wav", std::process::id()));
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        for enabled in [false, true] {
            let mut player = open_null();
            player.set_crossfade(1.5, false);
            player.set_beat_mix(true);
            player.load_cookie_at(&path.to_string_lossy(), "", 0.0, true).unwrap();
            wait_until(&mut player, |s| s.phase == PlaybackPhase::Paused);
            player.prepare_next(&path.to_string_lossy(), "", "next", false).unwrap();
            let deadline = Instant::now() + Duration::from_secs(5);
            while player.beat_plan().is_none() {
                assert!(!player.take_natural_end());
                player.prepare_beat_mix(&player.snapshot(), |window| {
                    let (plan, reply) = beat::Plan::new(1, 2, 3, window);
                    reply.upgrade().unwrap().set(0.9).unwrap();
                    Some(plan)
                });
                assert!(Instant::now() < deadline, "the second deck did not load");
                std::thread::sleep(Duration::from_millis(10));
            }
            player.audio_tick();
            player.set_beat_mix(enabled);
            player.set_paused(false);
            loop {
                assert!(!player.take_natural_end());
                if let Some(key) = player.take_promoted() {
                    assert_eq!(key, "next");
                    break;
                }
                assert!(Instant::now() < deadline, "the prepared deck did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
            let fade = player.fade.as_ref().unwrap();
            let start = 2.0 - fade.seconds;
            let expected = if enabled { 0.9 } else { 0.5 };
            assert!((start - expected).abs() < 0.15, "started at {start}, expected {expected}");
            assert!(player.snapshot().position_s < 0.15, "the intro was skipped");
            player.stop();
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn clean_mode_removes_live_processing_without_losing_the_curve_or_local_sleep_gain() {
        let source = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(source.path(), tone_wav(2.)).unwrap();
        let path = source.path().to_str().unwrap();
        let mut player = open_null();
        player.load_cookie_at(path, "", 0., true).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Paused);
        player.set_processing(Processing { night: true, automatic: true, trim: true, pure: false });
        player.set_eq_enabled(true);
        player.set_band(4, 3.);
        player.set_meter_mode(MeterMode::Stereo);
        player.set_gain(6.);
        player.set_sleep_gain(0.125);
        let curve = player.eq();
        let wet = player.audio_filter();
        assert!(wet.contains("acompressor") && wet.contains("equalizer") && wet.contains("astats"), "{wet}");
        player.prepare_next(path, "", "next", false).unwrap();
        player.set_processing(Processing { pure: true, ..player.processing() });
        assert!(player.audio_filter().is_empty(), "{}", player.audio_filter());
        assert_eq!(player.snapshot().phase, PlaybackPhase::Paused);
        assert_eq!(player.snapshot().volume, 0.8);
        assert_eq!(player.eq(), curve);
        assert!((prop_f64(player.mpv.as_ref().unwrap(), "volume").unwrap() - 40.).abs() < 0.01);
        player.prepare_next(path, "", "next", false).unwrap();
        assert!(player.prepared.as_ref().unwrap().deck.is_none());
        player.audition(path, "").unwrap();
        let sample = player.audition.as_ref().unwrap();
        assert!(sample.audio_filter().is_empty());
        assert!((prop_f64(sample.mpv.as_ref().unwrap(), "volume").unwrap() - 40.).abs() < 0.01);
        player.stop_audition();
        player.set_processing(Processing { pure: false, ..player.processing() });
        let wet = player.audio_filter();
        assert!(wet.contains("acompressor") && wet.contains("equalizer") && wet.contains("astats"), "{wet}");
        player.set_sleep_gain(1.);
        assert!((prop_f64(player.mpv.as_ref().unwrap(), "volume").unwrap() - 80.).abs() < 0.01);
    }

    #[test]
    fn measured_silence_skips_only_edges_and_automatic_fade_uses_the_trimmed_clock() {
        let source = tempfile::NamedTempFile::new().unwrap();
        let mut wav = frequency_wav(6., 48_000, 1000., &[16_384.]);
        wav[44..44 + 96_000].fill(0);
        wav[44 + 5 * 96_000..].fill(0);
        std::fs::write(source.path(), wav).unwrap();
        let path = source.path().to_str().unwrap();
        let mut player = open_null();
        player.set_processing(Processing { trim: true, automatic: true, ..Default::default() });
        player.set_normalization(Normalization::Track);
        player.load_cookie_at(path, "", 0., true).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Paused);
        player.set_audio_context(AudioTrack { key: "tone".into(), target: path.into(),
            cookie: String::new(), album: String::new() }, Vec::new());
        player.prepare_next(path, "", "next", false).unwrap();
        player.bind_prepared_audio(path, "", || "tone".into());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            player.take_natural_end();
            player.poll_normalization();
            let incoming = player.prepared.as_ref().unwrap().deck.as_ref().unwrap();
            if incoming.snapshot().position_s > 0.8 && player.snapshot().position_s > 0.8 { break; }
            assert!(Instant::now() < deadline, "{}", player.normalization_status());
            std::thread::sleep(Duration::from_millis(10));
        }
        // A -6 dBFS peak mono 1 kHz sine is approximately -9 LUFS.
        assert!((player.gain_db + 9.).abs() < 0.5, "{}", player.normalization_status());
        assert!((player.end_time(&player.snapshot()) - 5.1).abs() < 0.05);
        player.seek_seconds(0.2);
        player.poll_normalization();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Paused && (s.position_s - 0.2).abs() < 0.05);
        player.seek_seconds(4.25);
        player.set_sleep_gain(0.5);
        player.set_paused(false);
        let deadline = Instant::now() + Duration::from_secs(2);
        while player.take_promoted().is_none() {
            assert!(!player.take_natural_end());
            assert!(Instant::now() < deadline, "no automatic overlap");
            std::thread::sleep(Duration::from_millis(10));
        }
        player.set_paused(true);
        let fade = player.fade.as_ref().unwrap();
        assert!((fade.start - 0.9).abs() < 0.05);
        assert!(fade.seconds < 1.0 && player.fade_factor < 0.5);
        assert!((player.gain_db - fade.outgoing.gain_db).abs() < 0.01);
        assert!((player.linear_volume() + fade.outgoing.linear_volume() - 0.8f64.powi(3) * 0.5).abs() < 0.0001);
    }

    #[test]
    fn night_compression_reduces_loud_passages_without_raising_quiet_ones() {
        use libmpv2::{events::Event, mpv_end_file_reason};
        ensure_c_numeric();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("dynamics.wav");
        let output = temp.path().join("dynamics.raw");
        let mut wav = frequency_wav(1., 48_000, 1000., &[30_000.]);
        let quiet = frequency_wav(0.5, 48_000, 1000., &[1_000.]);
        wav[44..44 + 48_000].copy_from_slice(&quiet[44..]);
        std::fs::write(&source, wav).unwrap();
        let mpv = Mpv::with_initializer(|init| {
            init.set_option("vid", "no")?;
            init.set_option("audio-display", "no")?;
            init.set_option("ao", "pcm")?;
            init.set_option("ao-pcm-file", output.to_str().unwrap())?;
            init.set_option("ao-pcm-waveheader", "no")?;
            init.set_option("audio-format", "s16")?;
            Ok(())
        }).unwrap();
        mpv.command("af", &["pre", sound_lab::COMPRESSOR]).unwrap();
        mpv.command("loadfile", &[source.to_str().unwrap(), "replace"]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match mpv.wait_event(0.02) {
                Some(Ok(Event::EndFile(mpv_end_file_reason::Eof))) => break,
                Some(Err(error)) => panic!("PCM capture failed: {error}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "PCM capture did not finish");
        }
        drop(mpv);
        let bytes = std::fs::read(output).unwrap();
        let peak = |data: &[u8]| data.chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs()).max().unwrap();
        assert!((995..=1005).contains(&peak(&bytes[..40_000])));
        assert!((4_000..15_000).contains(&peak(&bytes[80_000..])));
    }

    #[test]
    fn untagged_audio_analysis_applies_gain_and_off_restores_user_volume() {
        let path = std::env::temp_dir().join(format!("hm-normalization-{}.wav", std::process::id()));
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.load_cookie_at(&path.to_string_lossy(), "", 0.0, true).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Paused);
        player.set_audio_context(AudioTrack {
            key: "untagged-test".into(), target: path.to_string_lossy().into_owned(),
            cookie: String::new(), album: String::new(),
        }, Vec::new());
        player.set_normalization(Normalization::Track);
        let deadline = Instant::now() + Duration::from_secs(8);
        while player.gain_db.abs() < 0.01 {
            player.poll_normalization();
            assert!(Instant::now() < deadline, "{}", player.normalization_status());
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(player.gain_db.is_finite());
        let applied = prop_f64(player.mpv.as_ref().unwrap(), "volume").unwrap();
        assert!((applied - f64::from(player.volume) * 100.0).abs() > 0.1);
        player.set_normalization(Normalization::Off);
        assert!((prop_f64(player.mpv.as_ref().unwrap(), "volume").unwrap() - 80.0).abs() < 0.01);
        player.stop();
        let _ = std::fs::remove_file(path);
    }

    use super::*;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn the_session_cookie_stays_out_of_a_refused_header() {
        assert_eq!(
            cookie_header("abc.def"),
            Some("Cookie: hm_session=abc.def".into())
        );
        assert!(cookie_header("bad\"cookie").is_none());
        assert!(cookie_header("").is_none());
    }

    fn wait_until(player: &mut Player, pred: impl Fn(&PlaybackState) -> bool) -> PlaybackState {
        let start = Instant::now();
        loop {
            assert!(!player.take_natural_end(), "unexpected queue advance while waiting");
            let state = player.snapshot();
            if pred(&state) {
                return state;
            }
            if start.elapsed() > Duration::from_secs(5) {
                panic!("timeout: {state:?} notice={}", player.status_or(""));
            }
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    fn wait_for_levels<const N: usize>(
        player: &mut Player, read: fn(&Player) -> [f32; N], matches: impl Fn([f32; N]) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(!player.take_natural_end(), "ended before expected meter levels");
            let levels = read(player);
            if matches(levels) { return; }
            assert!(Instant::now() < deadline, "last levels: {levels:?}, af: {}", player.audio_filter());
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    #[test]
    fn hifi_live_peak_balance_crossfeed_and_eq_coexist_with_visualization_and_bypass() {
        let source = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(source.path(), frequency_wav(6., 48_000, 100., &[16384., 0.])).unwrap();
        let path = source.path().to_str().unwrap();
        let mut player = open_null();
        player.set_volume(1.);
        player.set_meter_mode(MeterMode::Stereo);
        let mut choices = fidelity::Choices { peaks: true, enabled: true, ..Default::default() };
        player.set_fidelity(choices);
        player.load(path).unwrap();
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| l > 0.78 && r == 0.);
        let signal = player.signal_path();
        assert!((signal.peak.unwrap() + 6.02).abs() < 0.1);
        assert!((signal.bound.unwrap() + 6.02).abs() < 0.1);
        player.set_gain(7.);
        let boosted = player.signal_path();
        assert!((boosted.bound.unwrap() - 0.98).abs() < 0.1);
        assert_eq!(boosted.peak, signal.peak);
        player.set_gain(0.);
        player.set_eq_enabled(true);
        player.set_preamp(-3.);
        choices.curves[0][0] = (100, -6., 2.4);
        player.set_fidelity(choices);
        // −9 dB RMS sine, −3 dB graphic preamp and the −6 dB bell.
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| (l - 0.625).abs() < 0.02 && r == 0.);
        choices.curves[1][0] = (100, 3., 0.8);
        choices.slot = 1;
        choices.matched = true;
        choices.crossfeed = 50;
        choices.balance = 100;
        player.set_fidelity(choices);
        // The source only has left-channel audio. Hearing it *only* on the right
        // requires both real crossfeed and the balance matrix in the right order.
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| l == 0. && r > 0.2);
        player.reset_peaks();
        wait_until(&mut player, |s| s.position_s > 0.3);
        let signal = player.signal_path();
        assert!(signal.error.is_empty(), "{}", signal.error);
        assert!(signal.chain.contains("Crossfeed") && signal.chain.contains("лимитер"), "{}", signal.chain);
        player.audition_excerpt(path, "", 0., 1.).unwrap();
        assert!(player.audition.as_ref().unwrap().audio_filter().contains("crossfeed"));
        player.stop_audition();
        player.audition_calibration(path).unwrap();
        assert!(player.audition.as_ref().unwrap().audio_filter().is_empty());
        player.stop_audition();
        player.set_paused(false);
        player.set_processing(Processing { pure: true, ..Default::default() });
        assert!(player.audio_filter().is_empty());
        assert_eq!(player.snapshot().volume, 1.);
        player.set_processing(Processing::default());
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| l == 0. && r > 0.2);
        player.set_fidelity(fidelity::Choices::default());
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| (l - 0.75).abs() < 0.02 && r == 0.);
        assert!(player.signal_path().peak.is_none());
    }

    #[test]
    fn hifi_restored_preamp_applies_before_the_first_decoded_peak() {
        let path = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(path.path(), frequency_wav(2., 48_000, 500., &[16384., 16384.])).unwrap();
        let mut p = open_null();
        p.set_fidelity(fidelity::Choices { enabled: true, peaks: true, preamp: -12., ..Default::default() });
        p.load(path.path().to_str().unwrap()).unwrap();
        wait_until(&mut p, |s| s.position_s > 0.1);
        let signal = p.signal_path();
        assert!(signal.error.is_empty(), "{}", signal.error);
        assert!((signal.peak.unwrap() + 18.02).abs() < 0.15);
    }

    #[test]
    fn hifi_weak_gapless_renegotiates_real_output_rate_on_native_promotion() {
        let a = tempfile::NamedTempFile::new().unwrap();
        let b = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(a.path(), frequency_wav(0.7, 44_100, 440., &[8192., 8192.])).unwrap();
        std::fs::write(b.path(), frequency_wav(2., 48_000, 440., &[8192., 8192.])).unwrap();
        let mut player = open_null();
        player.set_fidelity(fidelity::Choices { follow: true, ..Default::default() });
        player.load(a.path().to_str().unwrap()).unwrap();
        wait_until(&mut player, |s| s.position_s > 0.05);
        assert!(player.signal_path().output.contains("44100"));
        player.prepare_next(b.path().to_str().unwrap(), "", "b", false).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while player.take_promoted().is_none() {
            assert!(!player.take_natural_end());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        wait_until(&mut player, |s| s.position_s > 0.1);
        assert!(player.signal_path().output.contains("48000"));
        player.set_fidelity(fidelity::Choices { exclusive: true, ..Default::default() });
        assert!(!player.fidelity().exclusive);
        assert!(player.signal_path().error.contains("Exclusive"));
        assert_eq!(player.snapshot().phase, PlaybackPhase::Playing);
    }

    #[test]
    fn hifi_excerpt_elapsed_limit_and_interruptions_belong_to_one_audition() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), tone_wav(8.)).unwrap();
        let path = file.path().to_str().unwrap();
        let mut p = open_null();
        p.load_cookie_at(path, "", 1., true).unwrap();
        wait_until(&mut p, |s| s.phase == PlaybackPhase::Paused);
        let before = p.audition_generation();
        assert!(p.audition_excerpt(path, "", -1., 1.).is_err());
        assert!(p.audition_excerpt(path, "", 1., f32::NAN).is_err());
        assert_eq!(before, p.audition_generation());
        p.audition_excerpt(path, "", 4., 0.8).unwrap();
        let excerpt = p.audition_generation();
        assert_ne!(before, excerpt);
        let mut heard = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while p.poll_audition().unwrap() {
            let elapsed = p.sample_position().unwrap();
            assert!((0.0..=0.8).contains(&elapsed));
            if elapsed > 0.1 {
                assert!(p.audition.as_ref().unwrap().snapshot().position_s >= 4.);
                heard = true;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(heard);
        assert_eq!(p.audition_generation(), excerpt);
        assert!(p.sample_position().is_none());
        assert_eq!(p.snapshot().phase, PlaybackPhase::Paused);
        p.audition(path, "").unwrap();
        let comparison = p.audition_generation();
        assert_ne!(comparison, excerpt);
        p.audition_calibration(path).unwrap();
        let calibration = p.audition_generation();
        assert_ne!(comparison, calibration);
        p.set_paused(true);
        assert_ne!(p.audition_generation(), calibration);
        assert!(!p.poll_audition().unwrap());
        assert!(!p.take_natural_end());
    }

    #[test]
    fn stereo_meter_reads_live_channels_after_eq_and_detaches_without_reload() {
        let mut wav = tone_channels_wav(6.0, 44_100, &[8192.0, 8192.0]);
        // Equal peaks, different energy: keep one in sixteen right-channel
        // samples. A peak-only tap would pin both bars at the same height.
        for (i, pair) in wav[44..].chunks_exact_mut(4).enumerate() {
            if i % 16 != 0 { pair[2..].fill(0); }
        }
        let url = serve_wav(wav);
        let mut player = open_null();
        player.set_volume(1.0);
        player.load(&url).unwrap();
        let before = wait_until(&mut player, |s| s.position_s > 0.15).position_s;
        assert!(!player.audio_filter().contains("astats"));
        assert_eq!(player.meter_levels(), [0.0; 2]);

        player.set_meter_mode(MeterMode::Stereo);
        // The sine reads -15 dBFS RMS; the sparse channel is another 12 dB down.
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| (l - 0.687).abs() < 0.02 && (r - 0.436).abs() < 0.02);
        player.set_eq_enabled(true);
        player.set_preamp(-6.0);
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| (l - 0.562).abs() < 0.02 && (r - 0.311).abs() < 0.02);
        player.set_paused(true);
        assert_eq!(player.meter_levels(), [0.0; 2]);
        player.set_meter_mode(MeterMode::Off);
        player.set_paused(false);
        let filters = player.audio_filter();
        assert!(!filters.contains("astats") && filters.contains("volume=-6.0dB"), "{filters}");
        assert_eq!(player.meter_levels(), [0.0; 2]);
        assert!(player.snapshot().position_s >= before);
        player.stop();
    }

    #[test]
    fn stereo_meter_combines_weighted_decks_and_duplicates_mono() {
        let left_only = serve_wav(tone_channels_wav(3.0, 44_100, &[8192.0, 0.0]));
        let mono = serve_wav(tone_channels_wav(4.0, 44_100, &[8192.0]));
        let mut player = open_null();
        player.set_volume(1.0);
        player.set_crossfade(1.5, false);
        player.load(&left_only).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        player.prepare_next(&mono, "", "mono", false).unwrap();
        player.set_meter_mode(MeterMode::Stereo); // Include the already prepared, paused deck.
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| (l - 0.687).abs() < 0.02 && r == 0.0);
        // Left stays at full source level while both decks contribute;
        // right is silent on the outgoing track and rises with the mono deck.
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| (l - 0.687).abs() < 0.02 && (r - 0.562).abs() < 0.02);
        assert!(player.fade.is_some());
        player.stop();
        assert_eq!(player.meter_levels(), [0.0; 2]);
    }

    #[test]
    fn frequency_spectrum_separates_mono_bass_and_right_only_treble_across_decks() {
        let low = serve_wav(frequency_wav(4.0, 8000, 62.5, &[16384.0]));
        let high = serve_wav(frequency_wav(6.0, 48000, 8000.0, &[0.0, 16384.0]));
        let mut player = open_null();
        player.set_volume(1.0);
        player.set_crossfade(1.5, false);
        player.load(&low).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        assert_eq!(player.spectrum_levels(), [0.0; 10]);
        player.prepare_next(&high, "", "treble", false).unwrap();
        player.set_meter_mode(MeterMode::Spectrum);
        assert_eq!(player.meter_levels(), [0.0; 2]);
        wait_for_levels(&mut player, Player::spectrum_levels, |v| v[1] > 0.65 && v[8] < 0.05);
        wait_for_levels(&mut player, Player::spectrum_levels, |v| v[1] > 0.45 && v[8] > 0.45);
        assert!(player.fade.is_some());
        wait_for_levels(&mut player, Player::spectrum_levels, |v| v[8] > 0.65 && v[1] < 0.05);
        player.set_paused(true);
        assert_eq!(player.spectrum_levels(), [0.0; 10]);
        player.set_meter_mode(MeterMode::Stereo);
        player.set_paused(false);
        wait_for_levels(&mut player, Player::meter_levels, |[l, r]| l == 0.0 && (r - 0.812).abs() < 0.02);
        assert_eq!(player.spectrum_levels(), [0.0; 10]);
        player.set_meter_mode(MeterMode::Off);
        assert!(!player.audio_filter().contains("astats"));
        assert!(player.side_tap.is_none());
        player.stop();
    }

    #[test]
    fn scope_tracks_signed_tone_frequency_after_eq_and_clears_on_pause() {
        // 300 Hz at the 4.8 kHz scope rate is exactly 16 points/period.
        let tone = serve_wav(frequency_wav(6.0, 48_000, 300.0, &[16_384.0]));
        let mut player = open_null();
        player.set_volume(1.0);
        player.set_meter_mode(MeterMode::Scope);
        player.load(&tone).unwrap();
        let matches_tone = |samples: [f32; SCOPE_POINTS], amplitude: f32| {
            samples.iter().enumerate().all(|(n, &sample)| {
                let expected = amplitude * (n as f32 * std::f32::consts::TAU / 16.0).sin();
                (sample - expected).abs() < 0.025
            })
        };
        wait_for_levels(&mut player, Player::scope_samples, |s| matches_tone(s, 0.5));
        player.set_eq_enabled(true);
        player.set_preamp(-6.0);
        wait_for_levels(&mut player, Player::scope_samples, |s| matches_tone(s, 0.25));
        player.set_paused(true);
        assert_eq!(player.scope_samples(), [0.0; SCOPE_POINTS]);
        player.set_paused(false);
        wait_for_levels(&mut player, Player::scope_samples, |s| matches_tone(s, 0.25));
        player.set_meter_mode(MeterMode::Off);
        assert!(!player.audio_filter().contains("astats"));
        assert_eq!(player.scope_samples(), [0.0; SCOPE_POINTS]);
        player.stop();
    }

    #[test]
    fn vectorscope_reads_signed_synchronized_channels_and_post_eq_gain() {
        let source = serve_wav(frequency_wav(6.0, 48_000, 375.0, &[16384.0, -8192.0]));
        let mut player = open_null();
        player.set_volume(1.0);
        player.set_meter_mode(MeterMode::Vectorscope);
        player.load(&source).unwrap();
        let mut pcm = [[0.0; 2]; VECTOR_SAMPLES];
        for amplitude in [0.5, 0.25] {
            if amplitude < 0.5 {
                player.set_eq_enabled(true);
                player.set_preamp(-6.0);
            }
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                assert!(!player.take_natural_end());
                let frame = player.vectorscope_samples(&mut pcm);
                let high = frame.iter().map(|p| p[0]).fold(0.0, f32::max);
                let low = frame.iter().map(|p| p[0]).fold(0.0, f32::min);
                if (high - amplitude).abs() < 0.025 && (low + amplitude).abs() < 0.025
                    && frame.iter().all(|[l, r]| (l + r * 2.0).abs() < 0.003) { break; }
                assert!(Instant::now() < deadline, "L extrema {low}, {high}; af={}", player.audio_filter());
                std::thread::sleep(Duration::from_millis(15));
            }
        }
        player.set_paused(true);
        assert!(player.vectorscope_samples(&mut pcm).is_empty());
        player.set_meter_mode(MeterMode::Off);
        assert!(player.side_tap.is_none());
        assert!(!player.audio_filter().contains("asplit"));
    }

    #[test]
    fn chroma_captures_contiguous_resampled_pcm_including_right_only_music() {
        let source = serve_wav(frequency_wav(5.0, 44_100, 375.0, &[0.0, 16384.0]));
        let mut player = open_null();
        player.set_meter_mode(MeterMode::Chroma);
        player.set_volume(1.0);
        player.load(&source).unwrap();
        let mut out = [0.0; 4096];
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            assert!(!player.take_natural_end());
            if player.chroma_samples(&mut out) {
                // 375 Hz at 12 kHz: opposite signed samples half a period apart.
                assert!(out.iter().copied().fold(0.0, f32::max) > 0.2);
                assert!(out[16..].iter().zip(&out).all(|(a, b)| (a + b).abs() < 0.02));
                break;
            }
            assert!(Instant::now() < deadline, "incomplete PCM frame; af={}", player.audio_filter());
            std::thread::sleep(Duration::from_millis(15));
        }
        player.set_paused(true);
        assert!(!player.chroma_samples(&mut out));
        player.set_meter_mode(MeterMode::Off);
        assert!(player.side_tap.is_none());
        assert!(!player.audio_filter().contains("asplit"));
    }

    #[test]
    fn pcm_side_branches_leave_native_dry_output_bit_exact_through_eof() {
        use libmpv2::{events::Event, mpv_end_file_reason};
        ensure_c_numeric();
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.wav");
        let output = dir.path().join("output.raw");
        let wav = frequency_wav(0.217, 44_100, 331.0, &[16000.0, -8153.0]);
        std::fs::write(&source, &wav).unwrap();
        let (_v, vectorscope) = pcm_tap::PcmTap::<VECTOR_SAMPLES, 2>::open().unwrap();
        let (_c, chroma) = pcm_tap::PcmTap::<4096, 1>::open().unwrap();
        for filter in [vectorscope, chroma] {
            let mpv = Mpv::with_initializer(|init| {
                init.set_option("vid", "no")?;
                init.set_option("audio-display", "no")?;
                init.set_option("msg-level", "all=no")?;
                init.set_option("ao", "pcm")?;
                init.set_option("ao-pcm-file", output.to_str().unwrap())?;
                init.set_option("ao-pcm-waveheader", "no")?;
                init.set_option("audio-format", "s16")?;
                Ok(())
            }).unwrap();
            mpv.command("af", &["add", &filter]).unwrap();
            mpv.command("loadfile", &[source.to_str().unwrap(), "replace"]).unwrap();
            let deadline = Instant::now() + Duration::from_secs(4);
            loop {
                match mpv.wait_event(0.02) {
                    Some(Ok(Event::EndFile(mpv_end_file_reason::Eof))) => break,
                    Some(Err(error)) => panic!("dry capture failed: {error}"),
                    _ => assert!(Instant::now() < deadline, "no EOF with {filter}"),
                }
            }
            drop(mpv);
            let pcm = std::fs::read(&output).unwrap();
            assert_eq!(pcm.len(), wav.len() - 44, "dry frame count with {filter}");
            assert!(pcm == wav[44..], "dry samples changed with {filter}");
        }
    }

    #[test]
    fn vectorscope_mixes_both_audible_decks_during_crossfade() {
        let left = serve_wav(frequency_wav(3.0, 48_000, 375.0, &[16384.0, 0.0]));
        let right = serve_wav(frequency_wav(4.0, 44_100, 625.0, &[0.0, 16384.0]));
        let mut player = open_null();
        player.set_volume(1.0);
        player.set_crossfade(1.5, false);
        player.set_meter_mode(MeterMode::Vectorscope);
        player.load(&left).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        player.prepare_next(&right, "", "right", false).unwrap();
        let mut pcm = [[0.0; 2]; VECTOR_SAMPLES];
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(!player.take_natural_end());
            let frame = player.vectorscope_samples(&mut pcm);
            let peaks = frame.iter().fold([0f32; 2], |[l, r], p| [l.max(p[0].abs()), r.max(p[1].abs())]);
            if peaks.into_iter().all(|v| v > 0.08 && v < 0.42) {
                assert!(player.fade.is_some());
                break;
            }
            assert!(Instant::now() < deadline, "no weighted stereo overlap: {peaks:?}");
            std::thread::sleep(Duration::from_millis(15));
        }
        player.set_meter_mode(MeterMode::Off);
        assert!(player.side_tap.is_none());
        assert!(player.fade.as_ref().unwrap().outgoing.side_tap.is_none());
        player.stop();
    }

    fn tone_wav(seconds: f32) -> Vec<u8> {
        tone_wav_at_rate(seconds, 44_100)
    }

    fn tone_wav_at_rate(seconds: f32, rate: u32) -> Vec<u8> {
        tone_channels_wav(seconds, rate, &[8_000.0])
    }

    fn tone_channels_wav(seconds: f32, rate: u32, amplitudes: &[f32]) -> Vec<u8> {
        frequency_wav(seconds, rate, 440.0, amplitudes)
    }

    fn frequency_wav(seconds: f32, rate: u32, hz: f32, amplitudes: &[f32]) -> Vec<u8> {
        let channels = amplitudes.len() as u16;
        let stride = channels * 2;
        let samples = (rate as f32 * seconds) as u32;
        let data_bytes = samples * u32::from(stride);
        let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
        bytes.extend(b"RIFF");
        bytes.extend((36 + data_bytes).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(channels.to_le_bytes());
        bytes.extend(rate.to_le_bytes());
        bytes.extend((rate * u32::from(stride)).to_le_bytes());
        bytes.extend(stride.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(data_bytes.to_le_bytes());
        for i in 0..samples {
            let t = i as f32 / rate as f32;
            let sample = (t * hz * std::f32::consts::TAU).sin();
            for amplitude in amplitudes {
                bytes.extend(((sample * amplitude) as i16).to_le_bytes());
            }
        }
        bytes
    }

    fn open_null() -> Player {
        let player = Player::open(PlayerOptions { null_audio: true });
        assert_eq!(player.status_or("ok"), "ok");
        player
    }

    fn assert_plays_and_seeks(player: &mut Player) {
        let started = wait_until(player, |state| state.duration_s > 0.8 && state.playing);
        let duration = started.duration_s;
        let moved = wait_until(player, |state| state.position_s > 0.12);
        assert!(moved.position_s < duration);
        player.seek_ratio(0.5);
        let half = duration * 0.5;
        let seeked = wait_until(player, |state| (state.position_s - half).abs() < 0.35);
        assert!(seeked.playing, "{seeked:?}");
        player.set_volume(0.25);
        let volume = player.snapshot().volume;
        assert!((volume - 0.25).abs() < 0.02, "{volume}");
        player.toggle();
        let paused = wait_until(player, |state| !state.playing && state.duration_s > 0.0);
        let mark = paused.position_s;
        std::thread::sleep(Duration::from_millis(250));
        let held = player.snapshot();
        assert!(!held.playing);
        assert!(
            (held.position_s - mark).abs() < 0.12,
            "{mark} -> {}",
            held.position_s
        );
        player.stop();
        let stopped = wait_until(player, |state| !state.playing && state.position_s < 0.05);
        let _ = stopped;
    }

    #[test]
    fn boosted_eq_limits_combined_peaks_including_later_normalization() {
        use libmpv2::{events::Event, mpv_end_file_reason};
        ensure_c_numeric();
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("loud.wav");
        let output = temp.path().join("samples.raw");
        std::fs::write(&source, frequency_wav(0.35, 48_000, 1000., &[30_000.])).unwrap();
        let mpv = Mpv::with_initializer(|init| {
            init.set_option("vid", "no")?;
            init.set_option("audio-display", "no")?;
            init.set_option("ao", "pcm")?;
            init.set_option("ao-pcm-file", output.to_str().unwrap())?;
            init.set_option("ao-pcm-waveheader", "no")?;
            init.set_option("audio-format", "s16")?;
            init.set_option("volume-max", "1000")?;
            Ok(())
        }).unwrap();
        let graph = eq::chain(Settings { enabled: true, preamp: 12., bands: [12.; 10] }, 6.).unwrap();
        mpv.set_property("volume", volume_setting(1., 6., 1.)).unwrap();
        mpv.command("af", &["pre", &format!("@eq:{graph}")]).unwrap();
        mpv.command("loadfile", &[source.to_str().unwrap(), "replace"]).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match mpv.wait_event(0.02) {
                Some(Ok(Event::EndFile(mpv_end_file_reason::Eof))) => break,
                Some(Err(error)) => panic!("PCM capture failed: {error}"),
                _ => {}
            }
            assert!(Instant::now() < deadline, "PCM capture did not finish");
        }
        drop(mpv);
        let bytes = std::fs::read(output).unwrap();
        let peak = bytes.chunks_exact(2).map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs()).max().unwrap();
        assert!((30_500..=31_500).contains(&peak), "expected a peak near 95%, got {peak}");
    }

    #[test]
    fn a_raised_band_reaches_mpv_and_a_flat_curve_clears_it() {
        let path = std::env::temp_dir().join("home music eq.wav");
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        let _ = wait_until(&mut player, |state| state.playing && state.duration_s > 0.4);
        player.set_eq_enabled(true);
        player.set_band(5, 6.0);
        let filtered = player.audio_filter();
        assert!(
            filtered.contains("equalizer") && filtered.contains("g=6"),
            "{filtered}"
        );
        player.reset_eq();
        let cleared = player.audio_filter();
        assert!(cleared.is_empty() || !cleared.contains("g=6"), "{cleared}");
        player.stop();
    }

    #[test]
    fn local_file_with_spaces_seeks_with_mpv() {
        let path = std::env::temp_dir().join("home music tone.wav");
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        assert_plays_and_seeks(&mut player);
    }

    #[test]
    fn http_url_seeks_with_mpv() {
        let url = serve_wav(tone_wav(2.0));
        let mut player = open_null();
        player.load(&url).unwrap();
        assert_plays_and_seeks(&mut player);
    }

    #[test]
    fn hi_res_requires_wide_lossless_audio_at_high_source_rate() {
        assert!(high_resolution("flac", Some(96_000), || "s32".into()));
        assert!(high_resolution("alac", Some(88_200), || "s32p".into()));
        assert!(high_resolution("pcm_s24le", Some(192_000), String::new));
        assert!(!high_resolution("flac", Some(96_000), || "s16".into()));
        assert!(!high_resolution("flac", Some(96_000), String::new));
        assert!(!high_resolution("flac", Some(48_000), || "s32".into()));
        assert!(!high_resolution("mp3", Some(96_000), || "s32".into()));
        assert!(!high_resolution("pcm_s24le", None, String::new));
    }

    #[test]
    fn library_formats_report_duration() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata");
        for name in ["tone.mp3", "tone.opus", "tone.m4a"] {
            let path = root.join(name);
            let mut player = open_null();
            player
                .load(&path.to_string_lossy())
                .unwrap_or_else(|err| panic!("{name}: {err}"));
            let state = wait_until(&mut player, |state| state.duration_s > 1.0 && state.playing);
            let info = player.stream_details();
            let expected = match name { "tone.mp3" => "mp3", "tone.opus" => "opus", _ => "aac" };
            assert!(info.codec.starts_with(expected), "{name}: {}", info.codec);
            assert!(!info.high_resolution);
            assert!(
                state.duration_s < 2.2,
                "{name} duration {}",
                state.duration_s
            );
            player.seek_ratio(0.5);
            let half = state.duration_s * 0.5;
            wait_until(&mut player, |state| (state.position_s - half).abs() < 0.4);
        }
    }

    #[test]
    #[ignore = "needs desktop/config.toml and a running Navidrome"]
    fn streams_one_navidrome_track() {
        let config = crate::navidrome::ServerConfig::load();
        let track = crate::navidrome::first_track(&config).unwrap_or_else(|err| panic!("{err}"));
        assert!(!track.title.is_empty(), "empty title");
        assert!(
            !track.stream_url.contains(&config.password),
            "stream url contains the password"
        );
        let mut player = open_null();
        player
            .load(&track.stream_url)
            .unwrap_or_else(|err| panic!("{err}"));
        let state = wait_until(&mut player, |state| {
            state.duration_s > 1.0 && state.position_s > 0.1 && state.playing
        });
        assert!(state.position_s < state.duration_s);
        eprintln!("playing: {} — {}", track.artist, track.title);
        let mut cover = crate::navidrome::cover_art(&config, &track.id)
            .map(|bytes| (track.artist.clone(), track.title.clone(), bytes.len()));
        if cover.is_none() {
            for _ in 0..5 {
                let candidate =
                    crate::navidrome::first_track(&config).unwrap_or_else(|err| panic!("{err}"));
                if let Some(bytes) = crate::navidrome::cover_art(&config, &candidate.id) {
                    cover = Some((candidate.artist, candidate.title, bytes.len()));
                    break;
                }
            }
        }
        let (artist, title, len) = cover.expect("no cover in the sampled tracks");
        eprintln!("cover: {artist} — {title} ({len} bytes)");
    }

    #[test]
    #[ignore = "needs desktop/config.toml and a running Navidrome"]
    fn streams_the_first_queued_track() {
        let config = crate::navidrome::ServerConfig::load();
        let library = crate::navidrome::load_queue(&config).unwrap_or_else(|err| panic!("{err}"));
        assert!(library.tracks.len() >= 2, "count {}", library.tracks.len());
        let total: u64 = library
            .tracks
            .iter()
            .map(|track| u64::from(track.duration_s))
            .sum();
        eprintln!(
            "queue: {} ({} tracks, {total}s)",
            library.name,
            library.tracks.len()
        );
        let url = crate::navidrome::stream_url(&config, &library.tracks[0].id);
        assert!(
            !url.contains(&config.password),
            "stream url contains the password"
        );
        let mut player = open_null();
        player.load(&url).unwrap_or_else(|err| {
            let safe = if err.contains("http") || err.contains(&config.password) {
                "Не удалось открыть поток".to_string()
            } else {
                err
            };
            panic!("{safe}");
        });
        let state = wait_until(&mut player, |state| {
            state.duration_s > 1.0 && state.position_s > 0.1 && state.playing
        });
        assert!(state.position_s < state.duration_s);
    }

    #[test]
    fn audition_eof_never_advances_the_queue_or_resumes_the_paused_deck() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata/tone.mp3");
        let mut player = open_null();
        player.load(path.to_str().unwrap()).unwrap();
        wait_until(&mut player, |s| s.position_s > 0.05);
        let sample = tempfile::Builder::new().suffix(".wav").tempfile().unwrap();
        std::fs::write(sample.path(), tone_wav(0.3)).unwrap();
        player.audition(sample.path().to_str().unwrap(), "").unwrap();
        let paused = player.snapshot();
        assert_eq!(paused.phase, PlaybackPhase::Paused);
        let deadline = Instant::now() + Duration::from_secs(4);
        while player.poll_audition().unwrap() {
            assert!(!player.take_natural_end());
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(player.snapshot().phase, PlaybackPhase::Paused);
        assert!((player.snapshot().position_s - paused.position_s).abs() < 0.1);
        assert!(!player.take_failed_media());
        player.audition(sample.path().to_str().unwrap(), "").unwrap();
        player.set_paused(false);
        assert!(!player.poll_audition().unwrap());
        wait_until(&mut player, |s| s.playing && s.position_s > paused.position_s);
    }

    #[test]
    fn natural_end_is_reported_once() {
        let path = std::env::temp_dir().join("home music end.wav");
        std::fs::write(&path, tone_wav(0.4)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        let start = Instant::now();
        let mut saw = false;
        while start.elapsed() < Duration::from_secs(4) {
            if player.take_natural_end() {
                saw = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(saw, "eof was not reported");
        assert!(!player.take_natural_end());
        std::thread::sleep(Duration::from_millis(200));
        assert!(!player.take_natural_end());
    }

    #[test]
    fn stop_is_not_a_natural_end() {
        let path = std::env::temp_dir().join("home music stop.wav");
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        wait_until(&mut player, |state| state.playing && state.position_s > 0.05);
        player.stop();
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(800) {
            assert!(
                !player.take_natural_end(),
                "stop was treated as the end of the file"
            );
            std::thread::sleep(Duration::from_millis(40));
        }
    }

    #[test]
    fn play_without_a_file_does_nothing() {
        let mut player = open_null();
        player.toggle();
        let state = player.snapshot();
        assert!(!state.playing);
        assert_eq!(state.position_s, 0.0);
    }

    #[test]
    fn failed_media_signals_once_and_recovers() {
        let root = std::env::temp_dir();
        let missing = root.join(format!(
            "home-music-missing-{}-private-token.wav",
            std::process::id()
        ));
        let mut player = open_null();
        player.load(&missing.to_string_lossy()).unwrap();
        assert_eq!(player.snapshot().phase, PlaybackPhase::Loading);
        let failed = wait_until(&mut player, |state| state.phase == PlaybackPhase::Error);
        assert!(!failed.playing);
        assert!(!failed.seekable);
        assert_eq!(failed.duration_s, 0.0);
        assert!(!player.take_natural_end());
        assert_eq!(player.notice(), Some("Не удалось загрузить файл или поток"));
        assert!(player.take_failed_media());
        assert!(!player.take_failed_media());

        let path = root.join(format!("home-music-recovery-{}.wav", std::process::id()));
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        player.load(&path.to_string_lossy()).unwrap();
        let recovered = wait_until(&mut player, |state| state.phase == PlaybackPhase::Playing);
        assert!(recovered.seekable);
        assert!(recovered.duration_s > 1.0);
        assert!(player.notice().is_none());
        player.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_media_never_skips_after_pause_stop_or_replacement() {
        let root = std::env::temp_dir();
        let missing = root.join(format!("hm-cancel-failed-{}.wav", std::process::id()));
        let missing = missing.to_string_lossy();
        let mut player = open_null();
        player.load_cookie_at(&missing, "", 0.0, true).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Error);
        assert!(!player.take_failed_media());

        player.load(&missing).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Error);
        player.stop();
        assert!(!player.take_failed_media());

        let path = root.join(format!("hm-replace-failed-{}.wav", std::process::id()));
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        player.load(&missing).unwrap();
        player.load(&path.to_string_lossy()).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        assert!(!player.take_failed_media());
        assert!(player.notice().is_none());
        player.fail_to_open("Нет адреса потока");
        assert!(!player.take_natural_end());
        assert_eq!(player.snapshot().phase, PlaybackPhase::Error);
        assert_eq!(player.notice(), Some("Нет адреса потока"));
        assert!(!player.take_failed_media());
        player.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_media_with_native_preload_leaves_the_successor_to_the_queue() {
        let root = std::env::temp_dir();
        let missing = root.join(format!("hm-bad-before-preload-{}.wav", std::process::id()));
        let next = root.join(format!("hm-native-after-bad-{}.wav", std::process::id()));
        std::fs::write(&next, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.load(&missing.to_string_lossy()).unwrap();
        player.prepare_next(&next.to_string_lossy(), "", "native", true).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Error);
        assert!(player.take_failed_media());
        assert!(player.take_promoted().is_none());
        player.load(&next.to_string_lossy()).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        assert!(!player.take_failed_media());
        player.stop();
        std::fs::remove_file(next).unwrap();
    }

    #[test]
    fn failed_media_in_native_successor_keeps_both_notifications() {
        let root = std::env::temp_dir();
        let path = root.join(format!("hm-before-failed-{}.wav", std::process::id()));
        let missing = root.join(format!("hm-preload-failed-{}.wav", std::process::id()));
        std::fs::write(&path, tone_wav(0.6)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Playing);
        player.prepare_next(&missing.to_string_lossy(), "", "bad-next", true).unwrap();
        wait_until(&mut player, |s| s.phase == PlaybackPhase::Error);
        assert_eq!(player.take_promoted().as_deref(), Some("bad-next"));
        assert!(player.take_failed_media());
        assert!(!player.take_failed_media());
        player.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn malformed_http_media_does_not_expose_url_or_cookie() {
        let url = format!("{}?token=private-token", serve_wav(b"not audio".to_vec()));
        let mut player = open_null();
        player.load_cookie(&url, "private-session").unwrap();
        wait_until(&mut player, |state| state.phase == PlaybackPhase::Error);
        assert_eq!(player.notice(), Some("Не удалось распознать формат файла"));
        assert!(!player.take_natural_end());
        assert!(player.take_failed_media());
    }

    #[test]
    fn failed_media_full_stream_503_is_not_an_eof() {
        let url = format!(
            "{}?ref=dz%3A370418141&full=1",
            serve_response(
                br#"{"detail":"Full recording unavailable"}"#.to_vec(),
                "503 Service Unavailable",
            )
        );
        let mut player = open_null();
        player.load_cookie(&url, "private-session").unwrap();
        assert!(player.snapshot().resolving_source);
        let failed = wait_until(&mut player, |state| state.phase == PlaybackPhase::Error);
        assert!(!failed.resolving_source);
        assert!(!failed.playing);
        assert!(!failed.seekable);
        assert_eq!(failed.duration_s, 0.0);
        assert_eq!(failed.position_s, 0.0);
        assert_eq!(player.notice(), Some("Не удалось загрузить файл или поток"));
        assert!(player.take_failed_media());
        for _ in 0..5 {
            assert!(!player.take_natural_end(), "unavailable audio counted as EOF");
            assert!(!player.take_failed_media());
            assert_eq!(player.snapshot().phase, PlaybackPhase::Error);
            std::thread::sleep(Duration::from_millis(30));
        }
    }

    #[test]
    fn replacing_playback_clears_old_timing_and_honors_pause_during_load() {
        let path = std::env::temp_dir().join(format!(
            "home-music-replacement-{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, tone_wav(2.0)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        wait_until(&mut player, |state| state.position_s > 0.05);
        player.load(&path.to_string_lossy()).unwrap();
        let loading = player.snapshot();
        assert_eq!(loading.phase, PlaybackPhase::Loading);
        assert!(!loading.resolving_source);
        assert!(player.stream_details().codec.is_empty());
        assert!(player.stream_details().bitrate_kbps.is_none());
        assert_eq!(loading.position_s, 0.0);
        assert_eq!(loading.duration_s, 0.0);
        assert!(!loading.seekable);
        assert!(!player.is_idle());
        player.toggle();
        let paused = wait_until(&mut player, |state| state.phase == PlaybackPhase::Paused);
        assert!(!paused.playing);
        assert!(paused.duration_s > 1.0);
        assert!(!player.take_natural_end());
        player.set_paused(false);
        wait_until(&mut player, |state| state.phase == PlaybackPhase::Playing);
        player.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn stop_before_draining_a_finished_load_never_advances() {
        let path = std::env::temp_dir().join(format!(
            "home-music-stop-pending-{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, tone_wav(0.1)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        std::thread::sleep(Duration::from_millis(500));
        player.stop();
        assert!(!player.take_natural_end());
        let stopped = player.snapshot();
        assert_eq!(stopped.phase, PlaybackPhase::Stopped);
        assert!(!stopped.seekable);
        assert!(!stopped.playing);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn active_playback_does_not_require_a_duration_and_pause_beats_cache_wait() {
        assert_eq!(active_phase(false, false), PlaybackPhase::Playing);
        assert_eq!(active_phase(false, true), PlaybackPhase::Buffering);
        assert_eq!(active_phase(true, true), PlaybackPhase::Paused);
        assert_eq!(active_phase(true, false), PlaybackPhase::Paused);
    }

    #[test]
    fn replacing_a_finished_file_discards_its_pending_natural_end() {
        let path = std::env::temp_dir().join(format!(
            "home-music-replace-ended-{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, tone_wav(0.5)).unwrap();
        let mut player = open_null();
        player.load(&path.to_string_lossy()).unwrap();
        wait_until(&mut player, |state| state.phase == PlaybackPhase::Playing);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !flag(player.mpv.as_ref().unwrap(), "idle-active").unwrap_or(false) {
            assert!(Instant::now() < deadline, "file did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        // EOF is now pending, but an explicit replacement must win over it.
        player.load(&path.to_string_lossy()).unwrap();
        player.set_paused(true);
        wait_until(&mut player, |state| state.phase == PlaybackPhase::Paused);
        assert!(!player.take_natural_end());
        player.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn paused_restore_beyond_end_never_advances_the_queue() {
        let path = std::env::temp_dir().join(format!(
            "home-music-resume-ended-{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, tone_wav(0.25)).unwrap();
        let mut player = open_null();
        player.load_cookie_at(&path.to_string_lossy(), "", 10.0, true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            assert!(!player.take_natural_end(), "paused restore advanced queue");
            let state = player.snapshot();
            assert!(!state.playing, "{state:?}");
            if state.phase != PlaybackPhase::Loading {
                break;
            }
            assert!(Instant::now() < deadline, "restore never completed");
            std::thread::sleep(Duration::from_millis(10));
        }
        player.stop();
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn restoring_at_position_is_paused_before_open_and_normal_load_resets_start() {
        let path = std::env::temp_dir().join(format!(
            "home-music-resume-{}.wav",
            std::process::id()
        ));
        std::fs::write(&path, tone_wav(4.0)).unwrap();
        let mut player = open_null();
        player.load_cookie_at(&path.to_string_lossy(), "", 1.5, true).unwrap();
        let loading = player.snapshot();
        assert_eq!(loading.phase, PlaybackPhase::Loading);
        assert!(!loading.playing);
        assert_eq!(flag(player.mpv.as_ref().unwrap(), "pause"), Some(true));
        assert_eq!(loading.duration_s, 0.0);
        let deadline = Instant::now() + Duration::from_secs(5);
        let restored = loop {
            assert!(!player.take_natural_end());
            let state = player.snapshot();
            assert!(!state.playing, "restore briefly played: {state:?}");
            if state.phase == PlaybackPhase::Paused && state.position_s > 1.0 {
                break state;
            }
            assert!(Instant::now() < deadline, "restore did not open: {state:?}");
            std::thread::sleep(Duration::from_millis(10));
        };
        assert!((restored.position_s - 1.5).abs() < 0.15, "{restored:?}");
        std::thread::sleep(Duration::from_millis(200));
        assert!((player.snapshot().position_s - restored.position_s).abs() < 0.01);
        player.load(&path.to_string_lossy()).unwrap();
        let started = wait_until(&mut player, |state| state.phase == PlaybackPhase::Playing);
        assert!(started.position_s < 0.5, "{started:?}");
        assert_eq!(flag(player.mpv.as_ref().unwrap(), "pause"), Some(false));
        player.stop();
        std::fs::remove_file(path).unwrap();
    }

    fn serve_wav(body: Vec<u8>) -> String {
        serve_response(body, "200 OK")
    }

    fn serve_response(body: Vec<u8>, response_status: &'static str) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(8);
            while Instant::now() < deadline {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let mut buf = [0u8; 4096];
                        let n = stream.read(&mut buf).unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let mut start = 0usize;
                        let mut end = body.len();
                        let mut partial = false;
                        if let Some(line) = req.lines().find(|line| {
                            response_status == "200 OK"
                                && line.to_ascii_lowercase().starts_with("range:")
                        })
                        {
                            if let Some(spec) = line.split('=').nth(1) {
                                if let Some((left, right)) = spec.trim().split_once('-') {
                                    if let Ok(value) = left.trim().parse::<usize>() {
                                        start = value.min(body.len());
                                        partial = true;
                                    }
                                    if let Ok(value) = right.trim().parse::<usize>() {
                                        end = (value + 1).min(body.len());
                                    }
                                }
                            }
                        }
                        if start > end {
                            start = end;
                        }
                        let chunk = &body[start..end];
                        let status = if partial {
                            "206 Partial Content"
                        } else {
                            response_status
                        };
                        let range_header = if partial {
                            format!(
                                "Content-Range: bytes {}-{}/{}\r\n",
                                start,
                                end.saturating_sub(1),
                                body.len()
                            )
                        } else {
                            String::new()
                        };
                        let header = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{range_header}Connection: close\r\n\r\n",
                            chunk.len()
                        );
                        let _ = stream.write_all(header.as_bytes());
                        let _ = stream.write_all(chunk);
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(15));
                    }
                    Err(_) => break,
                }
            }
        });
        format!("http://{addr}/tone.wav")
    }
}
