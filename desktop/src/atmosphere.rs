//! A device hint is attached to ordinary Wave requests only after a confirmed opt-in.
use std::{cell::Cell, rc::Rc, sync::mpsc, time::Duration};

use serde_json::{json, Value};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{feature_context::Context, HubState, StudioWindow, WaveAtmosphere};

fn permitted(enabled: bool, private: bool, latched: bool) -> bool {
    enabled && !private && !latched
}

pub(crate) fn device(hub: &HubState) -> Option<String> {
    let listening = hub.listening.borrow();
    permitted(hub.atmosphere_enabled.get(), hub.private_mode.get(), listening.private_attempt())
        .then(|| listening.device().to_owned())
}

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
    owner: Cell<Option<u64>>,
    starting: Cell<bool>,
    timer: Timer,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State {
        ctx: ctx.clone(), window: window.as_weak(), owner: Cell::new(None),
        starting: Cell::new(false), timer: Timer::default(),
    });
    let panel = window.global::<WaveAtmosphere>();
    let weak = Rc::downgrade(&state);
    panel.on_refresh(move || {
        if let Some(s) = weak.upgrade() { s.request(None); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_save(move |enabled| {
        if let Some(s) = weak.upgrade() { s.request(Some(enabled)); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_sync(move || {
        if let Some(s) = weak.upgrade() { s.sync(); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_start(move || {
        if let Some(s) = weak.upgrade() { s.start(); }
    });
    state.request(None);
    state
}

fn confirmed(value: &Value, owner: Option<u64>, change: Option<bool>) -> Result<(u64, bool), String> {
    match (value["user_id"].as_u64(), value["enabled"].as_bool()) {
        (Some(id), Some(on)) if id > 0 && owner.is_none_or(|o| id == o) && change.is_none_or(|v| on == v) => Ok((id, on)),
        _ => Err("Хаб не подтвердил настройку этой учётной записи.".into()),
    }
}

impl State {
    fn sync(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<WaveAtmosphere>();
        let hub = &self.ctx.hub;
        let private = hub.private_mode.get() || hub.listening.borrow().private_attempt();
        panel.set_is_private(private);
        let wave = hub.wave.borrow();
        let waiting = hub.wave_busy.get();
        panel.set_can_start(!waiting && !wave.on() && !private);
        if !waiting && self.starting.replace(false) && !wave.on() {
            panel.set_status(hub.hub_note.borrow().as_str().into());
        }
        let text = if private {
            "Приватный режим или текущая приватная песня. Контекст не передаётся."
        } else if !panel.get_loaded() {
            "Настройка не подтверждена. Волна работает без контекста."
        } else if !panel.get_enabled() {
            "Волна опирается на ваш профиль и обычные настройки подбора."
        } else if waiting {
            "Подбираем и проверяем полные записи…"
        } else if !wave.on() {
            "Запустите «Мою волну» здесь или в плеере. Здесь появится объяснение последнего подбора."
        } else if wave.notice.is_empty() {
            "Волна уже играет. Настройка применяется при следующем подборе."
        } else {
            wave.notice.as_str()
        };
        if panel.get_summary().as_str() != text { panel.set_summary(text.into()); }
    }

    fn start(&self) {
        let (Some(window), Some(ui)) = (self.window.upgrade(), self.ctx.ui.upgrade()) else { return };
        let panel = window.global::<WaveAtmosphere>();
        let hub = &self.ctx.hub;
        if panel.get_busy() || hub.wave_busy.get() || hub.wave.borrow().on()
            || !permitted(hub.atmosphere_enabled.get(), hub.private_mode.get(), hub.listening.borrow().private_attempt()) {
            return;
        }
        panel.set_status(Default::default());
        self.starting.set(true);
        crate::begin_wave(&ui, hub, None, "home_card");
        self.sync();
    }

    fn request(self: &Rc<Self>, change: Option<bool>) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<WaveAtmosphere>();
        if panel.get_busy() { return; }
        let owner = self.owner.get();
        if change.is_some() && (!panel.get_loaded() || owner.is_none()) { return; }
        // Stop sending immediately, even if the PUT fails. A read can reconcile a lost reply.
        if change == Some(false) { self.ctx.hub.atmosphere_enabled.set(false); }
        panel.set_busy(true);
        panel.set_status(if change.is_some() { "Сохраняем настройку…" } else { "Проверяем настройку…" }.into());
        let client = self.ctx.hub.hub.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let body = change.map(|enabled| json!({"expected_user_id": owner, "enabled": enabled}));
            let reply = client.send(if body.is_some() { "PUT" } else { "GET" }, "/api/atmosphere", body)
                .and_then(|value| confirmed(&value, owner, change));
            let _ = tx.send(reply);
        });
        let weak = Rc::downgrade(self);
        self.timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
            let Some(s) = weak.upgrade() else { return };
            let result = match rx.try_recv() {
                Ok(reply) => reply,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("Запрос прерван.".into()),
            };
            s.timer.stop();
            let Some(window) = s.window.upgrade() else { return };
            let panel = window.global::<WaveAtmosphere>();
            panel.set_busy(false);
            panel.set_loaded(result.is_ok());
            match result {
                Ok((id, enabled)) => {
                    s.owner.set(Some(id));
                    s.ctx.hub.atmosphere_enabled.set(enabled);
                    panel.set_enabled(enabled);
                    panel.set_status(if change.is_some() {
                        "Сохранено. Изменение действует со следующего подбора, без замены очереди."
                    } else { "" }.into());
                }
                Err(error) => {
                    s.ctx.hub.atmosphere_enabled.set(false);
                    panel.set_enabled(false);
                    panel.set_status(format!("Проверьте связь с Хабом и обновите настройку. {error}").into());
                }
            }
            s.sync();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_track_stays_out_even_after_leaving_private_mode() {
        assert!(!permitted(false, false, false));
        assert!(!permitted(true, true, false));
        assert!(!permitted(true, false, true));
        assert!(permitted(true, false, false));
    }

    #[test]
    fn another_account_or_unconfirmed_disable_cannot_restore_opt_in() {
        let reply = json!({"user_id": 7, "enabled": true});
        assert!(confirmed(&reply, Some(8), None).is_err());
        assert!(confirmed(&reply, Some(7), Some(false)).is_err());
        assert!(confirmed(&json!({"user_id": 7, "enabled": "true"}), Some(7), None).is_err());
        assert_eq!(confirmed(&reply, Some(7), Some(true)).unwrap(), (7, true));
    }
}
