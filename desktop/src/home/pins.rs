//! Pin identity is (type, library id), never the display name. Keep a small
//! account-bound preview so pins are available before the library comes back.
use std::cell::{Cell, RefCell};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use super::{personal::Event, Row};
use crate::{feature_context::Context, playback_session, AppWindow, Browser, HomeActions, HomeChoice, HubEvent, HubState};

const LIMIT: usize = 40;
const MAX_FILE: u64 = 256 * 1024;
const READ_ERROR: &str = "Не удалось прочитать закрепления. Файл не изменён.";
const WRITE_ERROR: &str = "Не удалось сохранить закрепления. Проверьте права доступа и свободное место.";

fn valid(text: &str) -> bool {
    text.len() <= 2048 && !text.contains("://") && !text.trim_start().starts_with("//")
}

fn pin(kind: &str, key: &str, title: &str, cover: &str) -> Option<Row> {
    if key.is_empty() || title.is_empty() || !valid(key) || !valid(title) { return None; }
    let (kind, label) = match kind {
        "artist" => ("artist", "Исполнитель"),
        "playlist" => ("playlist", "Плейлист"),
        _ => return None,
    };
    Some(Row {
        kind, key: key.into(), title: title.into(), detail: label.into(),
        cover_id: if valid(cover) { cover.into() } else { String::new() }, ..Default::default()
    })
}

fn load(path: &Path, account: &str) -> Result<Vec<Row>, &'static str> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(READ_ERROR),
    };
    let data: Value = serde_json::from_reader(file.take(MAX_FILE)).map_err(|_| READ_ERROR)?;
    if data["schema"] != 1 || data["account"] != account { return Err(READ_ERROR); }
    let rows = data["pins"].as_array().ok_or(READ_ERROR)?;
    if rows.len() > LIMIT { return Err(READ_ERROR); }
    rows.iter().map(|raw| {
        pin(raw["kind"].as_str().ok_or(READ_ERROR)?, raw["id"].as_str().ok_or(READ_ERROR)?,
            raw["name"].as_str().ok_or(READ_ERROR)?, raw["cover"].as_str().unwrap_or("")).ok_or(READ_ERROR)
    }).collect()
}

fn save(path: &Path, account: &str, pins: &[Row]) -> Result<(), &'static str> {
    let pins: Vec<_> = pins.iter().map(|p| json!({"kind":p.kind, "id":p.key, "name":p.title, "cover":p.cover_id})).collect();
    let body = serde_json::to_vec(&json!({"schema":1, "account":account, "pins":pins})).map_err(|_| WRITE_ERROR)?;
    if body.len() as u64 >= MAX_FILE { return Err(WRITE_ERROR); }
    playback_session::atomic_write(path, &body).map_err(|_| WRITE_ERROR)
}

type Sender = mpsc::Sender<Option<Vec<Row>>>;

pub(super) struct Binding {
    sender: Sender,
    worker: Option<thread::JoinHandle<()>>,
    clock: slint::Timer,
}

