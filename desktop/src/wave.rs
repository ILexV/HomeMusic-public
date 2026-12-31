//! The seek bar uses the same native decoders as playback, on a silent background player.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use libmpv2::{events::Event, mpv_end_file_reason, Mpv};
use tempfile::NamedTempFile;

use crate::media_cache::{Cache, Entry};

#[path = "wave_parts.rs"]
mod parts;

const BARS: usize = 4096;
// About 21 ms at 48 kHz. Avoid emitting four text records per decoder frame.
const CHUNK: usize = 1024;
const CACHE_SIZE: usize = 128;
const WAVE_AGE: Duration = Duration::from_secs(30 * 24 * 3600);
const WAVES_PER_BUCKET: usize = 25; // 32 MiB including one spectral byte per bar.
const ANALYSIS_TIMEOUT: Duration = Duration::from_secs(180);
// Bound scratch disk usage. Never present a prefix as the complete track.
const MAX_DOWNLOAD: u64 = 1024 * 1024 * 1024;

pub enum Update {
    Cleared,
    Loading,
    Ready(Arc<Envelope>),
    Unavailable,
}

#[derive(Debug, PartialEq)]
pub(crate) struct Envelope {
    pub levels: Vec<f32>,
    pub color: Vec<u8>,
    parts: Vec<parts::Part>,
}

impl Envelope {
    fn new(levels: Vec<f32>, color: Vec<u8>) -> Self {
        let parts = parts::estimate(&levels, &color);
        Self { levels, color, parts }
    }
}

pub(crate) fn show_parts(ui: &crate::AppWindow, update: &Update) {
    use slint::{ComponentHandle, Model, ModelRc, VecModel};
    let wave = ui.global::<crate::SignalWave>();
    let rows = match update {
        Update::Ready(data) if !data.parts.is_empty() => {
            ModelRc::new(VecModel::from(data.parts.iter().map(|part| crate::WavePart {
                start: part.start, end: part.end, label: part.name.into(),
            }).collect::<Vec<_>>()))
        }
        _ => ModelRc::default(),
    };
    wave.set_parts(rows);
    // A preloaded track can replace a visible wave with no Loading step.
    if matches!(update, Update::Loading | Update::Cleared) || ui.get_wave().row_count() > 0 {
        wave.set_buffer_end(0.);
        wave.set_loop_start(0.);
        wave.set_loop_end(0.);
        wave.set_marks(ModelRc::default());
        wave.invoke_refresh_marks();
    }
}

pub(crate) struct Decoded {
    wave: Option<Arc<Envelope>>,
    pub measurement: Option<Arc<crate::player::analysis::Measurement>>,
}

// WaveHub and the loudness worker live in the same account and share the decode,
// not the lifetime of a request. A cancelled producer wakes any still-live waiter.
#[derive(Default)]
pub(crate) struct Decoder {
    state: Mutex<Work>,
    changed: Condvar,
}

#[derive(Default)]
struct Work {
    running: Vec<Arc<Key>>,
    recent: VecDeque<(Arc<Key>, Arc<Decoded>)>,
}

impl Decoder {
    pub(crate) fn get(&self, target: &str, cookie: &str, selected: Option<&str>,
                      active: impl Fn() -> bool) -> Option<Arc<Decoded>> {
        let key = if !remote(target) {
            Key::File(target.into(), file_stamp(target), None)
        } else if cookie.is_empty() {
            let url = url::Url::parse(target).ok()?;
            match url.query_pairs().find(|(k, _)| k == "id") {
                Some((_, id)) if url.path().ends_with("/rest/stream.view") => Key::Library(id.into_owned()),
                _ => return analyze(target, cookie, active).map(Arc::new),
            }
        } else {
            Key::Remote(target.into(), selected.map(str::to_owned))
        };
        let mut work = self.state.lock().unwrap();
        loop {
            if !active() { return None; }
            if let Some((_, result)) = work.recent.iter().find(|(k, _)| **k == key) {
                return Some(result.clone());
            }
            if !work.running.iter().any(|k| **k == key) { break; }
            work = self.changed.wait_timeout(work, Duration::from_millis(50)).unwrap().0;
        }
        let key = Arc::new(key);
        work.running.push(key.clone());
        drop(work);
        let result = analyze(target, cookie, active).map(Arc::new);
        let mut work = self.state.lock().unwrap();
        work.running.retain(|k| !Arc::ptr_eq(k, &key));
        if let Some(data) = &result {
            if work.recent.len() == 8 { work.recent.pop_front(); }
            work.recent.push_back((key, data.clone()));
        }
        self.changed.notify_all();
        result
    }
}

// Navidrome signs each new URL; Hub URLs include the full/preview policy but
// not the selected recording. Both caches distinguish those choices.
#[derive(PartialEq, Eq)]
enum Key {
    Library(String),
    Remote(String, Option<String>),
    File(String, Option<(u64, SystemTime)>, Option<String>),
}

