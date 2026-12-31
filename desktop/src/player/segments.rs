//! Keep A–B on the foreground libmpv clock, not on a UI polling timer.
use super::{flag, prop_f64, PlaybackPhase, Player};

impl Player {
    pub(crate) fn segment(&self) -> Option<(f64, f64)> { self.segment }

    pub(crate) fn loop_segment(&mut self, a: f64, b: f64) -> Result<(), &'static str> {
        let state = self.snapshot();
        if !state.seekable || self.promoted.is_some() || self.native_ending
            || !(0.0..b).contains(&a) || !b.is_finite() || b > f64::from(state.duration_s) || b - a < 0.25 {
            return Err("Не удалось включить повтор. Проверьте запись и границы фрагмента.");
        }
        self.clear_segment();
        self.cancel_preload();
        let Some(mpv) = &self.mpv else { return Err("Звук недоступен.") };
        if mpv.set_property("ab-loop-a", a.to_string().as_str())
            .and_then(|_| mpv.set_property("ab-loop-b", b.to_string().as_str())).is_err() {
            let _ = mpv.set_property("ab-loop-a", "no");
            return Err("Этот плеер не поддерживает повтор A–B.");
        }
        self.segment = Some((a, b));
        // Also ends any overlap or audition and prevents automatic intro trimming.
        self.seek_seconds(a);
        self.set_paused(false);
        Ok(())
    }

    pub(crate) fn clear_segment(&mut self) {
        if self.segment.take().is_none() { return; }
        if let Some(mpv) = &self.mpv {
            let _ = mpv.set_property("ab-loop-b", "no");
            let _ = mpv.set_property("ab-loop-a", "no");
        }
    }

    // An endpoint in seconds, not cache fill % or bytes read by waveform analysis.
    pub(crate) fn network_buffer_end(&self) -> Option<f32> {
        if self.phase != PlaybackPhase::Playing { return None; }
        let mpv = self.mpv.as_ref()?;
        if flag(mpv, "demuxer-via-network") != Some(true) { return None; }
        prop_f64(mpv, "demuxer-cache-time").map(|v| v as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn native_loop_wraps_without_advancing_and_an_outside_seek_releases_it() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/testdata/tone.opus");
        let mut player = Player::open(super::super::PlayerOptions { null_audio: true });
        player.load_cookie_at(path, "", 0., true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(4);
        while !player.snapshot().seekable {
            assert!(!player.take_natural_end() && Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(player.network_buffer_end().is_none());
        assert!(player.loop_segment(f64::NAN, 0.7).is_err());
        player.loop_segment(0.15, 0.7).unwrap();
        player.prepare_next(path, "", "next", false).unwrap();
        assert!(player.prepared.is_none());
        let mut reached_b = false;
        loop {
            assert!(!player.take_natural_end() && Instant::now() < deadline);
            let pos = player.snapshot().position_s;
            assert!((0.15..=0.7).contains(&pos), "loop playhead escaped: {pos}");
            if reached_b && pos < 0.4 { break; }
            reached_b |= pos > 0.45;
            std::thread::sleep(Duration::from_millis(10));
        }
        player.seek_seconds(0.4);
        assert!(player.segment().is_some());
        player.seek_seconds(0.8);
        assert!(player.segment().is_none());
        assert_eq!(player.mpv.as_ref().unwrap().get_property::<String>("ab-loop-b").unwrap(), "no");
        player.loop_segment(0.15, 0.7).unwrap();
        player.load(path).unwrap();
        assert!(player.segment().is_none());
    }
}
