//! Local routing. mpv stays pinned even in “follow system” mode: change the
//! endpoint only after pausing all decks and deciding on a safe gain and EQ.
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use slint::{ComponentHandle, ModelRc, VecModel};
use crate::audio_output::{self, Inventory, Route};
use crate::feature_context::Context;
use crate::{remote_playback, sound, AudioOutputs, OutputRow, SoundProfiles, StudioWindow, ToolsWindow};

const LOST: &str = "Выход отключён. Выберите устройство в Студии → Аудиовыходы.";
const PROTECTED: &str = "Защитная пауза. Верните наушники или выберите выход в Студии → Аудиовыходы.";
const LOUDER: &str = "На новом выходе громче. Подтвердите уровень в Студии → Аудиовыходы.";
const FAILED: &str = "Не удалось открыть аудиовыход. Выберите его снова или смените устройство.";
const GRACE: Duration = Duration::from_secs(10);
const STABLE: Duration = Duration::from_millis(500);

#[derive(PartialEq, Clone, Copy)]
struct Intent {
    token: Option<u64>,
    generation: u64,
    volume: f32,
}

struct Return {
    intent: Intent,
    until: Instant,
    stable: Option<Instant>,
    restart: Option<f32>,
    observed_loss: bool,
}

impl Return {
    fn valid(&self, now: Instant, intent: Intent, enabled: bool, allowed: bool) -> bool {
        enabled && allowed && now < self.until && self.intent == intent && intent.token.is_some()
    }

    fn ready(&mut self, now: Instant, same: bool) -> bool {
        if !same { self.observed_loss = true; self.stable = None; return false; }
        if !self.observed_loss { return false; }
        now.duration_since(*self.stable.get_or_insert(now)) >= STABLE
    }
}

struct Choice {
    id: String,
    follow: bool,
    level: f32,
}

fn proposed(current: f32, saved: Option<f32>) -> (f32, bool) {
    let level = saved.unwrap_or(current);
    (level, level > current)
}

pub(crate) struct State {
    ctx: Context,
    sound: Rc<RefCell<sound::State>>,
    tools: slint::Weak<ToolsWindow>,
    remote: Rc<remote_playback::State>,
    timer: slint::Timer,
    request: mpsc::SyncSender<()>,
    results: mpsc::Receiver<(Instant, Option<Inventory>)>,
    next: Instant,
    fresh_after: Instant,
    #[cfg(target_os = "linux")]
    subscription: Option<audio_output::Subscription>,
    initialized: bool,
    inventory: Option<Inventory>,
    active: Option<Route>,
    pinned: Option<String>,
    held: Option<&'static str>,
    recovery: Option<Return>,
    pending: Option<Choice>,
    switching: Option<(Choice, f32)>,
    message: String,
    options: (bool, bool, bool),
    volume: f32,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow, tools: &ToolsWindow,
    sound: Rc<RefCell<sound::State>>, remote: Rc<remote_playback::State>) -> Rc<RefCell<State>> {
    let (request, rx) = mpsc::sync_channel(1);
    let (tx, results) = mpsc::sync_channel(1);
    std::thread::spawn(move || {
        while rx.recv().is_ok() {
            if tx.send((Instant::now(), audio_output::detect())).is_err() { break; }
        }
    });
    let state = Rc::new(RefCell::new(State {
        ctx: ctx.clone(), sound, tools: tools.as_weak(), remote, timer: slint::Timer::default(),
        request, results, next: Instant::now(), fresh_after: Instant::now(), initialized: false, inventory: None,
        #[cfg(target_os = "linux")]
        subscription: None,
        active: None, pinned: None, held: None, recovery: None, pending: None, switching: None,
        message: String::new(), options: (false, false, false), volume: -1.,
    }));
    let handler = |f: fn(&mut State, &ToolsWindow, i32)| {
        let weak = Rc::downgrade(&state);
        let target = window.as_weak();
        move |arg| {
            let (Some(state), Some(w)) = (weak.upgrade(), target.upgrade()) else { return };
            let mut state = state.borrow_mut();
            let Some(t) = state.tools.upgrade() else { return };
            f(&mut state, &t, arg);
            state.paint(&w);
        }
    };
    let ui = window.global::<AudioOutputs>();
    ui.on_pick(handler(State::pick));
    ui.on_confirm(handler(State::confirm));
    ui.on_option(handler(|s, t, n| {
        let (memory, protection, resume) = s.sound.borrow().output_options();
        match n {
            0 => t.global::<SoundProfiles>().invoke_remember_volume(!memory),
            1 => t.global::<SoundProfiles>().invoke_pause_headphones(!protection),
            2 if protection => s.sound.borrow_mut().set_resume(!resume),
            _ => return,
        }
        s.pending = None;
        s.switching = None;
        s.recovery = None;
    }));
    let refresh = handler(|s, _, _| { s.next = Instant::now(); s.message = "Обновляем список…".into(); });
    ui.on_refresh(move || refresh(0));
    let weak = Rc::downgrade(&state);
    ui.on_level(move |level| {
        if let Some(s) = weak.upgrade() {
            let s = s.borrow();
            if let Some(ui) = s.ctx.ui.upgrade() { ui.invoke_set_volume(level as f32 / 100.); }
        }
    });
    let weak = Rc::downgrade(&state);
    let target = window.as_weak();
    state.borrow().timer.start(slint::TimerMode::Repeated, Duration::from_millis(40), move || {
        if let (Some(s), Some(w)) = (weak.upgrade(), target.upgrade()) { s.borrow_mut().tick(&w); }
    });
    state
}