fn file_stamp(target: &str) -> Option<(u64, SystemTime)> {
    let metadata = std::fs::metadata(target).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

impl Key {
    fn disk_entry(&self, cache: &Cache, authenticated: bool) -> Option<Entry> {
        match self {
            Self::Library(id) => cache.entry("wave", &[b"nd", id.as_bytes()]),
            Self::Remote(target, selected) if authenticated => {
                // listen_url's query is just the encoded reference and optional full=1.
                let (_, query) = target.split_once('?')?;
                cache.entry("wave", &[b"hub", query.as_bytes(), selected.as_deref().unwrap_or("").as_bytes()])
            }
            Self::File(path, Some((size, changed)), selected) => {
                let nanos = changed.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_nanos();
                cache.entry("wave", &[b"file", path.as_bytes(), &size.to_le_bytes(), &nanos.to_le_bytes(),
                    selected.as_deref().unwrap_or("").as_bytes()])
            }
            // Neither an arbitrary stream nor an unstatable file has a stable identity.
            _ => None,
        }
    }
}

pub struct Source {
    key: Key,
    target: String,
    cookie: String,
}

impl Source {
    pub fn new(item: &crate::queue::Item, target: String, cookie: String, selected: Option<&str>) -> Self {
        let key = if !remote(&target) {
            Key::File(target.clone(), file_stamp(&target), selected.map(str::to_owned))
        } else if cookie.is_empty() && !item.id.is_empty() {
            Key::Library(item.id.clone())
        } else {
            Key::Remote(target.clone(), selected.map(str::to_owned))
        };
        Self { key, target, cookie }
    }
}

struct Job {
    key: Key,
    input: Option<(String, String)>,
    // Only the slot owns a strong reference. Moving next to current keeps the worker alive.
    lifetime: Arc<()>,
}

impl Job {
    fn new(source: Source) -> Self {
        Self { key: source.key, input: Some((source.target, source.cookie)), lifetime: Arc::default() }
    }
}

#[derive(Default)]
struct State {
    current: Option<Job>,
    next: Option<Job>,
    workers: usize,
    cache: VecDeque<(Key, Arc<Envelope>)>,
    pending: Option<Update>,
}

#[derive(Default)]
pub struct WaveHub {
    state: Mutex<State>,
    cache: Cache,
    decoder: Arc<Decoder>,
}

impl WaveHub {
    pub fn new(cache: Cache, decoder: Arc<Decoder>) -> Arc<Self> {
        Arc::new(Self { state: Mutex::default(), cache, decoder })
    }

    #[cfg(test)]
    fn with_cache(cache: Cache) -> Arc<Self> {
        Self::new(cache, Arc::default())
    }

    #[cfg(test)]
    fn shared() -> Arc<Self> { Arc::default() }

    /// A prepared wave belongs to the very first frame of the new track.
    pub fn load(self: &Arc<Self>, source: Option<Source>) -> Update {
        let mut state = self.state.lock().unwrap();
        state.pending = None;
        let next = state.next.take();
        let Some(source) = source else {
            state.current = None;
            return Update::Cleared;
        };
        if state.current.as_ref().is_some_and(|job| job.key == source.key) {
            return Update::Loading;
        }
        state.current = None;
        if let Some((_, peaks)) = state.cache.iter().find(|(key, _)| *key == source.key) {
            return Update::Ready(peaks.clone());
        }
        // Promote an in-flight analysis instead of downloading the track twice.
        state.current = Some(next.filter(|job| job.key == source.key).unwrap_or_else(|| Job::new(source)));
        self.start(&mut state);
        Update::Loading
    }

    pub fn prepare(self: &Arc<Self>, source: Option<Source>) {
        let mut state = self.state.lock().unwrap();
        let Some(source) = source else {
            state.next = None;
            return;
        };
        if state.next.as_ref().is_some_and(|job| job.key == source.key) { return; }
        state.next = None;
        if state.current.as_ref().is_some_and(|job| job.key == source.key)
            || state.cache.iter().any(|(key, _)| *key == source.key) { return; }
        state.next = Some(Job::new(source));
        self.start(&mut state);
    }

    // Never compete with the current wave for bandwidth. Allow one cancelled
    // HTTP read to drain without blocking a new selection, even on rapid skips.
    fn start(self: &Arc<Self>, state: &mut State) {
        if state.workers >= 2 { return; }
        let Some(job) = state.current.as_mut().or(state.next.as_mut()) else { return; };
        let Some((target, cookie)) = job.input.take() else { return; };
        let entry = job.key.disk_entry(&self.cache, !cookie.is_empty());
        let stamp = match &job.key { Key::File(_, stamp, _) => *stamp, _ => None };
        let selected = match &job.key { Key::Remote(_, selected) => selected.clone(), _ => None };
        let lifetime = Arc::downgrade(&job.lifetime);
        state.workers += 1;
        let hub = self.clone();
        std::thread::spawn(move || {
            let active = || lifetime.strong_count() != 0;
            let result = load_or_analyze(&hub.decoder, entry, stamp, &target, &cookie, selected.as_deref(), active);
            let mut state = hub.state.lock().unwrap();
            state.workers -= 1;
            if active() {
                let job = if state.current.is_some() {
                    state.pending = Some(result.clone().map_or(Update::Unavailable, Update::Ready));
                    state.current.take()
                } else {
                    state.next.take()
                };
                if let (Some(job), Some(peaks)) = (job, result) {
                    if state.cache.len() == CACHE_SIZE { state.cache.pop_front(); }
                    state.cache.push_back((job.key, peaks));
                }
            }
            hub.start(&mut state);
        });
    }

    pub fn poll(&self) -> Option<Update> {
        self.state.lock().unwrap().pending.take()
    }
}

fn read_wave(entry: &Entry) -> Option<Envelope> {
    let bytes = entry.read(BARS * 5, WAVE_AGE)?;
    if bytes.len() != BARS * 5 { return None; }
    let (rms, color) = bytes.split_at(BARS * 4);
    let mut levels = Vec::with_capacity(BARS);
    for chunk in rms.chunks_exact(4) {
        let peak = f32::from_le_bytes(chunk.try_into().ok()?);
        if !(0.0..=1.0).contains(&peak) { return None; }
        levels.push(peak);
    }
    levels.contains(&1.0).then(|| Envelope::new(levels, color.into()))
}

fn load_or_analyze(
    decoder: &Decoder, entry: Option<Entry>, stamp: Option<(u64, SystemTime)>, target: &str, cookie: &str,
    selected: Option<&str>, active: impl Fn() -> bool,
) -> Option<Arc<Envelope>> {
    if !active() { return None; }
    let unchanged = || stamp.is_none() || file_stamp(target) == stamp;
    if let Some(peaks) = entry.as_ref().and_then(read_wave) {
        return unchanged().then(|| Arc::new(peaks));
    }
    let peaks = decoder.get(target, cookie, selected, &active)?.wave.clone()?;
    if !active() || !unchanged() { return None; }
    if let Some(entry) = entry {
        let mut bytes = [0; BARS * 4];
        for (out, peak) in bytes.chunks_exact_mut(4).zip(&peaks.levels) {
            out.copy_from_slice(&peak.to_le_bytes());
        }
        let _ = entry.write(&[&bytes, &peaks.color], WAVES_PER_BUCKET);
    }
    Some(peaks)
}

fn remote(target: &str) -> bool {
    target.starts_with("http://") || target.starts_with("https://")
}

fn analyze(target: &str, cookie: &str, current: impl Fn() -> bool) -> Option<Decoded> {
    let deadline = std::time::Instant::now() + ANALYSIS_TIMEOUT;
    let active = || current() && std::time::Instant::now() < deadline;
    if !active() { return None; }
    if remote(target) {
        let mut builder = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(if cookie.is_empty() { 20 } else { 120 }));
        if !cookie.is_empty() {
            // Hub streams are proxied, not redirected. Never forward their session to another host.
            builder = builder.redirects(0);
        }
        let agent = builder.build();
        let mut request = agent.get(target);
        if !cookie.is_empty() {
            request = request
                .set("Cookie", &format!("hm_session={cookie}"))
                // Reading the waveform is not another listen or an economy-import download.
                .set("X-HomeMusic-Prefetch", "1");
        }
        let response = request.call().ok()?;
        if response.status() != 200 { return None; }
        let expected = response.header("Content-Length").and_then(|value| value.parse::<u64>().ok());
        // Remote MP4/M4A can keep their sample tables after the audio. Spool the
        // whole response to a private seekable file, not a truncated RAM prefix.
        let mut audio = NamedTempFile::new().ok()?;
        copy_complete(response.into_reader(), &mut audio, expected, MAX_DOWNLOAD, &active)?;
        analyze_file(audio.path(), active)
    } else {
        analyze_file(Path::new(target), active)
    }
}

