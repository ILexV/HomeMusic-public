//! CPU light field for the artwork views. One scalar exposure plane holds the
//! trail; only the final pass colours it. The two RGB buffers alternate because
//! Slint can still be displaying the previous frame when we paint the next one.
use std::f32::consts::TAU;

use slint::{Image, Rgb8Pixel, SharedPixelBuffer};

use super::{Envelope, BANDS};
use crate::{VisualStyle, VisualizationMode as Mode};

// Spectral ramps run from the unlit background through body and halo to hot cores.
const ICE: [u32; 6] = [0x030918, 0x182d76, 0x1467ad, 0x29cbdf, 0x95fff1, 0xf9ffff];
const SUNSET: [u32; 6] = [0x10061e, 0x471555, 0xa52168, 0xf15555, 0xffb553, 0xfff6c9];
const POLAR: [u32; 6] = [0x04071a, 0x322471, 0x7855ce, 0x1ac7b1, 0x71ffc9, 0xe4fff5];
const COSMOS: [u32; 6] = [0x07061a, 0x22245f, 0x525ced, 0xb468ff, 0xffa0cc, 0xfff8da];
const CHROME: [u32; 6] = [0x050912, 0x1b2138, 0x4b5d76, 0xadb8ca, 0xe7ddd5, 0xffffff];
const NEON: [u32; 6] = [0x070414, 0x291465, 0x822ee3, 0xfa439d, 0xffac9d, 0xfff7ed];
const ABYSS: [u32; 6] = [0x020717, 0x22177a, 0x3259ff, 0x04bed2, 0x83ffca, 0xfaffde];

pub(super) fn uses_stereo(mode: Mode) -> bool {
    matches!(mode, Mode::Orbit | Mode::ScopeDepth | Mode::NeonThread)
}

fn ramp(mode: Mode, palette: i32) -> [Rgb8Pixel; 256] {
    let stops = match palette {
        1 => ICE,
        2 => SUNSET,
        3 => POLAR,
        4 => COSMOS,
        5 => CHROME,
        _ => match mode {
            Mode::Aurora => POLAR,
            Mode::Orbit | Mode::ScopeDepth => ICE,
            Mode::Plasma => SUNSET,
            Mode::Galaxy | Mode::SoundSphere => COSMOS,
            Mode::NeonThread => NEON,
            Mode::SpectralTunnel => ABYSS,
            _ => CHROME,
        },
    };
    std::array::from_fn(|n| {
        let i = (n / 51).min(4);
        let t = (n - i * 51) as u32;
        let channel = |shift: u32| {
            let a = (stops[i] >> shift) & 255;
            let b = (stops[i + 1] >> shift) & 255;
            ((a * (51 - t) + b * t) / 51) as u8
        };
        Rgb8Pixel::new(channel(16), channel(8), channel(0))
    })
}

struct Film {
    edge: usize,
    light: Vec<u16>,
    halo: Vec<u8>,
    buffers: [SharedPixelBuffer<Rgb8Pixel>; 2],
    front: usize,
}

impl Film {
    fn new(edge: usize) -> Self {
        Self {
            edge, light: vec![0; edge * edge], halo: vec![0; (edge / 4 + 2).pow(2)],
            buffers: std::array::from_fn(|_| SharedPixelBuffer::new(edge as u32, edge as u32)), front: 0,
        }
    }

    fn fade(&mut self, seconds: f32, trail_ms: i32) {
        if trail_ms == 0 {
            self.light.fill(0);
        } else {
            // The slider specifies the time to 5% brightness, independent of FPS.
            let factor = (65536.0 * (-3000.0 * seconds / trail_ms as f32).exp()) as u32;
            for v in &mut self.light { *v = (u32::from(*v) * factor >> 16) as u16; }
        }
    }

    fn spot(&mut self, x: f32, y: f32, level: f32) {
        let half = (self.edge - 1) as f32 * 0.5;
        let (x, y) = ((1.0 + x) * half, (1.0 + y) * half);
        if x < 0.0 || y < 0.0 || x >= 2.0 * half || y >= 2.0 * half { return; }
        let i = y as usize * self.edge + x as usize;
        let (a, b) = (x.fract(), y.fract());
        let power = level * 65535.0;
        for (offset, weight) in [(0, 1.0 - b), (self.edge, b)] {
            let pair = &mut self.light[i + offset..i + offset + 2];
            pair[0] = pair[0].max((power * weight * (1.0 - a)) as u16);
            pair[1] = pair[1].max((power * weight * a) as u16);
        }
    }

