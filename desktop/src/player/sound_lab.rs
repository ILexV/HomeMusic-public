//! Per-deck processing policy. User choices survive bypass and deck promotion.
use std::time::Instant;
use super::{analysis::{Analyzer, Edges, Level}, beat, flag, prop_f64, AudioTrack, Normalization, PlaybackPhase, PlaybackState, Player, Prepared};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Processing {
    pub pure: bool,
    pub night: bool,
    pub automatic: bool,
    pub trim: bool,
}

#[derive(Default)]
pub(super) struct Signal {
    pub edges: Option<Edges>,
    pub head_checked: bool,
    pub offset: f64,
    pub tail_skipped: bool,
    pub track_done: bool,
    pub album_done: bool,
    pub ramp: Option<GainRamp>,
}

pub(super) struct GainRamp {
    from: f64,
    pub to: f64,
    started: Instant,
}

// Attenuation only. Link channels so a transient cannot pull the stereo image
// sideways, and don't auto-raise the noise floor or undo peak headroom.
pub(super) const COMPRESSOR: &str = "@night:lavfi-acompressor=threshold=0.125:ratio=4:attack=8:release=250:link=maximum:detection=peak:makeup=1";

fn tagged_gain(gain: &str, peak: Option<&str>) -> Option<f64> {
    let gain = gain.split_whitespace().next()?.parse::<f64>().ok().filter(|v| v.is_finite())?;
    let ceiling = peak.and_then(|s| s.trim().parse::<f64>().ok()).filter(|p| p.is_finite() && *p > 0.0)
        .map(|p| -1.0 - 20.0 * p.log10()).unwrap_or(0.0);
    Some(gain.clamp(-24.0, 12.0).min(ceiling))
}

fn automatic_overlap(out: Option<Edges>, input: Option<Edges>, shorter: f64, trim: bool) -> f64 {
    if shorter < 2.0 { return 0.0; }
    // Prefer a short handoff between two hard attacks. Long musical fades
    // tolerate a longer blend. With trim disabled, overlap (don't seek past)
    // any measured silence. Never consume more than a quarter of either song.
    let seconds = match (out, input) {
        (Some(a), Some(b)) => {
            let gap = if trim { 0.0 } else { a.tail + b.lead };
            1.5 + (a.outro_db + b.intro_db).min(30.0) * 0.18 + gap
        }
        _ => 3.0,
    };
    seconds.min(shorter * 0.25).min(12.0)
}

impl Player {
    pub(crate) fn processing(&self) -> Processing { self.processing }

    pub(crate) fn set_processing(&mut self, modes: Processing) {
        let previous = self.processing;
        if previous == modes { return; }
        let bypass = previous.pure != modes.pure;
        if bypass || previous.automatic != modes.automatic || previous.trim != modes.trim {
            self.cancel_preload();
            self.finish_fade();
            if let Some(analyzer) = &mut self.analyzer { analyzer.cancel(); }
        }
        self.processing = modes;
        if bypass {
            self.signal.track_done = false;
            self.signal.album_done = false;
            self.set_gain(0.0);
            self.set_meter_mode(self.requested_meter);
        }
        self.apply_eq();
        self.update_normalization();
    }

    pub(crate) fn analyzes_album(&self) -> bool {
        !self.processing.pure && self.normalization == Normalization::Album && !self.is_idle()
    }

    fn needs_analysis(&self) -> bool {
        !self.processing.pure && (self.normalization != Normalization::Off || self.processing.trim || self.processing.automatic)
    }

    pub(super) fn wants_overlap(&self) -> bool {
        !self.processing.pure && !self.fidelity.choices.exclusive && (self.processing.automatic || self.crossfade_s > 0.0)
    }

    pub(super) fn needs_deck(&self, same_album: bool) -> bool {
        // An exclusive endpoint has only one client. Use mpv's own playlist.
        if self.processing.pure || self.fidelity.choices.exclusive { return false; }
        (self.wants_overlap() && (!same_album || self.overlap_album)) || self.processing.trim
            || self.normalization == Normalization::Track || (self.normalization == Normalization::Album && !same_album)
    }

