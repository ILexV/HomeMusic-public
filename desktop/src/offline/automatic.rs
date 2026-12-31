//! Only the audio worker owns these plans. Playlists retain their order and duplicates,
//! while the download plan and disk budget count each actual recording only once.
use super::*;
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

const OPTIONS: &str = "automatic.json";
const RECENT: &str = "recent.json";
const WINDOW: usize = 200;
const TOP: usize = 12;
const MAX_LISTS: usize = 8;
const MAX_TRACKS: usize = 2000;
const INVALID: &str = "Повреждены настройки автокэша. Очистите хранилище для сброса";
const BAD_PLAYLIST: &str = "Хаб вернул неполный плейлист. Предыдущая копия сохранена";

pub(super) enum Change { Frequent(bool), Ahead(bool), Choose(String), Lists, Retry }

#[derive(Clone)]
pub(super) struct Choice {
    pub id: String,
    pub title: String,
    pub detail: String,
    pub items: Option<Arc<Vec<Item>>>,
}

#[derive(Default)]
pub(super) struct Info {
    pub frequent: bool,
    pub ahead: bool,
    pub choices: Vec<Choice>,
    pub repeated: usize,
    pub mirrors: usize,
}
impl Info {
    pub fn enabled(&self) -> bool { self.frequent || self.ahead || self.mirrors > 0 }
}

#[derive(Clone)]
struct Mirror {
    id: String, title: String, items: Arc<Vec<Item>>, due: Instant, error: String,
}
impl Mirror {
    fn new(id: String, title: String, items: Vec<Item>) -> Self {
        Self { id, title, items: Arc::new(items), due: Instant::now(), error: String::new() }
    }
    fn parse(row: &Value) -> Result<Self, String> {
        let id = row["id"].as_str().filter(|id| valid_id(id)).ok_or(INVALID)?;
        let title = row["name"].as_str().ok_or(INVALID)?;
        let tracks = row["tracks"].as_array().filter(|rows| rows.len() <= MAX_TRACKS).ok_or(INVALID)?;
        Ok(Self::new(id.into(), title.into(), parse_tracks(tracks)?))
    }
    fn update(&mut self, body: &Value) -> Result<(), String> {
        if body["id"].as_str() != Some(&self.id) { return Err(BAD_PLAYLIST.into()); }
        let tracks = body["tracks"].as_array().ok_or(BAD_PLAYLIST)?;
        if tracks.len() > MAX_TRACKS { return Err(format!("Плейлист больше {MAX_TRACKS} треков. Выберите меньший")); }
        if body["song_count"].as_u64().is_some_and(|n| n != tracks.len() as u64) { return Err(BAD_PLAYLIST.into()); }
        let items = tracks.iter().map(|row| {
            let song = crate::hub::playable(row).ok_or(BAD_PLAYLIST)?;
            let item = crate::playable_item(&song);
            key(&item).ok_or(BAD_PLAYLIST)?;
            Ok::<_, String>(item)
        }).collect::<Result<Vec<_>, _>>()?;
        self.title = body["name"].as_str().ok_or(BAD_PLAYLIST)?.into();
        self.items = Arc::new(items);
        self.error.clear();
        self.due = Instant::now() + Duration::from_secs(15 * 60);
        Ok(())
    }
}

fn parse_tracks(rows: &[Value]) -> Result<Vec<Item>, String> {
    rows.iter().map(|row| parse_item(row).filter(|item| key(item).is_some()).ok_or_else(|| INVALID.to_owned())).collect()
}

// Qualifying attempts only. Newest wins ties; one-off plays never start downloads.
fn ranking(recent: &VecDeque<Item>) -> Vec<Item> {
    let mut counts = HashMap::new();
    for (i, item) in recent.iter().enumerate() {
        if let Some(id) = key(item) {
            let entry = counts.entry(id).or_insert((0usize, i));
            entry.0 += 1;
            entry.1 = i;
        }
    }
    let mut order: Vec<_> = counts.into_values().filter(|(count, _)| *count >= 2).collect();
    order.sort_unstable_by(|a, b| b.cmp(a));
    order.into_iter().take(TOP).map(|(_, i)| recent[i].clone()).collect()
}