    fn line(&mut self, from: (f32, f32), to: (f32, f32), level: f32) {
        let (dx, dy) = (to.0 - from.0, to.1 - from.1);
        let steps = (dx.abs().max(dy.abs()) * self.edge as f32 * 0.64).ceil() as usize;
        for i in 1..=steps.max(1) {
            let f = i as f32 / steps.max(1) as f32;
            self.spot(from.0 + dx * f, from.1 + dy * f, level);
        }
    }

    fn develop(&mut self, palette: &[Rgb8Pixel; 256], glow: i32) -> Image {
        self.front ^= 1;
        let pixels = self.buffers[self.front].make_mut_slice();
        if glow == 0 {
            for (dst, &src) in pixels.iter_mut().zip(&self.light) { *dst = palette[(src >> 8) as usize]; }
        } else {
            // Pool highlights at quarter resolution. Interpolate the bloom in
            // fixed point; the dark one-cell gutter also handles edge pixels.
            let stride = self.edge / 4 + 2;
            self.halo.fill(0);
            for (y, row) in self.light.chunks_exact(self.edge).enumerate() {
                let start = (y / 4 + 1) * stride + 1;
                for (dst, group) in self.halo[start..].iter_mut().zip(row.chunks_exact(4)) {
                    let peak = group[0].max(group[1]).max(group[2]).max(group[3]);
                    *dst = (*dst).max((peak >> 8) as u8);
                }
            }
            let gain = glow as u32 * 2;
            for (y, (row, light)) in pixels.chunks_exact_mut(self.edge).zip(self.light.chunks_exact(self.edge)).enumerate() {
                let v = ((y + 2) % 4) as u32;
                let top = &self.halo[(y + 2) / 4 * stride..];
                let bottom = &top[stride..];
                let column = |i: usize| u32::from(top[i]) * (4 - v) + u32::from(bottom[i]) * v;
                let mut left = column(0);
                let mut right = column(1);
                for (x, (dst, &value)) in row.iter_mut().zip(light).enumerate() {
                    let u = ((x + 2) % 4) as u32;
                    if u == 0 { left = right; right = column((x + 2) / 4 + 1); }
                    let halo = (left * (4 - u) + right * u) >> 4;
                    let base = u32::from(value >> 8);
                    let lit = base + ((255 - base) * gain * halo >> 16);
                    *dst = palette[lit as usize];
                }
            }
        }
        Image::from_rgb8(self.buffers[self.front].clone())
    }
}

#[derive(Default)]
struct Sound {
    bands: [f32; BANDS],
    bass_floor: f32,
    kick: f32,
    balance: f32,
    width: f32,
    power: f32,
}

impl Sound {
    fn spectrum(&mut self, samples: [f32; BANDS], elapsed: f32) {
        let env = Envelope::new(elapsed);
        for (band, sample) in self.bands.iter_mut().zip(samples) { *band = env.follow(*band, sample); }
        let bass = self.bands[0].max(self.bands[1]);
        self.kick = (self.kick * (-elapsed / 0.20).exp()).max(((bass - self.bass_floor) * 2.6).clamp(0.0, 1.0));
        self.bass_floor += (bass - self.bass_floor) * (1.0 - (-elapsed / 0.38).exp());
        self.power = self.bands.iter().sum::<f32>() / BANDS as f32;
    }

    fn stereo(&mut self, samples: &[[f32; 2]], reference: f32, elapsed: f32) {
        let (mut left, mut right, mut side) = (0.0, 0.0, 0.0);
        for &[l, r] in samples { left += l * l; right += r * r; side += (l - r).powi(2); }
        let energy = left + right;
        let weight = 1.0 - (-elapsed / 0.085).exp();
        let power = (energy / samples.len().max(1) as f32).sqrt() / reference;
        self.power += (power.min(1.0) - self.power) * weight;
        if energy > 0.00001 {
            self.balance += ((right - left) / energy - self.balance) * weight;
            self.width += (side / (2.0 * energy) - self.width) * weight;
        }
    }
}

