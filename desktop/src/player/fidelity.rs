//! Per-deck additions to mpv's existing EQ, night filter and visualizer taps.
use std::cell::Cell;
use std::f64::consts::TAU;
use std::fmt::Write;

use super::{analysis::Metadata, flag, prop_f64, MeterMode, Mpv, PlaybackPhase, Player};

pub(crate) type Band = (i32, f32, f32); // centre Hz, gain dB, Q
pub(crate) const FLAT: [Band; 3] = [(100, 0., 1.), (1000, 0., 1.), (8000, 0., 1.)];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Choices {
    pub exclusive: bool,
    pub follow: bool,
    pub peaks: bool,
    pub enabled: bool,
    pub matched: bool,
    pub slot: usize,
    pub curves: [[Band; 3]; 2],
    pub preamp: f32,
    pub balance: i32,
    pub crossfeed: i32,
}

impl Default for Choices {
    fn default() -> Self {
        Self { exclusive: false, follow: false, peaks: false, enabled: false, matched: false,
            slot: 0, curves: [FLAT; 2], preamp: 0., balance: 0, crossfeed: 0 }
    }
}

impl Choices {
    pub fn valid(self) -> bool {
        self.slot < 2 && (-24.0..=0.).contains(&self.preamp) && (-100..=100).contains(&self.balance)
            && (0..=100).contains(&self.crossfeed) && self.curves.iter().flatten().all(|&(hz, db, q)| {
                (20..=20000).contains(&hz) && (-12.0..=12.).contains(&db) && (0.1..=12.).contains(&q)
            })
    }

    pub(super) fn needs_filters(self) -> bool { self.enabled || self.peaks }

    fn filter(self) -> Option<String> {
        if !self.enabled { return None; }
        let gain = f64::from(self.preamp) + self.match_db();
        let mut graph = String::new();
        if gain < -0.0001 { let _ = write!(graph, ",volume={gain:.5}dB"); }
        let mut boost = false;
        for (hz, db, q) in self.curves[self.slot] {
            if db.abs() < 0.05 { continue; }
            let _ = write!(graph, ",equalizer=f={hz}:t=q:w={q:.2}:g={db:.2}");
            boost |= db > 0.;
        }
        if self.crossfeed > 0 {
            // The libavfilter default input gain is 0.9, not unity.
            let _ = write!(graph, ",crossfeed=strength={:.2}:level_in=1:level_out=1", f64::from(self.crossfeed) / 100.);
        }
        if self.balance != 0 {
            let left = 1. - f64::from(self.balance.max(0)) / 100.;
            let right = 1. + f64::from(self.balance.min(0)) / 100.;
            let _ = write!(graph, ",pan=stereo|c0={left:.2}*c0|c1={right:.2}*c1");
        }
        if graph.is_empty() { return None; }
        if boost { graph.push_str(",alimiter=limit=0.95:level=0:latency=1"); }
        let layout = if self.crossfeed > 0 || self.balance != 0 { ":channel_layouts=stereo" } else { "" };
        Some(format!("@hifi:lavfi=[aformat=sample_fmts=fltp{layout}{graph}]"))
    }

    pub fn match_db(self) -> f64 {
        if !self.matched || self.curves[0] == self.curves[1] { return 0.; }
        let levels = self.curves.map(reference_power);
        10. * (levels[0].min(levels[1]) / levels[self.slot]).log10()
    }
}

// Integrate |H|² of the same constant-Q sections used by lavfi on a common
// 48 kHz pink reference (equal power per octave). Never amplify either slot,
// track moving programme loudness or alter the user's playback volume.
fn reference_power(curve: [Band; 3]) -> f64 {
    let sections = curve.map(|(hz, db, q)| {
        let w = TAU * f64::from(hz) / 48_000.;
        let a = 10f64.powf(f64::from(db) / 40.);
        let alpha = w.sin() / (2. * f64::from(q));
        (w.cos(), (alpha * a).powi(2), (alpha / a).powi(2))
    });
    const N: usize = 1024;
    let mut w = TAU * 20. / 48_000.;
    let ratio = 1000_f64.powf(1. / N as f64);
    let mut sum = 0.;
    for _ in 0..N {
        let (sin, cos) = w.sin_cos();
        let mut power = 1.;
        for (centre, b, a) in sections {
            let real = (cos - centre).powi(2);
            power *= (real + b * sin * sin) / (real + a * sin * sin);
        }
        sum += power;
        w *= ratio;
    }
    sum / N as f64
}