impl Drop for Binding {
    fn drop(&mut self) {
        let _ = self.sender.send(None);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

pub(super) fn bind(ctx: &Context, browser: &Rc<RefCell<Browser>>) -> Binding {
    let account = playback_session::account_key(&ctx.config);
    let path = crate::paths::dir().join("home-pins").join(format!("{account}.json"));
    let (sender, commands) = mpsc::channel::<Option<Vec<Row>>>();
    let events = Arc::clone(&ctx.hub.events);
    let worker = thread::spawn(move || {
        let notify = |result| crate::push_event(&events, HubEvent::Personal(Event::Pins(result)));
        let saved = load(&path, &account);
        let writable = saved.is_ok();
        notify(saved);
        while let Ok(Some(rows)) = commands.recv() {
            if writable { notify(save(&path, &account, &rows).map(|_| rows)); }
            else { notify(Err(READ_ERROR)); }
        }
    });
    let binding = Binding { sender, worker: Some(worker), clock: slint::Timer::default() };
    let Some(window) = ctx.ui.upgrade() else { return binding; };
    let actions = window.global::<HomeActions>();
    let context = ctx.clone();
    let hour = Cell::new(super::local_hour());
    binding.clock.start(slint::TimerMode::Repeated, Duration::from_secs(60), move || {
        super::personal::clock_tick(&context, &hour);
    });
    let context = ctx.clone();
    let catalog = browser.clone();
    actions.on_search(move || {
        if let Some(ui) = context.ui.upgrade() { choices(&ui, &context.hub, &catalog.borrow()); }
    });
    let context = ctx.clone();
    actions.on_manage(move || {
        let Some(ui) = context.ui.upgrade() else { return; };
        let actions = ui.global::<HomeActions>();
        actions.invoke_search();
        if !actions.get_artists() && !actions.get_loading() {
            actions.set_loading(true);
            crate::spawn_fetch(&context.hub, |client| HubEvent::Personal(Event::Choices(client.playlists())));
        }
    });
    let context = ctx.clone();
    let catalog = browser.clone();
    let sender = binding.sender.clone();
    actions.on_toggle(move |id, artist| {
        let Some(ui) = context.ui.upgrade() else { return; };
        let hub = &context.hub;
        let kind = if artist { "artist" } else { "playlist" };
        change(&ui, hub, &sender, kind, id.as_str(), || {
            if artist {
                let browser = catalog.borrow();
                let artist = browser.catalog.artists.iter().find(|a| a.id == id.as_str())?;
                let cover = if artist.cover_id.is_empty() {
                    browser.catalog.albums.iter().find(|a| a.artist_id == artist.id && !a.cover_id.is_empty())
                        .map(|a| a.cover_id.as_str()).unwrap_or(&artist.id)
                } else { &artist.cover_id };
                pin(kind, &artist.id, &artist.name, cover)
            } else {
                let lists = hub.personal.pin_lists.borrow();
                let list = lists.iter().find(|p| p.id == id.as_str())?;
                pin(kind, &list.id, &list.name, &list.cover_id)
            }
        });
    });
    let context = ctx.clone();
    let sender = binding.sender.clone();
    actions.on_unpin(move |source| {
        let Some(ui) = context.ui.upgrade() else { return; };
        let hub = &context.hub;
        let rows = hub.rows.borrow();
        let Some(row) = rows.get(source as usize) else { return; };
        change(&ui, hub, &sender, row.kind, &row.key, || None);
    });
    binding
}

fn change(ui: &AppWindow, hub: &HubState, sender: &Sender, kind: &str, key: &str, add: impl FnOnce() -> Option<Row>) {
    let actions = ui.global::<HomeActions>();
    if actions.get_saving() { return; }
    let mut rows = hub.personal.pinned.borrow().clone();
    if let Some(index) = rows.iter().position(|r| r.kind == kind && r.key == key) {
        rows.remove(index);
    } else if rows.len() == LIMIT {
        actions.set_status(format!("Можно закрепить до {LIMIT} карточек. Сначала открепите одну из них.").into());
        return;
    } else if let Some(row) = add() {
        rows.insert(0, row);
    } else {
        actions.set_status("Не удалось закрепить карточку. Проверьте название и обновите список.".into());
        return;
    }
    if sender.send(Some(rows)).is_ok() {
        actions.set_status("".into());
        actions.set_saving(true);
    } else {
        actions.set_status(WRITE_ERROR.into());
    }
}

pub(super) fn choices(ui: &AppWindow, hub: &HubState, browser: &Browser) {
    let actions = ui.global::<HomeActions>();
    if !actions.get_opened() { return; }
    let query = actions.get_query().trim().to_lowercase();
    let pins = hub.personal.pinned.borrow();
    let kind = if actions.get_artists() { "artist" } else { "playlist" };
    let choice = |key: &str, name: &str| {
        if !query.is_empty() && !name.to_lowercase().contains(&query) { return None; }
        Some(HomeChoice {
            id: key.into(), name: name.into(), pinned: pins.iter().any(|p| p.kind == kind && p.key == key),
        })
    };
    let items: Vec<_> = if actions.get_artists() {
        browser.catalog.artists.iter().filter_map(|a| choice(&a.id, &a.name)).collect()
    } else {
        hub.personal.pin_lists.borrow().iter().filter_map(|p| choice(&p.id, &p.name)).collect()
    };
    actions.set_choices(ModelRc::new(VecModel::from(items)));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_names_can_collide_without_losing_identity_or_crossing_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("pins.json");
        let rows = vec![pin("artist", "same", "Тёзка", "cover").unwrap(),
                        pin("playlist", "same", "Тёзка", "https://example.test/?token=secret").unwrap()];
        save(&file, "listener", &rows).unwrap();
        assert!(load(&file, "different").is_err());
        let saved = load(&file, "listener").unwrap();
        assert_eq!(rows, saved);
        assert!(saved[1].cover_id.is_empty());
        assert!(pin("artist", "https://user:secret@example.test", "Unsafe", "").is_none());
        save(&file, "listener", &rows[1..]).unwrap();
        assert_eq!(load(&file, "listener").unwrap(), rows[1..]);
    }
}
