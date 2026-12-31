//! Share one live audio measurement between the visible artwork and playing queue row.
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Image, Model, ModelNotify, ModelTracker, Rgb8Pixel, SharedPixelBuffer, VecModel};

use crate::{chroma::Chroma, player::{MeterMode, SCOPE_POINTS, VECTOR_RATE, VECTOR_SAMPLES}, vectorscope::{Projection, Vectorscope}, Appearance, AppWindow, Player, VisualStyle, VisualizationMode};

mod art;

pub(super) const EFFECTS: [(VisualizationMode, &str); 9] = [
    (VisualizationMode::Aurora, "aurora"), (VisualizationMode::Orbit, "orbit"),
    (VisualizationMode::Plasma, "plasma"), (VisualizationMode::Galaxy, "galaxy"),
    (VisualizationMode::ScopeDepth, "scope-3d"), (VisualizationMode::SpectralTunnel, "spectral-tunnel"),
    (VisualizationMode::LiquidMetal, "liquid-metal"), (VisualizationMode::NeonThread, "neon-thread"),
    (VisualizationMode::SoundSphere, "sound-sphere"),
];

pub(super) fn style(look: &mut Appearance, mode: VisualizationMode) -> Option<&mut VisualStyle> {
    Some(match mode {
        VisualizationMode::Aurora => &mut look.aurora,
        VisualizationMode::Orbit => &mut look.orbit,
        VisualizationMode::Plasma => &mut look.plasma,
        VisualizationMode::Galaxy => &mut look.galaxy,
        VisualizationMode::ScopeDepth => &mut look.scope_depth,
        VisualizationMode::LiquidMetal => &mut look.liquid_metal,
        VisualizationMode::SpectralTunnel => &mut look.spectral_tunnel,
        VisualizationMode::NeonThread => &mut look.neon_thread,
        VisualizationMode::SoundSphere => &mut look.sound_sphere,
        _ => return None,
    })
}

pub(super) fn bind_previews(ui: &AppWindow, tools: &crate::ToolsWindow) {
    ui.global::<crate::Theme>().on_visual_preview(art::preview);
    tools.global::<crate::Theme>().on_visual_preview(art::preview);
    let settings = tools.as_weak();
    let player = ui.as_weak();
    ui.global::<crate::Theme>().on_configure_visual(move |mode| {
        let (Some(tools), Some(ui)) = (settings.upgrade(), player.upgrade()) else { return };
        let index = EFFECTS.iter().position(|&(m, _)| m == mode).unwrap_or_default();
        tools.global::<crate::Theme>().set_edit_effect(index as i32);
        tools.set_active_panel(11);
        ui.invoke_open_tools();
    });
    let player = ui.as_weak();
    tools.global::<crate::Theme>().on_show_visual(move |mode| {
        if let Some(ui) = player.upgrade() {
            if ui.get_music_mode() { ui.set_stage_mode(mode); } else { ui.set_visualizer_mode(mode); }
        }
    });
}

// mpv delivers measurements in decoder bursts. Ease toward the last real
// measurement on every display tick instead of stepping, then holding it.
struct Envelope { attack: f32, release: f32 }

impl Envelope {
    fn new(elapsed: f32) -> Self {
        Self { attack: 1.0 - (-elapsed / 0.025).exp(), release: 1.0 - (-elapsed / 0.064).exp() }
    }

    fn follow(&self, current: f32, target: f32) -> f32 {
        let delta = target - current;
        if delta.abs() < 0.001 { return target; }
        current + delta * if delta > 0.0 { self.attack } else { self.release }
    }
}

#[derive(Default)]
struct Channel {
    level: f32,
    peak: f32,
    hold: f32,
}

impl Channel {
    fn sample(&mut self, value: f32, elapsed: f32, envelope: &Envelope) {
        self.level = envelope.follow(self.level, value);
        if value > 0.0 && value >= self.peak {
            self.peak = value;
            self.hold = 0.12;
        } else {
            let falling = (elapsed - self.hold).max(0.0);
            self.hold = (self.hold - elapsed).max(0.0);
            self.peak = (self.peak - 2.8 * falling).max(self.level);
        }
    }
}