// No frame reset: even a single full-scale sample between UI ticks is retained.
const PEAKS: &str = "@peak:lavfi-astats=metadata=1:reset=0:measure_perchannel=none:measure_overall=Peak_level";
const EXCLUSIVE_FAILED: &str = "WASAPI Exclusive недоступен. Возврат к общему выводу.";

#[derive(Default)]
pub(super) struct Engine {
    pub choices: Choices,
    pub pending: bool,
    pub bypassed: bool,
    pub resume: Cell<f32>,
    graph: Option<String>,
    measuring: bool,
    filter_error: &'static str,
    pub route_error: &'static str,
    pub device: Option<String>,
    #[cfg(windows)]
    pub endpoint: Option<crate::audio_output::WasapiFormat>,
    #[cfg(windows)]
    unverified_since: Option<std::time::Instant>,
    can_exclusive: bool,
}

impl Engine {
    pub fn open(mpv: &Mpv, null: bool) -> Self {
        // SAFETY: the mpv handle outlives the synchronous subscription. The
        // terminal-default filter receives only ao/wasapi (see open_mpv).
        let can_exclusive = cfg!(windows) && !null && unsafe {
            libmpv2_sys::mpv_request_log_messages(mpv.ctx.as_ptr(), c"terminal-default".as_ptr()) >= 0
        };
        Self { can_exclusive, ..Default::default() }
    }

    pub fn warning(&self) -> Option<&'static str> {
        [self.route_error, self.filter_error].into_iter().find(|s| !s.is_empty())
    }

    #[cfg(windows)]
    pub fn verify_output(&mut self, mpv: &Mpv) {
        if !self.choices.exclusive { return; }
        let Some(rate) = prop_f64(mpv, "audio-out-params/samplerate") else { return; };
        if self.endpoint.is_some_and(|e| e.exclusive && f64::from(e.rate) == rate)
            && matches!(mpv.get_property::<String>("current-ao").as_deref(), Ok("wasapi"))
            && flag(mpv, "audio-exclusive") == Some(true) {
            self.unverified_since = None;
            return;
        }
        // The AO may have opened between draining events and fetching its
        // properties. Allow its message to arrive before declining the route.
        if self.unverified_since.get_or_insert_with(std::time::Instant::now).elapsed().as_secs() >= 1
            && self.route(mpv, false) {
            self.route_error = "Не удалось подтвердить WASAPI Exclusive. Включён общий вывод.";
        }
    }

    fn route(&mut self, mpv: &Mpv, exclusive: bool) -> bool {
        #[cfg(windows)]
        { self.endpoint = None; self.unverified_since = None; }
        // Both options trigger mpv's native audio-output reload. Force a single
        // driver so failure cannot silently select DirectSound or a null AO.
        if exclusive && self.can_exclusive && mpv.set_property("audio-device", self.device.as_deref().unwrap_or("wasapi")).is_ok()
            && mpv.set_property("audio-exclusive", true).is_ok() {
            self.route_error = "";
            return true;
        }
        self.choices.exclusive = false;
        let shared = !self.can_exclusive || {
            let disabled = mpv.set_property("audio-exclusive", false).is_ok();
            mpv.set_property("audio-device", self.device.as_deref().unwrap_or("auto")).is_ok() && disabled
        };
        self.route_error = if !shared { "Не удалось восстановить общий вывод. Перезапустите плеер." }
            else if exclusive { EXCLUSIVE_FAILED } else { "" };
        shared && !exclusive
    }

    pub fn select_device(&mut self, mpv: &Mpv, device: &str) -> Result<(), String> {
        mpv.set_property("audio-device", device)
            .map_err(|_| "Плеер не принял аудиовыход. Проверьте устройство и повторите выбор.")?;
        self.device = Some(device.to_owned());
        #[cfg(windows)]
        { self.endpoint = None; self.unverified_since = None; }
        Ok(())
    }

    pub fn recover_shared(&mut self, mpv: &Mpv, entry: i64) -> bool {
        if !self.route(mpv, false) { return false; }
        self.route_error = EXCLUSIVE_FAILED;
        // Retry only this native occurrence, once. It owns its own HTTP headers;
        // don't copy credentials or resolve the queue a second time.
        let Some(index) = (0..2).find(|i| mpv.get_property::<i64>(&format!("playlist/{i}/id")).ok() == Some(entry)) else { return false };
        mpv.set_property("start", format!("{:.3}", self.resume.get()).as_str()).is_ok()
            && mpv.command("playlist-play-index", &[&index.to_string()]).is_ok()
    }
}

