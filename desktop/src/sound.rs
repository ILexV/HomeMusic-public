//! Controls shared by the main EQ and Settings. Only committed curves reach the player.
mod calibration;
mod profiles;

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::audio_output::{self, Output};
use crate::eq::Settings;
use crate::{autoeq, feature_context::Context, remote_playback, SoundProfiles, ToolsWindow};
use calibration::Trial;
use profiles::{Profiles, NAMES};

const PANEL: i32 = 9;

enum ResultData {
    Matches(Vec<autoeq::Model>),
    Correction(String, Settings),
    Samples(tempfile::TempDir),
}

pub(crate) struct State {
    ctx: Context,
    remote: Rc<remote_playback::State>,
    timer: slint::Timer,
    profiles: Profiles,
    gains: Rc<VecModel<f32>>,
    path: Option<PathBuf>,
    dirty: Option<Instant>,
    saving: Option<thread::JoinHandle<Result<(), String>>>,
    output: Option<Output>,
    probe: mpsc::SyncSender<()>,
    detected: mpsc::Receiver<Option<Output>>,
    next_probe: Instant,
    models: Vec<autoeq::Model>,
    pending: Option<thread::JoinHandle<Result<ResultData, String>>>,
    trial: Option<Trial>,
}

pub(crate) fn bind(ctx: &Context, tools: &ToolsWindow, remote: Rc<remote_playback::State>) -> Rc<RefCell<State>> {
    let ui = tools.global::<SoundProfiles>();
    let path = crate::paths::dir().join("eq-profiles.json");
    let current = ctx.player.borrow().eq();
    let (profiles, path) = match Profiles::load(&path, current) {
        Ok(bank) => (bank, Some(path)),
        Err(error) => {
            ui.set_save_error(error.into());
            (Profiles::initial(current), None)
        }
    };
    let (probe, requests) = mpsc::sync_channel(1);
    let (worker, detected) = mpsc::channel();
    thread::spawn(move || {
        while requests.recv().is_ok() {
            if worker.send(audio_output::detect()).is_err() { break; }
        }
    });
    let gains = Rc::new(VecModel::from(vec![0.; 11]));
    ui.set_gains(ModelRc::from(gains.clone()));
    let state = Rc::new(RefCell::new(State {
        ctx: ctx.clone(), remote, profiles, gains, path, dirty: None, saving: None,
        probe, detected, output: None, next_probe: Instant::now(),
        models: Vec::new(), pending: None, trial: None, timer: slint::Timer::default(),
    }));
    state.borrow().show(tools);
    // All callbacks run on Slint's thread and use the same fresh snapshot of the main EQ.
    let handler = |f: fn(&mut State, &ToolsWindow, i32)| {
        let weak = Rc::downgrade(&state);
        let tools = tools.as_weak();
        move |value| {
            if let (Some(s), Some(t)) = (weak.upgrade(), tools.upgrade()) {
                let mut s = s.borrow_mut();
                s.capture(&t);
                f(&mut s, &t, value);
            }
        }
    };
    ui.on_choose(handler(|s, t, i| s.route(t, |bank, o| bank.choose(i as usize, o))));
    let auto = handler(|s, t, on| s.route(t, |bank, o| { bank.automatic = on != 0; bank.select(o); }));
    ui.on_switch_auto(move |on| auto(i32::from(on)));
    let volume = handler(|s, t, on| {
        s.profiles.remember_volume = on != 0;
        s.capture_volume();
        s.commit(t, "");
    });
    ui.on_remember_volume(move |on| volume(i32::from(on)));
    let pause = handler(|s, t, on| s.route(t, |bank, _| bank.pause_headphones = on != 0));
    ui.on_pause_headphones(move |on| pause(i32::from(on)));
    let forget = handler(|s, t, _| s.route(t, |bank, o| { if let Some(o) = o { bank.forget(o); } }));
    ui.on_forget(move || forget(0));
    let enable = handler(|s, t, on| {
        s.ctx.player.borrow_mut().set_eq_enabled(on != 0);
        s.capture(t);
    });
    ui.on_enable(move |on| enable(i32::from(on)));
    let weak = Rc::downgrade(&state);
    let target = tools.as_weak();
    ui.on_adjust(move |i, db| {
        if let (Some(s), Some(t)) = (weak.upgrade(), target.upgrade()) {
            let mut s = s.borrow_mut();
            if i == 0 { s.ctx.player.borrow_mut().set_preamp(db); }
            else { s.ctx.player.borrow_mut().set_band((i - 1) as usize, db); }
            s.capture(&t);
        }
    });
    let reset = handler(|s, t, _| {
        s.profiles.curves[s.profiles.active] = profiles::Profile::default();
        s.commit(t, "Профиль сброшен. Другие профили не изменены.");
    });
    ui.on_reset(move || reset(0));
    let search = handler(|s, t, _| {
        let ui = t.global::<SoundProfiles>();
        if s.pending.is_some() { return; }
        let query = ui.get_query().to_string();
        s.models.clear();
        ui.set_matches(ModelRc::default());
        s.run(t, "Ищем модель…", move || autoeq::search(&query).map(ResultData::Matches));
    });
    ui.on_search(move |_| search(0));
    ui.on_correct(handler(|s, t, index| {
        let Some(model) = s.models.get(index as usize).cloned() else { return };
        s.run(t, "Загружаем коррекцию…", move || {
            let eq = autoeq::correction(&model)?;
            Ok(ResultData::Correction(model.label, eq))
        });
    }));
    let begin = handler(|s, t, _| {
        s.trial = Some(Trial::start(s.curve()));
        s.round(t);
    });
    ui.on_calibrate(move || begin(0));
    ui.on_sample(handler(|s, t, i| s.play_sample(t, i as usize)));
    ui.on_answer(handler(|s, t, i| {
        s.stop_sample(t);
        if s.trial.as_mut().is_some_and(|trial| trial.answer(i as usize)) { s.round(t); }
    }));
    let end = handler(|s, t, apply| {
        let Some(trial) = &s.trial else { return };
        if apply != 0 && trial.round == calibration::ROUNDS {
            s.profiles.curves[s.profiles.active].curve = trial.draft;
            s.commit(t, "Результат калибровки применён.");
        } else { s.cancel(t, "Калибровка отменена."); }
    });
    ui.on_finish(move |apply| end(i32::from(apply)));
    let weak = Rc::downgrade(&state);
    let target = tools.as_weak();
    state.borrow().timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        if let (Some(s), Some(t)) = (weak.upgrade(), target.upgrade()) { s.borrow_mut().tick(&t); }
    });
    state
}

