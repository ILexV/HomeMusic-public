//! The journal is independent of the audio index: clearing music must never discard a like.
//! One request at a time; a reply acknowledges an operation, not the current state of a song.
use super::*;
use crate::{hub::{self, Marks}, HubEvent, HubState};
use std::time::Instant;

const JOURNAL: &str = "likes.json";
const SNAPSHOT: &str = "starred.json";
const INVALID: &str = "Не удалось прочитать очередь лайков. Проверьте likes.json; файл не изменён";
const LIMIT: usize = 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind { Song, Reference, Album }
impl Kind {
    fn set(self, marks: &mut Marks) -> &mut HashSet<String> {
        match self { Self::Song => &mut marks.songs, Self::Reference => &mut marks.refs, Self::Album => &mut marks.albums }
    }
}

#[derive(Clone)]
struct Decision {
    kind: Kind, id: String, liked: bool, event: String, ts: String, confirmed: bool,
    // Discover decisions use typed targets, not the downloadable catalog action.
    discovery: Option<Value>,
}
impl Decision {
    fn apply(&self, marks: &mut Marks) {
        let set = self.kind.set(marks);
        if self.liked { set.insert(self.id.clone()); } else { set.remove(&self.id); }
    }
    fn discovery_body(&self) -> Option<Value> {
        let data = self.discovery.as_ref()?;
        let mut target = if self.kind == Kind::Reference { json!({"ref":self.id}) } else { json!({"nd_song_id":self.id}) };
        target["target_data"] = data.clone();
        Some(json!({"targets":[target], "client":"desktop", "context":"discover", "unstar":!self.liked}))
    }
    fn send(&self, hub: &Hub) -> Result<String, String> {
        if let Some(body) = self.discovery_body() {
            hub.send_star(body, &self.event, &self.ts)?;
        } else { match self.kind {
            Kind::Reference => return hub.star_reference(&self.id, !self.liked, &self.event, &self.ts),
            Kind::Song => hub.star_song(&self.id, !self.liked, &self.event, &self.ts)?,
            Kind::Album => hub.star_album(&self.id, !self.liked, &self.event, &self.ts)?,
        } }
        Ok(if self.liked { "Лайк сохранён" } else { "Лайк снят" }.into())
    }
}