impl Player {
    pub(crate) fn fidelity(&self) -> Choices { self.fidelity.choices }

    pub(crate) fn set_fidelity(&mut self, mut choices: Choices) {
        let old = self.fidelity.choices;
        if choices == old { return; }
        if choices.exclusive != old.exclusive {
            self.cancel_preload();
            self.finish_fade();
            if let Some((position, _)) = self.playback_position() {
                self.fidelity.resume.set(position as f32);
            }
        }
        let Some(mpv) = &self.mpv else { self.fidelity.route_error = "Звук недоступен"; return; };
        if choices.follow != old.follow {
            // Weak gapless preserves seamless handoff at the same rate, but asks
            // the AO to negotiate anew on a rate/channel change instead of SRC.
            if mpv.set_property("gapless-audio", if choices.follow { "weak" } else { "yes" }).is_err() {
                choices.follow = old.follow;
                self.fidelity.route_error = "Смена частоты недоступна в этой сборке mpv.";
            } else if choices.follow && !self.is_idle() && choices.exclusive == old.exclusive
                && mpv.command("ao-reload", &[]).is_err() {
                self.fidelity.route_error = "Не удалось переоткрыть вывод. Смена частоты — со следующей записи.";
            }
        }
        if choices.exclusive != old.exclusive && self.audition.is_none()
            && !self.fidelity.route(mpv, choices.exclusive) {
            choices.exclusive = false;
        }
        self.fidelity.choices = choices;
        self.install_fidelity();
        let shared = Choices { exclusive: false, ..choices };
        if let Some(deck) = self.prepared.as_mut().and_then(|p| p.deck.as_mut()) { deck.set_fidelity(shared); }
        if let Some(fade) = &mut self.fade { fade.outgoing.set_fidelity(shared); }
        if let Some(deck) = self.audition.as_mut().filter(|p| !p.calibration) { deck.set_fidelity(shared); }
    }

    pub(super) fn inherit_fidelity(&mut self, source: &Self) {
        self.set_fidelity(Choices { exclusive: false, ..source.fidelity.choices });
        // A graph already validated by the live foreground can be installed
        // before the first decoded sample of a preview/preloaded deck.
        if !source.fidelity.pending && !self.processing.pure {
            if let (Some(graph), Some(mpv)) = (&source.fidelity.graph, &self.mpv) {
                if mpv.command("af", &["pre", graph]).is_ok() {
                    self.fidelity.graph = Some(graph.clone());
                }
            }
        }
    }

    pub(super) fn suspend_exclusive(&mut self) -> Result<(), String> {
        if self.fidelity.choices.exclusive {
            let mpv = self.mpv.as_ref().ok_or("Звук недоступен")?;
            if !self.fidelity.route(mpv, false) { return Err(self.fidelity.route_error.into()); }
            self.fidelity.choices.exclusive = true;
        }
        Ok(())
    }

    pub(super) fn resume_exclusive(&mut self) {
        if let Some(mpv) = self.mpv.as_ref().filter(|_| self.fidelity.choices.exclusive) {
            self.fidelity.route(mpv, true);
        }
    }

    pub(super) fn prime_fidelity(&mut self) {
        let f = &mut self.fidelity;
        if !f.choices.enabled || self.processing.pure { return; }
        let Some(mpv) = &self.mpv else { return; };
        let graph = f.choices.filter();
        if graph == f.graph { return; }
        // An idle mpv accepts arbitrary composite graphs, even if a filter was
        // omitted from this build. Its direct bridge resolves names eagerly.
        // Probe only the required filters, before any media is loaded, so a
        // saved negative preamp or channel mute is effective on sample one.
        if let Some(filter) = &graph {
            let available = ["aformat", "volume", "equalizer", "alimiter", "crossfeed", "pan"].into_iter()
                .filter(|&name| filter.contains(name))
                .all(|name| mpv.command("af", &["pre", &format!("@hifi:lavfi-{name}")]).is_ok());
            if available && mpv.command("af", &["pre", filter]).is_ok() {
                f.graph = graph;
                return;
            }
            f.filter_error = "В сборке mpv отсутствует один из выбранных фильтров Hi-Fi.";
        }
        let _ = mpv.command("af", &["remove", "@hifi"]);
        f.graph = None;
    }

