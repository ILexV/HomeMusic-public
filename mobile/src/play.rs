use std::path::{Path, PathBuf};
use std::sync::Mutex;

use libmpv2::Mpv;

fn open_mpv(ao: Option<&str>) -> Result<Mpv, String> {
    Mpv::with_initializer(|init| {
        init.set_option("idle", "yes")?;
        init.set_option("vid", "no")?;
        init.set_option("audio-display", "no")?;
        init.set_option("ytdl", "no")?;
        init.set_option("msg-level", "all=no")?;
        init.set_option("gapless-audio", "yes")?;
        init.set_option("prefetch-playlist", "yes")?;
        init.set_option("network-timeout", "15")?;
        init.set_option("volume-max", "1000")?;
        if let Some(ao) = ao {
            init.set_option("ao", ao)?;
        }
        Ok(())
    })
    .map_err(|error| error.to_string())
}

pub struct Engine {
    mpv: Mpv,
    status: Mutex<String>,
}

impl Engine {
    /// `null_audio` selects mpv's `ao=null` and is the host-side check.
    /// On Android the first output that initializes wins: OpenSL ES, then AudioTrack.
    pub fn open(null_audio: bool) -> Result<Self, String> {
        let candidates: &[Option<&str>] = if null_audio {
            &[Some("null")]
        } else if cfg!(target_os = "android") {
            &[Some("opensles"), Some("audiotrack"), None]
        } else {
            &[None]
        };
        let mut last = String::from("libmpv did not open");
        for ao in candidates {
            match open_mpv(*ao) {
                Ok(mpv) => {
                    let version = mpv
                        .get_property::<String>("mpv-version")
                        .unwrap_or_else(|_| "unknown".into());
                    let chosen = ao.unwrap_or("default");
                    log::info!("mpv {version} ao={chosen}");
                    return Ok(Self {
                        mpv,
                        status: Mutex::new(format!("готово, {version}, ao={chosen}")),
                    });
                }
                Err(error) => {
                    log::warn!("ao={:?} failed: {error}", ao);
                    last = error;
                }
            }
        }
        Err(last)
    }

    pub fn play_file(&self, path: &str, looping: bool) -> Result<(), String> {
        self.mpv
            .set_property("pause", false)
            .map_err(|error| error.to_string())?;
        self.mpv
            .set_property("loop-file", if looping { "inf" } else { "no" })
            .map_err(|error| error.to_string())?;
        self.mpv
            .command("loadfile", &[path, "replace"])
            .map_err(|error| error.to_string())?;
        self.set_status(if looping {
            "играет встроенный тон"
        } else {
            "играет адрес"
        });
        Ok(())
    }

    pub fn set_paused(&self, paused: bool) -> Result<(), String> {
        self.mpv
            .set_property("pause", paused)
            .map_err(|error| error.to_string())?;
        self.set_status(if paused { "пауза" } else { "играет" });
        Ok(())
    }

    pub fn paused(&self) -> bool {
        self.mpv.get_property("pause").unwrap_or(false)
    }

    pub fn position(&self) -> f64 {
        self.mpv.get_property("time-pos").unwrap_or(0.0)
    }

    pub fn duration(&self) -> f64 {
        self.mpv.get_property("duration").unwrap_or(0.0)
    }

    pub fn status(&self) -> String {
        self.status.lock().expect("status").clone()
    }

    pub fn set_status(&self, text: impl Into<String>) {
        *self.status.lock().expect("status") = text.into();
    }

    /// Drop queued mpv events so the client queue cannot fill while the UI is paused.
    pub fn poll_events(&self) {
        loop {
            match self.mpv.wait_event(0.0) {
                Some(_) => continue,
                None => break,
            }
        }
    }
}

pub fn write_tone(dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(dir).map_err(|error| error.to_string())?;
    let path = dir.join("tone.mp3");
    std::fs::write(&path, include_bytes!("tone.mp3")).map_err(|error| error.to_string())?;
    Ok(path)
}

pub fn clock(seconds: f64) -> String {
    if !seconds.is_finite() || seconds < 0.0 {
        return "0:00".to_string();
    }
    let total = seconds.round() as u64;
    format!("{}:{:02}", total / 60, total % 60)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn tone_advances_then_pause_holds() {
        let dir = std::env::temp_dir().join("homemusic-playtest");
        let path = write_tone(&dir).expect("tone");
        let engine = Engine::open(true).expect("libmpv ao=null");
        engine
            .play_file(&path.to_string_lossy(), true)
            .expect("loadfile");

        let started = std::time::Instant::now();
        let mut position = 0.0;
        while started.elapsed() < Duration::from_secs(3) {
            engine.poll_events();
            position = engine.position();
            if position > 0.05 {
                break;
            }
            std::thread::sleep(Duration::from_millis(40));
        }
        assert!(
            position > 0.05,
            "time-pos stayed at {position}; duration {}",
            engine.duration()
        );

        engine.set_paused(true).expect("pause");
        let held = engine.position();
        std::thread::sleep(Duration::from_millis(400));
        engine.poll_events();
        let later = engine.position();
        assert!(
            (later - held).abs() < 0.2,
            "pause did not hold: {held} -> {later}"
        );
        assert!(engine.paused());
    }
}