pub(super) struct Art {
    mode: Mode,
    film: Film,
    sound: Sound,
    phase: f32,
    palette: [Rgb8Pixel; 256],
    palette_id: i32,
    tunnel: Option<Box<Tunnel>>,
}

impl Art {
    pub(super) fn resolution(mode: Mode, physical: f32, economy: bool) -> usize {
        let field = matches!(mode, Mode::Plasma | Mode::LiquidMetal | Mode::Aurora);
        let limit = match (field, economy) {
            (true, true) => 128, (true, false) => 256,
            (false, true) => 224, (false, false) => 416,
        };
        (physical as usize).clamp(64, limit).next_multiple_of(32)
    }

    pub(super) fn new(mode: Mode, edge: usize, style: VisualStyle) -> Self {
        Self { mode, film: Film::new(edge), sound: Sound::default(), phase: 0.0,
            palette: ramp(mode, style.palette), palette_id: style.palette,
            tunnel: (mode == Mode::SpectralTunnel).then(Box::default) }
    }

    pub(super) fn resize(&mut self, edge: usize) {
        if self.film.edge != edge { self.film = Film::new(edge); }
    }

    pub(super) fn draw(&mut self, input: Input<'_>, elapsed: f32, speed: f32, style: VisualStyle) -> Image {
        self.expose(input, elapsed, speed, style.trail_ms);
        if self.palette_id != style.palette {
            self.palette_id = style.palette;
            self.palette = ramp(self.mode, style.palette);
        }
        self.film.develop(&self.palette, style.glow)
    }

    fn expose(&mut self, input: Input<'_>, elapsed: f32, speed: f32, trail_ms: i32) {
        let (stereo, reference) = match input {
            Input::Bands(bands) => {
                self.sound.spectrum(bands, elapsed);
                (&[][..], 1.0)
            }
            Input::Stereo(samples, reference) => {
                self.sound.stereo(samples, reference, elapsed);
                (samples, reference)
            }
        };
        // The motion control never stretches the audio envelopes or the trail.
        let travel = elapsed.min(0.12) * speed;
        if self.sound.power > 0.001 {
            self.phase += travel * (0.48 + 0.72 * self.sound.power);
        }
        self.film.fade(elapsed, trail_ms);
        match self.mode {
            Mode::Aurora => aurora(&mut self.film, &self.sound, self.phase),
            Mode::Orbit => orbit(&mut self.film, &self.sound, self.phase),
            Mode::Plasma => field(&mut self.film, &self.sound, self.phase, false),
            Mode::Galaxy => galaxy(&mut self.film, &self.sound, self.phase),
            Mode::ScopeDepth => scope(&mut self.film, stereo, reference, self.phase),
            Mode::LiquidMetal => field(&mut self.film, &self.sound, self.phase, true),
            Mode::SpectralTunnel => self.tunnel.as_mut().unwrap().draw(&mut self.film, &self.sound, self.phase, travel),
            Mode::NeonThread => thread(&mut self.film, stereo, reference, self.phase),
            Mode::SoundSphere => sphere(&mut self.film, &self.sound, self.phase),
            _ => unreachable!(),
        }
    }
}

pub(super) enum Input<'a> {
    Bands([f32; BANDS]),
    Stereo(&'a [[f32; 2]], f32),
}

// The pop-up and settings use the actual renderer at thumbnail scale. This
// deterministic stereo chord is only a preview and never opens an audio tap.
pub(super) fn preview(mode: Mode, style: VisualStyle, edge: i32) -> Image {
    let mut art = Art::new(mode, edge as usize, style);
    art.phase = 1.4;
    if uses_stereo(mode) {
        let chord: [[f32; 2]; 160] = std::array::from_fn(|i| {
            let t = i as f32 * TAU / 80.0;
            [(3.0 * t).sin() * 0.77, (4.0 * t + 0.6).sin() * 0.85]
        });
        for _ in 0..4 { art.expose(Input::Stereo(&chord, 1.0), 0.09, 1.0, style.trail_ms); }
    } else {
        let frames = if mode == Mode::SpectralTunnel { 14 } else { 4 };
        for i in 0..frames {
            let bands = [0.35 + 0.16 * (i % 4) as f32, 0.6, 0.5, 0.42, 0.82, 0.24, 0.62, 0.73, 0.25, 0.5];
            art.expose(Input::Bands(bands), 0.09, 1.0, style.trail_ms);
        }
    }
    art.film.develop(&art.palette, style.glow)
}

