//! Popup actions refer to a queue occurrence, never just the row number currently under the pointer.
use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{text, State};
use crate::{hub, queue::Queue, WaveSteering};

const ACTIONS: [&str; 7] = ["more", "change", "energetic", "calm", "new", "not_now", "no_artist"];

fn target(q: &Queue, token: u64) -> Option<&str> {
    let i = q.row_index(token)?;
    if i < q.index()? || q.row_source(i).is_some() { return None; }
    let reference = q.items()[i].listen_ref.as_str();
    (!reference.is_empty()).then_some(reference)
}

impl State {
    pub(super) fn refresh_steering(&self, q: &Queue) {
        let Some(ui) = self.ctx.ui.upgrade() else { return };
        let panel = ui.global::<WaveSteering>();
        let mut rows = self.steering_rows.borrow_mut();
        let selected = rows.get(panel.get_target() as usize).copied();
        rows.clear();
        let mut labels = Vec::new();
        if self.ctx.hub.wave.borrow().on() {
            if let Some(current) = q.index() {
                for (i, item) in q.items().iter().enumerate().skip(current) {
                    if item.listen_ref.is_empty() || q.row_source(i).is_some() { continue; }
                    let label = if i == current { "Сейчас" } else { "Далее" };
                    labels.push(SharedString::from(format!("{label}: {} — {}", item.artist, item.title)));
                    rows.push(q.row_token(i).unwrap());
                }
            }
        }
        let index = selected.and_then(|row| rows.iter().position(|&r| r == row)).unwrap_or(0);
        panel.set_targets(ModelRc::new(VecModel::from(labels)));
        panel.set_target(index as i32);
    }

    pub(super) fn reset_steering(&self) {
        if let Some(ui) = self.ctx.ui.upgrade() {
            let panel = ui.global::<WaveSteering>();
            panel.set_only_new(false);
            panel.set_target(0);
            panel.set_message("".into());
        }
    }

    pub(super) fn update_steering(&self, wave: &hub::WaveLive) {
        if let Some(ui) = self.ctx.ui.upgrade() {
            let panel = ui.global::<WaveSteering>();
            panel.set_active(wave.on());
            panel.set_busy(wave.asking || wave.retuning || self.ctx.hub.wave_busy.get() || ui.get_queue_busy());
        }
    }

    pub(super) fn steer(&self, index: i32) {
        let Some(ui) = self.ctx.ui.upgrade() else { return };
        let Some(&action) = ACTIONS.get(index as usize) else { return };
        let panel = ui.global::<WaveSteering>();
        let q = self.ctx.queue.borrow();
        let mut wave = self.ctx.hub.wave.borrow_mut();
        if !wave.on() || wave.asking || wave.retuning || self.ctx.hub.wave_busy.get() || ui.get_queue_busy()
            || !self.mood.borrow().matches(&wave, q.instance()) { return; }
        let command = if action == "new" {
            json!({"action": action, "enabled": !panel.get_only_new()})
        } else {
            let token = self.steering_rows.borrow().get(panel.get_target() as usize).copied();
            let Some(reference) = token.and_then(|row| target(&q, row)) else {
                panel.set_message("Очередь изменилась. Выберите песню ещё раз.".into());
                return;
            };
            json!({"action": action, "ref": reference})
        };
        panel.set_busy(true);
        panel.set_message("Обновляем только следующие песни…".into());
        self.request_wave(&q, &mut wave, None, Some((action, command)));
    }

    pub(super) fn steering_error(&self, error: &str) {
        if let Some(ui) = self.ctx.ui.upgrade() {
            ui.global::<WaveSteering>().set_message(error.into());
        }
    }

    pub(super) fn steering_result(&self, action: &str, value: &Value, batch: &hub::WaveBatch) -> Result<(), String> {
        let Some(only_new) = value["only_new"].as_bool() else {
            return Err("Для управления волной обновите Хаб.".into());
        };
        let Some(ui) = self.ctx.ui.upgrade() else { return Ok(()) };
        let panel = ui.global::<WaveSteering>();
        panel.set_only_new(only_new);
        panel.set_target(0);
        let diagnostic = text(value, "preferences_status");
        let message = if batch.tracks.is_empty() {
            if batch.pending { "Готовим полные записи…" } else { "Нет подходящих полных записей." }
        } else if !diagnostic.is_empty() && matches!(action, "energetic" | "calm" | "more" | "change") {
            diagnostic
        } else {
            match action {
                "more" => "Усилили влияние выбранной песни.",
                "change" => "Постепенно меняем направление волны.",
                "energetic" => "Постепенно повышаем энергию.",
                "calm" => "Постепенно переходим к мягкому звучанию.",
                "new" if only_new => "Исключили знакомые записи из этой волны.",
                "new" => "Вернули обычные настройки знакомости.",
                "not_now" => "Не предложим эту песню в волне в течение часа.",
                _ => "Убрали исполнителя до конца этой волны.",
            }
        };
        panel.set_message(message.into());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Item;

    #[test]
    fn track_action_follows_the_row_but_never_retargets_manual_or_past_music() {
        let songs = ["dz:1", "dz:2", "dz:3"].map(|reference| {
            let mut item = Item::file("", "Название");
            item.listen_ref = reference.to_string();
            item
        });
        let mut q = Queue::from_tracks("Волна", songs.into());
        q.select(0);
        let selected = q.row_token(2).unwrap();
        q.move_item(2, 1);
        assert_eq!(target(&q, selected), Some("dz:3"));
        q.set_source(2..3, "search");
        assert_eq!(target(&q, q.row_token(2).unwrap()), None);
        q.select(2);
        assert_eq!(target(&q, selected), None);
        q.remove(1);
        assert_eq!(target(&q, selected), None);
    }
}