fn copy_complete(
    mut source: impl Read, mut output: impl Write, expected: Option<u64>, limit: u64,
    active: impl Fn() -> bool,
) -> Option<()> {
    if expected.is_some_and(|bytes| bytes > limit) { return None; }
    let mut received = 0u64;
    let mut buffer = [0u8; 64 * 1024];
    while active() {
        let count = source.read(&mut buffer).ok()?;
        if count == 0 {
            return (received > 0 && expected.is_none_or(|size| received == size)).then_some(());
        }
        received += count as u64;
        if received > expected.unwrap_or(limit) { return None; }
        output.write_all(&buffer[..count]).ok()?;
    }
    None
}

// libavfilter parses a graph and then parses each filter's options. Quote a
// literal at both levels, including Windows drive letters and user-directory names.
fn av_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn analyze_file(path: &Path, active: impl Fn() -> bool) -> Option<Decoded> {
    if !path.is_file() || !active() { return None; }
    let temp = || NamedTempFile::new().ok().map(|f| f.into_temp_path());
    let (levels, low, high, blocks) = (temp()?, temp()?, temp()?, temp()?);
    let quoted = |file: &Path| Some(av_quote(&av_quote(file.to_str()?)));
    let rms = |file: &Path| Some(format!(
        "astats=length=0:metadata=1:reset=1:measure_perchannel=none:measure_overall=RMS_level,ametadata=mode=print:key=lavfi.astats.Overall.RMS_level:file={}", quoted(file)?));
    // The side branches measure actual bass and treble energy, never the height
    // of the waveform. The original channels continue to the programme meter.
    let graph = format!(
        "asetnsamples=n={CHUNK}:p=0,asplit=3[l][h][main];[l]lowpass=f=220,{},anullsink;[h]highpass=f=3000,{},anullsink;[main]{},ametadata=mode=delete,ebur128=metadata=1:peak=true,astats=length=0:metadata=1:reset=1:measure_overall=Peak_level:measure_perchannel=none,ametadata=mode=print:file={}",
        rms(&low)?, rms(&high)?, rms(&levels)?, quoted(&blocks)?);
    // Pass the graph verbatim through mpv's filter-option parser.
    let filter = format!("lavfi=graph=%{}%{graph}:o=[threads=1]", graph.len());
    let mpv = Mpv::with_initializer(|init| {
        init.set_option("config", "no")?;
        init.set_option("load-scripts", "no")?;
        init.set_option("vid", "no")?;
        init.set_option("audio-display", "no")?;
        init.set_option("ytdl", "no")?;
        init.set_option("access-references", "no")?;
        init.set_option("msg-level", "all=no")?;
        init.set_option("ao", "null")?;
        init.set_option("ao-null-untimed", "yes")?;
        init.set_option("af", filter.as_str())?;
        Ok(())
    }).ok()?;
    mpv.command("loadfile", &[path.to_str()?, "replace"]).ok()?;
    let mut duration = None;
    loop {
        if !active() { return None; }
        match mpv.wait_event(0.025) {
            Some(Ok(Event::FileLoaded)) => {
                duration = mpv.get_property::<f64>("duration").ok().filter(|v| (0.4..=7200.).contains(v));
            }
            Some(Ok(Event::EndFile(mpv_end_file_reason::Eof))) => break,
            Some(Ok(Event::EndFile(_) | Event::Shutdown | Event::QueueOverflow)) | Some(Err(_)) => return None,
            _ => {}
        }
    }
    drop(mpv); // Flush the last filter frame and release its output file.
    let measurement = duration.and_then(|seconds| {
        let file = std::fs::File::open(&blocks).ok()?;
        crate::player::analysis::parse_blocks(BufReader::new(file), seconds).map(Arc::new)
    });
    let all = read_levels(&levels, &active)?;
    let levels = peaks_from_samples(&all, BARS);
    let wave = if levels.is_empty() { None } else {
        let bass = read_levels(&low, &active)?;
        let treble = read_levels(&high, &active)?;
        let color = spectrum(&all, &bass, &treble, BARS)?;
        Some(Arc::new(Envelope::new(levels, color)))
    };
    (wave.is_some() || measurement.is_some()).then_some(Decoded { wave, measurement })
}

