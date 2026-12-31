use std::cell::{Cell, RefCell};
use std::io::Read;
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use slint::ComponentHandle;

use super::{pins, section, Pane, Row};
use crate::hub::{self, MixSnapshot, Playable, PlaylistLine};
use crate::{feature_context::Context, AppWindow, Browser, HomeActions, HubEvent, HubState};

const REPEAT: &str = "На повторе · 4 недели";
const FORGOTTEN: &str = "Давно не слушал";
const DISCOVERY: &str = "Открытия недели";
const RELEASES: &str = "Новинки любимых исполнителей";
const MAX_CARDS: usize = 12;

#[derive(Default)]
pub(crate) struct Shelf {
    songs: Vec<Playable>,
    cards: Vec<Row>,
}

impl Shelf {
    fn parse(value: &Value, kind: &'static str) -> Self {
        let mut shelf = Self::default();
        for raw in value.as_array().into_iter().flatten().take(MAX_CARDS) {
            let Some(song) = hub::playable(raw) else { continue };
            let mut card = song_card(kind, shelf.songs.len(), &song);
            if card.cover_id.is_empty() { card.cover_id = catalog_art(raw); }
            if kind == "repeat" {
                if let Some(count) = raw["listens"].as_u64() { card.detail = format!("{count}× · {}", song.artist); }
            } else if kind == "discovery" {
                card.title.clone_from(&song.artist);
                card.detail.clone_from(&song.title);
            }
            shelf.cards.push(card);
            shelf.songs.push(song);
        }
        shelf
    }
}

fn song_card(kind: &'static str, index: usize, song: &Playable) -> Row {
    Row {
        kind, key: index.to_string(), title: song.title.clone(), detail: song.artist.clone(),
        cover_id: song.nd_song_id.clone(), song_id: song.nd_song_id.clone(), ..Default::default()
    }
}

fn release_cards(body: &Value) -> Vec<Row> {
    body["items"].as_array().into_iter().flatten().filter_map(|raw| {
        let key = raw["ref"].as_str()?;
        let id = key.strip_prefix("dz:")?;
        if id.is_empty() || id.len() > 20 || !id.bytes().all(|b| b.is_ascii_digit()) { return None; }
        Some(Row {
            kind: "release", key: key.into(), title: raw["title"].as_str()?.into(),
            detail: raw["artist"].as_str()?.into(), cover_id: catalog_art(raw), ..Default::default()
        })
    }).take(MAX_CARDS).collect()
}

// A catalog URL is not a download instruction. Retain just a Deezer cover digest;
// construct a fixed HTTPS thumbnail request without cookies, parameters or redirects.
fn catalog_art(raw: &Value) -> String {
    for field in ["cover_small_url", "cover_url"] {
        let Some(url) = raw[field].as_str().and_then(|s| url::Url::parse(s).ok()) else { continue };
        if url.scheme() != "https" || !matches!(url.host_str(), Some("e-cdns-images.dzcdn.net" | "cdn-images.dzcdn.net")) {
            continue;
        }
        let Some(id) = url.path().strip_prefix("/images/cover/").and_then(|rest| rest.split('/').next()) else { continue };
        if digest(id) { return format!("dz-art:{id}"); }
    }
    String::new()
}

fn digest(id: &str) -> bool { id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit()) }

fn fetch_art(client: &ureq::Agent, key: &str) -> Option<Vec<u8>> {
    let id = key.strip_prefix("dz-art:").filter(|id| digest(id))?;
    let response = client.get(&format!("https://e-cdns-images.dzcdn.net/images/cover/{id}/250x250-000000-80-0-0.jpg"))
        .call().ok()?;
    if response.status() != 200 { return None; }
    let mut bytes = Vec::new();
    response.into_reader().take(1_000_001).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 1_000_000 { return None; }
    let (width, height) = image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format().ok()?.into_dimensions().ok()?;
    (width <= 512 && height <= 512).then_some(bytes)
}

pub(crate) fn request_art(hub: &HubState, id: &str) -> Option<slint::Image> {
    if !id.starts_with("dz-art:") { return crate::request_cover(hub, id); }
    let mut cache = hub.covers.borrow_mut();
    if let Some(image) = cache.images.get(id) { return image.clone(); }
    let sender = hub.personal.art.borrow();
    if cache.reserve(id) && sender.as_ref().is_none_or(|tx| tx.send(id.to_owned()).is_err()) {
        cache.pending.remove(id);
    }
    None
}