impl State {
    fn curve(&self) -> Settings { self.profiles.curves[self.profiles.active].curve }

    fn show(&self, tools: &ToolsWindow) {
        let ui = tools.global::<SoundProfiles>();
        let bank = &self.profiles;
        let curve = self.curve();
        let name = self.output.as_ref().map(|o| o.name.as_str()).unwrap_or("не определён · выберите профиль вручную");
        ui.set_output(slint::format!("Системный выход: {}", name));
        ui.set_assigned(self.output.as_ref().is_some_and(|o| bank.assigned(o)));
        ui.set_automatic(bank.automatic);
        ui.set_volume_memory(bank.remember_volume);
        ui.set_headphone_pause(bank.pause_headphones);
        ui.set_profile(bank.active as i32);
        ui.set_eq_on(curve.enabled);
        ui.set_model(bank.curves[bank.active].model.as_str().into());
        for (i, db) in std::iter::once(curve.preamp).chain(curve.bands).enumerate() {
            if self.gains.row_data(i) != Some(db) { self.gains.set_row_data(i, db); }
        }
        if self.ctx.player.borrow().eq() != curve { self.ctx.player.borrow_mut().restore_eq(curve); }
        if let Some(window) = self.ctx.ui.upgrade() {
            window.set_eq_on(curve.enabled);
            window.set_preamp(curve.preamp);
            crate::show_bands(&window, &curve.bands);
        }
    }

    fn capture(&mut self, t: &ToolsWindow) {
        let current = self.ctx.player.borrow().eq();
        if current == self.curve() { return; }
        let profile = &mut self.profiles.curves[self.profiles.active];
        profile.curve = current;
        if current.bands == [0.; 10] && current.preamp == 0. { profile.model.clear(); }
        self.commit(t, "");
    }