fn spectrum(all: &[f32], low: &[f32], high: &[f32], bars: usize) -> Option<Vec<u8>> {
    let n = all.len();
    if n == 0 || low.len() != n || high.len() != n { return None; }
    Some((0..bars).map(|i| {
        let start = i * n / bars;
        let end = ((i + 1) * n / bars).max(start + 1);
        let energy = |slice: &[f32]| slice[start..end].iter().map(|v| v * v).sum::<f32>();
        let balance = (energy(high) - energy(low)) / energy(all).max(1e-10);
        (128. + 127. * balance.clamp(-1., 1.)).round() as u8
    }).collect())
}

fn read_levels(path: &Path, active: impl Fn() -> bool) -> Option<Vec<f32>> {
    let mut reader = BufReader::new(std::fs::File::open(path).ok()?);
    let mut line = String::new();
    let mut rms = Vec::new();
    while active() {
        line.clear();
        if reader.read_line(&mut line).ok()? == 0 {
            return Some(rms);
        }
        if let Some(db) = line.strip_prefix("lavfi.astats.Overall.RMS_level=") {
            let amplitude = 10f32.powf(db.trim_end().parse::<f32>().ok()? / 20.0);
            if !amplitude.is_finite() { return None; }
            rms.push(amplitude);
        }
    }
    None
}

/// RMS envelope at a fixed resolution, normalized once per track. Silence stays empty.
fn peaks_from_samples(samples: &[f32], bars: usize) -> Vec<f32> {
    if samples.is_empty() || bars == 0 {
        return Vec::new();
    }
    let mut out = vec![0.0f32; bars];
    let count = samples.len();
    for (bar, value) in out.iter_mut().enumerate() {
        let start = bar * count / bars;
        let end = ((bar + 1) * count / bars).max(start + 1).min(count);
        let energy = samples[start..end].iter().map(|sample| f64::from(*sample).powi(2)).sum::<f64>();
        *value = (energy / (end - start) as f64).sqrt() as f32;
    }
    let max = out.iter().copied().fold(0.0f32, f32::max);
    if max <= 0.0 {
        return Vec::new();
    }
    for value in &mut out {
        *value /= max;
    }
    out
}


#[cfg(test)]
mod tests {
    use super::*;

    fn peaks_from_bytes(bytes: Vec<u8>) -> Option<Vec<f32>> {
        let mut media = NamedTempFile::new().unwrap();
        media.write_all(&bytes).unwrap();
        Some(Arc::try_unwrap(analyze(media.path().to_str().unwrap(), "", || true)?.wave?).ok()?.levels)
    }

    fn local(path: &str) -> Source {
        Source::new(&crate::queue::Item::file(path, ""), path.into(), String::new(), None)
    }