    pub(crate) fn prepared_audio(&self) -> Option<&AudioTrack> {
        self.prepared.as_ref()?.deck.as_ref()?.audio_track.as_ref()
    }

    pub(crate) fn bind_prepared_audio(&mut self, target: &str, cookie: &str, key: impl FnOnce() -> String) {
        if !self.needs_analysis() { return; }
        if let Some(deck) = self.prepared.as_mut().and_then(|p| p.deck.as_mut()) {
            deck.audio_track.get_or_insert_with(|| AudioTrack {
                key: key(), target: target.into(), cookie: cookie.into(), album: String::new(),
            });
        }
    }

    pub(crate) fn prepared_album(&mut self, track: AudioTrack, tracks: Vec<AudioTrack>) {
        if let Some(deck) = self.prepared.as_mut().and_then(|p| p.deck.as_mut()) {
            if deck.audio_track.as_ref().is_some_and(|t| t.key == track.key) {
                deck.audio_track = Some(track);
                deck.album_tracks = tracks;
                deck.signal.album_done = false;
            }
        }
    }

    pub(crate) fn promotion_pending(&self) -> bool { self.promoted.is_some() }

    pub(super) fn update_normalization(&mut self) {
        if self.processing.pure {
            self.normalization_status = "Чистый звук · обработка отключена".into();
            return;
        }
        if !self.needs_analysis() || self.is_idle() {
            self.normalization_status = if self.normalization == Normalization::Off {
                "Нормализация выключена"
            } else { "Ожидание трека…" }.into();
            return;
        }
        if self.promoted.is_some() { return; }
        let mut analyzer = self.analyzer.take().unwrap_or_else(|| Analyzer::new(self.decoder.clone()));
        // Measure both edges before starting a potentially long album scan.
        self.measure_track(&mut analyzer);
        if let Some(deck) = self.prepared.as_mut().and_then(|p| p.deck.as_mut()) {
            deck.measure_track(&mut analyzer);
        }
        if self.normalization == Normalization::Album {
            self.measure_album(&mut analyzer);
            if let Some(prepared) = &mut self.prepared {
                if let Some(deck) = &mut prepared.deck {
                    if prepared.same_album {
                        deck.set_gain(self.gain_db);
                    } else {
                        deck.measure_album(&mut analyzer);
                    }
                }
            }
        }
        self.analyzer = Some(analyzer);
    }

    fn measure_track(&mut self, analyzer: &mut Analyzer) {
        if self.normalization == Normalization::Off {
            self.normalization_status = "Нормализация выключена".into();
        }
        if self.normalization != Normalization::Track && !self.processing.automatic && !self.processing.trim { return; }
        if self.signal.track_done {
            self.skip_head();
            return;
        }
        let Some(track) = self.audio_track.as_ref() else { return; };
        let result = analyzer.report(false, &track.key, std::slice::from_ref(track));
        let Some(report) = result else {
            if self.normalization == Normalization::Track { self.normalization_status = "Измеряем громкость трека…".into(); }
            return;
        };
        // Never apply a full recording's measurements to a preview or a
        // different edit returned for the same reference.
        if self.phase != PlaybackPhase::Playing { return; }
        let Some(mpv) = self.mpv.as_ref() else { return; };
        let Some(duration) = prop_f64(mpv, "duration") else { return; };
        let report = report.filter(|r| r.duration.is_some_and(|seconds| (seconds - duration).abs() <= 0.16));
        self.signal.edges = report.and_then(|r| r.edges);
        self.signal.track_done = true;
        if self.normalization == Normalization::Track {
            if let Some(level) = report.and_then(|r| r.level) {
                self.apply_level("Трек", level);
            } else {
                self.normalization_status = "Нет измерения трека · исходная громкость".into();
            }
        }
        self.skip_head();
    }

