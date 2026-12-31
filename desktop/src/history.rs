//! Local history follows played occurrences, not selections, preloads or network events.
//! Disk operations (including decoding a requested queue) run on one ordered worker.
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{feature_context::Context, playback_session::{self as session, SavedPlayback},
    player::PlaybackPhase, queue::{Queue, Start}, remote_playback, HistoryRow, ListeningHistory, ToolsWindow};

const PANEL: i32 = 10;
const TRACK_LIMIT: usize = 500;
const QUEUE_LIMIT: usize = 24;
const MAX_HEADER: usize = 16 * 1024;
const MAX_QUEUE: usize = 4 * 1024 * 1024;
const READ_ERROR: &str = "Не удалось прочитать историю. Повреждённые записи можно удалить кнопкой очистки.";
const WRITE_ERROR: &str = "Не удалось сохранить историю. Проверьте свободное место и права доступа.";
const BUSY: &str = "Хранилище истории занято. Повторите действие позже.";

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

// Compare civil days rather than subtracting 24 hours across a clock change.
fn local_time(ms: u64) -> Option<(i32, String)> {
    let seconds = libc::time_t::try_from(ms / 1000).ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    #[cfg(unix)]
    if unsafe { libc::localtime_r(&seconds, &mut tm) }.is_null() { return None; }
    #[cfg(windows)]
    if unsafe { libc::localtime_s(&mut tm, &seconds) } != 0 { return None; }
    let year = tm.tm_year + 1900;
    if !(1970..=9999).contains(&year) { return None; }
    let previous = year - 1;
    let day = previous * 365 + previous / 4 - previous / 100 + previous / 400 + tm.tm_yday;
    Some((day, format!("{:02}.{:02}.{} · {:02}:{:02}", tm.tm_mday, tm.tm_mon + 1, year, tm.tm_hour, tm.tm_min)))
}

#[derive(Clone)]
struct Entry {
    header: Value,
    slot: Option<usize>,
    day: i32,
    date: String,
}

impl Entry {
    fn parse(header: Value, account: &str, slot: Option<usize>) -> Option<Self> {
        if header["account"].as_str()? != account || header["schema"].as_u64()? != 1 { return None; }
        let (day, date) = local_time(header["at"].as_u64()?)?;
        let item = session::decode_item(&header["item"])?;
        if item.path.is_empty() && item.id.is_empty() && item.listen_ref.is_empty() { return None; }
        if header["index"].as_u64()? >= header["count"].as_u64()? { return None; }
        header["position"].as_f64()?;
        header["name"].as_str()?;
        Some(Self { header, slot, day, date })
    }

    fn at(&self) -> u64 { self.header["at"].as_u64().unwrap() }

    fn snapshot_key(&self) -> String {
        format!("{}:{}", self.slot.unwrap(), self.at())
    }