    fn route(&mut self, t: &ToolsWindow, change: impl FnOnce(&mut Profiles, Option<&Output>)) {
        change(&mut self.profiles, self.output.as_ref());
        self.commit(t, "");
    }

    fn commit(&mut self, t: &ToolsWindow, message: &str) {
        self.cancel(t, message);
        self.show(t);
        self.dirty = Some(Instant::now());
    }

    fn cancel(&mut self, t: &ToolsWindow, message: &str) {
        self.stop_sample(t);
        self.trial = None;
        // Retire replies when switching output, editing EQ, or closing the panel.
        self.pending = None;
        let ui = t.global::<SoundProfiles>();
        ui.set_busy(false);
        ui.set_round(0);
        ui.set_status(message.into());
    }

    fn run(&mut self, t: &ToolsWindow, status: &str, f: impl FnOnce() -> Result<ResultData, String> + Send + 'static) {
        let ui = t.global::<SoundProfiles>();
        ui.set_busy(true);
        ui.set_status(status.into());
        self.pending = Some(thread::spawn(f));
    }

    fn receive(&mut self, t: &ToolsWindow) {
        if !self.pending.as_ref().is_some_and(|job| job.is_finished()) { return; }
        let ui = t.global::<SoundProfiles>();
        let result = self.pending.take().unwrap().join().unwrap_or_else(|_| Err("Не удалось подготовить звук".into()));
        ui.set_busy(false);
        match result {
            Err(error) => self.cancel(t, &error),
            Ok(ResultData::Matches(models)) => {
                self.models = models;
                let labels = self.models.iter().map(|m| m.label.as_str().into()).collect::<Vec<_>>();
                ui.set_matches(ModelRc::new(VecModel::from(labels)));
                ui.set_selected(0);
                ui.set_status(if self.models.is_empty() { "Модель не найдена. Попробуйте короче.".into() }
                    else { slint::format!("Проверьте модель и источник. Коррекция заменит настройки профиля «{}».", NAMES[self.profiles.active]) });
            }
            Ok(ResultData::Correction(label, curve)) => {
                self.profiles.curves[self.profiles.active] = profiles::Profile { curve, model: label };
                self.commit(t, "Коррекция применена. Полосы можно подстроить вручную.");
            }
            Ok(ResultData::Samples(clips)) => {
                if let Some(trial) = &mut self.trial {
                    trial.clips = Some(clips);
                    ui.set_ready(true);
                    ui.set_status("".into());
                }
            }
        }
    }

    fn round(&mut self, t: &ToolsWindow) {
        let original = self.curve();
        let Some(trial) = &mut self.trial else { return };
        let ui = t.global::<SoundProfiles>();
        ui.set_round(trial.round as i32 + 1);
        ui.set_ready(false);
        ui.set_both(false);
        if trial.round == calibration::ROUNDS {
            let summary = if trial.draft == original { "Разницы нет. Настройки останутся прежними.".to_owned() }
                else { format!("Новые значения полос в дБ: {}", trial.draft.bands.iter().map(|db| format!("{db:+.1}")).collect::<Vec<_>>().join(" · ")) };
            ui.set_status(summary.into());
        } else {
            let options = trial.alternatives();
            self.run(t, "Выравниваем громкость…", move || calibration::render(options).map(ResultData::Samples));
        }
    }

    fn stop_sample(&mut self, t: &ToolsWindow) {
        if self.trial.as_mut().and_then(|trial| trial.playing.take()).is_some() && t.get_recording_audition().is_empty() {
            self.ctx.player.borrow_mut().stop_audition();
        }
        t.global::<SoundProfiles>().set_playing(0);
    }