fn band_at(bands: &[f32; BANDS], position: f32) -> f32 {
    let p = position * (BANDS - 1) as f32;
    let i = (p as usize).min(BANDS - 2);
    bands[i] + (bands[i + 1] - bands[i]) * (p - i as f32)
}

fn aurora(film: &mut Film, sound: &Sound, t: f32) {
    let step = 2.0 / film.edge as f32;
    for x in 0..film.edge {
        let u = x as f32 * step - 1.0;
        // Fold three curtains at different depths. Each spans its own
        // frequency range; overlapping rays transmit the light behind them.
        let curtains: [_; 3] = std::array::from_fn(|n| {
            let f = n as f32;
            let p = t * (0.72 + 0.13 * f) + f * 2.05;
            let strength = 0.40 * sound.bands[n * 3] + 0.60 * band_at(&sound.bands, (f + 0.5 * (u + 1.0)) / 3.0);
            let fold = (u * 5.0 - p).sin();
            let base = 0.02 + 0.17 * f + (2.7 * u + p + 0.7 * fold).sin() * (0.17 + 0.22 * strength)
                + 0.05 * (13.0 * u - p + fold).sin();
            let rays = (0.79 + 0.15 * (89.0 * u + 9.0 * fold).sin() + 0.06 * (151.0 * u - t).cos())
                * (0.26 + 0.38 * strength + 0.17 * f) * (1.0 - 0.78 * u.powi(6));
            let height = 0.12 + 0.36 * strength + 0.08 * fold;
            (base, rays, height.recip())
        });
        for (y, dst) in film.light[x..].iter_mut().step_by(film.edge).enumerate() {
            let v = y as f32 * step - 1.0;
            let mut light = 0.0;
            for &(base, rays, falloff) in &curtains {
                let distance = base - v;
                if distance < -0.13 { continue; }
                let d = distance * if distance < 0.0 { 37.0 } else { falloff };
                let hem = distance * 65.0;
                let value = rays * (0.65 / (1.0 + d * d) + 0.53 / (1.0 + hem * hem));
                light += (1.0 - light) * value;
            }
            *dst = (*dst).max((65535.0 * light) as u16);
        }
    }
}

fn orbit(film: &mut Film, sound: &Sound, t: f32) {
    // Mid/side energy opens each ring, channel balance turns the planes.
    // Perspective, rim lighting and the bright passing heads convey depth.
    let segments = (film.edge / 2).clamp(64, 192);
    for n in 0..3 {
        let f = n as f32;
        let tilt = 0.21 + 0.53 * sound.width + 0.13 * (t * 0.7 + f).sin();
        let radius = 0.43 + 0.15 * f + 0.15 * sound.power;
        let (sin, cos) = (f * TAU / 3.0 + sound.balance * 0.96 + 0.24 * t).sin_cos();
        let spin = if n == 1 { -1.0 } else { 1.0 };
        let head = t * (2.7 - f * 0.5) * spin + f;
        let depth_scale = (1.0 - tilt * tilt).sqrt();
        let mut previous = None;
        for i in 0..=segments {
            let angle = i as f32 * TAU / segments as f32;
            let (y, x) = (head - angle * spin).sin_cos();
            let depth = y * depth_scale;
            let distortion = 1.0 + 0.065 * sound.width * (3.0 * angle + t).sin();
            let scale = radius * distortion / (1.0 - 0.18 * depth);
            let (u, v) = (x * scale, y * tilt * scale);
            let point = (u * cos - v * sin, u * sin + v * cos);
            let age = angle % (TAU / 2.0);
            let light = (0.80 + 0.48 * depth) * (0.84 + 1.65 / (1.0 + 25.0 * age * age));
            if let Some(start) = previous { film.line(start, point, light); }
            previous = Some(point);
        }
    }
    let radius = 0.035 + 0.085 * sound.power;
    for i in 0..64 {
        let (y, x) = (i as f32 * TAU / 64.0).sin_cos();
        film.spot(radius * x, radius * y, 1.25);
    }
}

const RINGS: usize = 12;

#[derive(Default)]
struct Tunnel {
    rows: [[f32; BANDS]; RINGS],
    head: usize,
    fraction: f32,
}