    fn row(&self, today: i32) -> HistoryRow {
        let item = &self.header["item"];
        let title = item["title"].as_str().filter(|s| !s.is_empty()).unwrap_or("Без названия");
        let track = match item["artist"].as_str().unwrap_or("") {
            "" => title.to_owned(), artist => format!("{artist} — {title}"),
        };
        let name = self.header["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("Очередь");
        let (title, detail) = if self.slot.is_some() {
            let position = crate::clock(self.header["position"].as_f64().unwrap() as f32);
            let index = self.header["index"].as_u64().unwrap() + 1;
            (name.to_owned(), format!("{index} из {} · {position} · {track}", self.header["count"]))
        } else {
            let album = item["album"].as_str().unwrap_or("");
            (track, if album.is_empty() || album == name { name.to_owned() } else { format!("{album} · {name}") })
        };
        let date = match today - self.day {
            0 => format!("Сегодня · {}", &self.date[self.date.len()-5..]),
            1 => format!("Вчера · {}", &self.date[self.date.len()-5..]),
            _ => self.date.clone(),
        };
        HistoryRow { title: title.into(), detail: detail.into(), date: date.into() }
    }
}

// The home page uses the same account-bound previews as the history panel. Never
// address the rotating archive by list offset: a checkpoint may have just arrived.
fn resume_rows(entries: &VecDeque<Arc<Entry>>) -> Vec<crate::home::Row> {
    let mut seen = std::collections::HashSet::new();
    entries.iter().filter_map(|entry| {
        let header = &entry.header;
        let context = header["context"].as_str().unwrap_or("");
        let name = header["name"].as_str().filter(|s| !s.is_empty()).unwrap_or("Очередь");
        let item = &header["item"];
        let artist = item["artist"].as_str().unwrap_or("");
        // Two ad-hoc queues can have exactly the same display name. Merge only
        // known collections and named albums, keeping the newest checkpoint.
        let collection = match context {
            "album" => Some((context, name, artist)),
            "liked" => Some((context, "", "")),
            c if c.starts_with("playlist:") || c.starts_with("mix:") => Some((c, "", "")),
            _ => None,
        };
        if collection.is_some_and(|key| !seen.insert(key)) { return None; }
        let label = match context.split(':').next() {
            Some("album") => "Альбом",
            Some("playlist") => "Плейлист",
            Some("mix" | "liked") => "Подборка",
            _ => "Очередь",
        };
        let title = item["title"].as_str().unwrap_or("");
        let position = crate::clock(header["position"].as_f64().unwrap() as f32);
        let index = header["index"].as_u64().unwrap() + 1;
        Some(crate::home::Row {
            kind: "resume",
            title: name.into(),
            detail: format!("{label} · {index}/{} · {position} · {title}", header["count"]),
            key: entry.snapshot_key(),
            cover_id: item["id"].as_str().unwrap_or("").into(),
            ..Default::default()
        })
    }).take(12).collect()
}

struct Capture {
    instance: u64,
    started: bool,
    header: Value,
    body: Option<Vec<u8>>,
}

enum Command { Capture(Capture), Restore(Arc<Entry>), Clear, Quit }
enum Reply {
    Tracks(VecDeque<Arc<Entry>>), Queues(VecDeque<Arc<Entry>>),
    Restored(Result<SavedPlayback, &'static str>), Cleared(bool), Error(&'static str),
}

pub(super) struct Recorder {
    sender: mpsc::SyncSender<Command>,
    played: Option<u64>,
    cleared: Option<u64>,
    checkpoint: Option<(u64, Option<Vec<u8>>)>,
}

impl Recorder {
    fn new(sender: mpsc::SyncSender<Command>) -> Self {
        Self { sender, played: None, cleared: None, checkpoint: None }
    }

    // Move the bytes already encoded by playback-state into the writer. Keep a
    // loading checkpoint until the player confirms that this occurrence started.
    pub(super) fn checkpoint(&mut self, revision: u64, body: Vec<u8>) {
        self.checkpoint = Some((revision, (body.len() <= MAX_QUEUE).then_some(body)));
    }

    pub(super) fn observe(&mut self, queue: &Queue, phase: PlaybackPhase, position: f32, written: bool,
        encode: impl FnOnce() -> Result<Vec<u8>, String>) -> Result<(), String> {
        let Some(token) = queue.current_token() else { return Ok(()); };
        if self.cleared == Some(token) { return Ok(()); }
        let started = self.played != Some(token);
        if matches!(phase, PlaybackPhase::Stopped | PlaybackPhase::Error | PlaybackPhase::Ended) {
            self.played = None;
        }
        if started && phase != PlaybackPhase::Playing { return Ok(()); }
        if !started && (!written || !matches!(phase, PlaybackPhase::Playing | PlaybackPhase::Paused | PlaybackPhase::Stopped)) {
            return Ok(());
        }
        let body = match self.checkpoint.take() {
            Some((revision, bytes)) if revision == queue.revision() => bytes,
            _ => {
                let bytes = encode()?;
                (bytes.len() <= MAX_QUEUE).then_some(bytes)
            }
        };
        let header = json!({"schema": 1, "at": now(), "name": queue.name(), "context": queue.context(),
            "item": session::encode_item(queue.current().unwrap())?, "count": queue.items().len(),
            "index": queue.index(), "position": position});
        let command = Command::Capture(Capture { instance: queue.instance(), started, header, body });
        if let Err(error) = self.sender.try_send(command) {
            // Backpressure must not force another full encode on every player tick.
            if let mpsc::TrySendError::Full(Command::Capture(capture)) = error {
                self.checkpoint = Some((queue.revision(), capture.body));
            }
            return Err(BUSY.to_owned());
        }
        if started { self.played = Some(token); }
        Ok(())
    }

    fn clear(&mut self, current: Option<u64>) -> Result<(), &'static str> {
        self.sender.try_send(Command::Clear).map_err(|_| BUSY)?;
        self.cleared = current;
        self.played = None;
        self.checkpoint = None;
        Ok(())
    }
}