#[derive(Default)]
pub(super) struct Journal {
    rows: Vec<Decision>,
    invalid: bool,
    error: String,
}
impl Journal {
    pub(super) fn open(root: &Path) -> Self {
        match read_json(root, JOURNAL).and_then(|file| file.as_ref().map(Self::parse).transpose()) {
            Ok(Some(journal)) => journal,
            Ok(None) => Self::default(),
            Err(_) => Self { invalid: true, error: INVALID.into(), ..Default::default() },
        }
    }
    fn parse(file: &Value) -> Result<Self, String> {
        let rows = file["rows"].as_array().ok_or(INVALID)?;
        if file["version"] != 1 || rows.len() > LIMIT { return Err(INVALID.into()); }
        let mut journal = Self::default();
        for row in rows {
            let field = |k: &str| row[k].as_str().filter(|s| valid_id(s)).ok_or(INVALID);
            journal.rows.push(Decision {
                kind: match field("kind")? { "song" => Kind::Song, "ref" => Kind::Reference, "album" => Kind::Album, _ => return Err(INVALID.into()) },
                id: field("id")?.into(), event: field("event")?.into(), ts: field("ts")?.into(),
                liked: row["liked"].as_bool().ok_or(INVALID)?, confirmed: row["confirmed"].as_bool().ok_or(INVALID)?,
                discovery: match &row["discovery"] {
                    Value::Object(_) => Some(row["discovery"].clone()), Value::Null => None, _ => return Err(INVALID.into()),
                },
            });
        }
        Ok(journal)
    }
    fn save(&self, root: &Path) -> Result<(), String> {
        if self.invalid { return Err(INVALID.into()); }
        let rows: Vec<_> = self.rows.iter().map(|d| json!({
            "kind": match d.kind { Kind::Song => "song", Kind::Reference => "ref", Kind::Album => "album" },
            "id": d.id, "liked": d.liked, "event": d.event, "ts": d.ts, "confirmed": d.confirmed,
            "discovery": d.discovery,
        })).collect();
        write_json(root, JOURNAL, &json!({"version": 1, "rows": rows}))
    }
    fn stage(&mut self, root: &Path, kind: Kind, id: &str, discovery: Option<&Item>, marks: &mut Marks) -> Result<bool, String> {
        if !valid_id(id) { return Err("Нет подходящего идентификатора для лайка".into()); }
        let liked = !kind.set(marks).contains(id);
        let previous = self.rows.iter().position(|d| d.kind == kind && d.id == id).map(|i| (i, self.rows.remove(i)));
        if self.rows.len() >= LIMIT { return Err("Очередь лайков заполнена. Сначала синхронизируйте её с Хабом".into()); }
        let discovery = discovery.map(|item| json!({
            "artist":item.artist, "title":item.title, "album":item.album, "duration_s":item.duration_s,
        }));
        self.rows.push(Decision { kind, id: id.into(), liked, event: hub::event_id(), ts: hub::rfc3339_now(), confirmed: false, discovery });
        // Persist the new intent before painting or submitting it, including on a fast exit.
        if let Err(error) = self.save(root) {
            self.rows.pop();
            if let Some((at, old)) = previous { self.rows.insert(at, old); }
            return Err(error);
        }
        self.rows.last().unwrap().apply(marks);
        Ok(liked)
    }
    fn reply(&mut self, root: &Path, event: &str, result: Result<String, String>) -> Result<Option<String>, String> {
        let Some(pos) = self.rows.iter().position(|row| row.event == event) else { return Ok(None); };
        match result {
            Ok(message) => {
                // Keep acknowledged decisions visible on restart until a fresh snapshot is durable.
                self.rows[pos].confirmed = true;
                self.save(root)?;
                Ok(Some(message))
            }
            Err(error) => {
                // An expired catalog reference must not starve the other decisions.
                let failed = self.rows.remove(pos);
                self.rows.push(failed);
                Err(error)
            }
        }
    }
    fn apply(&self, marks: &mut Marks) { for d in &self.rows { d.apply(marks); } }
    pub(super) fn status(&self) -> String {
        let count = self.rows.iter().filter(|row| !row.confirmed).count();
        match (count, self.error.is_empty()) {
            (0, true) => String::new(),
            (0, false) => format!("Лайки: {}", self.error),
            (_, true) => format!("Ожидают отправки: {count} изменений лайков"),
            (_, false) => format!("Лайки в очереди: {count}. {}. Повторим автоматически", self.error),
        }
    }
}

fn toggle(hub: &HubState, kind: Kind, id: &str, discovery: Option<&Item>) -> Result<bool, String> {
    let cache = &hub.offline;
    let result = cache.likes.lock().unwrap().stage(&cache.root, kind, id, discovery, &mut hub.marks.borrow_mut());
    cache.changed();
    result
}

fn track_target(item: &Item) -> (Kind, &str) {
    if item.id.is_empty() { (Kind::Reference, &item.listen_ref) } else { (Kind::Song, &item.id) }
}

pub(crate) fn toggle_discovery(hub: &HubState, item: &Item) -> String {
    let (kind, id) = track_target(item);
    match toggle(hub, kind, id, Some(item)) {
        Ok(true) => "Лайк сохранён для отправки без скачивания".into(),
        Ok(false) => "Снятие лайка сохранено для отправки".into(),
        Err(error) => error,
    }
}