// A scope trace is one snapshot, not 96 independently changing meter bars.
// Keep the model bound and invalidate the plot once per new audio frame.
struct ScopeFrame {
    samples: RefCell<[f32; SCOPE_POINTS]>,
    notify: ModelNotify,
}

impl Model for ScopeFrame {
    type Data = f32;
    fn row_count(&self) -> usize { SCOPE_POINTS }
    fn row_data(&self, row: usize) -> Option<f32> { self.samples.borrow().get(row).copied() }
    fn model_tracker(&self) -> &dyn ModelTracker { &self.notify }
}

impl ScopeFrame {
    fn replace(&self, samples: [f32; SCOPE_POINTS]) {
        if *self.samples.borrow() != samples {
            *self.samples.borrow_mut() = samples;
            self.notify.reset();
        }
    }
}

// A row is either logarithmic frequency bands or the twelve pitch classes.
// Ping-pong the immutable Slint images instead of allocating pixel storage per tick.
const ROW_TIME: Duration = Duration::from_millis(40);
const HISTORY_ROWS: usize = 120;
const BANDS: usize = 10;

struct Waterfall<const N: usize> {
    front: SharedPixelBuffer<Rgb8Pixel>,
    back: SharedPixelBuffer<Rgb8Pixel>,
    peaks: [f32; N],
    last: Option<Instant>,
}

impl<const N: usize> Waterfall<N> {
    fn new() -> Self {
        let mut front = SharedPixelBuffer::new(N as u32, HISTORY_ROWS as u32);
        front.make_mut_slice().fill(Self::color(0.0));
        let back = SharedPixelBuffer::new(N as u32, HISTORY_ROWS as u32);
        Self { front, back, peaks: [0.0; N], last: None }
    }

    fn color(level: f32) -> Rgb8Pixel {
        const RAMP: [[u8; 3]; 5] = [
            [27, 27, 27], [49, 40, 84], [135, 57, 106], [232, 135, 42], [255, 240, 176],
        ];
        let pos = level.clamp(0.0, 1.0) * 4.0;
        let i = (pos as usize).min(3);
        let channel = |c: usize| {
            let a = f32::from(RAMP[i][c]);
            (a + (f32::from(RAMP[i + 1][c]) - a) * (pos - i as f32)).round() as u8
        };
        Rgb8Pixel::new(channel(0), channel(1), channel(2))
    }

    fn freeze(&mut self) {
        self.last = None;
        self.peaks.fill(0.0);
    }

    fn update(&mut self, now: Instant, samples: [f32; N]) -> Option<Image> {
        let steps = match self.last {
            None => 1,
            Some(last) => ((now - last).as_millis() / ROW_TIME.as_millis()).min(HISTORY_ROWS as u128) as usize,
        };
        // Preserve a short attack that lands between two raster rows.
        for (peak, level) in self.peaks.iter_mut().zip(samples) { *peak = peak.max(level); }
        if steps == 0 { return None; }
        self.last = Some(match self.last {
            Some(last) if steps < HISTORY_ROWS => last + ROW_TIME * steps as u32,
            _ => now,
        });
        let retained = (HISTORY_ROWS - steps) * N;
        let newest = (HISTORY_ROWS - 1) * N;
        let pixels = self.back.make_mut_slice();
        pixels[..retained].copy_from_slice(&self.front.as_slice()[steps * N..]);
        // A delayed UI frame is a gap, not a repeated audio measurement.
        pixels[retained..newest].fill(Self::color(0.0));
        for (p, peak) in pixels[newest..].iter_mut().zip(&mut self.peaks) {
            *p = Self::color(std::mem::take(peak));
        }
        std::mem::swap(&mut self.front, &mut self.back);
        Some(Image::from_rgb8(self.front.clone()))
    }
}

struct NoteWaterfall {
    plot: Waterfall<12>,
    analyzer: Chroma,
    pcm: [f32; 4096],
    levels: [f32; 12],
}

impl NoteWaterfall {
    fn new() -> Self {
        Self { plot: Waterfall::new(), analyzer: Chroma::new(), pcm: [0.0; 4096], levels: [0.0; 12] }
    }