impl State {
    fn intent(&self) -> Intent {
        let player = self.ctx.player.borrow();
        Intent { token: self.ctx.queue.borrow().current_token(), generation: player.audition_generation(),
            volume: player.output_volume() }
    }

    fn tick(&mut self, w: &StudioWindow) {
        let now = Instant::now();
        let Some(t) = self.tools.upgrade() else { return };
        let options = self.sound.borrow().output_options();
        let mut dirty = options != self.options;
        if dirty && self.options.0 != options.0 { self.pending = None; }
        if let Some(ticket) = &self.recovery {
            if !ticket.valid(now, self.intent(), options.1 && options.2, self.remote.can_compare()) {
                self.recovery = None;
                dirty = true;
            }
        }
        let failed = self.ctx.player.borrow_mut().take_output_failure();
        if failed {
            self.hold(&t, FAILED);
            self.next = now;
            dirty = true;
        }
        #[cfg(target_os = "linux")]
        if let Some(sub) = &mut self.subscription {
            let active = self.active.as_ref().and_then(|a| a.pulse_index);
            match sub.changed(active) {
                Some((true, removed)) => {
                    self.next = now;
                    if removed && self.active.as_ref().is_some_and(|a| self.sound.borrow().protects(&a.output)) {
                        // Don't wait for two pactl round trips after a confirmed
                        // unplug, or let a pre-unplug reply undo this pause.
                        self.hold(&t, PROTECTED);
                        self.fresh_after = now;
                        self.inventory = None;
                        dirty = true;
                    }
                }
                None => { self.subscription = None; self.next = now; }
                _ => {}
            }
        }
        if let Some((_, inventory)) = self.results.try_recv().ok().filter(|(at, _)| *at >= self.fresh_after) {
            let changed = !self.initialized || self.inventory != inventory;
            #[cfg(target_os = "linux")]
            if self.subscription.is_none() && inventory.as_ref().is_some_and(|i| i.routes.iter().any(|r| r.device.starts_with("pulse/"))) {
                self.subscription = audio_output::Subscription::open();
            }
            self.inventory = inventory;
            if let Some((choice, before)) = self.switching.take() {
                // A jack can now be a speaker even though mpv's selector string
                // did not change. Never grant a stale confirmation to a new ID.
                let selected = self.inventory.as_ref().and_then(|i| i.find((!choice.follow).then_some(choice.id.as_str())))
                    .filter(|r| r.output.id == choice.id).cloned();
                let current = self.ctx.player.borrow().output_volume();
                if let Some(route) = selected.filter(|_| current == before) {
                    self.apply(&t, route, choice.follow, choice.level, None);
                } else {
                    self.observe(&t, now);
                    self.message = "Выход или уровень изменился. Выберите устройство ещё раз.".into();
                }
                dirty = true;
            } else if changed || self.recovery.is_some() {
                self.observe(&t, now);
                dirty |= changed || self.recovery.is_none();
            }
            self.initialized = true;
            if self.message == "Обновляем список…" { self.message.clear(); dirty = true; }
        }
        if now >= self.next {
            let _ = self.request.try_send(());
            let active = !self.ctx.player.borrow().is_idle() || self.ctx.player.borrow().sample_position().is_some();
            #[cfg(target_os = "linux")]
            let has_events = self.subscription.is_some();
            #[cfg(not(target_os = "linux"))]
            let has_events = false;
            let delay = if self.recovery.is_some() { 250 }
                else if !has_events && (active || self.held.is_some()) { 450 } else { 2000 };
            self.next = now + Duration::from_millis(delay);
        }
        let volume = self.ctx.player.borrow().output_volume();
        if self.volume != volume {
            self.volume = volume;
            w.global::<AudioOutputs>().set_volume((volume * 100.).round() as i32);
        }
        if dirty { self.paint(w); }
    }

