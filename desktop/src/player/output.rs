//! The gate belongs to the transport, not to a decoder: a remote start,
//! replacement file or preview must not bypass an outstanding output choice.
use super::Player;

#[derive(Default)]
pub(super) struct Guard {
    pub reason: Option<&'static str>,
    probing: bool,
    pub start: bool,
    pub failed: bool,
    pub interrupted: Option<f32>,
}

impl Guard {
    pub fn request(&mut self, paused: bool) -> bool {
        if self.probing { self.start = !paused; }
        paused || self.reason.is_some()
    }
}

impl Player {
    pub(crate) fn begin_output_probe(&mut self) {
        self.output.probing = true;
        self.output.reason = Some("Определяем аудиовыход…");
    }

    pub(crate) fn output_volume(&self) -> f32 { self.volume }

    pub(crate) fn take_output_failure(&mut self) -> bool {
        std::mem::take(&mut self.output.failed)
    }

    pub(crate) fn take_interruption(&mut self) -> Option<f32> {
        self.output.interrupted.take()
    }

    pub(crate) fn hold_output(&mut self, reason: &'static str) -> bool {
        let playing = self.output.start || self.snapshot().playing;
        self.output.start = false;
        self.output.probing = false;
        self.output.reason = Some(reason);
        self.pause_foreground(true);
        self.stop_audition();
        self.finish_fade();
        self.cancel_preload();
        if self.snapshot().playing { self.stop(); return false; }
        playing
    }

    pub(crate) fn release_output(&mut self) { self.output.reason = None; }

    pub(crate) fn pin_output(&mut self, device: &str) -> Result<(), String> {
        let mpv = self.mpv.as_ref().ok_or("Плеер недоступен")?;
        // Identical selectors can mean a new physical port on the same sink,
        // or a newly reconnected endpoint. Discard the old buffered audio.
        if self.fidelity.device.as_deref() == Some(device) && !self.is_idle() {
            mpv.command("ao-reload", &[]).map_err(|_| "Не удалось переоткрыть аудиовыход")?;
        } else {
            self.fidelity.select_device(mpv, device)?;
        }
        Ok(())
    }

    pub(super) fn inherit_output(&mut self, source: &Self) -> Result<(), String> {
        if let Some(device) = source.fidelity.device.as_deref() { self.pin_output(device)?; }
        Ok(())
    }
}