    fn wait_for_analysis(waves: &WaveHub) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while waves.state.lock().unwrap().workers != 0 {
            assert!(std::time::Instant::now() < deadline, "analysis did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn opus_wave_reaches_the_rendered_seek_bar_in_each_layout() {
        use slint::{platform, ComponentHandle, PhysicalSize};
        use std::rc::Rc;

        let (ui, advance) = crate::tests::offscreen_player();
        let waves = WaveHub::shared();
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/tone.opus");
        waves.prepare(Some(local(path)));
        wait_for_analysis(&waves);
        assert!(waves.poll().is_none(), "preparation replaced the playing track");
        let Update::Ready(peaks) = waves.load(Some(local(path))) else { panic!("Opus not ready on selection") };
        assert_eq!(peaks.levels.len(), BARS);
        ui.set_track_title("Проверка шкалы".into());
        ui.set_track_artist("Исполнитель".into());
        let seek = Rc::new(std::cell::Cell::new(0.0));
        let requested = seek.clone();
        ui.on_seek(move |ratio| requested.set(ratio));
        for (mode, width, height) in [
            (crate::Mode::Mini, 560, 150),
            (crate::Mode::Mini, 600, 180),
            (crate::Mode::Medium, 540, 700),
            (crate::Mode::Large, 1200, 800),
        ] {
            ui.set_mode(mode);
            ui.window().set_size(PhysicalSize::new(width, height));
            use crate::player::{PlaybackPhase, PlaybackState};
            use platform::{PointerEventButton, WindowEvent};
            let playback = |phase| {
                crate::push_playback(&ui, &PlaybackState {
                    phase, playing: phase == PlaybackPhase::Playing, resolving_source: false,
                    seekable: true, position_s: 30.0, duration_s: 120.0, volume: 0.8,
                });
            };
            playback(PlaybackPhase::Playing);
            crate::show_wave(&ui, Update::Cleared);
            ui.window().take_snapshot().unwrap();
            // The initial volume change briefly displays a percentage. Let it
            // disappear before comparing the entire unplayed region across frames.
            advance(1000);
            ui.window().take_snapshot().unwrap();
            advance(500);
            let empty = ui.window().take_snapshot().unwrap();
            crate::show_wave(&ui, Update::Ready(peaks.clone()));
            ui.window().take_snapshot().unwrap();
            advance(75);
            let fading = ui.window().take_snapshot().unwrap();
            advance(500);
            let rendered = ui.window().take_snapshot().unwrap();
            // Isolate the unplayed columns from status text and transport icons.
            let playing = rendered.as_slice().iter().zip(empty.as_slice()).enumerate()
                .filter(|(_, (new, old))| new != old && [new.r, new.g, new.b] == [0x7a; 3])
                .map(|(i, _)| i as u32).collect::<Vec<_>>();
            assert!(playing.len() > 100, "no waveform visible in {mode:?}");
            assert!(playing.iter().any(|&i| {
                let i = i as usize;
                let pixel = fading.as_slice()[i];
                pixel != empty.as_slice()[i] && pixel != rendered.as_slice()[i]
            }), "wave appeared without a fade in {mode:?}");

            // Keep the same wave mounted through both changes. Compare the full
            // unplayed region, including gaps where enlarged bars would appear.
            let x = playing.iter().map(|i| i % width);
            let (left, right) = (x.clone().min().unwrap(), x.max().unwrap());
            let (top, bottom) = (playing[0] / width, playing.last().unwrap() / width);
            for phase in [PlaybackPhase::Paused, PlaybackPhase::Playing] {
                playback(phase);
                advance(500);
                let frame = ui.window().take_snapshot().unwrap();
                for y in top..=bottom {
                    let row = (y * width + left) as usize..=(y * width + right) as usize;
                    assert!(frame.as_slice()[row.clone()] == rendered.as_slice()[row],
                        "wave changed during {phase:?} in {mode:?} at y={y}, region {left}..{right} × {top}..{bottom}");
                }
            }

            // The middle of the unplayed 75% should seek to 62.5% of the track.
            let position = slint::LogicalPosition::new(((left + right) / 2) as f32, ((top + bottom) / 2) as f32);
            ui.window().dispatch_event(WindowEvent::PointerMoved { position });
            let hover = ui.window().take_snapshot().unwrap();
            let cursor = position.x as u32;
            let mut changed_above = 0;
            for y in top.saturating_sub(54)..top {
                for x in cursor.saturating_sub(65)..(cursor + 65).min(width) {
                    let i = (y * width + x) as usize;
                    if hover.as_slice()[i] != rendered.as_slice()[i] {
                        assert!(x.abs_diff(cursor) <= 32, "oversized time hint in {mode:?}");
                        changed_above += 1;
                    }
                }
            }
            assert!(changed_above > 100, "no time hint above the wave in {mode:?}");
            assert!(playing.iter().all(|&i| (i % width).abs_diff(cursor) <= 1
                || hover.as_slice()[i as usize] == rendered.as_slice()[i as usize]),
                "preview obscured the seek target in {mode:?}");
            let selection = Rc::new(std::cell::Cell::new((0., 0.)));
            let selected = selection.clone();
            ui.global::<crate::SignalWave>().on_select_range(move |a, b| selected.set((a, b)));
            let button = PointerEventButton::Right;
            let end = slint::LogicalPosition::new(position.x - 25., position.y);
            ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            ui.window().dispatch_event(WindowEvent::PointerMoved { position: end });
            ui.window().dispatch_event(WindowEvent::PointerReleased { position: end, button });
            let (a, b) = selection.get();
            assert!((a - 0.625).abs() < 0.02 && b < a, "no reverse A–B drag in {mode:?}: {a}..{b}");
            assert_eq!(seek.get(), 0., "selection must not seek in {mode:?}");
            let button = PointerEventButton::Left;
            seek.set(0.0);
            ui.window().dispatch_event(WindowEvent::PointerPressed { position, button });
            ui.window().dispatch_event(WindowEvent::PointerReleased { position, button });
            ui.window().dispatch_event(WindowEvent::PointerExited);
            assert!((seek.get() - 0.625).abs() < 0.02, "seek in {mode:?}: {}", seek.get());
            seek.set(0.);

            // On a two-second track a normal 200 ms sample spans 10% of the
            // bar. Measure the moving boundary using the same unplayed pixels.
            let boundary = || {
                let frame = ui.window().take_snapshot().unwrap();
                let first = playing.iter().copied().filter(|&i| {
                    let p = frame.as_slice()[i as usize];
                    [p.r, p.g, p.b] == [0x7a; 3]
                }).map(|i| i % width).min().unwrap();
                0.25 + 0.75 * (first - left) as f32 / (right - left) as f32
            };
            ui.set_duration(2.0);
            ui.set_position(0.5);
            advance(1);
            assert!((boundary() - 0.25).abs() < 0.02, "track switch in {mode:?}");
            ui.set_position(0.7);
            advance(1);
            advance(100);
            assert!((boundary() - 0.30).abs() < 0.02, "no intermediate frame in {mode:?}");
            ui.set_playing(false);
            advance(1);
            assert!((boundary() - 0.35).abs() < 0.02, "pause lagged in {mode:?}");
            ui.set_playing(true);
            advance(1);
            assert!((boundary() - 0.35).abs() < 0.02, "resume jumped in {mode:?}");
            ui.set_position(1.5);
            advance(1);
            assert!((boundary() - 0.75).abs() < 0.02, "seek lagged in {mode:?}");
            ui.set_position(0.5);
            advance(1);
            assert!((boundary() - 0.25).abs() < 0.02, "rewind lagged in {mode:?}");
        }
    }

    #[test]
    fn network_buffer_fills_gradually_and_drops_stale_progress_on_seek() {
        use slint::{ComponentHandle, PhysicalSize};
        let (ui, advance) = crate::tests::offscreen_player();
        ui.set_mode(crate::Mode::Mini);
        ui.window().set_size(PhysicalSize::new(600, 180));
        ui.set_duration(120.);
        ui.set_position(30.);
        ui.set_seek_enabled(true);
        ui.window().take_snapshot().unwrap();
        advance(1500);
        let empty = ui.window().take_snapshot().unwrap();
        let changed = || {
            let frame = ui.window().take_snapshot().unwrap();
            frame.as_slice().iter().zip(empty.as_slice()).filter(|(a, b)| a != b).count()
        };
        let wave = ui.global::<crate::SignalWave>();
        wave.set_buffer_end(110.);
        advance(1);
        changed();
        advance(200);
        let filling = changed();
        advance(200);
        let full = changed();
        assert!(filling > 0 && full > filling, "cached playback range must grow across frames");
        wave.set_buffer_end(0.);
        advance(1);
        assert_eq!(changed(), 0, "an invalidated cache must not appear seekable");
    }

    #[test]
    fn remote_analysis_requires_a_complete_response_within_budget() {
        let transfer = |expected, limit| {
            let mut data = Vec::new();
            copy_complete(b"abcd".as_slice(), &mut data, expected, limit, || true)?;
            Some(data)
        };
        assert_eq!(transfer(None, 4).unwrap(), b"abcd");
        assert_eq!(transfer(Some(4), 4).unwrap(), b"abcd");
        assert!(transfer(None, 3).is_none());     // chunked body over budget
        assert!(transfer(Some(4), 3).is_none());  // too large before first read
        assert!(transfer(Some(3), 4).is_none());  // advertised too little
        assert!(transfer(Some(5), 6).is_none());  // interrupted transfer
    }

    #[test]
    fn large_m4a_reads_the_sample_table_after_the_audio() {
        use std::io::{Seek, SeekFrom};
        let bytes = include_bytes!("../testdata/tone.m4a");
        // The fixture stores mdat before moov. Insert a valid sparse free atom
        // between them, without moving any audio samples or their chunk offsets.
        let table = bytes.windows(4).rposition(|tag| tag == b"moov").unwrap() - 4;
        let padding = 65 * 1024 * 1024u32;
        let mut media = NamedTempFile::new().unwrap();
        media.write_all(&bytes[..table]).unwrap();
        media.write_all(&padding.to_be_bytes()).unwrap();
        media.write_all(b"free").unwrap();
        media.seek(SeekFrom::Current(i64::from(padding - 8))).unwrap();
        media.write_all(&bytes[table..]).unwrap();
        let decoded = analyze(media.path().to_str().unwrap(), "", || true).expect("complete M4A");
        assert_eq!(decoded.wave.unwrap().levels.len(), BARS);
    }

    #[test]
    fn loud_half_is_taller_than_the_quiet_half() {
        let mut samples = vec![0.2f32; 96];
        for sample in &mut samples[..48] {
            *sample = 1.0;
        }
        let peaks = peaks_from_samples(&samples, BARS);
        assert_eq!(peaks.len(), BARS);
        assert!(peaks[0] > 0.9, "loud bar {}", peaks[0]);
        assert!(peaks[BARS - 1] < 0.4, "quiet bar {}", peaks[BARS - 1]);
        let loud: f32 = peaks[..BARS / 2].iter().sum();
        let quiet: f32 = peaks[BARS / 2..].iter().sum();
        assert!(loud > quiet * 2.0, "loud {loud} quiet {quiet}");
    }

    #[test]
    fn bass_and_treble_have_distinct_accents_and_share_the_programme_measurement() {
        let mut media = NamedTempFile::new().unwrap();
        let samples = (0..96_000).map(|i| {
            let frequency = if i < 48_000 { 85. } else { 8_000. };
            (12_000. * (std::f64::consts::TAU * frequency * i as f64 / 48_000.).sin()) as i16
        }).collect::<Vec<_>>();
        media.write_all(&wav_pcm16(&samples, 48_000)).unwrap();
        let path = media.path().to_str().unwrap();
        let decoder = Decoder::default();
        let decoded = decoder.get(path, "", None, || true).unwrap();
        let envelope = decoded.wave.as_ref().unwrap();
        assert!(envelope.color[BARS / 4] < 60 && envelope.color[3 * BARS / 4] > 200);
        assert!(decoded.measurement.is_some());
        let second = decoder.get(path, "", None, || true).unwrap();
        assert!(Arc::ptr_eq(&decoded, &second));
    }

    #[test]
    fn silence_leaves_the_bar_empty() {
        assert!(peaks_from_samples(&[], BARS).is_empty());
        assert!(peaks_from_samples(&[0.0, 0.0, 0.0], BARS).is_empty());
        assert!(peaks_from_bytes(br#"{"status":"failed"}"#.to_vec()).is_none());
    }

    #[test]
    fn a_wav_keeps_the_loud_half() {
        let mut samples = Vec::with_capacity(4800);
        samples.extend(std::iter::repeat(20_000i16).take(2400));
        samples.extend(std::iter::repeat(2_000i16).take(2400));
        let peaks = peaks_from_bytes(wav_pcm16(&samples, 48_000)).expect("wav");
        assert!(peaks[0] > peaks[peaks.len() - 1] * 2.0);
        let loud: f32 = peaks[..peaks.len() / 2].iter().sum();
        let quiet: f32 = peaks[peaks.len() / 2..].iter().sum();
        assert!(loud > quiet);
    }

    #[test]
    fn equal_peak_transients_do_not_flatten_different_energy_levels() {
        let mut samples = vec![3_000i16; 64 * CHUNK];
        samples[32 * CHUNK..].fill(12_000);
        for chunk in samples.chunks_mut(CHUNK) {
            chunk[0] = 30_000;
        }
        let envelope = peaks_from_bytes(wav_pcm16(&samples, 48_000)).expect("wav");
        let quiet = envelope[..envelope.len() / 2].iter().sum::<f32>();
        let loud = envelope[envelope.len() / 2..].iter().sum::<f32>();
        assert!(quiet < loud * 0.5, "equal peaks hid the quiet section: {quiet} / {loud}");
        assert!(quiet > 0.0);
    }

    #[test]
    fn empty_id3_metadata_does_not_hide_the_audio() {
        let mut samples = vec![16_000i16; 8192];
        samples[4096..].fill(2_000);
        let mut tagged = b"ID3\x04\x00\x00\x00\x00\x00\x00".to_vec();
        tagged.extend(wav_pcm16(&samples, 48_000));
        let envelope = peaks_from_bytes(tagged).expect("audio after an empty tag");
        assert!(envelope[0] > envelope[envelope.len() - 1] * 2.0);
    }

    fn accept_request(listener: &std::net::TcpListener) -> (std::net::TcpStream, String) {
        use std::time::Instant;
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut socket, _) = loop {
            match listener.accept() {
                Ok(connection) => break connection,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("wave request was not received: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut request = Vec::new();
        let mut byte = [0];
        while !request.ends_with(b"\r\n\r\n") && request.len() < 8192 {
            socket.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        (socket, String::from_utf8(request).unwrap().to_ascii_lowercase())
    }

    #[test]
    fn authenticated_stream_produces_a_wave_without_an_extra_listen() {
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut samples = vec![16_000i16; 8192];
        samples[4096..].fill(2_000);
        let audio = wav_pcm16(&samples, 48_000);
        let (started, accepted) = std::sync::mpsc::channel();
        let (resume, gate) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            let (mut socket, request) = accept_request(&listener);
            if !request.contains("\r\ncookie: hm_session=wave-test\r\n") {
                socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                return 0;
            }
            let listens = usize::from(!request.contains("\r\nx-homemusic-prefetch: 1\r\n"));
            started.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", audio.len()).unwrap();
            socket.write_all(&audio).unwrap();
            listens
        });
        let root = tempfile::tempdir().unwrap();
        let open = || WaveHub::with_cache(Cache::at(Some(root.path().into()), &crate::navidrome::ServerConfig::default()));
        let waves = open();
        let source = |selected| Source::new(&crate::queue::Item::file("", ""),
            format!("http://{address}/api/listen/stream?ref=dz:test"), "wave-test".into(), selected);
        waves.prepare(Some(source(None)));
        accepted.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(waves.load(Some(source(None))), Update::Loading));
        resume.send(()).unwrap();
        wait_for_analysis(&waves);
        let Some(Update::Ready(envelope)) = waves.poll() else { panic!("lost prepared download") };
        assert!(envelope.levels[0] > envelope.levels[BARS - 1] * 2.0);
        assert_eq!(server.join().unwrap(), 0, "analysis counted as playback");
        assert!(matches!(waves.load(Some(source(None))), Update::Ready(_)));
        drop(waves);
        let waves = open();
        let mut resumed = source(None);
        resumed.cookie = "new-session".into();
        waves.load(Some(resumed));
        wait_for_analysis(&waves);
        assert!(matches!(waves.poll(), Some(Update::Ready(p)) if p == envelope));
        let full = Source::new(&crate::queue::Item::file("", ""),
            format!("http://{address}/api/listen/stream?ref=dz:test&full=1"), "new-session".into(), None);
        waves.load(Some(full));
        wait_for_analysis(&waves);
        assert!(matches!(waves.poll(), Some(Update::Unavailable)));
        assert!(matches!(waves.load(Some(source(Some("file:other")))), Update::Loading));
        wait_for_analysis(&waves);
        assert!(matches!(waves.poll(), Some(Update::Unavailable)));
    }

    #[test]
    fn a_failed_load_does_not_leave_the_loading_message_forever() {
        let waves = WaveHub::shared();
        let mut media = NamedTempFile::new().unwrap();
        let path = media.path().to_str().unwrap().to_owned();
        assert!(matches!(waves.load(Some(local(&path))), Update::Loading));
        wait_for_analysis(&waves);
        assert!(matches!(waves.poll(), Some(Update::Unavailable)));
        media.write_all(include_bytes!("../testdata/tone.opus")).unwrap();
        assert!(matches!(waves.load(Some(local(&path))), Update::Loading));
        wait_for_analysis(&waves);
        assert!(matches!(waves.poll(), Some(Update::Ready(_))));
        media.as_file().set_len(0).unwrap();
        assert!(matches!(waves.load(Some(local(&path))), Update::Loading));
        assert!(matches!(waves.load(None), Update::Cleared));
        wait_for_analysis(&waves);
        assert!(waves.poll().is_none(), "a cancelled analysis updated an empty queue");
    }

    #[test]
    fn prepared_successor_never_overwrites_the_current_wave() {
        let waves = WaveHub::shared();
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/tone.opus");
        let mut media = NamedTempFile::new().unwrap();
        let mut samples = vec![1_000; CHUNK * 8];
        samples[CHUNK * 4..].fill(15_000);
        media.write_all(&wav_pcm16(&samples, 48_000)).unwrap();
        let next = media.path().to_str().unwrap();
        waves.load(Some(local(path)));
        waves.prepare(Some(local(next)));
        wait_for_analysis(&waves);
        let Some(Update::Ready(first)) = waves.poll() else { panic!("lost current wave") };
        let Update::Ready(second) = waves.load(Some(local(next))) else { panic!("not prepared") };
        assert!(first != second, "successor was published as the current track");
        assert!(second.levels[0] < second.levels[BARS - 1] * 0.1);
        assert!(waves.poll().is_none());
        let Update::Ready(replay) = waves.load(Some(local(path))) else { panic!("replay not cached") };
        assert_eq!(first, replay);
    }

    #[test]
    fn a_new_navidrome_signature_reuses_only_the_same_song() {
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let source = |id: &str, salt: &str| {
            let mut item = crate::queue::Item::file("", "");
            item.id = id.into();
            Source::new(&item, format!("http://{address}/rest/stream.view?s={salt}&id={id}"),
                String::new(), None)
        };
        let root = tempfile::tempdir().unwrap();
        let open = |user: &str| WaveHub::with_cache(Cache::at(Some(root.path().into()),
            &crate::navidrome::ServerConfig { user: user.into(), ..Default::default() }));
        let waves = open("first");
        waves.prepare(Some(source("one", "a")));
        let (mut socket, _) = accept_request(&listener);
        let audio = include_bytes!("../testdata/tone.opus");
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", audio.len()).unwrap();
        socket.write_all(audio).unwrap();
        drop(socket);
        wait_for_analysis(&waves);
        let Update::Ready(first) = waves.load(Some(source("one", "b"))) else { panic!("memory miss") };
        drop(waves);
        let waves = open("first");
        waves.prepare(Some(source("one", "c")));
        wait_for_analysis(&waves);
        assert!(matches!(waves.load(Some(source("one", "d"))), Update::Ready(p) if p == first));
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock, "second download");
        drop(listener);
        assert!(matches!(waves.load(Some(source("two", "b"))), Update::Loading));
        wait_for_analysis(&waves);
        assert!(matches!(waves.poll(), Some(Update::Unavailable)));
        let other = open("other");
        other.load(Some(source("one", "b")));
        wait_for_analysis(&other);
        assert!(matches!(other.poll(), Some(Update::Unavailable)));
    }

    #[test]
    fn local_wave_rejects_invalid_levels_and_same_size_replacements() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("local.wav");
        let target = path.to_str().unwrap();
        let open = || Cache::at(Some(root.path().into()), &crate::navidrome::ServerConfig::default());
        let load = || {
            let waves = WaveHub::with_cache(open());
            waves.load(Some(local(target)));
            wait_for_analysis(&waves);
            let Some(Update::Ready(peaks)) = waves.poll() else { panic!("missing local wave") };
            peaks
        };
        let mut samples = vec![2_000; CHUNK * 8];
        samples[..CHUNK * 4].fill(16_000);
        std::fs::write(&path, wav_pcm16(&samples, 48_000)).unwrap();
        let entry = local(target).key.disk_entry(&open(), false).unwrap();
        let mut invalid = 1.0f32.to_le_bytes().repeat(BARS);
        invalid.resize(BARS * 5, 128);
        invalid[..4].copy_from_slice(&f32::NAN.to_le_bytes());
        entry.write(&[&invalid], WAVES_PER_BUCKET).unwrap();
        let first = load();
        assert!(first.levels[0] > 2.0 * first.levels[BARS - 1]);
        samples.reverse();
        std::fs::write(&path, wav_pcm16(&samples, 48_000)).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
        let second = load();
        assert!(second.levels[BARS - 1] > 2.0 * second.levels[0]);
    }

    fn wav_pcm16(samples: &[i16], rate: u32) -> Vec<u8> {
        let data_bytes = (samples.len() * 2) as u32;
        let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
        bytes.extend(b"RIFF");
        bytes.extend((36 + data_bytes).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(rate.to_le_bytes());
        bytes.extend((rate * 2).to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(data_bytes.to_le_bytes());
        for sample in samples {
            bytes.extend(sample.to_le_bytes());
        }
        bytes
    }
}