    fn hold(&mut self, t: &ToolsWindow, reason: &'static str) {
        if self.held.is_some() { return; }
        let protected = self.active.as_ref().is_some_and(|a| self.sound.borrow().protects(&a.output));
        let playing = self.ctx.player.borrow_mut().hold_output(reason);
        let restart = self.ctx.player.borrow_mut().take_interruption();
        self.sound.borrow_mut().route_output(t, None);
        self.held = Some(reason);
        self.pending = None;
        self.message.clear();
        let intent = self.intent();
        if protected && (playing || restart.is_some()) && self.sound.borrow().output_options().2
            && self.remote.can_compare() && intent.token.is_some() {
            self.recovery = Some(Return { intent, until: Instant::now() + GRACE, stable: None, restart,
                observed_loss: reason == PROTECTED });
        }
    }

    fn observe(&mut self, t: &ToolsWindow, now: Instant) {
        if self.inventory.is_none() && self.active.is_none() && self.held.is_none() {
            // No supported monitor (e.g. ALSA-only): do not claim protection,
            // but preserve normal playback through mpv's system selector.
            if !self.initialized {
                let mut player = self.ctx.player.borrow_mut();
                let play = player.hold_output(LOST);
                player.release_output();
                if play { player.set_paused(false); }
            }
            return;
        }
        self.pending = None;
        let target = self.inventory.as_ref().and_then(|i| i.find(self.pinned.as_deref()));
        let same = target.is_some_and(|r| self.active.as_ref().is_some_and(|a| a.output.id == r.output.id && a.device == r.device));
        if let Some(ticket) = self.recovery.as_mut() {
            if !ticket.ready(now, same) { return; }
        }
        if same && self.held.is_none() {
            if let Some(route) = target.filter(|r| Some(*r) != self.active.as_ref()) {
                self.sound.borrow_mut().route_output(t, Some(route.output.clone()));
                self.active = Some(route.clone());
            }
            return;
        }
        let protected = self.active.as_ref().is_some_and(|a| self.sound.borrow().protects(&a.output));
        if !same && protected {
            self.hold(t, PROTECTED);
            return;
        }
        let Some(route) = target.cloned() else { self.hold(t, LOST); return };
        if self.held == Some(FAILED) && self.recovery.is_none() { return; }
        let current = self.ctx.player.borrow().output_volume();
        let (level, louder) = proposed(current, self.sound.borrow().saved_volume(&route.output.id));
        if louder {
            self.hold(t, LOUDER);
            self.pending = Some(Choice { id: route.output.id, follow: self.pinned.is_none(), level });
            self.recovery = None;
            return;
        }
        let resume = self.recovery.take();
        self.apply(t, route, self.pinned.is_none(), level, resume);
    }

    fn pick(&mut self, _: &ToolsWindow, index: i32) {
        let Some(inventory) = &self.inventory else { return };
        let follow = index == -1;
        let Some(route) = (if follow { inventory.find(None) } else { inventory.routes.get(index as usize) }).cloned() else { return };
        self.recovery = None;
        self.pending = None;
        self.switching = None;
        self.message.clear();
        if self.held.is_none() && self.active.as_ref() == Some(&route) {
            self.pinned = (!follow).then_some(route.output.id);
            return;
        }
        let (level, louder) = proposed(self.ctx.player.borrow().output_volume(), self.sound.borrow().saved_volume(&route.output.id));
        let choice = Choice { id: route.output.id, follow, level };
        if louder { self.pending = Some(choice); } else { self.request_choice(choice); }
    }

    fn confirm(&mut self, _: &ToolsWindow, action: i32) {
        let Some(mut choice) = self.pending.take() else { return };
        if action == 0 { return; }
        if action == 1 { choice.level = self.ctx.player.borrow().output_volume().min(choice.level); }
        self.request_choice(choice);
    }

    fn request_choice(&mut self, choice: Choice) {
        self.switching = Some((choice, self.ctx.player.borrow().output_volume()));
        self.fresh_after = Instant::now();
        self.next = self.fresh_after;
    }