// One bounded list of played tracks and a ring of independent snapshots. The
// first line is a small account-bound preview; the second is playback-state JSON.
// Opening the panel never reads or deserializes the queues themselves.
struct Archive {
    root: PathBuf,
    account: String,
    tracks: VecDeque<Arc<Entry>>,
    queues: VecDeque<Arc<Entry>>,
    current_instance: Option<u64>,
}

impl Archive {
    fn new(root: PathBuf, account: String) -> Self {
        Self { root, account, tracks: VecDeque::new(), queues: VecDeque::new(), current_instance: None }
    }

    fn tracks_path(&self) -> PathBuf { self.root.join("tracks.json") }
    fn slot_path(&self, slot: usize) -> PathBuf { self.root.join(format!("queue-{slot}.jsonl")) }

    fn load_tracks(&mut self) -> Result<(), &'static str> {
        let Some(file) = open(&self.tracks_path())? else { return Ok(()); };
        let reader = BufReader::new(file.take((TRACK_LIMIT * (MAX_HEADER + 1) + 2) as u64));
        let rows: Vec<Value> = serde_json::from_reader(reader).map_err(|_| READ_ERROR)?;
        let count = rows.len();
        self.tracks = rows.into_iter().take(TRACK_LIMIT)
            .filter_map(|row| Entry::parse(row, &self.account, None).map(Arc::new)).collect();
        if self.tracks.len() == count { Ok(()) } else { Err(READ_ERROR) }
    }

    fn load(&mut self) -> Result<(), &'static str> {
        let mut corrupt = self.load_tracks().is_err();
        for slot in 0..QUEUE_LIMIT {
            let file = match open(&self.slot_path(slot)) {
                Ok(Some(file)) => file,
                Ok(None) => continue,
                Err(_) => { corrupt = true; continue; }
            };
            let mut reader = BufReader::new(file);
            match read_header(&mut reader).and_then(|row| Entry::parse(row, &self.account, Some(slot))) {
                Some(entry) => self.queues.push_back(Arc::new(entry)),
                None => corrupt = true,
            }
        }
        self.queues.make_contiguous().sort_by_key(|entry| std::cmp::Reverse(entry.at()));
        if corrupt { Err(READ_ERROR) } else { Ok(()) }
    }

    fn capture(&mut self, mut capture: Capture) -> Result<(), &'static str> {
        capture.header["account"] = json!(self.account);
        let header = serde_json::to_vec(&capture.header).map_err(|_| WRITE_ERROR)?;
        if header.len() > MAX_HEADER || !safe_metadata(&header) {
            return Err("Трек с сетевым адресом или слишком длинным описанием не сохранён в истории.");
        }
        let mut entry = Entry::parse(capture.header, &self.account, None).ok_or(WRITE_ERROR)?;
        if capture.started {
            let rows: Vec<_> = std::iter::once(&entry.header)
                .chain(self.tracks.iter().map(|track| &track.header)).take(TRACK_LIMIT).collect();
            let bytes = serde_json::to_vec(&rows).map_err(|_| WRITE_ERROR)?;
            session::atomic_write(&self.tracks_path(), &bytes).map_err(|_| WRITE_ERROR)?;
            self.tracks.push_front(Arc::new(entry.clone()));
            self.tracks.truncate(TRACK_LIMIT);
        }
        let body = capture.body.ok_or("Очередь больше 4 МиБ. В истории сохранён только трек.")?;
        if !safe_metadata(&body) { return Err("Очередь с сетевыми адресами не сохранена в истории."); }
        // Advance within a queue in place. The first checkpoint of another local
        // day must not overwrite yesterday, even if the window was never closed.
        let replacing = self.current_instance == Some(capture.instance)
            && self.queues.front().is_some_and(|latest| latest.day == entry.day);
        let slot = if replacing { self.queues.front().unwrap().slot.unwrap() }
            else if self.queues.len() == QUEUE_LIMIT { self.queues.back().unwrap().slot.unwrap() }
            else { (0..QUEUE_LIMIT).find(|s| !self.queues.iter().any(|q| q.slot == Some(*s))).unwrap() };
        session::atomic_write_parts(&self.slot_path(slot), &[&header, b"\n", &body]).map_err(|_| WRITE_ERROR)?;
        if replacing { self.queues.pop_front(); }
        entry.slot = Some(slot);
        self.queues.push_front(Arc::new(entry));
        self.queues.truncate(QUEUE_LIMIT);
        self.current_instance = Some(capture.instance);
        Ok(())
    }

    fn restore(&self, entry: &Entry) -> Result<SavedPlayback, &'static str> {
        let file = open(&self.slot_path(entry.slot.ok_or(READ_ERROR)?))?.ok_or(READ_ERROR)?;
        let mut reader = BufReader::new(file);
        if read_header(&mut reader).as_ref() != Some(&entry.header) {
            return Err("Снимок обновился. Выберите очередь ещё раз.");
        }
        let mut body = Vec::new();
        reader.take(MAX_QUEUE as u64 + 1).read_to_end(&mut body).map_err(|_| READ_ERROR)?;
        if body.len() > MAX_QUEUE || !safe_metadata(&body) { return Err(READ_ERROR); }
        let mut saved = session::decode(&body, &self.account).ok_or(READ_ERROR)?;
        if saved.queue.index() != entry.header["index"].as_u64().map(|i| i as usize)
            || saved.queue.items().len() as u64 != entry.header["count"].as_u64().unwrap()
            || saved.queue.current() != session::decode_item(&entry.header["item"]).as_ref() { return Err(READ_ERROR); }
        // The header can be newer than the last loading checkpoint.
        let position = entry.header["position"].as_f64().unwrap() as f32;
        saved.position_s = session::usable_position(position, saved.queue.current());
        Ok(saved)
    }

    fn clear(&mut self) -> bool {
        let mut cleared = remove(&self.tracks_path());
        for slot in 0..QUEUE_LIMIT { cleared &= remove(&self.slot_path(slot)); }
        self.tracks.clear();
        self.queues.clear();
        self.current_instance = None;
        if !cleared { let _ = self.load(); }
        cleared
    }

    fn run(mut self, commands: mpsc::Receiver<Command>, replies: mpsc::Sender<Reply>) {
        if let Err(message) = self.load() { let _ = replies.send(Reply::Error(message)); }
        let _ = replies.send(Reply::Tracks(self.tracks.clone()));
        let _ = replies.send(Reply::Queues(self.queues.clone()));
        while let Ok(command) = commands.recv() {
            match command {
                Command::Capture(capture) => {
                    let started = capture.started;
                    if let Err(message) = self.capture(capture) { let _ = replies.send(Reply::Error(message)); }
                    if started { let _ = replies.send(Reply::Tracks(self.tracks.clone())); }
                    let _ = replies.send(Reply::Queues(self.queues.clone()));
                }
                Command::Restore(entry) => { let _ = replies.send(Reply::Restored(self.restore(&entry))); }
                Command::Clear => {
                    let ok = self.clear();
                    let _ = replies.send(Reply::Tracks(self.tracks.clone()));
                    let _ = replies.send(Reply::Queues(self.queues.clone()));
                    let _ = replies.send(Reply::Cleared(ok));
                }
                Command::Quit => break,
            }
        }
    }
}

