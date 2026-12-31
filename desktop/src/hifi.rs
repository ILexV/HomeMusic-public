//! Local device settings only. No media references or listening state are saved.
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::feature_context::Context;
use crate::player::fidelity::{Choices, FLAT};
use crate::{Hifi, HifiBand, StudioWindow};

const FILE: &str = "hifi.json";
const BAD: &str = "Некорректный файл hifi.json. Автосохранение Hi-Fi отключено.";

fn load(path: &Path) -> Result<Choices, String> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Choices::default()),
        Err(e) => return Err(format!("Не удалось прочитать hifi.json: {e}. Автосохранение отключено.")),
    };
    let mut v: Value = serde_json::from_slice(&data).map_err(|_| BAD)?;
    if v["version"] != 1 { return Err(BAD.into()); }
    let (exclusive, follow, peaks, enabled, matched, slot) = serde_json::from_value(v["options"].take()).map_err(|_| BAD)?;
    let (preamp, balance, crossfeed) = serde_json::from_value(v["mix"].take()).map_err(|_| BAD)?;
    let curves = serde_json::from_value(v["curves"].take()).map_err(|_| BAD)?;
    let choices = Choices { exclusive, follow, peaks, enabled, matched, slot, curves, preamp, balance, crossfeed };
    choices.valid().then_some(choices).ok_or_else(|| BAD.into())
}

fn save(path: &Path, c: Choices) -> Result<(), String> {
    let bytes = serde_json::to_vec(&json!({"version": 1,
        "options": [c.exclusive, c.follow, c.peaks, c.enabled, c.matched, c.slot],
        "curves": c.curves, "mix": [c.preamp, c.balance, c.crossfeed],
    })).map_err(|e| e.to_string())?;
    crate::playback_session::atomic_write(path, &bytes).map_err(|e| format!("Не удалось сохранить Hi-Fi: {e}"))
}

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
    timer: slint::Timer,
    bands: Rc<VecModel<HifiBand>>,
    choices: Choices,
    pending: bool,
    path: Option<PathBuf>,
    dirty: Option<Instant>,
    saving: Option<std::thread::JoinHandle<Result<(), String>>>,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<RefCell<State>> {
    let ui = window.global::<Hifi>();
    let path = crate::paths::dir().join(FILE);
    let (choices, path) = match load(&path) {
        Ok(c) => (c, Some(path)),
        Err(error) => { ui.set_save_error(error.into()); (Choices::default(), None) }
    };
    ctx.player.borrow_mut().set_fidelity(choices);
    let bands = Rc::new(VecModel::from(vec![HifiBand::default(); FLAT.len()]));
    ui.set_bands(ModelRc::from(bands.clone()));
    ui.set_windows(cfg!(windows));
    let state = Rc::new(RefCell::new(State {
        ctx: ctx.clone(), window: window.as_weak(), timer: Default::default(), bands, choices,
        pending: false, path, dirty: None, saving: None,
    }));
    state.borrow().publish(window);
    // Coalesce slider events before rebuilding mpv filters, not just before saving.
    macro_rules! change {
        ($method:ident, |$c:ident $(, $arg:ident)*| $body:block) => {{
            let weak = Rc::downgrade(&state);
            ui.$method(move |$($arg),*| {
                let Some(state) = weak.upgrade() else { return; };
                let mut state = state.borrow_mut();
                let Some(window) = state.window.upgrade() else { return; };
                let mut draft = state.choices;
                let $c = &mut draft;
                $body
                if draft.valid() && draft != state.choices {
                    state.choices = draft;
                    state.pending = true;
                    state.dirty = Some(Instant::now());
                    state.publish(&window);
                }
            });
        }};
    }
    change!(on_route, |c, exclusive, follow| { c.exclusive = exclusive; c.follow = follow; });
    change!(on_measure, |c, enabled| { c.peaks = enabled; });
    change!(on_process, |c, enabled, matched| { c.enabled = enabled; c.matched = matched; });
    change!(on_select_slot, |c, slot| { c.slot = slot as usize; });
    change!(on_copy_slot, |c| { c.curves[1 - c.slot] = c.curves[c.slot]; });
    change!(on_reset_slot, |c| { c.curves[c.slot] = FLAT; });
    change!(on_band, |c, index, hz, gain, q| {
        if let Some(band) = c.curves[c.slot].get_mut(index as usize) {
            *band = (hz, (gain * 10.).round() / 10., (q * 10.).round() / 10.);
        }
    });
    change!(on_mix, |c, preamp, balance, crossfeed| { c.preamp = preamp; c.balance = balance; c.crossfeed = crossfeed; });
    let weak = Rc::downgrade(&state);
    ui.on_reset_peaks(move || {
        if let Some(s) = weak.upgrade() { s.borrow().ctx.player.borrow_mut().reset_peaks(); }
    });
    let weak = Rc::downgrade(&state);
    state.borrow().timer.start(slint::TimerMode::Repeated, Duration::from_millis(140), move || {
        if let Some(s) = weak.upgrade() { s.borrow_mut().tick(); }
    });
    state
}