    pub(super) fn install_fidelity(&mut self) {
        let Some(mpv) = &self.mpv else { return; };
        let f = &mut self.fidelity;
        f.bypassed = self.processing.pure;
        let options = if f.bypassed { Choices::default() } else { f.choices };
        f.pending = false;
        f.filter_error = "";
        // Direct lavfi-astats is validated even before loadfile. A composite
        // lavfi graph must instead be tried on a live chain with mpv rollback.
        if f.measuring != options.peaks {
            let args = if options.peaks { ["add", PEAKS] } else { ["remove", "@peak"] };
            if mpv.command("af", &args).is_ok() { f.measuring = options.peaks; }
            else { f.filter_error = "Не удалось переключить измеритель пиков mpv."; }
        }
        if options.enabled && (self.phase != PlaybackPhase::Playing || prop_f64(mpv, "audio-out-params/samplerate").is_none()) {
            f.pending = self.phase == PlaybackPhase::Playing;
            return;
        }
        let graph = options.filter();
        if graph == f.graph { return; }
        if let Some(filter) = &graph {
            if mpv.command("af", &["pre", filter]).is_ok() { f.graph = graph; return; }
            f.filter_error = "mpv отклонил фильтры Hi-Fi. Проверьте поддержку equalizer, crossfeed, pan и alimiter.";
        }
        if f.graph.is_some() {
            if mpv.command("af", &["remove", "@hifi"]).is_ok() { f.graph = None; }
            else { f.filter_error = "Не удалось убрать предыдущие фильтры Hi-Fi. Перезапустите плеер."; }
        }
    }

    pub(crate) fn reset_peaks(&mut self) {
        if self.fidelity.measuring {
            if let Some(mpv) = &self.mpv {
                if mpv.command("af", &["remove", "@peak"]).is_ok() {
                    self.fidelity.measuring = false;
                    self.install_fidelity();
                } else { self.fidelity.filter_error = "Не удалось сбросить измерение пиков."; }
            }
        }
        if let Some(fade) = &mut self.fade { fade.outgoing.reset_peaks(); }
        if let Some(deck) = &mut self.audition { deck.reset_peaks(); }
    }

    fn peak(&self) -> Option<f64> {
        if !self.fidelity.measuring || self.phase != PlaybackPhase::Playing { return None; }
        let tags = self.mpv.as_ref()?.get_property::<Metadata>("af-metadata/peak").ok()?;
        tags.raw_number("lavfi.astats.Overall.Peak_level").filter(|x| !x.is_nan())
    }