    fn measure_album(&mut self, analyzer: &mut Analyzer) {
        if self.signal.album_done { return; }
        let Some(track) = self.audio_track.as_ref() else { return; };
        if !track.album.is_empty() && !self.album_tracks.is_empty() {
            match analyzer.report(true, &track.album, &self.album_tracks) {
                None => {
                    self.normalization_status = "Измеряем полный альбом…".into();
                    return;
                }
                Some(result) => {
                    if let Some(level) = result.and_then(|r| r.level) {
                        self.signal.album_done = true;
                        self.apply_level("Альбом", level);
                        return;
                    }
                }
            }
        }
        // Never substitute per-track gain for missing album data. A tagged
        // album without its peak may attenuate but must never boost.
        if self.phase != PlaybackPhase::Playing { return; }
        let tag = |name| self.mpv.as_ref()?.get_property::<String>(name).ok();
        let gain = tag("metadata/by-key/REPLAYGAIN_ALBUM_GAIN").and_then(|value| {
            tagged_gain(&value, tag("metadata/by-key/REPLAYGAIN_ALBUM_PEAK").as_deref())
        });
        self.signal.album_done = true;
        if let Some(gain) = gain {
            self.measured_gain(gain);
            self.normalization_status = format!("Альбом · ReplayGain · {gain:+.1} дБ");
        } else {
            self.normalization_status = "Альбом · нет полного измерения или тегов".into();
        }
    }

    fn apply_level(&mut self, mode: &str, level: Level) {
        self.measured_gain(level.gain_db);
        self.normalization_status = format!("{mode} · {:.1} LUFS · {:+.1} дБ", level.lufs, level.gain_db);
    }

    fn measured_gain(&mut self, gain: f64) {
        // The first play can already be audible by the time analysis finishes.
        // Ease into its static gain. A paused or preloaded deck starts matched.
        if self.phase == PlaybackPhase::Playing && self.mpv.as_ref().and_then(|m| flag(m, "pause")) == Some(false)
            && (self.gain_db - gain).abs() > 0.1 {
            self.signal.ramp = Some(GainRamp { from: self.gain_db, to: gain, started: Instant::now() });
            if gain > self.gain_db.max(0.) && self.eq.enabled { self.apply_eq(); }
        } else { self.set_gain(gain); }
    }

    pub(super) fn ease_gain(&mut self) {
        let Some(ramp) = &self.signal.ramp else { return; };
        let progress = ramp.started.elapsed().as_secs_f64() / 1.2;
        if progress >= 1.0 {
            let relax = ramp.from.max(0.) > ramp.to.max(0.);
            self.gain_db = ramp.to;
            self.signal.ramp = None;
            self.apply_volume();
            if relax && self.eq.enabled { self.apply_eq(); }
        } else {
            self.gain_db = ramp.from + progress * (ramp.to - ramp.from);
            self.apply_volume();
        }
    }

    fn skip_head(&mut self) {
        if !self.processing.trim || self.signal.head_checked || self.fade.is_some() || self.audition.is_some() { return; }
        let Some(edges) = self.signal.edges else { return; };
        // mpv may not publish time-pos until the first sample is played.
        // A deck loaded paused at the start has no running clock yet; explicit
        // seeks and resumed positions have already set head_checked.
        let position = match self.playback_position() {
            Some((pos, true)) => pos,
            None if self.mpv.as_ref().and_then(|m| flag(m, "pause")) == Some(true)
                && self.snapshot().seekable => 0.0,
            _ => return,
        };
        self.signal.head_checked = true;
        if position + 0.05 < edges.lead {
            self.seek_seconds(edges.lead);
            self.signal.offset = edges.lead;
        }
    }

    pub(super) fn end_time(&self, state: &PlaybackState) -> f64 {
        let duration = f64::from(state.duration_s);
        if self.processing.pure || !self.processing.trim || !state.seekable || self.signal.tail_skipped {
            return duration;
        }
        duration - self.signal.edges.map_or(0.0, |e| e.tail)
    }

