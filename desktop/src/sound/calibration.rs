//! The two clips contain the same plucked notes, bass and percussion. Render the EQ
//! before matching their K-weighted power: a louder alternative must not win by default.
use std::f64::consts::TAU;
use std::hash::{BuildHasher, RandomState};
use std::io::Write;
use std::path::Path;

use crate::eq::{self, Settings};

const RATE: u32 = 48_000;
const GROUPS: [std::ops::Range<usize>; 3] = [0..4, 4..7, 7..10];
pub(super) const ROUNDS: usize = GROUPS.len();

pub(super) struct Trial {
    pub draft: Settings,
    pub round: usize,
    pub heard: [bool; 2],
    pub playing: Option<usize>,
    pub clips: Option<tempfile::TempDir>,
    options: [Settings; 2],
}

impl Trial {
    pub fn start(base: Settings) -> Self {
        Self { draft: base, round: 0, heard: [false; 2], playing: None, clips: None, options: [base; 2] }
    }

    pub fn alternatives(&mut self) -> [Settings; 2] {
        let swap = RandomState::new().hash_one(self.round) & 1 != 0;
        self.options = if swap { [3., -3.] } else { [-3., 3.] }.map(|delta| {
            let mut option = self.draft;
            option.enabled = true;
            for db in &mut option.bands[GROUPS[self.round].clone()] {
                *db = eq::clamp_db(*db + delta);
            }
            option
        });
        self.options
    }

    pub fn answer(&mut self, choice: usize) -> bool {
        if self.heard != [true; 2] || choice > 2 { return false; }
        if choice < 2 { self.draft = self.options[choice]; }
        self.heard = [false; 2];
        self.playing = None;
        self.clips = None;
        self.round += 1;
        true
    }
}

fn reference() -> Vec<f64> {
    let mut seed = 53_u32;
    let mut signal = Vec::with_capacity(3 * RATE as usize);
    for hz in [220., 329.63, 392., 293.66, 261.63, 329.63, 293.66, 246.94] {
        for i in 0..RATE * 3 / 8 {
            let t = f64::from(i) / f64::from(RATE);
            let phase = TAU * hz * t;
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let noise = f64::from(seed) / f64::from(u32::MAX) - 0.5;
            let bass = (phase / 4.).sin() * (-5. * t).exp();
            let note = (phase.sin() + 0.45 * (3. * phase).sin() + 0.25 * (6. * phase).sin()) * (-8. * t).exp();
            let edge = (t.min(0.375 - t) * 200.).min(1.);
            signal.push(edge * (bass + note + 1.6 * noise * (-32. * t).exp()));
        }
    }
    signal
}

fn biquad(samples: &mut [f64], b: [f64; 3], a: [f64; 2]) {
    let (mut z1, mut z2) = (0., 0.);
    for x in samples {
        let y = b[0] * *x + z1;
        z1 = b[1] * *x - a[0] * y + z2;
        z2 = b[2] * *x - a[1] * y;
        *x = y;
    }
}

// Same constant-Q peaking sections as lavfi equalizer. Preamp is a scalar
// and cancels out during level matching; it remains unchanged in the saved curve.
fn filtered(mut signal: Vec<f64>, curve: Settings) -> Vec<f64> {
    for (hz, db) in eq::BAND_HZ.into_iter().zip(curve.bands) {
        if db.abs() < 0.05 { continue; }
        let w = TAU * f64::from(hz) / f64::from(RATE);
        let amp = 10_f64.powf(f64::from(db) / 40.);
        let alpha = w.sin() / (2. * f64::from(eq::Q));
        let scale = 1. / (1. + alpha / amp);
        let mid = -2. * w.cos() * scale;
        biquad(&mut signal, [(1. + alpha * amp) * scale, mid, (1. - alpha * amp) * scale],
               [mid, (1. - alpha / amp) * scale]);
    }
    signal
}

fn weighted_rms(samples: &[f64]) -> f64 {
    // ITU-R BS.1770 K-weighting at 48 kHz, no gating for the fixed, continuous loop.
    let mut weighted = samples.to_vec();
    biquad(&mut weighted, [1.53512485958697, -2.69169618940638, 1.19839281085285],
           [-1.69065929318241, 0.73248077421585]);
    biquad(&mut weighted, [1., -2., 1.], [-1.99004745483398, 0.99007225036621]);
    (weighted.iter().map(|s| s * s).sum::<f64>() / weighted.len() as f64).sqrt()
}

fn matched(options: [Settings; 2]) -> [Vec<f64>; 2] {
    let source = reference();
    let mut clips = [filtered(source.clone(), options[0]), filtered(source, options[1])];
    let levels = clips.each_ref().map(|s| weighted_rms(s));
    // The same target for both, never above -22 dB RMS or -6 dB peak.
    let mut target = 0.079_f64;
    for (clip, level) in clips.iter().zip(levels) {
        let peak = clip.iter().fold(0_f64, |max, s| max.max(s.abs()));
        target = target.min(0.5 * level / peak);
    }
    for (clip, level) in clips.iter_mut().zip(levels) {
        let gain = target / level;
        for sample in clip { *sample *= gain; }
    }
    clips
}

fn wav(path: &Path, samples: &[f64]) -> std::io::Result<()> {
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let bytes = 2 * samples.len() as u32;
    file.write_all(b"RIFF")?;
    file.write_all(&(36 + bytes).to_le_bytes())?;
    file.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0")?;
    file.write_all(&RATE.to_le_bytes())?;
    file.write_all(&(2 * RATE).to_le_bytes())?;
    file.write_all(b"\x02\0\x10\0data")?;
    file.write_all(&bytes.to_le_bytes())?;
    for s in samples { file.write_all(&((s * 32767.).round() as i16).to_le_bytes())?; }
    file.flush()
}

pub(super) fn render(options: [Settings; 2]) -> Result<tempfile::TempDir, String> {
    let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
    for (i, samples) in matched(options).iter().enumerate() {
        wav(&dir.path().join(format!("{i}.wav")), samples).map_err(|e| e.to_string())?;
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blind_order_keeps_the_chosen_variant_and_no_difference_changes_nothing() {
        let base = Settings { bands: [11.; 10], preamp: -4., enabled: false };
        let mut trial = Trial::start(base);
        trial.alternatives();
        trial.heard[0] = true;
        assert!(!trial.answer(0));
        trial.heard[1] = true;
        assert!(trial.answer(2));
        assert_eq!(trial.draft, base);
        let options = trial.alternatives();
        assert_ne!(options[0], options[1]);
        trial.heard = [true; 2];
        let boost = usize::from(options[1].bands[5] > options[0].bands[5]);
        assert!(trial.answer(boost));
        assert_eq!(trial.draft.bands, [11., 11., 11., 11., 12., 12., 12., 11., 11., 11.]);
        assert_eq!(trial.draft.preamp, -4.);
        assert!(trial.draft.enabled);
    }

    #[test]
    fn opposite_extreme_curves_are_different_but_level_matched_without_clipping() {
        let [a,b] = matched([12., -12.].map(|db| Settings { bands: [db, db, db, db, 0., 0., 0., -db, -db, -db], preamp: db, enabled: true }));
        assert!(a.iter().chain(&b).all(|s| s.abs() <= 0.501));
        assert!((20. * (weighted_rms(&a) / weighted_rms(&b)).log10()).abs() < 0.01);
        assert!(a.iter().zip(&b).any(|(x, y)| (x - y).abs() > 0.1));
    }
}