    pub(crate) fn signal_path(&self) -> SignalPath {
        if let Some(deck) = &self.audition {
            let mut path = deck.signal_path();
            path.source.insert_str(0, if deck.calibration { "Калибровка · " } else { "Фрагмент · " });
            if self.fidelity.choices.exclusive { path.output.push_str(" · Exclusive приостановлен"); }
            return path;
        }
        let f = &self.fidelity;
        let mut path = SignalPath { source: "Нет активной записи".into(), output: "Ожидание вывода".into(),
            error: [f.route_error, f.filter_error].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" "),
            pure: self.processing.pure, ..Default::default() };
        let Some(mpv) = self.mpv.as_ref().filter(|_| self.phase == PlaybackPhase::Playing) else { return path; };
        let text = |name: &str| mpv.get_property::<String>(name).unwrap_or_else(|_| "—".into());
        let rate = prop_f64(mpv, "audio-params/samplerate");
        path.source = format!("{} · {} Гц · {} · {}", text("audio-codec-name"), text("audio-params/samplerate"),
            text("audio-params/format"), text("audio-params/hr-channels"));
        if let Some(out) = prop_f64(mpv, "audio-out-params/samplerate") {
            let ao = text("current-ao");
            path.output = format!("{ao} · {out:.0} Гц · {} · {}", text("audio-out-params/format"), text("audio-out-params/hr-channels"));
            #[cfg(windows)]
            if let Some(wire) = f.endpoint.filter(|w| ao == "wasapi" && f64::from(w.rate) == out) {
                let mode = if wire.exclusive { "Exclusive" } else { "общий" };
                let _ = write!(path.output, " · {mode} · {} из {} бит", wire.valid, wire.bits);
            } else if ao == "wasapi" { path.output.push_str(" · режим не подтверждён"); }
            if rate.is_some_and(|r| r != out) { path.output.push_str(" · пересчёт частоты"); }
        }
        let af = text("af");
        let mut stages = Vec::new();
        let mut stage = |label: &str, title: &str| {
            if let Some(index) = af.find(label) { stages.push((index, title.to_owned())); }
        };
        if self.eq_filter_active { stage("@eq", "Графический EQ"); }
        if self.night_active { stage("@night", "Компрессор"); }
        if let Some(graph) = &f.graph {
            let mut dsp = format!("Hi-Fi {}", if f.choices.slot == 0 { "A" } else { "B" });
            if graph.contains("equalizer") { dsp.push_str(" · PEQ"); }
            if graph.contains("crossfeed") { dsp.push_str(" · Crossfeed"); }
            if graph.contains("pan=") { dsp.push_str(" · баланс"); }
            if graph.contains("alimiter") { dsp.push_str(" · лимитер"); }
            stage("@hifi", &dsp);
            if graph.contains("pan=") || graph.contains("crossfeed") {
                if prop_f64(mpv, "audio-params/channel-count") != Some(2.) {
                    path.error.push_str(" Баланс и Crossfeed переводят сигнал в стерео.");
                }
            }
            if rate.is_some_and(|r| f.choices.curves[f.choices.slot].iter().any(|&(hz, db, _)| db != 0. && f64::from(hz * 2) >= r)) {
                path.error.push_str(" Полоса выше половины частоты записи не действует.");
            }
        }
        if self.meter_mode != MeterMode::Off { stage("@meter", "Визуализация"); }
        if f.measuring { stage("@peak", "Пик"); }
        stages.sort_unstable_by_key(|v| v.0);
        for (_, name) in stages { let _ = write!(path.chain, "{name} → "); }
        if self.gain_db != 0. { let _ = write!(path.chain, "Коррекция {:+.1} дБ → ", self.gain_db); }
        if self.sleep_gain < 1. { path.chain.push_str("Таймер сна → "); }
        if self.fade.is_some() { path.chain.push_str("Перекрытие → "); }
        let _ = write!(path.chain, "Громкость {:.0}%", self.volume * 100.);
        if flag(mpv, "pause") == Some(true) { path.chain.push_str(" · пауза"); }
        if let Some(db) = self.peak() {
            let mut amplitude = 10f64.powf((db + self.gain_db) / 20.) * self.linear_volume();
            path.peak = Some(db);
            if let Some(fade) = &self.fade {
                if let Some(previous) = fade.outgoing.peak() {
                    amplitude += 10f64.powf((previous + fade.outgoing.gain_db) / 20.) * fade.outgoing.linear_volume();
                    path.peak = Some(db.max(previous));
                } else { return path; }
            }
            path.bound = Some(20. * amplitude.log10());
        }
        path
    }
}

#[derive(Default)]
pub(crate) struct SignalPath {
    pub source: String,
    pub chain: String,
    pub output: String,
    pub pure: bool,
    pub peak: Option<f64>,
    pub bound: Option<f64>,
    pub error: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hifi_matching_never_boosts_and_compensates_the_reference_in_both_directions() {
        let mut c = Choices { matched: true, ..Default::default() };
        c.curves[0] = [(90, 7., 0.7), (300, 0., 1.), (8000, 6., 1.)];
        c.curves[1][0] = (100, -6., 0.5);
        let trims = [0, 1].map(|slot| Choices { slot, ..c }.match_db());
        assert!(trims[0] < -1.);
        assert_eq!(trims[1], 0.);
        let adjusted = [0, 1].map(|i| reference_power(c.curves[i]) * 10f64.powf(trims[i] / 10.));
        assert!((adjusted[0] - adjusted[1]).abs() < 1e-7);
        c.curves.swap(0, 1);
        assert_eq!(c.match_db(), 0.);
        c.matched = false;
        c.slot = 1;
        assert_eq!(c.match_db(), 0.);
    }
}