pub(super) fn upcoming(queue: &Queue) -> Vec<Item> {
    use crate::queue::{Repeat, Shuffle};
    let Some(current) = queue.index() else { return Vec::new(); };
    if queue.repeat() == Repeat::One { return Vec::new(); }
    let tracks = queue.items();
    if queue.shuffle() == Shuffle::NoRepeats {
        // Only the next item is knowable without mutating the played set.
        return queue.peek_next().filter(|item| key(item).is_some()).map(canonical).into_iter().collect();
    }
    let head = if queue.repeat() == Repeat::All { &tracks[..current] } else { &[] };
    tracks[current + 1..].iter().chain(head).take(3).filter(|item| key(item).is_some()).map(canonical).collect()
}

#[derive(Default)]
pub(super) struct Plan {
    frequent: bool,
    ahead: bool,
    recent: VecDeque<Item>,
    hot: Vec<Item>,
    mirrors: Vec<Mirror>,
    lists: Vec<crate::hub::PlaylistLine>,
    // Only retry transient errors at a bounded cadence; never loop over an oversized playlist.
    cooldown: Option<Instant>,
    failed: HashMap<String, Instant>,
    removed: HashSet<String>,
    idle: Option<(Vec<Item>, u64, u64, u64)>,
    invalid: bool,
}
impl Plan {
    pub fn load(cache: &Cache) -> Self {
        let plan = Self::read(&cache.root).unwrap_or_else(|error| {
            cache.status(error, false, 0);
            Self { invalid: true, ..Default::default() }
        });
        plan.publish(cache);
        plan
    }
    fn read(root: &Path) -> Result<Self, String> {
        let Some(body) = read_json(root, OPTIONS)? else {
            erase_recent(root)?;
            return Ok(Self::default());
        };
        if body["version"] != 1 { return Err(INVALID.into()); }
        let rows = body["playlists"].as_array().filter(|rows| rows.len() <= MAX_LISTS).ok_or(INVALID)?;
        let mut plan = Self {
            frequent: body["frequent"].as_bool().ok_or(INVALID)?,
            ahead: body["ahead"].as_bool().ok_or(INVALID)?,
            mirrors: rows.iter().map(Mirror::parse).collect::<Result<_, _>>()?,
            ..Default::default()
        };
        if plan.frequent {
            if let Some(recent) = read_json(root, RECENT)? {
                let rows = recent.as_array().filter(|rows| rows.len() <= WINDOW).ok_or(INVALID)?;
                plan.recent = parse_tracks(rows)?.into();
                plan.hot = ranking(&plan.recent);
            }
        } else { erase_recent(root)?; }
        Ok(plan)
    }
    fn save(&self, root: &Path) -> Result<(), String> {
        let playlists: Vec<_> = self.mirrors.iter().map(|m| json!({
            "id": m.id, "name": m.title, "tracks": m.items.iter().map(item_json).collect::<Vec<_>>(),
        })).collect();
        write_json(root, OPTIONS, &json!({"version": 1, "frequent": self.frequent, "ahead": self.ahead, "playlists": playlists}))
    }
    fn publish(&self, cache: &Cache) {
        let mut choices = Vec::with_capacity(self.lists.len().max(self.mirrors.len()));
        for mirror in &self.mirrors {
            choices.push(Choice { id: mirror.id.clone(), title: mirror.title.clone(), detail: mirror.error.clone(), items: Some(mirror.items.clone()) });
        }
        for row in &self.lists {
            if !self.mirrors.iter().any(|m| m.id == row.id) {
                choices.push(Choice { id: row.id.clone(), title: row.name.clone(), detail: format!("Треков: {}", row.songs), items: None });
            }
        }
        let mut view = cache.view.lock().unwrap();
        view.auto = Info { frequent: self.frequent, ahead: self.ahead, choices, repeated: self.hot.len(), mirrors: self.mirrors.len() };
        view.auto_revision += 1;
        view.revision += 1;
    }
    pub fn clear(&mut self, cache: &Cache) -> Result<(), String> {
        // Allow recovery even when the filesystem cannot create another temporary file.
        match fs::remove_file(cache.root.join(OPTIONS)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(disk_error()),
        }
        *self = Self::default();
        self.publish(cache);
        erase_recent(&cache.root)
    }
    pub fn remove(&mut self, id: String) { self.removed.insert(id); }
    pub fn change(&mut self, change: Change, cache: &Cache, hub: &Hub) -> Result<String, String> {
        if self.invalid { return Err(INVALID.into()); }
        let old = (self.frequent, self.ahead, self.mirrors.clone());
        match change {
            Change::Lists => {
                cache.status("Запрашиваем плейлисты Хаба…", true, 0);
                self.lists = hub.playlists()?;
                self.publish(cache);
                return Ok(format!("Плейлистов на Хабе: {}", self.lists.len()));
            }
            Change::Frequent(enabled) => self.frequent = enabled,
            Change::Ahead(enabled) => self.ahead = enabled,
            Change::Choose(id) => {
                if let Some(i) = self.mirrors.iter().position(|m| m.id == id) {
                    self.mirrors.remove(i);
                } else {
                    let row = self.lists.iter().find(|p| p.id == id && valid_id(&p.id)).ok_or("Обновите плейлисты Хаба")?;
                    if self.mirrors.len() >= MAX_LISTS { return Err(format!("Выберите не больше {MAX_LISTS} плейлистов")); }
                    if row.songs as usize > MAX_TRACKS { return Err(format!("Для автокэша подходят плейлисты до {MAX_TRACKS} треков")); }
                    self.mirrors.push(Mirror::new(id, row.name.clone(), Vec::new()));
                }
            }
            Change::Retry => {
                self.idle = None;
                for mirror in &mut self.mirrors { mirror.due = Instant::now(); }
                self.failed.clear();
                self.removed.clear();
                self.cooldown = None;
                return Ok("Обновление запрошено".into());
            }
        }
        if let Err(error) = self.save(&cache.root) {
            (self.frequent, self.ahead, self.mirrors) = old;
            return Err(error);
        }
        self.cooldown = None;
        if !self.frequent && old.0 {
            self.recent.clear();
            self.hot.clear();
            self.publish(cache);
            erase_recent(&cache.root)?;
        } else { self.publish(cache); }
        Ok("Настройки автокэша сохранены. Незакреплённые копии можно вытеснять".into())
    }
    pub fn heard(&mut self, cache: &Cache, index: &mut Index, item: Item) -> Result<String, String> {
        let Some(id) = key(&item) else { return Ok(String::new()); };
        if let Some(entry) = index.entries.iter_mut().find(|entry| entry.key == id) {
            entry.touched = stamp();
            persist(&cache.root, index)?;
        }
        if self.frequent {
            if self.recent.len() == WINDOW { self.recent.pop_front(); }
            self.recent.push_back(item);
            self.hot = ranking(&self.recent);
            self.publish(cache);
            let rows = self.recent.iter().map(item_json).collect();
            write_json(&cache.root, RECENT, &Value::Array(rows))?;
        }
        Ok(String::new())
    }
    fn refresh(&mut self, i: usize, cache: &Cache, hub: &Hub, epoch: u64) -> Result<String, String> {
        let old = self.mirrors[i].clone();
        cache.status(format!("Проверка плейлиста «{}»…", old.title), true, 0);
        let path = format!("/api/playlists/{}", crate::hub::encode(&old.id));
        let result = hub.send("GET", &path, None).and_then(|body| {
            cache.check_cancel(epoch)?;
            self.mirrors[i].update(&body)?;
            self.save(&cache.root)
        });
        if let Err(error) = result {
            self.mirrors[i] = old;
            self.mirrors[i].error = error.clone();
            self.mirrors[i].due = Instant::now() + Duration::from_secs(120);
            self.publish(cache);
            return Err(error);
        }
        self.publish(cache);
        Ok(format!("Плейлист «{}» обновлён. Треков: {}", self.mirrors[i].title, self.mirrors[i].items.len()))
    }
    pub fn step(&mut self, cache: &Cache, index: &mut Index, queue: Vec<Item>, epoch: u64, config: &ServerConfig,
                hub: &Hub, prefs: &Preferences) -> Result<String, String> {
        cache.check_cancel(epoch)?;
        let now = Instant::now();
        if !index.writable || self.invalid || self.cooldown.is_some_and(|until| now < until) { return Ok(String::new()); }
        let (list_revision, auto_revision) = {
            let view = cache.view.lock().unwrap();
            (view.list_revision, view.auto_revision)
        };
        let due = self.mirrors.iter().position(|m| m.due <= now);
        if due.is_none() && self.failed.values().all(|until| *until > now)
            && self.idle.as_ref().is_some_and(|(last, list, auto, quota)| {
                last == &queue && *list == list_revision && *auto == auto_revision && *quota == index.quota
            }) { return Ok(String::new()); }
        self.idle = None;
        self.failed.retain(|_, until| *until > now);
        let present: HashSet<_> = index.entries.iter().map(|e| e.key.as_str()).collect();
        let mut missing = |item: &&Item| {
            let Some(id) = key(item) else { return false; };
            if self.removed.contains(&id) || self.failed.contains_key(&id) { return false; }
            if present.contains(id.as_str()) {
                // Never let a lower-priority candidate evict an earlier item and start
                // a download loop when the plan is bigger than the quota.
                index.reserved.insert(id);
                false
            } else { true }
        };
        let priority = queue.iter().filter(|_| self.ahead).chain(&self.hot).find(&mut missing);
        let next = if let Some(item) = priority { item } else {
            if let Some(i) = due { return self.refresh(i, cache, hub, epoch); }
            let Some(item) = self.mirrors.iter().flat_map(|m| m.items.iter()).find(missing) else {
                self.idle = Some((queue, list_revision, auto_revision, index.quota));
                return Ok(String::new());
            };
            item
        };
        let id = key(&next).unwrap();
        cache.status(format!("Автокэш: {}", next.title), true, 0);
        let result = cache.save_one(index, next, false, epoch, config, hub, prefs.selected(next));
        if let Err(error) = result {
            if cache.check_cancel(epoch).is_ok() {
                self.failed.insert(id, now + Duration::from_secs(5 * 60));
                self.cooldown = Some(now + Duration::from_secs(30));
            }
            return Err(format!("Автокэш: {error}"));
        }
        Ok(format!("Без сети: {}", next.title))
    }
}