impl Tunnel {
    fn draw(&mut self, film: &mut Film, sound: &Sound, phase: f32, travel: f32) {
        // The mouth is live. As it recedes, freeze the actual spectrum of
        // that instant; never redraw history with the current frequencies.
        self.fraction += travel * 8.0;
        while self.fraction >= 1.0 {
            self.fraction -= 1.0;
            self.head = (self.head + 1) % RINGS;
            if self.fraction >= 1.0 { self.rows[self.head].fill(0.0); }
        }
        self.rows[self.head] = sound.bands;
        let segments = (film.edge / 24).clamp(6, 16) * 8;
        let bend = (0.24 * (phase * 0.71).sin(), 0.20 * (phase * 0.83).cos());
        let mut rails = [(0.0, 0.0); 8];
        for age in 0..RINGS {
            let bands = &self.rows[(self.head + RINGS - age) % RINGS];
            let d = (age as f32 + self.fraction - 1.0).max(0.0);
            let scale = 1.0 / (1.0 + 0.24 * d + 0.039 * d * d);
            let center = (bend.0 * (1.0 - scale), bend.1 * (1.0 - scale));
            let turn = 0.42 * phase + 0.13 * d;
            let mut previous = None;
            for i in 0..=segments {
                let a = i as f32 / segments as f32;
                let band = band_at(bands, (2.0 * a - 1.0).abs());
                let (y, x) = (a * TAU + turn).sin_cos();
                let radius = scale * (0.69 + 0.28 * band);
                let point = (center.0 + radius * x, center.1 + radius * y);
                let light = (0.20 + 1.25 * scale) * (0.61 + 0.80 * band);
                if let Some(start) = previous { film.line(start, point, light); }
                previous = Some(point);
                if i < segments && i % (segments / 8) == 0 {
                    let rail = &mut rails[i * 8 / segments];
                    if age > 0 { film.line(*rail, point, 0.38 * light); }
                    *rail = point;
                }
            }
        }
    }
}

// A short triggered stereo oscilloscope swept across a curved focal plane.
// The mid channel lifts the filament and the side channel pulls it in depth.
fn thread(film: &mut Film, samples: &[[f32; 2]], reference: f32, phase: f32) {
    const SPAN: usize = 112;
    let recent = &samples[samples.len().saturating_sub(SPAN + 56)..];
    if recent.len() < 2 { return; }
    let count = recent.len().min(SPAN);
    let start = recent[..recent.len() - count + 1].windows(2).rposition(|p| {
        p[0][0] <= 0.0 && p[1][0] > 0.0
    }).unwrap_or(recent.len() - count);
    let trace = &recent[start..start + count];
    if trace.iter().all(|&[l, r]| l == 0.0 && r == 0.0) { return; }
    let tilt = 0.22 * (phase * 0.8).sin();
    let gain = 0.5 / reference;
    let mut previous = None;
    for (i, &[l, r]) in trace.iter().enumerate() {
        let u = 2.0 * i as f32 / (count - 1) as f32 - 1.0;
        let mid = (l + r) * gain;
        let side = (r - l) * gain;
        let (sin, cos) = (1.4 * u + phase).sin_cos();
        let depth = 0.75 * side + 0.25 * mid * sin;
        let perspective = 1.0 / (1.0 - 0.13 * depth);
        let point = ((0.81 * u + 0.09 * depth) * perspective,
            (tilt * u - 0.62 * mid + 0.37 * side * cos) * perspective);
        if let Some(start) = previous { film.line(start, point, 1.53 + 0.67 * depth); }
        previous = Some(point);
    }
}

