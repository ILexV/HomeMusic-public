//! Estimate structural changes from the same full-track RMS and band energies as
//! the bars. Never impose a verse/chorus grid on a featureless signal.
const FRAMES: usize = 256;
const WINDOW: usize = 8;
const LIMIT: usize = 14;

#[derive(Debug, PartialEq)]
pub(super) struct Part {
    pub start: f32,
    pub end: f32,
    pub name: &'static str,
}

#[derive(Clone, Copy, Default)]
struct Frame {
    level: f32,
    tone: f32,
    pulse: f32,
}

impl Frame {
    fn distance(self, other: Self) -> f32 {
        (self.level - other.level).abs() + 0.65 * (self.tone - other.tone).abs()
            + 0.6 * (self.pulse - other.pulse).abs()
    }
}

fn average(frames: &[Frame]) -> Frame {
    let n = frames.len() as f32;
    Frame { level: frames.iter().map(|x| x.level).sum::<f32>() / n,
            tone: frames.iter().map(|x| x.tone).sum::<f32>() / n,
            pulse: frames.iter().map(|x| x.pulse).sum::<f32>() / n }
}

fn recurrence(a: &[Frame], b: &[Frame]) -> bool {
    let (short, long) = (a.len().min(b.len()), a.len().max(b.len()));
    if short * 3 < long * 2 { return false; }
    // Compare the shape of both passages, not just their mean loudness. Allow
    // slightly different tempos and a small shift at a section boundary.
    let bin = |s: &[Frame], i: usize| average(&s[i * s.len() / WINDOW..(i + 1) * s.len() / WINDOW]);
    (0..WINDOW).map(|i| bin(a, i).distance(bin(b, i))).sum::<f32>() < WINDOW as f32 * 0.105
}

pub(super) fn estimate(levels: &[f32], color: &[u8]) -> Vec<Part> {
    let mut frames = [Frame::default(); FRAMES];
    let step = levels.len() / FRAMES;
    for (i, frame) in frames.iter_mut().enumerate() {
        let bars = i * step..(i + 1) * step;
        let levels = &levels[bars.clone()];
        let energy = levels.iter().map(|v| v * v).sum::<f32>();
        frame.level = (energy / step as f32).sqrt();
        frame.tone = levels.iter().zip(&color[bars]).map(|(v, tone)| {
            v * v * (f32::from(*tone) - 128.) / 127.
        }).sum::<f32>() / energy.max(1e-6);
        frame.pulse = levels.windows(2).map(|w| (w[1] - w[0]).abs()).sum::<f32>() / (step - 1) as f32;
    }
    let mut novelty = [0.0; FRAMES];
    for i in WINDOW..=FRAMES - WINDOW {
        let before = average(&frames[i - WINDOW..i]);
        let after = average(&frames[i..i + WINDOW]);
        novelty[i] = before.distance(after);
    }
    let mut sorted = novelty;
    sorted.sort_unstable_by(f32::total_cmp);
    // Suppress isolated accents in highly dynamic tracks as well as the noise floor.
    let threshold = (sorted[FRAMES / 2] * 2.4).max(0.095);
    let mut cuts = vec![0, FRAMES];
    while cuts.len() <= LIMIT {
        let Some((i, _)) = novelty.iter().enumerate().filter(|(_, v)| **v > threshold)
            .max_by(|a, b| a.1.total_cmp(b.1)) else { break };
        cuts.push(i);
        novelty[i.saturating_sub(WINDOW + 2)..(i + WINDOW + 3).min(FRAMES)].fill(0.);
    }
    if cuts.len() < 4 { return Vec::new(); }
    cuts.sort_unstable();
    let slices = cuts.windows(2).map(|w| &frames[w[0]..w[1]]).collect::<Vec<_>>();
    let means = slices.iter().map(|s| average(s)).collect::<Vec<_>>();
    let whole = average(&frames);
    // Prefer a prominent passage recurring after a contrasting section. A lone
    // loud peak or two adjacent halves of a crescendo aren't evidence of a chorus.
    let mut chorus = None;
    for (i, a) in slices.iter().enumerate() {
        if means[i].level < whole.level || means[i].level < 0.1 { continue; }
        for (j, b) in slices.iter().enumerate().skip(i + 2) {
            if means[j].level < whole.level || !recurrence(a, b) { continue; }
            let strength = means[i].level.min(means[j].level);
            if chorus.is_none_or(|(_, best)| strength > best) { chorus = Some((i, strength)); }
        }
    }
    let mut parts = Vec::with_capacity(slices.len());
    for (i, passage) in slices.iter().enumerate() {
        let profile = means[i];
        if profile.level < 0.025 { continue; }
        let name = if chorus.is_some_and(|(j, _)| i == j || recurrence(passage, slices[j])) {
            "Припев"
        } else if i == 0 && passage.len() <= FRAMES / 5 && profile.level < means[1].level {
            "Вступление"
        } else if profile.level < 0.68 * whole.level || (profile.tone - whole.tone).abs() > 0.22 {
            "Проигрыш"
        } else {
            "Куплет"
        };
        parts.push(Part { start: cuts[i] as f32 / FRAMES as f32,
                          end: cuts[i + 1] as f32 / FRAMES as f32, name });
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_estimate_tracks_moved_boundaries_and_does_not_label_a_lone_peak_as_chorus() {
        let mut rms = [0.55; super::super::BARS];
        let mut color = [128; super::super::BARS];
        assert!(estimate(&rms, &color).is_empty());
        for intro in [12, 36] {
            rms.fill(0.55);
            color.fill(128);
            rms[..intro * 16].fill(0.21);
            rms[72 * 16..112 * 16].fill(0.9);
            color[170 * 16..202 * 16].fill(211);
            assert!(!estimate(&rms, &color).iter().any(|p| p.name == "Припев"));
            rms[202 * 16..242 * 16].fill(0.9);
            let parts = estimate(&rms, &color);
            assert_eq!(parts[0].end, intro as f32 / FRAMES as f32);
            assert_eq!(parts.iter().map(|p| p.name).collect::<Vec<_>>(),
                ["Вступление", "Куплет", "Припев", "Куплет", "Проигрыш", "Припев", "Куплет"]);
        }
    }
}