    fn update(&mut self, now: Instant, player: &Player) -> Option<Image> {
        if self.plot.last.is_some_and(|last| now - last < ROW_TIME) { return None; }
        if player.chroma_samples(&mut self.pcm) {
            self.levels = self.analyzer.levels(&self.pcm);
        } else if !self.pcm.iter().any(|s| s.abs() > 1e-6) {
            self.levels.fill(0.0);
        }
        // Decoder reads arrive in bursts. If the last complete PCM window is
        // still valid, retain its analysis rather than drawing a false silence.
        self.plot.update(now, self.levels)
    }
}

// Both axes share a reference: a loud attack must fit immediately, but a quiet
// frame must not suddenly expand. Advance on audio time, not on repaint count.
struct StereoRange { reference: f32, hold: f32 }

impl StereoRange {
    const FLOOR: f32 = 0.32;

    fn new() -> Self { Self { reference: Self::FLOOR, hold: 0.0 } }

    fn follow(&mut self, peak: f32, seconds: f32) -> f32 {
        let target = peak.max(Self::FLOOR);
        if target >= self.reference {
            self.reference = target;
            self.hold = 0.16;
        } else {
            let release = (seconds - self.hold).max(0.0);
            self.hold = (self.hold - seconds).max(0.0);
            if release > 0.0 {
                self.reference = target + (self.reference - target) * (-release / 0.80).exp();
            }
        }
        self.reference
    }
}

struct StereoDisplay {
    plot: Vectorscope,
    range: StereoRange,
    pcm: [[f32; 2]; VECTOR_SAMPLES],
}

struct ArtDisplay {
    plot: art::Art,
    range: StereoRange,
    pcm: Option<Box<[[f32; 2]; VECTOR_SAMPLES]>>,
    last_pcm: Option<Instant>,
}

fn stereo_peak(samples: &[[f32; 2]]) -> f32 {
    samples.iter().fold(0.0_f32, |p, &[l, r]| p.max(l.abs()).max(r.abs()))
}

fn stage_energy(ui: &AppWindow, level: f32, elapsed: f32) {
    if !ui.get_music_mode() { return; }
    let old = ui.get_stage_energy();
    let response = if level > old { 0.055 } else { 0.26 };
    let next = old + (level.clamp(0.0, 1.0) - old) * (1.0 - (-elapsed / response).exp());
    ui.set_stage_energy(next);
}

// The inline and expanded labels share a spindle. Count only time spent
// playing in this view, never the time since the last repaint across a pause.
#[derive(Default)]
struct Turntable {
    degrees: f32,
    last: Option<Instant>,
}

impl Turntable {
    fn advance(&mut self, now: Instant, motion: f32) -> f32 {
        if let Some(previous) = self.last.replace(now) {
            // 33 1/3 rpm at normal animation speed.
            self.degrees = (self.degrees + 200.0 * (now - previous).as_secs_f32() / motion) % 360.0;
        }
        self.degrees
    }

    fn freeze(&mut self) { self.last = None; }
}

#[derive(Default)]
pub(crate) struct Meter {
    active: VisualizationMode,
    vinyl: Turntable,
    paused_since: Option<Instant>,
    last_sample: Option<Instant>,
    channels: [Channel; 2],
    spectrum: Option<Rc<VecModel<f32>>>,
    scope: Option<Rc<ScopeFrame>>,
    waterfall: Option<Waterfall<BANDS>>,
    notes: Option<Box<NoteWaterfall>>,
    vectorscope: Option<Box<StereoDisplay>>,
    art: Option<Box<ArtDisplay>>,
}

