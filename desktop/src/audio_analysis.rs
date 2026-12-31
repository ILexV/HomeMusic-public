//! Bounded, cancellable full-stream EBU R128 analysis, separate from audible playback.
use std::collections::VecDeque;
use std::io::{BufRead, BufReader};
use std::sync::{atomic::{AtomicU64, Ordering}, mpsc, Arc};
use std::time::{Duration, Instant};
use libmpv2::{events::Event, mpv_end_file_reason, Mpv};

#[derive(Clone, Debug)]
pub struct AudioTrack {
    /// Canonical media identity; never a signed URL or a queue occurrence token.
    pub key: String,
    pub target: String,
    pub cookie: String,
    /// Album artist + album identity. Empty means no album is known.
    pub album: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Normalization { #[default] Off, Track, Album }

impl AudioTrack {
    // A Hub preview and the full recording may have the same catalog ref.
    // Never admit the former to a full-album gain or transition calculation.
    fn preview_allowed(&self) -> bool {
        !self.cookie.is_empty() && !self.target.ends_with("&full=1")
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Level {
    pub lufs: f64,
    pub gain_db: f64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Edges {
    pub duration: f64,
    pub lead: f64,
    pub tail: f64,
    // Attenuation relative to the strongest peak over each two-second edge.
    pub intro_db: f64,
    pub outro_db: f64,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Report {
    pub level: Option<Level>,
    pub duration: Option<f64>,
    pub edges: Option<Edges>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Track, PreviewAllowed, Album }

struct Job { id: u64, kind: Kind, key: String, tracks: Vec<AudioTrack> }
struct ResultEntry { id: u64, kind: Kind, key: String, report: Option<Report> }

pub(super) struct Analyzer {
    jobs: mpsc::SyncSender<Job>,
    results: mpsc::Receiver<ResultEntry>,
    generation: Arc<AtomicU64>,
    pending: Vec<(Kind, String)>,
    cache: VecDeque<ResultEntry>,
}

impl Analyzer {
    pub fn new() -> Self {
        // Current and preloaded track, and (at most) their two albums. Only one
        // silent decoder at a time; reuse its measurements across these jobs.
        let (jobs, input) = mpsc::sync_channel::<Job>(4);
        let (output, results) = mpsc::sync_channel(4);
        let generation = Arc::new(AtomicU64::new(0));
        let cancel = generation.clone();
        std::thread::spawn(move || {
            let mut cache = VecDeque::new();
            while let Ok(job) = input.recv() {
                if cancel.load(Ordering::Relaxed) != job.id { continue; }
                let report = analyze(&job, &cancel, &mut cache);
                if cancel.load(Ordering::Relaxed) != job.id { continue; }
                let result = ResultEntry { id: job.id, kind: job.kind, key: job.key, report };
                if output.send(result).is_err() { break; }
            }
        });
        Self { jobs, results, generation, pending: Vec::new(), cache: VecDeque::new() }
    }

    pub fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.pending.clear();
        // A failed stream may be playable on the next explicit attempt.
        self.cache.retain(|entry| entry.report.is_some());
    }

    /// Outer None means pending; inner None means analysis failed (never success at 0 dB).
    pub fn report(&mut self, album: bool, key: &str, tracks: &[AudioTrack]) -> Option<Option<Report>> {
        let id = self.generation.load(Ordering::Relaxed);
        let kind = if album { Kind::Album } else if tracks[0].preview_allowed() { Kind::PreviewAllowed } else { Kind::Track };
        while let Ok(result) = self.results.try_recv() {
            if result.id != id { continue; }
            self.pending.retain(|(a, k)| *a != result.kind || k != &result.key);
            if self.cache.len() == 128 { self.cache.pop_front(); }
            self.cache.push_back(result);
        }
        if let Some(entry) = self.cache.iter().find(|e| e.kind == kind && e.key == key) {
            return Some(entry.report);
        }
        if !self.pending.iter().any(|(a, k)| *a == kind && k == key)
            && self.jobs.try_send(Job { id, kind, key: key.to_owned(), tracks: tracks.to_vec() }).is_ok() {
            self.pending.push((kind, key.to_owned()));
        }
        None
    }
}

impl Drop for Analyzer {
    fn drop(&mut self) { self.cancel(); }
}

// EBU R128: one 400 ms K-weighted block every 100 ms. Keep a histogram,
// not a mean of per-song LUFS: the -10 LU relative gate belongs to the whole
// programme, including quiet interludes and tracks with long silent passages.
struct Programme {
    histogram: Box<[u32]>,
    peak_db: f64,
}

impl Programme {
    fn new() -> Self {
        Self { histogram: vec![0; 10_001].into_boxed_slice(), peak_db: f64::NEG_INFINITY }
    }

    fn block(&mut self, lufs: f64) {
        if lufs >= -70.0 {
            let index = ((lufs + 70.0) * 100.0).round() as usize;
            self.histogram[index.min(10_000)] += 1;
        }
    }

    fn merge(&mut self, other: &Self) {
        self.peak_db = self.peak_db.max(other.peak_db);
        for (total, count) in self.histogram.iter_mut().zip(&other.histogram) { *total += count; }
    }

    fn mean(&self, gate: f64) -> Option<f64> {
        let mut count = 0u64;
        let mut energy = 0.0;
        for (i, &n) in self.histogram.iter().enumerate() {
            if n == 0 { continue; }
            let lufs = i as f64 / 100.0 - 70.0;
            if lufs < gate { continue; }
            count += u64::from(n);
            energy += f64::from(n) * 10f64.powf(lufs / 10.0);
        }
        (count > 0).then(|| 10.0 * (energy / count as f64).log10())
    }

    fn level(&self) -> Option<Level> {
        if !self.peak_db.is_finite() { return None; }
        let lufs = self.mean(self.mean(-70.0)? - 10.0)?;
        // Never raise a track to the target at the expense of headroom.
        let gain_db = (-18.0 - lufs).min(12.0).min(-1.0 - self.peak_db);
        Some(Level { lufs, gain_db })
    }
}

struct Measurement {
    programme: Programme,
    duration: f64,
    edges: Option<Edges>,
}

fn analyze(job: &Job, cancel: &AtomicU64, cache: &mut VecDeque<(String, bool, Measurement)>) -> Option<Report> {
    let mut album = (job.kind == Kind::Album).then(Programme::new);
    for track in &job.tracks {
        if cancel.load(Ordering::Relaxed) != job.id { return None; }
        let preview = track.preview_allowed();
        let measurement = if let Some((_, _, value)) = cache.iter().find(|(key, p, _)| key == &track.key && *p == preview) {
            value
        } else {
            let value = measure(track, cancel, job.id)?;
            if cache.len() == 64 { cache.pop_front(); }
            cache.push_back((track.key.clone(), preview, value));
            &cache.back()?.2
        };
        if let Some(album) = &mut album {
            album.merge(&measurement.programme);
        } else {
            return Some(Report { level: measurement.programme.level(), edges: measurement.edges,
                duration: Some(measurement.duration) });
        }
    }
    Some(Report { level: album?.level(), edges: None, duration: None })
}

/// Own the complete native map. mpv 0.37's nested af-metadata GET_TYPE path
/// dereferences NULL tags; reading the map itself avoids that broken API path.
/// libmpv2 exposes GetData but does not provide an owning MPV_FORMAT_NODE type.
pub(crate) struct Metadata(libmpv2_sys::mpv_node);

// SAFETY: get_from_c_void passes storage for precisely mpv_node, with the matching
// format, and only assumes initialization after mpv reports success. Drop releases
// the returned allocation through mpv's own allocator exactly once.
unsafe impl libmpv2::GetData for Metadata {
    fn get_format() -> libmpv2::Format { libmpv2::Format::Node }

    fn get_from_c_void<T, F: FnMut(*mut std::ffi::c_void) -> Result<T, libmpv2::Error>>(
        mut get: F,
    ) -> Result<Self, libmpv2::Error> {
        let mut node = std::mem::MaybeUninit::<libmpv2_sys::mpv_node>::uninit();
        get(node.as_mut_ptr().cast())?;
        Ok(Self(unsafe { node.assume_init() }))
    }
}

impl Metadata {
    pub(crate) fn number(&self, name: &str) -> Option<f64> {
        self.raw_number(name).filter(|value| value.is_finite())
    }

    // A level of -inf is a real, silent channel, distinct from an absent channel.
    pub(super) fn raw_number(&self, name: &str) -> Option<f64> {
        use libmpv2::mpv_format;
        use std::ffi::CStr;
        if self.0.format != mpv_format::Map { return None; }
        // SAFETY: libmpv owns an immutable, valid node map until our Drop; each
        // union member is read only under its corresponding format discriminator.
        unsafe {
            let list = self.0.u.list.as_ref()?;
            if !(0..=512).contains(&list.num) || list.keys.is_null() || list.values.is_null() {
                return None;
            }
            for index in 0..list.num as usize {
                let key = *list.keys.add(index);
                if key.is_null() || CStr::from_ptr(key).to_bytes() != name.as_bytes() { continue; }
                let value = &*list.values.add(index);
                let number = match value.format {
                    mpv_format::String if !value.u.string.is_null() =>
                        CStr::from_ptr(value.u.string).to_str().ok()?.parse::<f64>().ok()?,
                    mpv_format::Double => value.u.double_,
                    _ => return None,
                };
                return Some(number);
            }
        }
        None
    }
}

impl Drop for Metadata {
    fn drop(&mut self) {
        // SAFETY: this node was returned successfully by mpv_get_property and has
        // not been freed or modified since.
        unsafe { libmpv2_sys::mpv_free_node_contents(&mut self.0) };
    }
}

fn measure(track: &AudioTrack, cancel: &AtomicU64, id: u64) -> Option<Measurement> {
    if cancel.load(Ordering::Relaxed) != id { return None; }
    // The fast null output runs far ahead of property polling. Capture every
    // block at the filter, including the final partial frame's sample peak.
    let levels = tempfile::NamedTempFile::new().ok()?.into_temp_path();
    let quote = |s: &str| format!("'{}'", s.replace('\'', "'\\''"));
    let file = quote(&quote(levels.to_str()?));
    let graph = format!("ametadata=mode=delete,ebur128=metadata=1:peak=true,astats=length=0:metadata=1:reset=1:measure_overall=Peak_level:measure_perchannel=none,ametadata=mode=print:file={file}");
    let filter = format!("lavfi=graph=%{}%{graph}:o=[threads=1]", graph.len());
    let mpv = Mpv::with_initializer(|init| {
        init.set_option("config", "no")?;
        init.set_option("load-scripts", "no")?;
        init.set_option("access-references", "no")?;
        init.set_option("vid", "no")?;
        init.set_option("audio-display", "no")?;
        init.set_option("ytdl", "no")?;
        init.set_option("msg-level", "all=no")?;
        init.set_option("ao", "null")?;
        init.set_option("ao-null-untimed", "yes")?;
        init.set_option("keep-open", "always")?;
        init.set_option("network-timeout", "15")?;
        init.set_option("af", filter.as_str())?;
        Ok(())
    }).ok()?;
    super::apply_cookie(&mpv, &track.cookie);
    if !track.cookie.is_empty() {
        mpv.command("change-list", &["http-header-fields", "append", "X-HomeMusic-Prefetch: 1"]).ok()?;
    }
    mpv.command("loadfile", &[&track.target, "replace"]).ok()?;
    let deadline = Instant::now() + Duration::from_secs(180);
    let mut duration = None;
    loop {
        if Instant::now() >= deadline || cancel.load(Ordering::Relaxed) != id { return None; }
        match mpv.wait_event(0.025) {
            Some(Ok(Event::FileLoaded)) => {
                duration = super::prop_f64(&mpv, "duration").filter(|v| (0.4..=7200.0).contains(v));
                duration?;
            }
            Some(Ok(Event::EndFile(mpv_end_file_reason::Eof))) => break,
            Some(Ok(Event::EndFile(_) | Event::Shutdown | Event::QueueOverflow)) | Some(Err(_)) => return None,
            _ => {}
        }
        if duration.is_some() && super::flag(&mpv, "eof-reached") == Some(true) { break; }
    }
    drop(mpv); // Flush ametadata before reading; the private file is deleted on every exit.
    let reader = BufReader::new(std::fs::File::open(&levels).ok()?);
    parse_blocks(reader, duration?)
}

fn parse_blocks(mut input: impl BufRead, duration: f64) -> Option<Measurement> {
    let mut line = String::new();
    let mut programme = Programme::new();
    let mut peaks = Vec::new();
    let mut blocks = 0usize;
    let mut silent_block = false;
    let mut true_peak = None;
    loop {
        line.clear();
        if input.read_line(&mut line).ok()? == 0 { break; }
        let Some((key, raw)) = line.trim_end().split_once('=') else { continue; };
        match key {
            "lavfi.r128.M" => {
                let value = raw.parse::<f64>().ok()?;
                if value.is_finite() {
                    programme.block(value);
                } else {
                    // ebur128 can report NaN after subtracting the last audible
                    // samples from its rolling sum. Confirm silence independently
                    // over the whole 400 ms window before accepting that block.
                    if silent_block || value == f64::INFINITY || blocks != peaks.len() { return None; }
                    silent_block = true;
                }
                blocks += 1;
            }
            "lavfi.r128.true_peak" => {
                // libavfilter reports cumulative *linear* true peak, not dBTP.
                true_peak = Some(raw.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0)?);
            }
            "lavfi.astats.Overall.Peak_level" => {
                let value = raw.parse::<f64>().ok().filter(|v| v.is_finite() || *v == f64::NEG_INFINITY)?;
                programme.peak_db = programme.peak_db.max(value);
                peaks.push(value);
                if silent_block {
                    if peaks.iter().rev().take(4).any(|&db| db != f64::NEG_INFINITY) { return None; }
                    silent_block = false;
                }
            }
            _ => {}
        }
    }
    // Truncated downloads and unmetered output are not complete programmes.
    if silent_block || blocks == 0 || !(blocks..=blocks + 1).contains(&peaks.len())
        || (duration - blocks as f64 * 0.1).abs() > 0.16 { return None; }
    programme.peak_db = programme.peak_db.max(20.0 * true_peak?.log10());
    Some(Measurement { programme, duration, edges: edges(&peaks, duration) })
}

fn edges(peaks: &[f64], duration: f64) -> Option<Edges> {
    // Test peaks, not means: retain even a single quiet attack in either
    // channel. Never treat internal rests or an all-silent file as an edge.
    let first = peaks.iter().position(|v| *v >= -60.0)?;
    let last = peaks.iter().rposition(|v| *v >= -60.0)?;
    if last - first < 4 { return None; }
    let trim = |s: f64| if s >= 0.5 { s - 0.1 } else { 0.0 };
    let lead = trim(first as f64 * 0.1);
    let tail = trim(duration - (last + 1) as f64 * 0.1);
    let active = &peaks[first..=last];
    let max = active.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let width = active.len().min(20);
    let attenuation = |slice: &[f64]| {
        let energy = slice.iter().map(|db| 10f64.powf((db - max) / 10.0)).sum::<f64>();
        -10.0 * (energy / width as f64).log10()
    };
    Some(Edges { duration, lead, tail, intro_db: attenuation(&active[..width]),
        outro_db: attenuation(&active[active.len() - width..]) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn programme(lufs: f64, peak_db: f64, blocks: usize) -> Programme {
        let mut value = Programme::new();
        for _ in 0..blocks { value.block(lufs); }
        value.peak_db = peak_db;
        value
    }

    #[test]
    fn album_uses_a_single_relative_gate_and_peak_ceiling() {
        let mut album = programme(-14.0, -2.0, 2400);
        let quiet = programme(-30.0, -20.0, 600);
        assert!((quiet.level().unwrap().gain_db - 12.0).abs() < 0.001);
        album.merge(&quiet);
        // Below the album gate even though audible on its own.
        assert!((album.level().unwrap().gain_db + 4.0).abs() < 0.001);
        let mut dynamic = programme(-28.0, -3.0, 100);
        dynamic.merge(&programme(-30.0, 0.5, 20));
        assert!((dynamic.level().unwrap().gain_db + 1.5).abs() < 0.001);
    }

    #[test]
    fn album_weights_audible_blocks_by_energy_not_decibels() {
        let mut album = programme(-20.0, -10.0, 600);
        album.merge(&programme(-14.0, -2.0, 2400));
        let expected = 10.0 * ((10f64.powf(-2.0) + 4.0 * 10f64.powf(-1.4)) / 5.0).log10();
        assert!((album.level().unwrap().lufs - expected).abs() < 1e-8);
    }

    #[test]
    fn rejects_partial_or_unmetered_streams_and_does_not_amplify_silence() {
        let frame = "lavfi.r128.M=-29.0\nlavfi.r128.true_peak=1.100\nlavfi.astats.Overall.Peak_level=-9\n";
        assert!(parse_blocks(frame.repeat(5).as_bytes(), 1.5).is_none());
        let complete = parse_blocks(frame.repeat(5).as_bytes(), 0.5).unwrap();
        assert!(complete.programme.level().unwrap().gain_db < -1.8);
        assert!(programme(-100., -90., 100).level().is_none());
        assert!(edges(&[-90.; 10], 1.).is_none());
    }

    #[test]
    fn invalid_loudness_is_ignored_only_when_the_entire_window_is_silent() {
        let frame = |m: &str, peak: &str| format!("lavfi.r128.M={m}\nlavfi.r128.true_peak=0.5\nlavfi.astats.Overall.Peak_level={peak}\n");
        let tone = frame("-12", "-6");
        let silence = frame("-120", "-inf");
        let silent_tail = frame("nan", "-inf");
        let input = format!("{tone}{}{silent_tail}", silence.repeat(3));
        let measured = parse_blocks(input.as_bytes(), 0.5).unwrap();
        assert!((measured.programme.level().unwrap().gain_db + 6.).abs() < 0.01);
        assert!(parse_blocks(format!("{tone}{}{silent_tail}", silence.repeat(2)).as_bytes(), 0.4).is_none());
        assert!(parse_blocks(format!("{input}{}", frame("nan", "-6")).as_bytes(), 0.6).is_none());
    }

    #[test]
    fn trims_only_sustained_outer_silence_with_a_guard_for_quiet_attacks() {
        let mut peaks = [-90.; 50];
        peaks[6] = -58.;
        peaks[20..39].fill(-8.);
        let e = edges(&peaks, 5.).unwrap();
        assert!((e.lead - 0.5).abs() < 1e-6 && (e.tail - 1.).abs() < 1e-6);
        assert!(e.intro_db > e.outro_db);
        peaks[3] = -20.;
        assert_eq!(edges(&peaks, 5.).unwrap().lead, 0.);
    }
}