#[derive(Default)]
pub(crate) struct Personal {
    pub(crate) resumes: RefCell<Vec<Row>>,
    pub(super) pinned: RefCell<Vec<Row>>,
    pub(super) pin_lists: RefCell<Vec<PlaylistLine>>,
    repeat: RefCell<Shelf>,
    forgotten: RefCell<Shelf>,
    discoveries: RefCell<Shelf>,
    releases: RefCell<Vec<Row>>,
    art: RefCell<Option<mpsc::Sender<String>>>,
    requested: Cell<Option<Instant>>,
    pending: Cell<u8>,
    failures: RefCell<Vec<&'static str>>,
}

fn append(rows: &mut Vec<Row>, title: &str, cards: &[Row]) {
    if cards.is_empty() { return; }
    rows.push(section(title));
    rows.extend_from_slice(cards);
}

impl Personal {
    pub(super) fn append(&self, rows: &mut Vec<Row>, mix: &MixSnapshot, hour: u32) {
        append(rows, "Продолжить прослушивание", &self.resumes.borrow());
        append(rows, "Закреплено", &self.pinned.borrow());
        // Surface a different stretch of the account's daily mix in each daypart.
        // Card indices point into the real mix, not into the rotated preview.
        if !mix.tracks.is_empty() {
            let (period, label) = match hour {
                0..=4 => (0, "Ночной микс"), 5..=11 => (1, "Утренний микс"),
                12..=17 => (2, "Дневной микс"), _ => (3, "Вечерний микс"),
            };
            rows.push(section(&format!("Специально для тебя · {label}")));
            let count = mix.tracks.len();
            let start = period * count / 4;
            for i in 0..MAX_CARDS.min(count) {
                let index = (start + i) % count;
                rows.push(song_card("recommend", index, &mix.tracks[index]));
            }
        }
        append(rows, DISCOVERY, &self.discoveries.borrow().cards);
        append(rows, FORGOTTEN, &self.forgotten.borrow().cards);
        append(rows, REPEAT, &self.repeat.borrow().cards);
        append(rows, RELEASES, &self.releases.borrow());
    }

    pub(crate) fn with_songs(&self, kind: &str, play: impl FnOnce(&str, &[Playable])) {
        let (name, shelf) = match kind {
            "repeat" => (REPEAT, &self.repeat),
            "forgotten" => (FORGOTTEN, &self.forgotten),
            "discovery" => (DISCOVERY, &self.discoveries),
            _ => return,
        };
        play(name, &shelf.borrow().songs);
    }
}