impl Meter {
    /// Called by the transport tick so a hidden window needs no animation timer.
    pub(crate) fn sync_mode(&mut self, ui: &AppWindow, player: &mut Player) -> bool {
        let stage = ui.get_music_mode();
        let visible = (stage || ui.get_mode() != crate::Mode::Ultra || ui.get_visualizer_expanded())
            && ui.window().is_visible() && !ui.window().is_minimized();
        let view = if stage { ui.get_stage_mode() } else { ui.get_visualizer_mode() };
        let theme = ui.global::<crate::Theme>();
        let motion = theme.get_motion();
        let playing = ui.get_playing() && !ui.get_playback_busy() && !ui.get_playback_error();
        let artwork = visible && EFFECTS.iter().any(|&(m, _)| m == view);
        if stage {
            let moving = visible && playing && !(artwork && theme.get_look().visual_economy);
            ui.global::<crate::Stage>().set_backdrop_running(moving);
        }
        if visible && view == VisualizationMode::Vinyl && motion > 0.0 && playing {
            theme.set_vinyl_degrees(self.vinyl.advance(Instant::now(), motion));
        } else {
            self.vinyl.freeze();
        }

        // Keep a paused light field across a trip to the tray. Its exposure
        // clock and audio tap must both stop while there is no visible plot.
        if !visible && self.art.is_some() && view == self.active {
            self.last_sample = None;
            player.set_meter_mode(MeterMode::Off);
            return false;
        }
        let mode = if !visible {
            VisualizationMode::Cover
        } else if stage && matches!(view, VisualizationMode::Cover | VisualizationMode::Vinyl) {
            // No plot tap to share; drive the cover light from the stereo meter.
            VisualizationMode::Stereo
        } else if matches!(view, VisualizationMode::Cover | VisualizationMode::Vinyl)
            && ui.get_queue_visible() && ui.get_current_queue_row() >= 0 && motion > 0.0
        {
            // Neither artwork view needs an audio tap of its own.
            VisualizationMode::Spectrum
        } else {
            view
        };
        let tap = match mode {
            VisualizationMode::Cover | VisualizationMode::Vinyl => MeterMode::Off,
            VisualizationMode::Stereo | VisualizationMode::AnalogVu => MeterMode::Stereo,
            VisualizationMode::Scope => MeterMode::Scope,
            VisualizationMode::Chroma => MeterMode::Chroma,
            VisualizationMode::Vectorscope | VisualizationMode::StereoBloom => MeterMode::Vectorscope,
            _ if art::uses_stereo(mode) => MeterMode::Vectorscope,
            _ => MeterMode::Spectrum,
        };
        // A stationary camera still shows real audio, just as in the inline view.
        let suspended = if artwork { !playing || player.processing().pure } else { stage && motion == 0.0 };
        player.set_meter_mode(if suspended { MeterMode::Off } else { tap });
        if mode != self.active {
            match self.active {
                VisualizationMode::Stereo | VisualizationMode::AnalogVu => {
                    self.channels = Default::default();
                    self.publish_stereo(ui);
                }
                VisualizationMode::Spectrum | VisualizationMode::CircularSpectrum => {
                    if let Some(bands) = &self.spectrum {
                        for i in 0..bands.row_count() { bands.set_row_data(i, 0.0); }
                    }
                }
                VisualizationMode::Scope => {
                    if let Some(frame) = &self.scope { frame.replace([0.0; SCOPE_POINTS]); }
                }
                VisualizationMode::Cover | VisualizationMode::Vinyl => {}
                _ => {
                    self.waterfall = None;
                    self.notes = None;
                    self.vectorscope = None;
                    self.art = None;
                    ui.set_visualizer_image(Image::default());
                }
            }
            self.active = mode;
            self.last_sample = None;
        }
        if suspended || (stage && !playing) {
            self.last_sample = None;
            if let Some(plot) = &mut self.waterfall { plot.freeze(); }
            if let Some(notes) = &mut self.notes { notes.plot.freeze(); }
            return false;
        }
        if playing {
            self.paused_since = None;
        } else if self.paused_since.get_or_insert_with(Instant::now).elapsed() >= Duration::from_millis(650) {
            // Let the envelopes decay once, then keep a still frame until playback resumes.
            self.last_sample = None;
            return false;
        }
        !matches!(mode, VisualizationMode::Cover | VisualizationMode::Vinyl)
    }