impl State {
    fn publish(&self, window: &StudioWindow) {
        let ui = window.global::<Hifi>();
        let c = self.choices;
        ui.set_exclusive(c.exclusive);
        ui.set_follow(c.follow);
        ui.set_processing(c.enabled);
        ui.set_peaks(c.peaks);
        ui.set_matched(c.matched);
        ui.set_slot(c.slot as i32);
        ui.set_trim(if c.matched { format!("{} · {:+.2} дБ", if c.slot == 0 { "A" } else { "B" }, c.match_db()).into() } else { "".into() });
        ui.set_preamp(c.preamp);
        ui.set_balance(c.balance);
        ui.set_crossfeed(c.crossfeed);
        for (i, (hz, gain, q)) in c.curves[c.slot].into_iter().enumerate() {
            let band = HifiBand { hz, gain, q };
            if self.bands.row_data(i).as_ref() != Some(&band) { self.bands.set_row_data(i, band); }
        }
    }

    fn tick(&mut self) {
        let Some(window) = self.window.upgrade() else { return; };
        let ui = window.global::<Hifi>();
        if self.pending {
            self.ctx.player.borrow_mut().set_fidelity(self.choices);
            self.pending = false;
        }
        // A rejected exclusive request is downgraded by the player, even when
        // the page is closed. Never reapply it on every track or app restart.
        let current = self.ctx.player.borrow().fidelity();
        if self.choices != current {
            self.choices = current;
            self.dirty = Some(Instant::now());
            self.publish(&window);
        }
        if self.saving.as_ref().is_some_and(|job| job.is_finished()) {
            let saved = self.saving.take().unwrap().join().unwrap_or_else(|_| Err("Ошибка записи hifi.json".into()));
            ui.set_save_error(saved.err().unwrap_or_default().into());
        }
        if self.saving.is_none() && self.dirty.is_some_and(|since| since.elapsed() >= Duration::from_millis(450)) {
            self.dirty = None;
            if let Some(path) = self.path.clone() {
                self.saving = Some(std::thread::spawn(move || save(&path, current)));
            }
        }
        if window.get_page() != 9 || !window.window().is_visible() { return; }
        let signal = self.ctx.player.borrow().signal_path();
        ui.set_source(signal.source.into());
        ui.set_chain(signal.chain.into());
        ui.set_output(signal.output.into());
        ui.set_warning(signal.error.into());
        ui.set_pure(signal.pure);
        let peak = signal.peak.unwrap_or(f64::NEG_INFINITY);
        let bound = signal.bound.unwrap_or(f64::NEG_INFINITY);
        ui.set_level(((peak + 48.) / 48.).clamp(0., 1.) as f32);
        ui.set_overload(peak >= 0. || bound >= 0.);
        ui.set_reading(if !current.peaks || signal.pure { "Измерение выключено".into() }
            else if signal.peak.is_none() { "Нет измерения".into() }
            else if !peak.is_finite() { "Тишина".into() }
            else if bound >= 0. { format!("{peak:.2} dBFS · риск клиппинга +{bound:.2} дБ").into() }
            else if peak >= 0. { format!("{peak:.2} dBFS · предел до громкости").into() }
            else if bound.is_finite() { format!("{peak:.2} dBFS · расч. запас {:.1} дБ", -bound).into() }
            else { format!("{peak:.2} dBFS").into() });
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(job) = self.saving.take() { let _ = job.join(); }
        let live = self.ctx.player.borrow().fidelity();
        if self.dirty.is_some() || self.choices != live {
            if let Some(path) = &self.path {
                if let Err(e) = save(path, if self.pending { self.choices } else { live }) { eprintln!("{e}"); }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hifi_curves_survive_restart_but_invalid_q_cannot_activate_processing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        let mut c = Choices { enabled: true, follow: true, matched: true, slot: 1,
            balance: -31, crossfeed: 50, preamp: -4., ..Default::default() };
        c.curves[1][2] = (8100, 2.5, 0.6);
        save(&path, c).unwrap();
        assert_eq!(load(&path).unwrap(), c);
        c.curves[0][1].2 = 0.;
        save(&path, c).unwrap();
        assert!(load(&path).is_err());
    }
}