    fn apply(&mut self, t: &ToolsWindow, route: Route, follow: bool, level: f32, resume: Option<Return>) {
        let playing = self.ctx.player.borrow_mut().hold_output(FAILED);
        let result = self.ctx.player.borrow_mut().pin_output(&route.device);
        if let Err(error) = result {
            self.sound.borrow_mut().route_output(t, None);
            self.held = Some(FAILED);
            self.message = error;
            return;
        }
        self.sound.borrow_mut().route_output(t, Some(route.output.clone()));
        self.pinned = (!follow).then(|| route.output.id.clone());
        self.active = Some(route);
        self.held = None;
        self.message.clear();
        let mut player = self.ctx.player.borrow_mut();
        player.set_volume(level);
        player.release_output();
        if let Some(position) = resume.as_ref().and_then(|ticket| ticket.restart) {
            drop(player);
            if let Err(error) = self.ctx.play_current_at(position, false) { self.message = error; }
        } else if playing || resume.is_some() {
            player.set_paused(false);
        } else if !player.is_idle() {
            self.message = "Выход выбран. Для продолжения нажмите воспроизведение в плеере.".into();
        }
    }

    fn paint(&mut self, w: &StudioWindow) {
        let ui = w.global::<AudioOutputs>();
        let sound = self.sound.borrow();
        self.options = sound.output_options();
        ui.set_memory(self.options.0);
        ui.set_protect(self.options.1);
        ui.set_recover(self.options.1 && self.options.2);
        ui.set_follow(self.pinned.is_none());
        ui.set_blocked(self.held.is_some());
        ui.set_current(match &self.active {
            Some(r) => r.output.name.as_str().into(),
            None if !self.initialized => "Определяем устройства…".into(),
            None => "Системный выход".into(),
        });
        let status = if self.switching.is_some() { "Проверяем подключение перед переключением…" }
            else if !self.message.is_empty() { self.message.as_str() }
            else if self.recovery.is_some() { "Защитная пауза. Ждём те же наушники до 10 секунд." }
            else if let Some(reason) = self.held { reason }
            else if self.inventory.is_none() && self.initialized { "Нет данных системы. Автовыбор, защита и память громкости недоступны." }
            else if self.pinned.is_some() { "Закреплено за плеером до его закрытия. Системные настройки не изменены." }
            else { "Плеер следует за системным выходом. Профили EQ настраиваются в Настройках." };
        ui.set_status(status.into());
        let default = self.inventory.as_ref().and_then(|i| i.find(None));
        ui.set_system(default.map(|r| r.output.name.as_str()).unwrap_or("").into());
        let rows = self.inventory.iter().flat_map(|i| &i.routes).map(|route| {
            let output = &route.output;
            let selected = self.held.is_none() && self.active.as_ref() == Some(route);
            let saved = sound.saved_volume(&output.id);
            let driver = route.device.split_once('/').map(|p| p.0).unwrap_or("");
            let driver = match driver { "pulse" => "PulseAudio", "pipewire" => "PipeWire", "wasapi" => "WASAPI", other => other };
            OutputRow { name: output.name.as_str().into(), selected, system: Some(route) == default,
                driver: driver.into(), saved: saved.map_or(-1, |v| (v * 100.).round() as i32) }
        }).collect::<Vec<_>>();
        ui.set_rows(ModelRc::new(VecModel::from(rows)));
        ui.set_warning(if let Some(choice) = &self.pending {
            let name = self.inventory.as_ref().and_then(|i| i.find(Some(&choice.id))).map_or("", |r| r.output.name.as_str());
            slint::format!("Громче: {:.0}% · {}", choice.level * 100., name)
        } else { "".into() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_a_real_device_level_and_only_an_increase_needs_consent() {
        assert_eq!(proposed(0.6, Some(0.)), (0., false));
        assert_eq!(proposed(0., Some(0.25)), (0.25, true));
        assert_eq!(proposed(0.25, None), (0.25, false));
    }

    #[test]
    fn recovery_needs_a_stable_return_and_an_uninterrupted_local_intent() {
        let now = Instant::now();
        let intent = Intent { token: Some(12), generation: 3, volume: 0.3 };
        let mut ticket = Return { intent, until: now + GRACE, stable: None, restart: None, observed_loss: false };
        assert!(ticket.valid(now, intent, true, true));
        assert!(!ticket.ready(now, true));
        assert!(!ticket.ready(now + STABLE, true));
        assert!(!ticket.ready(now + STABLE, false));
        assert!(!ticket.ready(now + STABLE, true));
        assert!(ticket.ready(now + STABLE * 2, true));
        assert!(!ticket.valid(now + GRACE, intent, true, true));
        assert!(!ticket.valid(now, intent, true, false));
        assert!(!ticket.valid(now, Intent { token: Some(13), ..intent }, true, true));
        assert!(!ticket.valid(now, Intent { generation: 4, ..intent }, true, true));
        assert!(!ticket.valid(now, Intent { volume: 0.7, ..intent }, true, true));
    }
}