    pub(crate) fn update(&mut self, ui: &AppWindow, player: &Player) {
        match self.active {
            VisualizationMode::Waterfall => {
                if ui.get_playing() {
                    let waterfall = self.waterfall.get_or_insert_with(Waterfall::new);
                    let levels = player.spectrum_levels();
                    if let Some(image) = waterfall.update(Instant::now(), levels) {
                        stage_energy(ui, levels.iter().copied().fold(0.0, f32::max), ROW_TIME.as_secs_f32());
                        ui.set_visualizer_image(image);
                    }
                } else if let Some(waterfall) = &mut self.waterfall {
                    waterfall.freeze();
                }
            }
            VisualizationMode::Chroma => {
                if ui.get_playing() {
                    let notes = self.notes.get_or_insert_with(|| Box::new(NoteWaterfall::new()));
                    if let Some(image) = notes.update(Instant::now(), player) {
                        if ui.get_music_mode() {
                            let peak = notes.pcm.iter().fold(0.0_f32, |p, s| p.max(s.abs()));
                            stage_energy(ui, peak, ROW_TIME.as_secs_f32());
                        }
                        ui.set_visualizer_image(image);
                    }
                } else if let Some(notes) = &mut self.notes { notes.plot.freeze(); }
            }
            VisualizationMode::Vectorscope | VisualizationMode::StereoBloom => {
                let logical = ui.get_vectorscope_edge();
                if logical <= 0.0 { return; }
                let edge = (logical * ui.window().scale_factor()).round().clamp(32.0, 1024.0) as u32;
                let playing = ui.get_playing();
                let elapsed = if playing { self.elapsed() } else { self.last_sample = None; 0.0 };
                let initial = self.vectorscope.is_none();
                let display = self.vectorscope.get_or_insert_with(|| {
                    let projection = if self.active == VisualizationMode::StereoBloom { Projection::Bloom } else { Projection::MidSide };
                    Box::new(StereoDisplay {
                        plot: Vectorscope::new(edge, projection), range: StereoRange::new(), pcm: [[0.0; 2]; VECTOR_SAMPLES],
                    })
                });
                let resized = display.plot.resize(edge);
                if playing || resized || initial {
                    let samples = if playing { player.vectorscope_samples(&mut display.pcm) } else { &[] };
                    let peak = stereo_peak(samples);
                    let reference = display.range.follow(peak, samples.len() as f32 / VECTOR_RATE as f32);
                    stage_energy(ui, peak / reference, elapsed);
                    ui.set_visualizer_image(display.plot.draw(samples, reference, elapsed));
                }
            }
            VisualizationMode::Scope => {
                let samples = player.scope_samples();
                if ui.get_music_mode() {
                    stage_energy(ui, samples.iter().fold(0.0_f32, |p, s| p.max(s.abs())), self.elapsed());
                }
                self.update_scope(ui, samples);
            }
            VisualizationMode::Stereo | VisualizationMode::AnalogVu => {
                let elapsed = self.elapsed();
                let envelope = Envelope::new(elapsed);
                for (channel, sample) in self.channels.iter_mut().zip(player.meter_levels()) {
                    channel.sample(sample, elapsed, &envelope);
                }
                self.publish_stereo(ui);
                stage_energy(ui, self.channels[0].level.max(self.channels[1].level), elapsed);
            }
            VisualizationMode::Spectrum | VisualizationMode::CircularSpectrum => {
                let elapsed = self.elapsed();
                let samples = player.spectrum_levels();
                self.update_bands(ui, samples, &Envelope::new(elapsed));
                stage_energy(ui, samples.into_iter().fold(0.0, f32::max), elapsed);
            }
            VisualizationMode::Cover | VisualizationMode::Vinyl => {}
            _ => self.update_art(ui, player),
        }
    }