pub(crate) fn toggle_track(hub: &HubState, item: &Item) -> String {
    let (kind, id) = track_target(item);
    match toggle(hub, kind, id, None) {
        Ok(liked) => {
            if !private(hub) { crate::note_wave_mark(item, hub, if liked { "like" } else { "unlike" }); }
            if !liked { "Снятие лайка сохранено для отправки" }
            else if kind == Kind::Reference { "Лайк сохранён. После связи с Хабом трек попадёт в загрузки" }
            else { "Лайк сохранён для отправки" }.into()
        }
        Err(error) => error,
    }
}

pub(crate) fn toggle_album(hub: &HubState, id: &str) {
    if let Err(error) = toggle(hub, Kind::Album, id, None) { crate::push_event(&hub.events, HubEvent::Note(error)); }
}

pub(crate) fn overlay(hub: &HubState, marks: &mut Marks) { hub.offline.likes.lock().unwrap().apply(marks); }

enum Reply {
    Sent(String, Result<String, String>),
    Loaded(Result<(Marks, Result<(), String>), String>),
}

pub(super) struct Reconcile {
    receiver: Option<mpsc::Receiver<Reply>>,
    retry: Instant,
    refresh: Option<Instant>,
    refresh_retry: Instant,
    loaded: bool,
    failures: u32,
}
impl Reconcile {
    pub(super) fn open(hub: &HubState) -> Self {
        let mut marks = read_json(&hub.offline.root, SNAPSHOT).ok().flatten()
            .map(|value| hub::parse_starred(&value)).unwrap_or_default();
        overlay(hub, &mut marks);
        hub.marks.replace(marks);
        let now = Instant::now();
        Self { receiver: None, retry: now, refresh: Some(now), refresh_retry: now, loaded: false, failures: 0 }
    }
    pub(super) fn retry(&mut self) {
        self.retry = Instant::now();
        self.refresh_retry = self.retry;
        self.refresh = Some(self.retry);
    }
    pub(super) fn tick(&mut self, hub: &HubState) {
        let cache = &hub.offline;
        if let Some(rx) = &self.receiver {
            let reply = match rx.try_recv() {
                Ok(reply) => Ok(reply),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err("Синхронизация лайков прервана".to_string()),
            };
            self.receiver = None;
            let refreshing = matches!(&reply, Ok(Reply::Loaded(_)));
            let result = reply.and_then(|reply| self.accept(hub, reply));
            let mut journal = cache.likes.lock().unwrap();
            if let Err(error) = result {
                if !journal.invalid { journal.error = error; }
                self.failures = (self.failures + 1).min(4);
                let retry = Instant::now() + Duration::from_secs(10 << self.failures);
                if refreshing { self.refresh_retry = retry; } else { self.retry = retry; }
            } else if !journal.invalid && (!refreshing || journal.rows.is_empty()) {
                journal.error.clear();
                self.failures = 0;
            }
            drop(journal);
            cache.changed();
        }
        let now = Instant::now();
        // Refresh independently of delivery. A rejected or expired target shouldn't
        // prevent seeing favorites from other devices, including at startup.
        let refreshing = now >= self.refresh_retry && self.refresh.is_some_and(|at| at <= now);
        let decision = if refreshing {
            None
        } else {
            if now < self.retry { return; }
            let journal = cache.likes.lock().unwrap();
            let Some(row) = journal.rows.iter().find(|d| !d.confirmed) else { return; };
            Some(row.clone())
        };
        let client = hub.hub.clone();
        let root = cache.root.clone();
        let initial = !self.loaded;
        let (tx, rx) = mpsc::channel();
        self.receiver = Some(rx);
        std::thread::spawn(move || {
            let reply = if let Some(d) = decision {
                let result = d.send(&client);
                Reply::Sent(d.event, result)
            } else {
                let marks = if initial { client.load_marks() } else { client.load_stars() };
                Reply::Loaded(marks.map(|marks| {
                    let saved = write_json(&root, SNAPSHOT, &json!({"song_ids": marks.songs, "refs": marks.refs, "album_ids": marks.albums}));
                    (marks, saved)
                }))
            };
            let _ = tx.send(reply);
        });
    }
    fn accept(&mut self, hub: &HubState, reply: Reply) -> Result<(), String> {
        let cache = &hub.offline;
        let mut journal = cache.likes.lock().unwrap();
        match reply {
            Reply::Loaded(result) => {
                let (mut marks, saved) = result?;
                if self.loaded { marks.disliked = hub.marks.borrow().disliked.clone(); }
                self.loaded = true;
                crate::push_event(&hub.events, HubEvent::Marks(marks));
                // A full disk must not hide live hearts, or discard the journal prematurely.
                saved?;
                self.refresh = None;
                if journal.rows.iter().any(|d| d.confirmed) {
                    journal.rows.retain(|d| !d.confirmed);
                    journal.save(&cache.root)?;
                }
            }
            Reply::Sent(event, result) => {
                if result.is_ok() {
                    self.refresh = Some(Instant::now() + Duration::from_secs(3));
                    self.refresh_retry = Instant::now();
                }
                if let Some(note) = journal.reply(&cache.root, &event, result)? {
                    if journal.rows.iter().all(|d| d.confirmed) {
                        crate::push_event(&hub.events, HubEvent::LikesChanged);
                        crate::push_event(&hub.events, HubEvent::Note(note));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn older_reply_cannot_erase_a_newer_unlike_even_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut marks = Marks::default();
        let mut j = Journal::open(root);
        assert!(j.stage(root, Kind::Reference, "dz:1", None, &mut marks).unwrap());
        let first = j.rows[0].event.clone();
        assert!(!j.stage(root, Kind::Reference, "dz:1", None, &mut marks).unwrap());
        let second = j.rows[0].clone();
        assert_ne!(first, second.event);
        assert!(j.reply(root, &first, Ok(String::new())).unwrap().is_none());
        let reopened = Journal::open(root);
        assert_eq!((&reopened.rows[0].event, &reopened.rows[0].ts), (&second.event, &second.ts));
        assert!(!reopened.rows[0].confirmed);
        marks.refs.insert("dz:1".into());
        reopened.apply(&mut marks);
        assert!(!marks.refs.contains("dz:1"));
    }
    #[test]
    fn discovery_stays_download_free_after_restarting_with_a_pending_catalog_like() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let song = Item { listen_ref: "dz:1".into(), ..Item::file("https://example.invalid/secret", "sample") };
        let mut marks = Marks::default();
        let mut journal = Journal::open(root);
        journal.stage(root, Kind::Reference, &song.listen_ref, Some(&song), &mut marks).unwrap();
        let recovered = Journal::open(root);
        let body = recovered.rows[0].discovery_body().unwrap();
        assert_eq!(body["targets"][0]["ref"], "dz:1");
        assert_eq!(body["targets"][0]["target_data"]["title"], "sample");
        assert_eq!(body["unstar"], false);
        assert!(!fs::read_to_string(root.join(JOURNAL)).unwrap().contains("secret"));
    }
    #[test]
    fn failed_song_does_not_block_album_or_overwrite_corrupt_journal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut marks = Marks::default();
        let mut j = Journal::open(root);
        j.stage(root, Kind::Song, "id", None, &mut marks).unwrap();
        j.stage(root, Kind::Album, "id", None, &mut marks).unwrap();
        let event = j.rows[0].event.clone();
        assert!(j.reply(root, &event, Err("нет сети".into())).is_err());
        assert!(j.rows[0].kind == Kind::Album);
        let album_event = j.rows[0].event.clone();
        j.reply(root, &album_event, Ok(String::new())).unwrap();
        let recovered = Journal::open(root);
        assert_eq!(recovered.rows.iter().find(|d| !d.confirmed).unwrap().event, event);
        fs::write(root.join(JOURNAL), "broken").unwrap();
        assert!(Journal::open(root).stage(root, Kind::Song, "id", None, &mut marks).is_err());
        assert!(marks.songs.contains("id"));
        assert_eq!(fs::read_to_string(root.join(JOURNAL)).unwrap(), "broken");
    }
}