fn erase_recent(root: &Path) -> Result<(), String> {
    match fs::remove_file(root.join(RECENT)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Не удалось удалить локальные счётчики автокэша".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str) -> Item {
        Item { id: id.into(), duration_s: 120, ..Item::file("https://example.invalid/?token=secret", id) }
    }

    #[test]
    fn queue_preparation_follows_repeat_without_storing_urls_or_changing_the_cursor() {
        let mut q = Queue::from_tracks("test", ["a", "b", "c", "d"].map(item).to_vec());
        q.select(2);
        q.set_repeat(crate::queue::Repeat::All);
        let next = upcoming(&q);
        assert_eq!(next.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(), ["d", "a", "b"]);
        assert!(next.iter().all(|i| i.path.is_empty()));
        assert_eq!(q.current().unwrap().id, "c");
        q.set_repeat(crate::queue::Repeat::One);
        assert!(upcoming(&q).is_empty());
    }

    #[test]
    fn frequency_needs_distinct_measured_attempts_and_survives_restart_until_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let cache = Cache::at(root.to_owned());
        let mut index = cache.initial.lock().unwrap().take().unwrap();
        let hub = Hub::from_config(&Default::default());
        let mut plan = Plan::default();
        plan.change(Change::Frequent(true), &cache, &hub).unwrap();
        cache.listened(&item("skipped"), "0", 29_999);
        cache.listened(&item("song"), "a", 30_000);
        cache.listened(&item("song"), "a", 80_000);
        cache.listened(&item("once"), "b", 50_000);
        cache.listened(&item("song"), "c", 31_000);
        let rx = cache.receiver.lock().unwrap().take().unwrap();
        for cmd in rx.try_iter() {
            if let Command::Heard(track) = cmd { plan.heard(&cache, &mut index, track).unwrap(); }
        }
        let mut reopened = Plan::read(root).unwrap();
        assert_eq!(reopened.recent.len(), 3);
        assert_eq!(reopened.hot, [canonical(&item("song"))]);
        assert!(!fs::read_to_string(root.join(RECENT)).unwrap().contains("secret"));
        reopened.change(Change::Frequent(false), &cache, &hub).unwrap();
        assert!(!root.join(RECENT).exists());
        assert!(Plan::read(root).unwrap().hot.is_empty());
    }

    #[test]
    fn mirror_keeps_order_duplicates_and_last_good_snapshot_on_incomplete_reply() {
        let dir = tempfile::tempdir().unwrap();
        let mut mirror = Mirror::new("pl".into(), "test".into(), vec![]);
        let track = |id| json!({"title":"track","nd_song_id":id,"duration_s":90});
        let mut body = json!({"id":"pl","name":"list","song_count":3,"tracks":[track("b"),track("a"),track("b")]});
        mirror.update(&body).unwrap();
        body["tracks"][1] = Value::Null;
        assert!(mirror.update(&body).is_err());
        let plan = Plan { mirrors: vec![mirror], ..Default::default() };
        plan.save(dir.path()).unwrap();
        let recovered = Plan::read(dir.path()).unwrap();
        let tracks = &recovered.mirrors[0].items;
        assert_eq!(tracks.iter().map(|t| t.id.as_str()).collect::<Vec<_>>(), ["b", "a", "b"]);
    }
}