    fn update_art(&mut self, ui: &AppWindow, player: &Player) {
        // The frame timer may fire just before the transport observes a pause or hide.
        if !ui.get_playing() || ui.get_playback_busy() || ui.get_playback_error() || player.processing().pure
            || !ui.window().is_visible() || ui.window().is_minimized() { return; }
        let logical = ui.get_vectorscope_edge();
        if logical <= 0.0 { return; }
        // Only consume PCM when drawing; the tap keeps the unread suffix
        // across skipped ticks. Keep exposure and motion on elapsed time.
        let theme = ui.global::<crate::Theme>();
        let mut look = theme.get_look();
        let interval = Duration::from_millis(if look.visual_economy { 62 } else { 28 });
        let now = Instant::now();
        if self.last_sample.is_some_and(|last| now - last < interval) { return; }
        let elapsed = self.last_sample.replace(now).map_or(1.0 / 30.0, |last| (now - last).as_secs_f32());
        let mode = self.active;
        let style = if look.shared_visuals { look.shared_effect } else { *style(&mut look, mode).unwrap() };
        let edge = art::Art::resolution(mode, logical * ui.window().scale_factor(), look.visual_economy);
        let display = self.art.get_or_insert_with(|| Box::new(ArtDisplay {
            plot: art::Art::new(mode, edge, style), range: StereoRange::new(),
            last_pcm: None,
            pcm: art::uses_stereo(mode)
                .then(|| Box::new([[0.0; 2]; VECTOR_SAMPLES])),
        }));
        let input = if let Some(pcm) = &mut display.pcm {
            let samples = player.vectorscope_samples(pcm);
            if !samples.is_empty() {
                display.last_pcm = Some(now);
            } else if mode != VisualizationMode::Orbit && style.trail_ms == 0
                && display.last_pcm.is_some_and(|last| now - last < Duration::from_millis(250))
            {
                // No new packet is not a silent frame. With no persistence,
                // hold the last snapshot instead of flashing black between bursts.
                return;
            }
            let peak = stereo_peak(samples);
            let reference = display.range.follow(peak, samples.len() as f32 / VECTOR_RATE as f32);
            stage_energy(ui, peak / reference, elapsed);
            art::Input::Stereo(samples, reference)
        } else {
            let bands = player.spectrum_levels();
            stage_energy(ui, bands.into_iter().fold(0.0, f32::max), elapsed);
            art::Input::Bands(bands)
        };
        display.plot.resize(edge);
        let motion = theme.get_motion();
        let speed = if motion > 0.0 { look.visual_speed as f32 / (100.0 * motion) } else { 0.0 };
        ui.set_visualizer_image(display.plot.draw(input, elapsed, speed, style));
    }

    fn elapsed(&mut self) -> f32 {
        let now = Instant::now();
        self.last_sample.replace(now).map_or(1.0 / 60.0, |last| (now - last).as_secs_f32())
    }

    fn update_scope(&mut self, ui: &AppWindow, samples: [f32; SCOPE_POINTS]) {
        if let Some(frame) = &self.scope {
            frame.replace(samples);
        } else {
            let frame = Rc::new(ScopeFrame { samples: RefCell::new(samples), notify: Default::default() });
            ui.set_scope_samples(frame.clone().into());
            self.scope = Some(frame);
        }
    }

    fn update_bands(&mut self, ui: &AppWindow, samples: [f32; 10], envelope: &Envelope) {
        // Bind once and notify only changed bars, without replacing the repeater every frame.
        let bands = self.spectrum.get_or_insert_with(|| {
            let model = Rc::new(VecModel::from(vec![0.0; samples.len()]));
            ui.set_spectrum_levels(model.clone().into());
            model
        });
        for (i, sample) in samples.into_iter().enumerate() {
            let old = bands.row_data(i).unwrap_or_default();
            let level = envelope.follow(old, sample);
            if level != old { bands.set_row_data(i, level); }
        }
    }

