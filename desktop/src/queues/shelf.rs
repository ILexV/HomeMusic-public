//! One account-bound atomic file. Keep both sides of a switch until the
//! ordinary playback checkpoint has also caught up. Never persist live events.
use std::path::PathBuf;
use serde_json::{json, Value};
use crate::{playback_session::{self as session, SavedPlayback}, queue::Queue};

const MAX_SLOTS: usize = 12;
const MAX_BYTES: usize = 32 * 1024 * 1024;
const BAD: &str = "Не удалось прочитать очереди. Сохранённый файл оставлен без изменений.";

struct Slot {
    key: usize,
    name: String,
    body: Vec<u8>,
    detail: String,
    // Retain the journal, pending wave feedback and in-memory errors without
    // serialising them. No other instance can inherit them through a title.
    live: Option<SavedPlayback>,
}

pub(super) struct Shelf {
    account: String,
    path: PathBuf,
    slots: Vec<Slot>,
    active: usize,
}

fn detail(queue: &Queue, position: f32) -> String {
    match queue.index() {
        Some(i) => format!("{} из {} · {}", i + 1, queue.items().len(), crate::queue::total_clock(position as u64)),
        None => queue.total_label(),
    }
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty() && name.chars().count() <= 36 && !name.chars().any(char::is_control) && !name.contains("://")
}

fn safe(body: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(body) else { return false };
    text.match_indices("://").all(|(i, _)| text[..i].ends_with("\"file") && text[i..].starts_with(":///"))
}