pub(crate) enum Event {
    Listening(Result<(Shelf, Shelf), String>),
    Discoveries(Result<Shelf, String>),
    Releases(Result<(Vec<Row>, bool), String>),
    Choices(Result<Vec<PlaylistLine>, String>),
    Pins(Result<Vec<Row>, &'static str>),
}

pub(crate) fn fetch_personal(hub: &HubState) {
    let state = &hub.personal;
    if state.pending.get() != 0 || state.requested.get().is_some_and(|time| time.elapsed() < Duration::from_secs(600)) {
        return;
    }
    state.pending.set(3);
    state.requested.set(Some(Instant::now()));
    state.failures.borrow_mut().clear();
    crate::spawn_fetch(hub, |client| HubEvent::Personal(Event::Listening(
        client.send("GET", "/api/personal-home", None).map(|v| (
            Shelf::parse(&v["repeat"], "repeat"), Shelf::parse(&v["forgotten"], "forgotten"),
        )))));
    crate::spawn_fetch(hub, |client| HubEvent::Personal(Event::Discoveries(
        client.send("GET", "/api/personal-home/discoveries", None).map(|v| Shelf::parse(&v, "discovery")))));
    crate::spawn_fetch(hub, |client| HubEvent::Personal(Event::Releases(
        client.send("GET", "/api/releases?period=month", None).map(|v| (release_cards(&v), v["partial"] == true)))));
}

pub(crate) fn apply(ui: &AppWindow, hub: &HubState, browser: &RefCell<Browser>, event: Event) {
    let state = &hub.personal;
    let actions = ui.global::<HomeActions>();
    let failed = match event {
        Event::Listening(Ok((repeat, forgotten))) => {
            state.repeat.replace(repeat);
            state.forgotten.replace(forgotten);
            None
        }
        Event::Discoveries(Ok(shelf)) => { state.discoveries.replace(shelf); None }
        Event::Releases(Ok((rows, partial))) => {
            state.releases.replace(rows);
            partial.then_some("часть новинок")
        }
        Event::Listening(Err(_)) => Some("история прослушиваний"),
        Event::Discoveries(Err(_)) => Some("открытия недели"),
        Event::Releases(Err(_)) => Some("новинки"),
        Event::Choices(result) => {
            actions.set_loading(false);
            match result {
                Ok(lists) => { state.pin_lists.replace(lists); }
                Err(_) => actions.set_status("Не удалось обновить плейлисты.".into()),
            }
            pins::choices(ui, hub, &browser.borrow());
            return;
        }
        Event::Pins(result) => {
            actions.set_saving(false);
            match result {
                Ok(rows) => { state.pinned.replace(rows); }
                Err(message) => actions.set_status(message.into()),
            }
            pins::choices(ui, hub, &browser.borrow());
            return;
        }
    };
    let mut failures = state.failures.borrow_mut();
    if let Some(shelf) = failed { failures.push(shelf); }
    state.pending.set(state.pending.get() - 1);
    actions.set_notice(if failures.is_empty() { "".into() } else {
        format!("Не удалось обновить: {}.", failures.join(", ")).into()
    });
}

pub(crate) fn bind(ctx: &Context, browser: &Rc<RefCell<Browser>>) -> impl Drop {
    let (tx, rx) = mpsc::channel::<String>();
    ctx.hub.personal.art.replace(Some(tx));
    let events = Arc::clone(&ctx.hub.events);
    let config = ctx.config.as_ref().clone();
    thread::spawn(move || {
        let client = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(5)).build();
        let cache = crate::media_cache::Cache::new(&config);
        while let Ok(id) = rx.recv() {
            let pixels = cache.cover(&id, || fetch_art(&client, &id));
            crate::push_event(&events, HubEvent::Cover { id, pixels });
        }
    });
    pins::bind(ctx, browser)
}

pub(super) fn clock_tick(ctx: &Context, hour: &Cell<u32>) {
    if ctx.hub.pane.get() != Pane::Home { return; }
    let Some(ui) = ctx.ui.upgrade() else { return; };
    let current = super::local_hour();
    if hour.replace(current) != current {
        crate::refresh_home(&ui, &ctx.hub, ctx.player.borrow().snapshot().playing);
        fetch_personal(&ctx.hub);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rotated_cards_and_compacted_discoveries_keep_the_actual_song_index() {
        let mix = hub::parse_mix_today(&json!({"mix":{"tracks":[
            {"ref":"nd:one", "title":"One"}, {"ref":"nd:two", "title":"Two"},
            {"ref":"nd:three", "title":"Three"}, {"ref":"nd:four", "title":"Four"}
        ]}}));
        let state = Personal::default();
        state.discoveries.replace(Shelf::parse(&json!([{}, {"ref":"dz:1", "artist":"Guest", "title":"New"}]), "discovery"));
        let mut rows = Vec::new();
        state.append(&mut rows, &mix, 20);
        assert_eq!(rows[1].key, "3");
        assert_eq!(rows[1].cover_id, "four");
        assert_eq!(rows[2].key, "0");
        let card = rows.last().unwrap();
        assert_eq!(card.title, "Guest");
        state.with_songs(card.kind, |_, songs| assert_eq!(songs[card.key.parse::<usize>().unwrap()].reference, "dz:1"));
    }

    #[test]
    fn releases_retain_only_album_identity_and_a_valid_thumbnail_digest() {
        let digest = "1234567890abcdef1234567890abcdef";
        let cards = release_cards(&json!({"items":[
            {"ref":"dz:7", "artist":"A", "title":"Same", "cover_url":format!("https://e-cdns-images.dzcdn.net/images/cover/{digest}/250.jpg?token=private")},
            {"ref":"dz:8", "artist":"A", "title":"Same", "cover_url":format!("https://images.invalid/images/cover/{digest}/250.jpg")},
            {"ref":"dz:7/path", "artist":"A", "title":"Bad"}
        ]}));
        assert_eq!(cards.len(), 2);
        assert_eq!(cards[0].cover_id, format!("dz-art:{digest}"));
        assert!(cards[1].cover_id.is_empty());
        assert_eq!(cards[1].key, "dz:8");
    }
}