fn open(path: &Path) -> Result<Option<File>, &'static str> {
    match File::open(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(READ_ERROR),
    }
}

fn remove(path: &Path) -> bool {
    match fs::remove_file(path) {
        Ok(()) => true,
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn read_header(reader: &mut BufReader<File>) -> Option<Value> {
    let mut header = Vec::new();
    reader.take(MAX_HEADER as u64 + 1).read_until(b'\n', &mut header).ok()?;
    if header.last() != Some(&b'\n') || !safe_metadata(&header) { return None; }
    serde_json::from_slice(&header).ok()
}

// Resolved paths are stripped by playback_session. Also reject URL-bearing
// metadata (e.g. a server-supplied title, queue label or wave notice).
fn safe_metadata(bytes: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(bytes) else { return false; };
    text.match_indices("://").all(|(i, _)| text[..i].ends_with("\"file") && text[i..].starts_with(":///"))
}

const PAGE_SIZE: usize = 30;

pub(super) struct State {
    ctx: Context,
    tools: slint::Weak<ToolsWindow>,
    remote: Rc<remote_playback::State>,
    timer: slint::Timer,
    worker: Option<thread::JoinHandle<()>>,
    sender: mpsc::SyncSender<Command>,
    replies: mpsc::Receiver<Reply>,
    tracks: RefCell<VecDeque<Arc<Entry>>>,
    queues: RefCell<VecDeque<Arc<Entry>>>,
    visible: RefCell<Vec<Arc<Entry>>>,
    dirty: Cell<bool>,
    next_clock: Cell<Instant>,
    today: Cell<i32>,
    pending: Cell<Option<(u64, u64, bool)>>,
    from_home: Cell<bool>,
}

pub(super) fn bind(ctx: &Context, tools: &ToolsWindow, remote: Rc<remote_playback::State>) -> Rc<State> {
    let account = session::account_key(&ctx.config);
    let root = crate::paths::dir().join("listening-history").join(&account);
    let (sender, commands) = mpsc::sync_channel(8);
    let (events, replies) = mpsc::channel();
    let worker = thread::spawn(move || Archive::new(root, account).run(commands, events));
    ctx.hub.playback_store.borrow_mut().history = Some(Recorder::new(sender.clone()));
    let state = Rc::new(State {
        ctx: ctx.clone(), tools: tools.as_weak(), remote, timer: slint::Timer::default(),
        worker: Some(worker), sender, replies, tracks: RefCell::default(),
        queues: RefCell::default(), visible: RefCell::default(), dirty: Cell::new(true),
        next_clock: Cell::new(Instant::now()), today: Cell::new(0), pending: Cell::new(None),
        from_home: Cell::new(false),
    });
    let ui = tools.global::<ListeningHistory>();
    let weak = Rc::downgrade(&state);
    ui.on_refresh(move || {
        if let Some(state) = weak.upgrade() {
            if let Some(tools) = state.tools.upgrade() { state.paint(&tools); }
        }
    });
    let weak = Rc::downgrade(&state);
    ui.on_open(move |index| {
        if let Some(state) = weak.upgrade() { state.open(index); }
    });
    let weak = Rc::downgrade(&state);
    ui.on_clear(move || {
        let Some(state) = weak.upgrade() else { return; };
        let Some(tools) = state.tools.upgrade() else { return; };
        let ui = tools.global::<ListeningHistory>();
        if ui.get_busy() { return; }
        let current = state.ctx.queue.borrow().current_token();
        let mut store = state.ctx.hub.playback_store.borrow_mut();
        if let Some(recorder) = &mut store.history {
            match recorder.clear(current) {
                Ok(()) => { ui.set_busy(true); ui.set_status("Очищаем историю…".into()); }
                Err(error) => ui.set_status(error.into()),
            }
        }
    });
    let weak = Rc::downgrade(&state);
    state.timer.start(slint::TimerMode::Repeated, Duration::from_millis(150), move || {
        if let Some(state) = weak.upgrade() { state.tick(); }
    });
    state
}

impl Drop for State {
    fn drop(&mut self) {
        // Finish any outstanding checkpoint or clear before the process exits.
        let _ = self.sender.send(Command::Quit);
        if let Some(worker) = self.worker.take() { let _ = worker.join(); }
    }
}

impl State {
    fn guard(&self) -> (u64, u64, bool) {
        (self.ctx.queue.borrow().revision(), self.ctx.hub.queue_generation.get(), self.ctx.player.borrow().snapshot().playing)
    }

    fn open(&self, index: i32) {
        let Some(tools) = self.tools.upgrade() else { return; };
        let ui = tools.global::<ListeningHistory>();
        if ui.get_busy() { return; }
        if !self.remote.can_compare() {
            ui.set_status("Дождитесь завершения команды или передачи на другое устройство.".into());
            return;
        }
        let Some(entry) = self.visible.borrow().get(index as usize).cloned() else { return; };
        if entry.slot.is_some() {
            if let Err(message) = self.request_queue(&tools, entry, false) {
                ui.set_status(message.into());
            }
        } else if let Some(item) = session::decode_item(&entry.header["item"]) {
            if let Some(window) = self.ctx.ui.upgrade() { window.set_queue_search("".into()); }
            let mut queue = Queue::from_tracks("Из истории", vec![item]);
            queue.select(0);
            self.ctx.hub.hub_note.borrow_mut().clear();
            self.ctx.launch_queue(queue, Start::Manual);
            ui.set_status("Трек открыт в плеере.".into());
        }
    }

    pub(super) fn resume(&self, key: &str) -> Result<(), &'static str> {
        let tools = self.tools.upgrade().ok_or(BUSY)?;
        let (slot, at) = key.split_once(':').ok_or(READ_ERROR)?;
        let slot = slot.parse::<usize>().map_err(|_| READ_ERROR)?;
        let at = at.parse::<u64>().map_err(|_| READ_ERROR)?;
        let entry = self.queues.borrow().iter().find(|e| e.slot == Some(slot) && e.at() == at).cloned()
            .ok_or("Снимок обновился. Выберите очередь ещё раз.")?;
        self.request_queue(&tools, entry, true)
    }

    fn request_queue(&self, tools: &ToolsWindow, entry: Arc<Entry>, from_home: bool) -> Result<(), &'static str> {
        let ui = tools.global::<ListeningHistory>();
        if ui.get_busy() { return Err(BUSY); }
        if !self.remote.can_compare() {
            return Err("Дождитесь завершения команды или передачи на другое устройство.");
        }
        self.sender.try_send(Command::Restore(entry)).map_err(|_| BUSY)?;
        self.pending.set(Some(self.guard()));
        self.from_home.set(from_home);
        ui.set_busy(true);
        ui.set_status("Открываем очередь…".into());
        Ok(())
    }

    fn restore(&self, result: Result<SavedPlayback, &'static str>, paused: bool) -> Result<(), String> {
        if self.pending.take() != Some(self.guard()) || !self.remote.can_compare() {
            return Err("Воспроизведение изменилось. Выберите очередь ещё раз.".into());
        }
        let mut saved = result?;
        let ui = self.ctx.ui.upgrade().ok_or("Окно плеера закрыто")?;
        // Replay the recorded list, not an old live session or its pending requests.
        if saved.queue.context().starts_with("wave:") { saved.queue.set_context(""); }
        ui.set_queue_search("".into());
        self.ctx.hub.hub_note.borrow_mut().clear();
        self.ctx.replace_queue(saved.queue, None);
        *self.ctx.hub.album_id.borrow_mut() = saved.album_id;
        self.ctx.player.borrow_mut().stop();
        let result = self.ctx.play_current_at(saved.position_s, paused);
        self.ctx.hub.playback_store.borrow_mut().resume_at(&self.ctx.queue.borrow(), saved.position_s);
        crate::push_playback(&ui, &self.ctx.player.borrow().snapshot());
        result
    }

    fn tick(&self) {
        let Some(tools) = self.tools.upgrade() else { return; };
        let ui = tools.global::<ListeningHistory>();
        let mut refresh_home = false;
        while let Ok(reply) = self.replies.try_recv() {
            match reply {
                Reply::Tracks(rows) => {
                    *self.tracks.borrow_mut() = rows;
                    if !ui.get_queues() { self.dirty.set(true); }
                }
                Reply::Queues(rows) => {
                    self.ctx.hub.personal.resumes.replace(resume_rows(&rows));
                    refresh_home = true;
                    *self.queues.borrow_mut() = rows;
                    if ui.get_queues() { self.dirty.set(true); }
                }
                Reply::Restored(result) => {
                    ui.set_busy(false);
                    let home = self.from_home.replace(false);
                    match self.restore(result, !home) {
                        Ok(()) if home => ui.set_status("Прослушивание продолжено в плеере.".into()),
                        Ok(()) => ui.set_status("Очередь восстановлена на паузе. Нажмите воспроизведение в плеере.".into()),
                        Err(error) => {
                            ui.set_status(error.as_str().into());
                            if home { *self.ctx.hub.hub_note.borrow_mut() = error; }
                        }
                    }
                    refresh_home |= home;
                }
                Reply::Cleared(ok) => {
                    ui.set_busy(false);
                    ui.set_status(if ok { "Локальная история очищена." } else { "Не все записи удалось удалить. Проверьте права доступа." }.into());
                    self.dirty.set(true);
                }
                Reply::Error(message) => ui.set_status(message.into()),
            }
        }
        if refresh_home && self.ctx.hub.pane.get() == crate::home::Pane::Home {
            if let Some(window) = self.ctx.ui.upgrade() {
                crate::refresh_home(&window, &self.ctx.hub, self.ctx.player.borrow().snapshot().playing);
            }
        }
        if !tools.window().is_visible() || tools.get_active_panel() != PANEL { return; }
        if Instant::now() >= self.next_clock.get() {
            self.next_clock.set(Instant::now() + Duration::from_secs(15));
            if let Some((today, _)) = local_time(now()) {
                if self.today.replace(today) != today { self.dirty.set(true); }
            }
        }
        if self.dirty.get() { self.paint(&tools); }
    }

    fn paint(&self, tools: &ToolsWindow) {
        let ui = tools.global::<ListeningHistory>();
        let rows = if ui.get_queues() { self.queues.borrow() } else { self.tracks.borrow() };
        let today = self.today.get();
        let filter = ui.get_day();
        let matching = rows.iter().filter(|row| filter == 0 || today - row.day == filter - 1);
        let count = matching.clone().count();
        let page = (ui.get_page() as usize).min(count.saturating_sub(1) / PAGE_SIZE);
        let mut visible = self.visible.borrow_mut();
        visible.clear();
        visible.extend(matching.skip(page * PAGE_SIZE).take(PAGE_SIZE).cloned());
        let model: Vec<_> = visible.iter().map(|entry| entry.row(today)).collect();
        ui.set_rows(ModelRc::from(Rc::new(VecModel::from(model))));
        ui.set_page(page as i32);
        ui.set_pages(count.div_ceil(PAGE_SIZE) as i32);
        self.dirty.set(false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{Item, Repeat};

    const ACCOUNT: &str = "listener-a";
    const DAY: u64 = 86_400_000;
    const TODAY: u64 = 1_735_732_800_000;

    fn queue() -> Queue {
        let mut item = Item::file("/music/a.flac", "Первая");
        item.duration_s = 240;
        let mut online = Item::file("https://example.org/stream?token=secret", "Вторая");
        online.listen_ref = "dz:123".into();
        let mut queue = Queue::from_tracks("Вечер", vec![item.clone(), online, item]);
        queue.select(2);
        queue.set_repeat(Repeat::All);
        queue
    }

    fn capture(queue: &Queue, at: u64, position: f32) -> Capture {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut recorder = Recorder::new(tx);
        recorder.observe(queue, PlaybackPhase::Playing, position, false,
            || session::encode(ACCOUNT, queue, 0.0, "album", None)).unwrap();
        let Command::Capture(mut capture) = rx.recv().unwrap() else { panic!() };
        capture.header["at"] = json!(at);
        capture
    }

    #[test]
    fn only_played_occurrences_are_logged_and_clear_does_not_repopulate_on_tick() {
        let (tx, rx) = mpsc::sync_channel(4);
        let mut recorder = Recorder::new(tx);
        let mut queue = queue();
        let unexpected = || -> Result<Vec<u8>, String> { panic!("unexpected re-encode") };
        recorder.checkpoint(queue.revision(), session::encode(ACCOUNT, &queue, 0.0, "", None).unwrap());
        for phase in [PlaybackPhase::Loading, PlaybackPhase::Buffering, PlaybackPhase::Paused] {
            recorder.observe(&queue, phase, 0.0, false, unexpected).unwrap();
        }
        assert!(rx.try_recv().is_err());
        recorder.observe(&queue, PlaybackPhase::Playing, 2.0, false, unexpected).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Command::Capture(Capture { started: true, .. }))));
        for phase in [PlaybackPhase::Playing, PlaybackPhase::Paused, PlaybackPhase::Playing] {
            recorder.observe(&queue, phase, 3.0, false, unexpected).unwrap();
        }
        recorder.checkpoint(queue.revision(), session::encode(ACCOUNT, &queue, 10.0, "", None).unwrap());
        recorder.observe(&queue, PlaybackPhase::Paused, 10.0, true, unexpected).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Command::Capture(Capture { started: false, .. }))));
        recorder.clear(queue.current_token()).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Command::Clear)));
        recorder.observe(&queue, PlaybackPhase::Playing, 12.0, true, unexpected).unwrap();
        assert!(rx.try_recv().is_err());
        queue.select(0); // same local file, distinct occurrence
        recorder.observe(&queue, PlaybackPhase::Playing, 1.0, false,
            || session::encode(ACCOUNT, &queue, 1.0, "", None)).unwrap();
        assert!(matches!(rx.try_recv(), Ok(Command::Capture(Capture { started: true, .. }))));
    }

    #[test]
    fn midnight_preserves_yesterdays_order_duplicate_cursor_and_modes_across_restart() {
        let dir = tempfile::tempdir().unwrap();
        let open = || Archive::new(dir.path().into(), ACCOUNT.into());
        let mut archive = open();
        let mut queue = queue();
        archive.capture(capture(&queue, TODAY - DAY, 28.5)).unwrap();
        queue.move_item(2, 1);
        archive.capture(capture(&queue, TODAY, 30.0)).unwrap();
        let stale = archive.queues[0].clone();
        let mut update = capture(&queue, TODAY + 1000, 31.5);
        update.started = false;
        archive.capture(update).unwrap();
        assert!(archive.restore(&stale).is_err());
        let mut reopened = open();
        reopened.load().unwrap();
        assert_eq!(reopened.tracks.len(), 2);
        assert_eq!(reopened.queues.len(), 2);
        let today = reopened.queues[0].day;
        assert!(reopened.queues[1].row(today).date.starts_with("Вчера"));
        let yesterday = reopened.restore(&reopened.queues[1]).unwrap();
        assert_eq!(yesterday.queue.index(), Some(2));
        assert_eq!(yesterday.queue.repeat(), Repeat::All);
        assert_eq!(yesterday.queue.items()[1].listen_ref, "dz:123");
        assert_eq!(yesterday.queue.items()[0], yesterday.queue.items()[2]);
        assert_eq!(yesterday.position_s, 28.5);
        assert_eq!(yesterday.album_id, "album");
        let latest = reopened.restore(&reopened.queues[0]).unwrap();
        assert_eq!(latest.queue.index(), Some(1));
        assert_eq!(latest.position_s, 31.5);
    }

    #[test]
    fn home_resumes_latest_cursor_per_playlist_not_by_title_or_ring_offset() {
        let dir = tempfile::tempdir().unwrap();
        let mut archive = Archive::new(dir.path().into(), ACCOUNT.into());
        for (idx, id) in ["one", "two", "one"].iter().enumerate() {
            let mut queue = queue();
            queue.set_context(format!("playlist:{id}"));
            archive.capture(capture(&queue, TODAY + idx as u64, 60.0 + idx as f32)).unwrap();
        }
        let rows = resume_rows(&archive.queues);
        assert_eq!(rows.len(), 2);
        assert!(rows[0].detail.contains("Плейлист · 3/3 · 1:02"));
        let entry = archive.queues.iter().find(|e| e.snapshot_key() == rows[1].key).unwrap();
        let restored = archive.restore(entry).unwrap();
        assert_eq!(restored.queue.context(), "playlist:two");
        assert_eq!(restored.position_s, 61.0);
        assert!(archive.clear());
        assert!(resume_rows(&archive.queues).is_empty());
    }

    #[test]
    fn urls_and_foreign_accounts_cannot_enter_history_and_clear_removes_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let mut archive = Archive::new(dir.path().into(), ACCOUNT.into());
        let mut queue = queue();
        queue.select(1);
        archive.capture(capture(&queue, TODAY, 5.0)).unwrap();
        for file in fs::read_dir(dir.path()).unwrap() {
            let body = fs::read_to_string(file.unwrap().path()).unwrap();
            assert!(!body.contains("secret"));
        }
        let mut unsafe_entry = capture(&queue, TODAY, 0.0);
        unsafe_entry.header["name"] = json!("https://user:password@example.org");
        assert!(archive.capture(unsafe_entry).is_err());
        let mut foreign = Archive::new(dir.path().into(), "listener-b".into());
        assert!(foreign.load().is_err());
        assert!(foreign.tracks.is_empty() && foreign.queues.is_empty());
        assert!(foreign.restore(&archive.queues[0]).is_err());
        let slot = archive.queues[0].slot.unwrap();
        let file = archive.slot_path(slot);
        let body = fs::read(&file).unwrap();
        fs::write(file, &body[..body.len()-1]).unwrap();
        assert!(archive.restore(&archive.queues[0]).is_err());
        assert!(archive.clear());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn damaged_track_index_does_not_hide_independent_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let mut archive = Archive::new(dir.path().into(), ACCOUNT.into());
        archive.capture(capture(&queue(), TODAY, 9.0)).unwrap();
        fs::write(archive.tracks_path(), b"[{").unwrap();
        let mut reopened = Archive::new(dir.path().into(), ACCOUNT.into());
        assert!(reopened.load().is_err());
        assert!(reopened.tracks.is_empty());
        assert_eq!(reopened.restore(&reopened.queues[0]).unwrap().position_s, 9.0);
    }

    #[test]
    fn snapshot_ring_evicts_oldest_without_overwriting_latest() {
        let dir = tempfile::tempdir().unwrap();
        let mut archive = Archive::new(dir.path().into(), ACCOUNT.into());
        for i in 0..=QUEUE_LIMIT {
            archive.capture(capture(&queue(), TODAY + i as u64, i as f32)).unwrap();
        }
        let mut reopened = Archive::new(dir.path().into(), ACCOUNT.into());
        reopened.load().unwrap();
        assert_eq!(reopened.queues.len(), QUEUE_LIMIT);
        assert_eq!(reopened.restore(reopened.queues.front().unwrap()).unwrap().position_s, QUEUE_LIMIT as f32);
        assert_eq!(reopened.restore(reopened.queues.back().unwrap()).unwrap().position_s, 1.0);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), QUEUE_LIMIT + 1);
    }
}