impl Shelf {
    pub(super) fn load(account: String, path: PathBuf) -> Result<Self, &'static str> {
        let mut shelf = Shelf { account, path, slots: Vec::new(), active: 0 };
        let mut file = match std::fs::File::open(&shelf.path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                shelf.slots.push(Slot { key: 0, name: "Основная".into(), body: Vec::new(), detail: String::new(), live: None });
                return Ok(shelf);
            }
            Err(_) => return Err(BAD),
        };
        use std::io::Read;
        let mut data = Vec::new();
        file.by_ref().take(MAX_BYTES as u64 + 1).read_to_end(&mut data).map_err(|_| BAD)?;
        if data.len() > MAX_BYTES { return Err(BAD); }
        let mut lines = data.split(|b| *b == b'\n');
        let header: Value = serde_json::from_slice(lines.next().ok_or(BAD)?).map_err(|_| BAD)?;
        if header["schema"] != 1 || header["account"] != shelf.account { return Err(BAD); }
        let names = header["names"].as_array().ok_or(BAD)?;
        if !(1..=MAX_SLOTS).contains(&names.len()) { return Err(BAD); }
        shelf.active = usize::try_from(header["active"].as_u64().ok_or(BAD)?).ok().filter(|i| *i < names.len()).ok_or(BAD)?;
        for entry in names {
            let name = entry["name"].as_str().filter(|n| valid_name(n)).ok_or(BAD)?;
            let key = usize::try_from(entry["key"].as_u64().ok_or(BAD)?).ok().filter(|k| *k < MAX_SLOTS).ok_or(BAD)?;
            if shelf.slots.iter().any(|slot| slot.key == key) { return Err(BAD); }
            let body = lines.next().filter(|bytes| safe(bytes)).ok_or(BAD)?;
            let saved = session::decode(body, &shelf.account).ok_or(BAD)?;
            shelf.slots.push(Slot { key, name: name.into(), body: body.into(), detail: detail(&saved.queue, saved.position_s), live: None });
        }
        if lines.next().is_some() { return Err(BAD); }
        Ok(shelf)
    }

    pub(super) fn active(&self) -> usize { self.slots[self.active].key }

    // The playback checkpoint identifies what was actually opened. If the
    // process stopped between the two atomic writes, the old player still
    // owns its previous slot; never overwrite the unopened destination.
    pub(super) fn resume(&mut self, current: Option<usize>) {
        if let Some(index) = self.slots.iter().position(|slot| Some(slot.key) == current) { self.active = index; }
    }

    fn save(&self) -> Result<(), &'static str> {
        let names: Vec<_> = self.slots.iter().map(|slot| json!({"key":slot.key,"name":slot.name})).collect();
        let header = json!({"schema":1,"account":self.account,"active":self.active,"names":names}).to_string();
        let mut parts = vec![header.as_bytes()];
        for slot in &self.slots { parts.push(b"\n"); parts.push(&slot.body); }
        if parts.iter().map(|p| p.len()).sum::<usize>() > MAX_BYTES { return Err("Очереди занимают больше 32 МБ. Изменения не сохранены."); }
        session::atomic_write_parts(&self.path, &parts).map_err(|_| "Не удалось сохранить очереди. Проверьте свободное место и права доступа.")
    }

    pub(super) fn lines(&self, q: &Queue, position: f32) -> Vec<crate::SavedLine> {
        self.slots.iter().enumerate().map(|(i, slot)| crate::SavedLine {
            name: slot.name.as_str().into(), active: i == self.active,
            detail: if i == self.active { detail(q, position).into() } else { slot.detail.as_str().into() },
        }).collect()
    }

    pub(super) fn checkpoint(&mut self, q: &Queue, position: f32, album: &str, wave: &crate::hub::WaveLive) -> Result<(), String> {
        let body = session::encode(&self.account, q, position, album, wave.on().then_some(wave))?;
        if !safe(&body) { return Err("Очередь содержит сетевые адреса. Переключение отменено.".into()); }
        self.slots[self.active].body = body;
        self.slots[self.active].detail = detail(q, position);
        Ok(())
    }

    // Write failure leaves both the live queue and the list of slots untouched.
    pub(super) fn change(&mut self, action: &str, index: usize, name: &str) -> Result<Option<(usize, SavedPlayback)>, String> {
        let old = self.active;
        let name = name.trim();
        if matches!(action, "create" | "rename") {
            if !valid_name(name) { return Err("Введите название от 1 до 36 знаков без сетевых адресов.".into()); }
            let key = name.to_lowercase();
            if self.slots.iter().any(|slot| slot.name.to_lowercase() == key) { return Err("Такое название уже занято.".into()); }
        } else if index >= self.slots.len() || index == old { return Err("Выберите другую очередь.".into()); }
        match action {
            "rename" => {
                let previous = std::mem::replace(&mut self.slots[old].name, name.to_string());
                if let Err(error) = self.save() { self.slots[old].name = previous; return Err(error.into()); }
                return Ok(None);
            }
            "delete" => {
                let removed = self.slots.remove(index);
                if index < old { self.active -= 1; }
                if let Err(error) = self.save() { self.slots.insert(index, removed); self.active = old; return Err(error.into()); }
                return Ok(None);
            }
            "create" => {
                if self.slots.len() >= MAX_SLOTS { return Err("Можно хранить до 12 очередей. Удалите ненужную перед созданием новой.".into()); }
                let q = Queue::from_tracks("", Vec::new());
                let body = session::encode(&self.account, &q, 0.0, "", None)?;
                self.active = self.slots.len();
                let key = (0..MAX_SLOTS).find(|key| self.slots.iter().all(|slot| slot.key != *key)).unwrap();
                self.slots.push(Slot { key, name: name.into(), body, detail: q.total_label(), live: None });
            }
            "open" => self.active = index,
            _ => return Err("Неизвестное действие с очередью".into()),
        }
        if let Err(error) = self.save() {
            self.active = old;
            if action == "create" { self.slots.pop(); }
            return Err(error.into());
        }
        let slot = &mut self.slots[self.active];
        let saved = slot.live.take().or_else(|| session::decode(&slot.body, &self.account)).ok_or(BAD)?;
        Ok(Some((old, saved)))
    }

    pub(super) fn park(&mut self, at: usize, saved: SavedPlayback) { self.slots[at].live = Some(saved); }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn named_slots_survive_restart_keep_duplicate_cursor_and_reject_foreign_or_truncated_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queues");
        let mut shelf = Shelf::load("a".into(), path.clone()).unwrap();
        let mut q = Queue::from_tracks("", vec![crate::queue::Item::file("song", "Один"); 2]);
        q.select(1);
        shelf.checkpoint(&q, 73., "album", &Default::default()).unwrap();
        let (_, second) = shelf.change("create", 0, "Дорога").unwrap().unwrap();
        assert!(second.queue.is_empty());
        assert!(Shelf::load("b".into(), path.clone()).is_err());
        let mut interrupted = Shelf::load("a".into(), path.clone()).unwrap();
        interrupted.resume(Some(0));
        assert_eq!(interrupted.active(), 0);
        let mut restored = Shelf::load("a".into(), path.clone()).unwrap();
        let (_, first) = restored.change("open", 0, "").unwrap().unwrap();
        assert_eq!(first.queue.index(), Some(1));
        assert_eq!(first.position_s, 73.);
        assert_eq!(first.album_id, "album");
        assert!(restored.checkpoint(&Queue::from_path("https://example.org/credential", "", ""), 0., "", &Default::default()).is_err());
        std::fs::write(&path, b"{\"schema\":1}").unwrap();
        assert!(Shelf::load("a".into(), path).is_err());
    }
}
