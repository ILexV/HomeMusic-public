//! Private listening is a local account switch, not a network request. The optional
//! extra cues are independently controlled by the authenticated Hub account.
use std::{cell::Cell, path::{Path, PathBuf}, rc::Rc, sync::mpsc, time::Duration};

use serde_json::json;
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{feature_context::Context, navidrome::ServerConfig, playback_session, ListeningPrivacy, StudioWindow};

fn marker(config: &ServerConfig) -> PathBuf {
    crate::paths::dir().join("listening-data").join(playback_session::account_key(config)).join("private")
}

fn read_mode(path: &Path) -> Result<bool, ()> {
    match std::fs::read(path) {
        Ok(body) if body == b"1" => Ok(true),
        Ok(body) if body == b"0" => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        _ => Err(()),
    }
}

pub(crate) fn load(config: &ServerConfig) -> bool {
    read_mode(&marker(config)).unwrap_or(true)
}

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<StudioWindow>,
    owner: Cell<Option<u64>>,
    timer: Timer,
    reconnect: Timer,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<State> {
    let state = Rc::new(State { ctx: ctx.clone(), window: window.as_weak(), owner: Cell::new(None),
                              timer: Timer::default(), reconnect: Timer::default() });
    let panel = window.global::<ListeningPrivacy>();
    panel.set_is_private(ctx.hub.private_mode.get());
    if read_mode(&marker(&ctx.config)).is_err() {
        panel.set_local_error("Не удалось прочесть настройку. Для защиты истории включён приватный режим.".into());
    }
    let weak = Rc::downgrade(&state);
    panel.on_toggle_private(move || {
        if let Some(s) = weak.upgrade() { s.toggle_private(); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_refresh(move || {
        if let Some(s) = weak.upgrade() { s.request(None); }
    });
    let weak = Rc::downgrade(&state);
    panel.on_toggle_cues(move || {
        let Some(s) = weak.upgrade() else { return };
        let Some(window) = s.window.upgrade() else { return };
        s.request(Some(!window.global::<ListeningPrivacy>().get_cues()));
    });
    let weak = Rc::downgrade(&state);
    panel.on_sync_status(move || {
        let Some(s) = weak.upgrade() else { return };
        let Some(window) = s.window.upgrade() else { return };
        let panel = window.global::<ListeningPrivacy>();
        let listening = s.ctx.hub.listening.borrow();
        panel.set_outbox(listening.sync_status().into());
        panel.set_latched(listening.private_attempt());
    });
    state.request(None);
    state
}

impl State {
    fn toggle_private(&self) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<ListeningPrivacy>();
        let hub = &self.ctx.hub;
        let private = !hub.private_mode.get();
        let saved = playback_session::atomic_write(&marker(&self.ctx.config), if private { b"1" } else { b"0" });
        if saved.is_err() {
            if !private {
                panel.set_local_error("Не удалось сохранить настройку. Приватный режим остался включён.".into());
                return;
            }
            panel.set_local_error("Приватный режим включён до выхода. Не удалось сохранить настройку на диске.".into());
        } else {
            panel.set_local_error(Default::default());
        }
        hub.private_mode.set(private);
        if private { hub.listening.borrow_mut().enter_private(); }
        // Force the prepared deck and waveform to pick up the new stream policy, even
        // when the next row itself has not changed.
        self.ctx.player.borrow_mut().cancel_preload();
        self.ctx.waves.prepare(None);
        hub.recording_revision.set(hub.recording_revision.get().wrapping_add(1));
        panel.set_is_private(private);
        panel.invoke_sync_status();
    }

    fn request(self: &Rc<Self>, change: Option<bool>) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<ListeningPrivacy>();
        if panel.get_busy() { return; }
        let owner = self.owner.get();
        if change.is_some() && owner.is_none() { return; }
        self.reconnect.stop();
        if change == Some(false) { self.ctx.hub.listening.borrow_mut().set_behavior(false); }
        panel.set_busy(true);
        let client = self.ctx.hub.hub.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let body = change.map(|enabled| json!({"expected_user_id": owner, "enabled": enabled}));
            let response = client.send(if body.is_some() { "PUT" } else { "GET" }, "/api/plays/behavior", body)
                .and_then(|value| match (value["user_id"].as_u64(), value["enabled"].as_bool()) {
                    (Some(id), Some(on)) if id > 0 && owner.is_none_or(|o| id == o) && change.is_none_or(|v| on == v) => Ok((id, on)),
                    _ => Err("Хаб не подтвердил настройку этой учётной записи.".to_owned()),
                });
            let _ = tx.send(response);
        });
        let weak = Rc::downgrade(self);
        self.timer.start(TimerMode::Repeated, Duration::from_millis(150), move || {
            let Some(s) = weak.upgrade() else { return };
            let response = match rx.try_recv() {
                Ok(reply) => reply,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("Запрос прерван.".to_owned()),
            };
            s.timer.stop();
            let Some(window) = s.window.upgrade() else { return };
            let panel = window.global::<ListeningPrivacy>();
            panel.set_busy(false);
            match response {
                Ok((id, enabled)) => {
                    s.owner.set(Some(id));
                    s.ctx.hub.listening.borrow_mut().set_behavior(enabled);
                    panel.set_cues(enabled);
                    panel.set_loaded(true);
                    panel.set_remote_error(Default::default());
                }
                Err(error) => {
                    s.ctx.hub.listening.borrow_mut().set_behavior(false);
                    panel.set_loaded(false);
                    panel.set_remote_error(format!("Настройка Хаба не подтверждена. Новые жесты не записываются. {error}").into());
                    // Re-read only; never replay a failed mutation over a newer setting.
                    let weak = Rc::downgrade(&s);
                    s.reconnect.start(TimerMode::SingleShot, Duration::from_secs(120), move || {
                        if let Some(s) = weak.upgrade() { s.request(None); }
                    });
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_marker_survives_restart_and_is_account_bound() {
        let config = ServerConfig { user: "alice".into(), hub: "https://hub.invalid".into(), ..Default::default() };
        let mut other = config.clone();
        other.user = "bob".into();
        assert_ne!(marker(&config), marker(&other));
        other = config.clone();
        other.hub = "https://other.invalid".into();
        assert_ne!(marker(&config), marker(&other));
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("private");
        assert_eq!(read_mode(&file), Ok(false));
        playback_session::atomic_write(&file, b"1").unwrap();
        assert_eq!(read_mode(&file), Ok(true));
        playback_session::atomic_write(&file, b"").unwrap();
        assert!(read_mode(&file).unwrap_or(true));
        playback_session::atomic_write(&file, b"0").unwrap();
        assert_eq!(read_mode(&file), Ok(false));
    }
}