fn sphere(film: &mut Film, sound: &Sound, phase: f32) {
    // Equal spacing along a meridian; shorten each parallel's population
    // towards the poles. A rotation recurrence avoids per-particle trig.
    let parallels = (film.edge / 7).clamp(14, 44);
    let (pitch, up) = (0.48 + 0.26 * (phase * 0.62).sin()).sin_cos();
    let (roll, right) = (0.34 * phase + 0.4).sin_cos();
    for row in 0..parallels {
        let v = (row as f32 + 0.5) / parallels as f32;
        let (latitude, span) = ((v - 0.5) * TAU * 0.5).sin_cos();
        let level = band_at(&sound.bands, v);
        let count = (2.0 * parallels as f32 * span).round() as usize;
        let (dy, dx) = (TAU / count as f32).sin_cos();
        let (mut z, mut x) = (2.4 * row as f32 + phase * 0.8 + 0.55 * level).sin_cos();
        let radius = 0.51 + 0.18 * level + 0.14 * sound.kick;
        for i in 0..count {
            let ripple = level * 0.064 * x * (4.0 * x * x - 3.0);
            let size = radius + ripple;
            let y = latitude * up - span * z * pitch;
            let depth = latitude * pitch + span * z * up;
            let scale = size / (1.0 - 0.23 * depth);
            let light = (0.86 + 0.65 * depth) * (0.83 + 0.68 * level);
            let glint = if (i + row) % 9 == 0 { 1.5 } else { 1.0 };
            film.spot((span * x * right - y * roll) * scale, (span * x * roll + y * right) * scale, light * glint);
            (x, z) = (x * dx - z * dy, z * dx + x * dy);
        }
    }
}

fn galaxy(film: &mut Film, sound: &Sound, t: f32) {
    // Stable dust coordinates: a beat opens the spiral without re-seeding it.
    let mut seed = 723147u32;
    let mut noise = || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (seed >> 8) as f32 / 16777216.0 - 0.5
    };
    let spread = 0.67 + 0.19 * sound.kick + 0.10 * sound.power;
    for i in 0..1650 {
        let f = i as f32 / 1650.0;
        let radius = f * spread;
        let angle = (i % 3) as f32 * TAU / 3.0 - 6.8 * f + t * 0.38 + 0.6 * sound.kick * f + noise() * 0.65;
        let (sin, cos) = angle.sin_cos();
        let x = radius * cos + noise() * 0.08;
        let y = radius * sin + noise() * 0.08;
        let light = (0.8 + noise()) * (1.16 - 0.65 * f + 0.5 * sound.bands[i % BANDS]);
        film.spot(x, y * 0.75 - x * 0.22, light);
    }
}

fn scope(film: &mut Film, samples: &[[f32; 2]], reference: f32, phase: f32) {
    // Mid/side plus a delayed mid coordinate gives mono a real depth axis,
    // without introducing a synthetic time ramp across decoder packet seams.
    let (sin, cos) = (phase * 0.62 + 0.58).sin_cos();
    let mut previous = None;
    let scale = 0.5 / reference;
    for (i, &[l, r]) in samples.iter().enumerate() {
        let [a, b] = samples[i.saturating_sub(7)];
        let side = (r - l) * scale;
        let mid = (r + l) * scale;
        let delay = (a + b) * scale;
        let z = delay * cos - side * sin;
        let perspective = 0.62 / (1.0 - 0.18 * z);
        let point = ((side * cos + delay * sin) * perspective, (0.36 * z - 0.90 * mid) * perspective);
        if l != 0.0 || r != 0.0 || delay != 0.0 || previous.is_some() {
            film.line(previous.unwrap_or(point), point, 1.28 + 0.56 * z);
        }
        previous = (l != 0.0 || r != 0.0 || delay != 0.0).then_some(point);
    }
}