    fn play_sample(&mut self, t: &ToolsWindow, i: usize) {
        let same = self.trial.as_ref().is_some_and(|trial| trial.playing == Some(i));
        self.stop_sample(t);
        if same { return; }
        let Some(trial) = &mut self.trial else { return };
        let Some(files) = &trial.clips else { return };
        let ui = t.global::<SoundProfiles>();
        if !self.remote.can_compare() || !t.get_recording_audition().is_empty() {
            ui.set_status("Дождитесь завершения передачи или сравнения записи.".into());
            return;
        }
        let path = files.path().join(format!("{i}.wav"));
        match self.ctx.player.borrow_mut().audition_calibration(&path.to_string_lossy()) {
            Ok(()) => {
                trial.playing = Some(i);
                ui.set_playing(i as i32 + 1);
                ui.set_status("".into());
            }
            Err(error) => ui.set_status(error.into()),
        }
    }

    fn poll_sample(&mut self, t: &ToolsWindow) {
        let Some(trial) = &mut self.trial else { return };
        let Some(i) = trial.playing else { return };
        if !self.remote.can_compare() || !t.get_recording_audition().is_empty() {
            self.stop_sample(t);
            return;
        }
        let mut player = self.ctx.player.borrow_mut();
        let ui = t.global::<SoundProfiles>();
        let result = player.poll_audition();
        if let Ok(true) = result {
            if !trial.heard[i] && player.sample_position().is_some_and(|p| p >= 0.4) {
                trial.heard[i] = true;
                ui.set_both(trial.heard == [true; 2]);
            }
        } else {
            if let Err(error) = result { ui.set_status(error.into()); }
            trial.playing = None;
            ui.set_playing(0);
        }
    }

    fn capture_volume(&mut self) {
        if !self.profiles.remember_volume { return; }
        let Some(o) = &self.output else { return };
        let volume = self.ctx.player.borrow().snapshot().volume;
        if self.profiles.volumes.get(&o.id) != Some(&volume) {
            self.profiles.volumes.insert(o.id.clone(), volume);
            self.dirty = Some(Instant::now());
        }
    }

    fn tick(&mut self, t: &ToolsWindow) {
        self.capture(t);
        self.capture_volume();
        let visible = t.get_active_panel() == PANEL && t.window().is_visible();
        if (visible || self.profiles.automatic || self.profiles.remember_volume || self.profiles.pause_headphones)
            && Instant::now() >= self.next_probe {
            let _ = self.probe.try_send(());
            let delay = if self.profiles.pause_headphones { 500 } else { 2000 };
            self.next_probe = Instant::now() + Duration::from_millis(delay);
        }
        if let Ok(output) = self.detected.try_recv() {
            if self.output != output {
                if self.profiles.disconnected(self.output.as_ref(), output.as_ref()) {
                    self.ctx.player.borrow_mut().set_paused(true);
                }
                if self.profiles.remember_volume {
                    if let Some(&volume) = output.as_ref().and_then(|o| self.profiles.volumes.get(&o.id)) {
                        self.ctx.player.borrow_mut().set_volume(volume);
                    }
                }
                self.output = output;
                let active = self.profiles.active;
                self.profiles.select(self.output.as_ref());
                if active != self.profiles.active || self.trial.is_some() {
                    self.commit(t, "Аудиовыход изменился.");
                } else { self.show(t); }
            }
        }
        if visible {
            self.receive(t);
            self.poll_sample(t);
        } else if self.pending.is_some() || self.trial.is_some() { self.cancel(t, ""); }
        if self.saving.as_ref().is_some_and(|job| job.is_finished()) {
            let result = self.saving.take().unwrap().join().unwrap_or_else(|_| Err("Ошибка сохранения EQ".into()));
            t.global::<SoundProfiles>().set_save_error(result.err().unwrap_or_default().into());
        }
        if self.saving.is_none() && self.dirty.is_some_and(|at| at.elapsed() >= Duration::from_millis(350)) {
            self.dirty = None;
            if let Some(path) = self.path.clone() {
                let bank = self.profiles.clone();
                self.saving = Some(thread::spawn(move || bank.save(&path)));
            }
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(job) = self.saving.take() { let _ = job.join(); }
        self.capture_volume();
        if let Some(path) = &self.path {
            let current = self.ctx.player.borrow().eq();
            if self.dirty.is_some() || self.curve() != current {
                self.profiles.curves[self.profiles.active].curve = current;
                if let Err(error) = self.profiles.save(path) { eprintln!("{error}"); }
            }
        }
    }
}