    fn publish_stereo(&self, ui: &AppWindow) {
        let [left, right] = &self.channels;
        ui.set_meter_left(left.level);
        ui.set_meter_right(right.level);
        ui.set_peak_left(left.peak);
        ui.set_peak_right(right.peak);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hidden_or_paused_stage_keeps_its_frame_and_resumes_at_the_new_quality() {
        let (ui, advance) = crate::tests::offscreen_player();
        let mut player = Player::open(crate::player::PlayerOptions { null_audio: true });
        let mut meter = Meter::default();
        ui.window().set_size(slint::PhysicalSize::new(1040, 738));
        ui.set_music_mode(true);
        ui.set_stage_mode(VisualizationMode::LiquidMetal);
        ui.set_playing(true);
        advance(30);
        ui.window().take_snapshot().unwrap();
        advance(30);
        assert!(meter.sync_mode(&ui, &mut player));
        meter.update(&ui, &player);
        let full = ui.get_visualizer_image().size();
        assert!(full.width > 128);
        ui.set_playing(false);
        assert!(!meter.sync_mode(&ui, &mut player));
        ui.global::<crate::Theme>().set_look(Appearance { visual_economy: true, ..Appearance::default() });
        meter.update(&ui, &player);
        assert_eq!(ui.get_visualizer_image().size(), full);
        ui.hide().unwrap();
        ui.set_playing(true);
        assert!(!meter.sync_mode(&ui, &mut player));
        assert_eq!(ui.get_visualizer_image().size(), full);
        ui.show().unwrap();
        assert!(meter.sync_mode(&ui, &mut player));
        meter.update(&ui, &player);
        let reduced = ui.get_visualizer_image().size();
        assert!(reduced.width > 0 && reduced.width < full.width);
    }

    #[test]
    fn showing_an_effect_from_settings_targets_the_visible_player() {
        let (ui, _) = crate::tests::offscreen_player();
        let tools = crate::ToolsWindow::new().unwrap();
        bind_previews(&ui, &tools);
        let theme = tools.global::<crate::Theme>();
        theme.invoke_show_visual(VisualizationMode::SoundSphere);
        assert_eq!(ui.get_visualizer_mode(), VisualizationMode::SoundSphere);
        ui.set_music_mode(true);
        theme.invoke_show_visual(VisualizationMode::NeonThread);
        assert_eq!(ui.get_stage_mode(), VisualizationMode::NeonThread);
        assert_eq!(ui.get_visualizer_mode(), VisualizationMode::SoundSphere);
    }

    #[test]
    fn vinyl_resumes_at_the_same_angle_even_after_a_long_pause() {
        let mut disc = Turntable::default();
        let start = Instant::now();
        disc.advance(start, 1.0);
        let stopped = disc.advance(start + Duration::from_millis(450), 1.0);
        assert!((stopped - 90.0).abs() < 0.001);
        disc.freeze();
        let resume = start + Duration::from_secs(60);
        assert_eq!(disc.advance(resume, 1.5), stopped);
        let next = disc.advance(resume + Duration::from_millis(2250), 1.5);
        assert!((next - 30.0).abs() < 0.001);
    }

    #[test]
    fn vectorscope_range_holds_a_peak_then_recovers_on_audio_time() {
        let mut a = StereoRange::new();
        assert_eq!(a.follow(1.25, 0.01), 1.25);
        assert_eq!(a.follow(0.01, 0.13), 1.25);
        assert_eq!(a.follow(0.01, 0.0), 1.25);
        let after = a.follow(0.10, 0.8);
        assert!((0.63..0.71).contains(&after));
        let mut b = StereoRange::new();
        b.follow(1.25, 0.01);
        for _ in 0..93 { b.follow(0.10, 0.01); }
        assert!((b.reference - after).abs() < 1e-5);
        assert_eq!(b.follow(1.6, 0.01), 1.6);
    }

    #[test]
    fn waterfall_scrolls_old_energy_up_and_preserves_attacks_between_rows() {
        let mut plot = Waterfall::new();
        let start = Instant::now();
        let mut bass = [0.0; BANDS];
        bass[0] = 0.75;
        let mut high = [0.0; BANDS];
        high[BANDS - 1] = 1.0;
        plot.update(start, bass);
        assert!(plot.update(start + ROW_TIME / 2, high).is_none());
        plot.update(start + ROW_TIME, [0.0; BANDS]);
        // Skip one row: a delayed tick must not stretch the burst across the gap.
        plot.update(start + ROW_TIME * 3, bass);
        let rows = plot.front.as_slice().chunks_exact(BANDS).rev().take(4).collect::<Vec<_>>();
        assert_eq!(rows[0][0], Waterfall::<BANDS>::color(0.75));
        assert!(rows[1].iter().all(|&pixel| pixel == Waterfall::<BANDS>::color(0.0)));
        assert_eq!(rows[2][BANDS - 1], Waterfall::<BANDS>::color(1.0));
        assert_eq!(rows[2][0], Waterfall::<BANDS>::color(0.0));
        assert_eq!(rows[3][0], Waterfall::<BANDS>::color(0.75));
    }
}