// Three travelling ripples. Plasma colours their interference pattern. The
// metal surface instead reflects a striped lightbox using the local slope.
fn field(film: &mut Film, sound: &Sound, t: f32, metal: bool) {
    let step = 2.0 / film.edge as f32;
    // A low-frequency attack expands the whole reflective surface, not
    // just one ripple. The slower envelope keeps the dome under sustained bass.
    let pressure = if metal { 0.34 * sound.kick + 0.14 * sound.bands[0].max(sound.bands[1]) } else { 0.0 };
    let waves: [(f32, f32, f32, f32); 3] = std::array::from_fn(|i| {
        let f = i as f32;
        let p = 0.45 * t + 2.1 * f;
        let size = 0.55 + 0.28 * sound.bands[i * 3];
        (size * p.cos(), size * (p * 1.3).sin(), (5.0 + 1.6 * f + 1.8 * sound.bands[3 * i + 1]) / (1.0 + pressure),
            t * (1.0 + f * 0.35) + sound.bands[3 * i + 2] * 1.35)
    });
    for (y, row) in film.light.chunks_exact_mut(film.edge).enumerate() {
        let v = y as f32 * step - 1.0;
        for (x, dst) in row.iter_mut().enumerate() {
            let u = x as f32 * step - 1.0;
            let mut sum = 0.0;
            for &(cx, cy, k, phase) in &waves {
                let (dx, dy) = (u - cx, v - cy);
                let r = (dx * dx + dy * dy + 0.025).sqrt();
                let wave = (r * k - phase).cos();
                sum += if metal { wave * (0.35 * dx + 0.9 * dy) / r } else { wave };
            }
            let value = if metal {
                let dome = pressure * (0.85 * v + 0.42 * u) / (0.20 + u * u + v * v);
                let reflection = (sum * 1.45 + 1.6 * v + 0.36 * u + 3.4 * dome).sin();
                let highlight = (8.0 - 2.5 * sound.bands[9]) * (reflection - 0.48);
                0.08 + 0.44 * reflection.abs().powi(3) + (0.85 + 0.48 * pressure) / (1.0 + highlight * highlight)
            } else {
                let charge = 0.5 + sum / 6.0;
                0.065 + charge * charge * (0.75 + 0.64 * sound.power) + 0.14 * (sum * 2.5 + t).cos()
            };
            let vignette = 1.0 - 0.29 * (u * u + v * v);
            *dst = (*dst).max((65535.0 * value * vignette) as u16);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn energy_radius(film: &Film) -> f32 {
        let mut weighted = 0.0;
        let mut energy = 0.0;
        let mid = (film.edge - 1) as f32 * 0.5;
        for (i, &v) in film.light.iter().enumerate() {
            let dx = (i % film.edge) as f32 - mid;
            let dy = (i / film.edge) as f32 - mid;
            weighted += (dx * dx + dy * dy) * v as f32;
            energy += v as f32;
        }
        (weighted / energy).sqrt()
    }

    #[test]
    fn bass_opens_the_galaxy_more_than_an_identical_treble_hit() {
        let hit = |band: usize| {
            let mut art = Art::new(Mode::Galaxy, 96, VisualStyle::default());
            let mut bands = [0.0; BANDS];
            bands[band] = 1.0;
            art.expose(Input::Bands(bands), 0.04, 0.0, 0);
            energy_radius(&art.film)
        };
        assert!(hit(0) > 1.15 * hit(8));
    }

    #[test]
    fn redistributing_energy_changes_ribbons_and_fields_even_without_animation() {
        for mode in [Mode::Aurora, Mode::Plasma, Mode::LiquidMetal] {
            let image = |band: usize| {
                let mut art = Art::new(mode, 64, VisualStyle::default());
                let mut bands = [0.0; BANDS];
                bands[band] = 0.85;
                art.expose(Input::Bands(bands), 0.05, 0.0, 0);
                art.film.light
            };
            let (bass, high) = (image(0), image(6));
            let changed = bass.iter().zip(high).filter(|(a, b)| a.abs_diff(*b) > 1500).count();
            assert!(changed > 400, "{mode:?} ignores the spectrum");
        }
    }

    #[test]
    fn stereo_effects_distinguish_opposite_phase_at_equal_rms() {
        for mode in [Mode::Orbit, Mode::ScopeDepth, Mode::NeonThread] {
            let trace = |sign: f32| {
                let mut art = Art::new(mode, 96, VisualStyle::default());
                let pcm: [[f32; 2]; 120] = std::array::from_fn(|n| {
                    let v = (n as f32 * 0.21).sin();
                    [v, sign * v]
                });
                art.expose(Input::Stereo(&pcm, 1.0), 0.10, 0.0, 0);
                art.film.light
            };
            let (mono, opposite) = (trace(1.0), trace(-1.0));
            assert!(opposite.iter().any(|&v| v > 20000));
            assert!(mono.iter().zip(opposite).filter(|(a, b)| a.abs_diff(*b) > 5000).count() > 60);
        }
    }

    #[test]
    fn a_bass_hit_expands_the_particle_shell_more_than_treble() {
        let projection = |index: usize| {
            let mut art = Art::new(Mode::SoundSphere, 128, VisualStyle::default());
            let mut bands = [0.0; BANDS];
            bands[index] = 1.0;
            art.expose(Input::Bands(bands), 0.08, 0.0, 0);
            energy_radius(&art.film)
        };
        assert!(projection(0) > projection(9) * 1.12);
    }

    #[test]
    fn past_spectra_recede_inside_the_tunnel_even_with_trails_disabled() {
        let frame = |band: usize| {
            let mut tunnel = Tunnel::default();
            let mut film = Film::new(160);
            let mut sound = Sound::default();
            sound.bands[band] = 1.0;
            tunnel.draw(&mut film, &sound, 0.0, 0.0);
            sound.bands.fill(0.0);
            for _ in 0..3 {
                film.fade(0.1, 0);
                tunnel.draw(&mut film, &sound, 0.0, 0.125);
            }
            film.light
        };
        let (low, high) = (frame(1), frame(8));
        let mut changed = 0;
        for (i, (a, b)) in low.iter().zip(high).enumerate() {
            if a.abs_diff(b) > 3000 {
                let dx = i as f32 % 160.0 - 79.5;
                let dy = (i / 160) as f32 - 79.5;
                assert!(dx * dx + dy * dy < 55.0 * 55.0, "the old hit leaked to the live mouth");
                changed += 1;
            }
        }
        assert!(changed > 30, "historical spectrum was lost");
    }

    #[test]
    fn a_silent_thread_only_leaves_the_user_selected_afterglow() {
        let mut art = Art::new(Mode::NeonThread, 96, VisualStyle::default());
        art.expose(Input::Stereo(&[[0.7, -0.4], [-0.5, 0.4]], 1.0), 0.03, 1.0, 400);
        art.expose(Input::Stereo(&[], 1.0), 0.04, 1.0, 400);
        assert!(art.film.light.iter().any(|&pixel| pixel > 10000));
        art.expose(Input::Stereo(&[[0.0; 2]; 160], 1.0), 0.04, 1.0, 0);
        assert!(art.film.light.iter().all(|&pixel| pixel == 0));
    }

    #[test]
    fn changing_speed_moves_the_rings_but_does_not_stretch_a_trail() {
        let frame = |speed| {
            let mut art = Art::new(Mode::Orbit, 128, VisualStyle::default());
            art.film.light[0] = 65535;
            art.expose(Input::Stereo(&[[0.7, 0.3]; 100], 1.0), 0.1, speed, 700);
            art.film.light
        };
        let (slow, fast) = (frame(0.25), frame(2.0));
        assert_eq!(slow[0], fast[0]);
        assert!(slow.iter().zip(fast).filter(|(a, b)| a.abs_diff(*b) > 5000).count() > 100);
    }

    #[test]
    fn turning_off_glow_and_trail_clears_the_halo_and_both_buffers() {
        let mut film = Film::new(32);
        let palette = ramp(Mode::Orbit, 1);
        film.light[16 * 32 + 16] = u16::MAX;
        film.develop(&palette, 100);
        assert_ne!(film.buffers[film.front].as_slice()[16 * 32 + 17], palette[0]);
        film.develop(&palette, 0);
        assert_eq!(film.buffers[film.front].as_slice()[16 * 32 + 17], palette[0]);
        film.fade(0.5, 1500);
        assert!(film.light[16 * 32 + 16] > 20000);
        film.fade(0.04, 0);
        for _ in 0..2 {
            film.develop(&palette, 100);
            assert!(film.buffers[film.front].as_slice().iter().all(|&p| p == palette[0]));
        }
    }

    #[test]
    fn switching_palette_recolours_a_held_trace_without_adding_silent_samples() {
        let mut style = VisualStyle { glow: 0, trail_ms: 600, palette: 1 };
        let mut art = Art::new(Mode::ScopeDepth, 64, style);
        art.draw(Input::Stereo(&[[0.6, -0.4], [-0.5, 0.8]], 1.0), 0.03, 1.0, style);
        let i = art.film.light.iter().enumerate().max_by_key(|&(_, level)| level).unwrap().0;
        let before = art.film.buffers[art.film.front].as_slice()[i];
        style.palette = 2;
        art.draw(Input::Stereo(&[], 1.0), 0.0, 0.0, style);
        let after = art.film.buffers[art.film.front].as_slice()[i];
        assert!(before.b > before.r && after.r > after.b);
        art.draw(Input::Stereo(&[[0.0; 2]; 32], 1.0), 3.0, 1.0, style);
        assert!(art.film.light.iter().all(|&v| v == 0));
    }
}