    pub(super) fn window(&self, state: &PlaybackState, prepared: &Prepared) -> Option<beat::Window> {
        if !self.wants_overlap() || (prepared.same_album && !self.overlap_album) { return None; }
        let deck = prepared.deck.as_ref().filter(|deck| deck.phase == PlaybackPhase::Playing)?;
        let incoming = prepared.duration?;
        let end = self.end_time(state);
        let start = deck.signal.offset;
        let overlap = if self.processing.automatic {
            let shorter = (end - self.signal.offset).min(incoming - start - if self.processing.trim {
                deck.signal.edges.map_or(0.0, |e| e.tail)
            } else { 0.0 });
            automatic_overlap(self.signal.edges, deck.signal.edges, shorter, self.processing.trim)
        } else { self.crossfade_s.min(incoming - start) };
        (overlap > 0.0).then_some(beat::Window { outgoing: f64::from(state.duration_s), incoming, overlap, end, start })
    }

    pub(crate) fn transition_status(&self) -> String {
        if self.processing.pure { return String::new(); }
        let mut status = String::new();
        if self.fidelity.choices.exclusive && (self.processing.automatic || self.crossfade_s > 0.) {
            status.push_str("WASAPI Exclusive: переходы без перекрытия. ");
        }
        if self.processing.night && !self.night_active {
            status.push_str("Ночной режим недоступен в этой сборке mpv. ");
        }
        if self.processing.trim {
            if let Some(e) = self.signal.edges {
                status.push_str(&format!("Тишина: начало {:.1} с · конец {:.1} с. ", e.lead, e.tail));
            } else { status.push_str("Нет данных о тишине. "); }
        }
        if self.processing.automatic {
            if let Some(prepared) = self.prepared.as_ref() {
                if let Some(window) = self.window(&self.snapshot(), prepared) {
                    status.push_str(&format!("Автопереход: до {:.1} с.", window.overlap));
                } else if prepared.same_album && !self.overlap_album {
                    status.push_str("Альбом без перекрытия.");
                }
            }
        }
        status
    }

    pub(super) fn update_night_filter(&mut self) {
        let enabled = self.processing.night && !self.processing.pure;
        if self.night_active == enabled { return; }
        let Some(mpv) = &self.mpv else { return; };
        if enabled {
            self.night_active = mpv.command("af", &["pre", COMPRESSOR]).is_ok();
        } else if mpv.command("af", &["remove", "@night"]).is_ok() {
            self.night_active = false;
        }
    }

    pub(super) fn refresh_duration(prepared: &mut Prepared) {
        if let Some(deck) = &mut prepared.deck {
            deck.take_natural_end();
            if prepared.duration.is_none() && deck.phase == PlaybackPhase::Playing {
                prepared.duration = deck.mpv.as_ref().and_then(|m| prop_f64(m, "duration")).filter(|d| *d > 0.0);
            }
        }
    }

    pub(super) fn skip_tail(&mut self, state: &PlaybackState) {
        if self.end_time(state) >= f64::from(state.duration_s) { return; }
        if self.promote_deck(None) { return; }
        // Use native EOF for the last row too. A seek never manufactures a
        // second queue advance, and a paused restore cannot enter this branch.
        self.seek_seconds(f64::from(state.duration_s));
        self.signal.tail_skipped = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_overlap_respects_attacks_silence_and_short_tracks() {
        let hard = Edges { duration: 90., lead: 0., tail: 0., intro_db: 0., outro_db: 0. };
        let soft = Edges { lead: 2., intro_db: 15., ..hard };
        let blend = |a, b, trim| automatic_overlap(Some(a), Some(b), 90., trim);
        assert!(blend(hard, hard, false) < blend(hard, soft, true));
        assert!((blend(hard, soft, false) - blend(hard, soft, true) - 2.).abs() < 1e-8);
        assert_eq!(automatic_overlap(None, None, 1.8, false), 0.);
        assert_eq!(automatic_overlap(None, None, 8., false), 2.);
    }

    #[test]
    fn missing_or_untrusted_album_peaks_cannot_raise_the_gain() {
        assert_eq!(tagged_gain("9 dB", None), Some(0.));
        assert_eq!(tagged_gain("9 dB", Some("NaN")), Some(0.));
        assert_eq!(tagged_gain("9 dB", Some("1.0")), Some(-1.));
        assert_eq!(tagged_gain("-7 dB", None), Some(-7.));
        assert_eq!(tagged_gain("NaN", Some("0.2")), None);
    }
}
