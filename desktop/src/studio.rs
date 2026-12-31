//! Quick actions never hold a filtered queue index across a change of queue.
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::feature_context::Context;
use crate::playback_session as session;
use crate::{hub, queue, Browser, QuickRow, StudioWindow, Theme, VolumeWheel};

#[derive(Clone)]
enum Action {
    Page(i32), Section(&'static str), Settings(i32), Queue(u64, u64), Track(queue::Item),
    Artist(String), Album(crate::navidrome::Album), CatalogAlbum(String, String, String),
    Playlist(String), Bookmark(usize),
}

struct Search {
    query: String,
    online: bool,
    job: std::thread::JoinHandle<Result<Vec<hub::CatalogHit>, String>>,
}

struct Bookmarks {
    path: PathBuf,
    account: String,
    entries: Vec<(queue::Item, f32)>,
}

impl Bookmarks {
    fn load(path: PathBuf, account: String) -> Result<Self, String> {
        let mut saved = Self { path, account, entries: Vec::new() };
        const ERROR: &str = "Не удалось прочитать закладки. Исходный файл сохранён.";
        let bytes = match std::fs::read(&saved.path) {
            Ok(data) => data,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(saved),
            Err(_) => return Err(ERROR.into()),
        };
        let data: Value = serde_json::from_slice(&bytes).map_err(|_| ERROR)?;
        if data["account"] != saved.account || data["version"] != 1 { return Err(ERROR.into()); }
        for row in data["marks"].as_array().ok_or(ERROR)? {
            let song = session::decode_item(&row["track"]).ok_or(ERROR)?;
            let position = row["seconds"].as_f64().ok_or(ERROR)? as f32;
            if !position.is_finite() || position < 0.0 { return Err(ERROR.into()); }
            saved.entries.push((song, position));
        }
        Ok(saved)
    }

    fn save(&self) -> Result<(), String> {
        let mut rows = Vec::with_capacity(self.entries.len());
        for (song, seconds) in &self.entries {
            rows.push(json!({"track": session::encode_item(song)?, "seconds": seconds}));
        }
        let data = json!({"account": self.account, "version": 1, "marks": rows});
        session::atomic_write(&self.path, data.to_string().as_bytes()).map_err(|_| "Не удалось записать закладки".into())
    }

    fn insert(&mut self, item: queue::Item, position: f32) -> Result<(), String> {
        let at = session::usable_position(position, Some(&item));
        if self.entries.iter().any(|(i, t)| same_recording(i, &item) && (*t - at).abs() < 1.) {
            return Err("Этот момент уже сохранён".into());
        }
        self.entries.insert(0, (item, at));
        if let Err(error) = self.save() { self.entries.remove(0); return Err(error); }
        Ok(())
    }
}

fn same_recording(a: &queue::Item, b: &queue::Item) -> bool {
    if !a.listen_ref.is_empty() && !b.listen_ref.is_empty() { a.listen_ref == b.listen_ref }
    else if !a.id.is_empty() { a.id == b.id }
    else { !a.path.is_empty() && a.path == b.path }
}

struct State {
    ctx: Context,
    browser: Rc<RefCell<Browser>>,
    tools: slint::Weak<crate::ToolsWindow>,
    window: slint::Weak<StudioWindow>,
    marks: Result<Bookmarks, String>,
    actions: Vec<Action>,
    search: Option<Search>,
    pending: Option<(Instant, bool)>,
    playlists_loaded: bool,
    sleep: Option<Instant>,
    last_second: Option<u64>,
    now: Option<(u64, u32)>,
}

pub(crate) struct Studio {
    _window: StudioWindow,
    _tick: Timer,
    _wheel: Rc<Timer>,
    _state: Rc<RefCell<State>>,
}

pub(crate) fn bind(ctx: &Context, browser: &Rc<RefCell<Browser>>, tools: &crate::ToolsWindow,
                   window: StudioWindow) -> Studio {
    let ui = ctx.ui.upgrade().unwrap();
    let account = session::account_key(&ctx.config);
    let path = crate::paths::dir().join("bookmarks").join(format!("{account}.json"));
    let state = Rc::new(RefCell::new(State {
        ctx: ctx.clone(), browser: browser.clone(), tools: tools.as_weak(), window: window.as_weak(),
        marks: Bookmarks::load(path, account), actions: Vec::new(), search: None, pending: None,
        playlists_loaded: false, sleep: None, last_second: None, now: None,
    }));
    let target = ui.as_weak();
    ui.global::<VolumeWheel>().on_outputs(move || {
        if let Some(ui) = target.upgrade() { ui.invoke_open_studio(22); }
    });
    let weak = Rc::downgrade(&state);
    ui.global::<crate::SignalWave>().on_bookmarks(move || {
        let Some(state) = weak.upgrade() else { return Default::default() };
        let Ok(s) = state.try_borrow() else { return Default::default() };
        let Ok(q) = s.ctx.queue.try_borrow() else { return Default::default() };
        let (Some(item), Ok(marks)) = (q.current(), &s.marks) else { return Default::default() };
        ModelRc::new(VecModel::from(marks.entries.iter().filter(|(i, _)| same_recording(i, item))
            .map(|(_, at)| *at).take(32).collect::<Vec<_>>()))
    });
    let weak = Rc::downgrade(&state);
    ui.on_open_studio(move |page| {
        let Some(state) = weak.upgrade() else { return };
        let mut s = state.borrow_mut();
        let (Some(w), Some(ui)) = (s.window.upgrade(), s.ctx.ui.upgrade()) else { return };
        w.global::<Theme>().set_look(ui.global::<Theme>().get_look());
        w.set_page(page);
        let _ = crate::show_centered(&ui, &w);
        if page == 0 {
            if !s.playlists_loaded && s.ctx.hub.playlists.borrow().is_empty() {
                s.playlists_loaded = true;
                crate::spawn_fetch(&s.ctx.hub, |client| match client.playlists() {
                    Ok(lists) => crate::HubEvent::Lists(lists),
                    Err(message) => crate::HubEvent::Note(message),
                });
            }
            w.set_query(Default::default());
            s.update(&w, false);
            w.invoke_focus_query();
        }
    });
    let target = window.as_weak();
    window.on_dismiss(move || { if let Some(w) = target.upgrade() { let _ = w.hide(); } });
    let weak = Rc::downgrade(&state);
    window.on_search(move |_, online| {
        if let Some(state) = weak.upgrade() {
            let mut s = state.borrow_mut();
            if let Some(w) = s.window.upgrade() { s.update(&w, online); }
        }
    });
    let weak = Rc::downgrade(&state);
    window.on_choose(move |index| {
        if let Some(state) = weak.upgrade() { state.borrow().choose(index as usize); }
    });
    let weak = Rc::downgrade(&state);
    window.on_bookmark(move || {
        if let Some(state) = weak.upgrade() { state.borrow_mut().mark(None); }
    });
    let weak = Rc::downgrade(&state);
    window.on_remove(move |index| {
        if let Some(state) = weak.upgrade() { state.borrow_mut().mark(Some(index as usize)); }
    });
    let weak = Rc::downgrade(&state);
    window.on_sleep(move |minutes| {
        if let Some(state) = weak.upgrade() {
            let mut s = state.borrow_mut();
            s.sleep = (minutes > 0).then(|| Instant::now() + Duration::from_secs(60 * minutes.min(240) as u64));
            s.last_second = None;
            s.ctx.player.borrow_mut().set_sleep_gain(1.);
            if let Some(w) = s.window.upgrade() { w.set_sleep_label(Default::default()); }
        }
    });
    let weak = Rc::downgrade(&state);
    let tick = Timer::default();
    tick.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        if let Some(s) = weak.upgrade() { s.borrow_mut().tick(); }
    });
    Studio { _window: window, _tick: tick, _wheel: volume_wheel(ctx), _state: state }
}

fn volume_wheel(ctx: &Context) -> Rc<Timer> {
    let timer = Rc::new(Timer::default());
    let weak = Rc::downgrade(&timer);
    let ui = ctx.ui.upgrade().unwrap();
    let player = ctx.player.clone();
    let window = ui.as_weak();
    let target = Cell::new(0.0);
    ui.global::<VolumeWheel>().on_adjust(move |steps| {
        let Some(timer) = weak.upgrade() else { return };
        let current = player.borrow().snapshot().volume;
        let from = if timer.running() { target.get() } else { current };
        let end = (from + steps * crate::commands::VOLUME_STEP).clamp(0., 1.);
        target.set(end);
        let start = Instant::now();
        let weak = weak.clone();
        let window = window.clone();
        let player = player.clone();
        let mut last = current;
        timer.start(TimerMode::Repeated, Duration::from_millis(16), move || {
            let Some(timer) = weak.upgrade() else { return };
            let Some(window) = window.upgrade() else { timer.stop(); return };
            // A slider drag or remote volume command supersedes the animation.
            if (player.borrow().snapshot().volume - last).abs() > 0.0001 { timer.stop(); return; }
            let t = (start.elapsed().as_secs_f32() / 0.12).min(1.);
            last = end + (current - end) * (1. - t).powi(2);
            window.invoke_set_volume(last.clamp(0., 1.));
            if t >= 1. { timer.stop(); }
        });
    });
    timer
}

fn sleep_gain(seconds: f32) -> f32 { (seconds / 15.).clamp(0., 1.).powi(2) }

impl State {
    fn tick(&mut self) {
        let Some(w) = self.window.upgrade() else { return };
        if let Some(deadline) = self.sleep {
            let left = deadline.saturating_duration_since(Instant::now());
            let seconds = left.as_secs_f32().ceil() as u64;
            if self.last_second != Some(seconds) {
                w.set_sleep_label(if seconds > 0 { crate::clock(seconds as f32).into() } else { Default::default() });
                self.last_second = Some(seconds);
            }
            if left.is_zero() {
                self.sleep = None;
                let mut player = self.ctx.player.borrow_mut();
                player.set_paused(true);
                player.set_sleep_gain(1.);
            } else if seconds <= 15 { self.ctx.player.borrow_mut().set_sleep_gain(sleep_gain(left.as_secs_f32())); }
        }
        if !w.window().is_visible() || w.get_page() != 0 { return; }
        let q = self.ctx.queue.borrow();
        let position = self.ctx.player.borrow().snapshot().position_s as u32;
        let now = q.current_token().map(|token| (token, position));
        if self.now != now {
            self.now = now;
            w.set_now(q.current().map(|i| {
                let time = crate::clock(position as f32);
                if i.artist.is_empty() { format!("{time}   ·   {}", i.title) }
                else { format!("{time}   ·   {} — {}", i.artist, i.title) }
            }).unwrap_or_default().into());
        }
        drop(q);
        if self.search.as_ref().is_some_and(|s| s.job.is_finished()) {
            let s = self.search.take().unwrap();
            if self.pending.is_none() && s.query == w.get_query().trim() {
                self.results(&w, &s.query, s.online, s.job.join().unwrap_or_else(|_| Err("Поиск прерван".into())));
                w.set_busy(false);
            }
        }
        if self.search.is_none() && self.pending.is_some_and(|(at, _)| at <= Instant::now()) {
            let (_, online) = self.pending.take().unwrap();
            let query = w.get_query().trim().to_string();
            let text = query.clone();
            let client = self.ctx.hub.hub.clone();
            let job = std::thread::spawn(move || client.search(&text, !online));
            self.search = Some(Search { query, online, job });
        }
    }

    fn update(&mut self, w: &StudioWindow, online: bool) {
        let q = w.get_query();
        let query = q.trim();
        self.pending = (!query.is_empty()).then(|| (Instant::now() + Duration::from_millis(if online { 0 } else { 250 }), online));
        w.set_busy(self.pending.is_some());
        self.results(w, query, online, Ok(Vec::new()));
    }

    fn results(&mut self, w: &StudioWindow, query: &str, online: bool, hits: Result<Vec<hub::CatalogHit>, String>) {
        let needle = query.to_lowercase();
        let matches = |text: &str| text.to_lowercase().contains(&needle);
        let mut rows = Vec::new();
        self.actions.clear();
        let actions = &mut self.actions;
        let mut push = |title: &str, detail: &str, icon: &str, label: &str, action| {
            rows.push(QuickRow { title: title.into(), detail: detail.into(), icon: icon.into(), action: label.into(),
                bookmark: matches!(action, Action::Bookmark(_)) });
            actions.push(action);
        };
        if let Ok(marks) = &self.marks {
            for (i, (song, at)) in marks.entries.iter().enumerate() {
                if query.is_empty() || matches(&song.title) || matches(&song.artist) {
                    let mut detail = format!("Закладка · {}", crate::clock(*at));
                    if !song.artist.is_empty() { detail.push_str(" · "); detail.push_str(&song.artist); }
                    push(&song.title, &detail, "clock", "С момента", Action::Bookmark(i));
                }
            }
        }
        if !query.is_empty() {
            let q = self.ctx.queue.borrow();
            for (index, item) in q.items().iter().enumerate().filter(|(_, t)| matches(&t.title) || matches(&t.artist)).take(8) {
                if let Some(token) = q.row_token(index) {
                    let detail = if item.artist.is_empty() { "Очередь".into() } else { format!("Очередь · {}", item.artist) };
                    push(&item.title, &detail, "playlist", "Слушать", Action::Queue(q.instance(), token));
                }
            }
            let browser = self.browser.borrow();
            for a in browser.catalog.artists.iter().filter(|a| matches(&a.name)).take(5) {
                push(&a.name, "Исполнитель", "vinyl", "Открыть", Action::Artist(a.id.clone()));
            }
            for a in browser.catalog.albums.iter().filter(|a| matches(&a.name) || matches(&a.artist)).take(5) {
                push(&a.name, &format!("Альбом · {}", a.artist), "vinyl", "Открыть", Action::Album(a.clone()));
            }
            for p in self.ctx.hub.playlists.borrow().iter().filter(|p| matches(&p.name)).take(5) {
                push(&p.name, "Плейлист", "playlist", "Слушать", Action::Playlist(p.id.clone()));
            }
        }
        for (label, action) in [ ("Собрать музыку по описанию", Action::Page(1)), ("Статистика прослушиваний", Action::Page(2)),
            ("Найти похожее по фрагменту", Action::Page(4)), ("Музыкальная ДНК", Action::Page(5)),
            ("Приватный режим и обучение", Action::Page(6)), ("Музыкальный маршрут", Action::Page(7)),
            ("Быстрые открытия", Action::Page(8)), ("Аудиофильский режим и эквалайзер", Action::Page(9)),
            ("Воспоминания и музыкальный архив", Action::Page(10)), ("Качество рекомендаций", Action::Page(11)),
            ("Монитор ресурсов", Action::Page(12)), ("Библиотека и диск", Action::Page(3)),
            ("Общее звучание нескольких песен", Action::Page(13)), ("Направления вкуса", Action::Page(14)),
            ("Музыкальная галактика", Action::Page(15)), ("Контекст Волны", Action::Page(16)),
            ("Сравнить звучание двух треков", Action::Page(17)), ("Управление очередями", Action::Page(18)),
            ("Качество файлов и версии записей", Action::Page(19)), ("Редактор тегов и обложек", Action::Page(20)),
            ("Устройства вывода звука", Action::Page(22)), ("Обслуживание сервера", Action::Page(23)),
            ("Главная", Action::Section("home")), ("Понравившиеся", Action::Section("liked")),
            ("Плейлисты", Action::Section("playlists")), ("Альбомы и исполнители", Action::Section("albums")),
            ("Звук и переходы", Action::Settings(0)), ("Текст песни и перевод", Action::Settings(4)), ("Профили EQ", Action::Settings(9)),
            ("Внешний вид", Action::Settings(11)), ("Режим очереди", Action::Settings(1)), ("Рекомендации", Action::Settings(8)),
            ("Учётная запись", Action::Settings(7)), ("Устройства", Action::Settings(6)), ("Офлайн-музыка", Action::Settings(3)),
            ("Источник и версии", Action::Settings(2)), ("История", Action::Settings(10)), ("Умные плейлисты", Action::Settings(5)) ] {
            if query.is_empty() || matches(label) { push(label, "Раздел", "chevron", "Открыть", action); }
        }
        let error = hits.as_ref().err().cloned();
        for hit in hits.unwrap_or_default() {
            if hit.kind == hub::HitKind::Album {
                push(&hit.title, &format!("Альбом в сети · {}", hit.artist), "vinyl", "Открыть",
                     Action::CatalogAlbum(hit.reference, hit.title.clone(), hit.artist));
            } else if let Some(item) = crate::catalog_track(hit) {
                let source = if item.id.is_empty() { "В сети" } else { "Библиотека" };
                let title = item.title.clone();
                push(&title, &format!("{source} · {}", item.artist), "play", "Слушать", Action::Track(item));
            }
        }
        let status = if let Err(e) = &self.marks { e.clone() } else if let Some(e) = error { e }
            else if query.is_empty() { "Закладки и быстрые переходы".into() }
            else if self.pending.is_some() { if online { "Ищем в сети…" } else { "Ищем в библиотеке…" }.into() }
            else if rows.is_empty() { "Ничего не найдено".into() }
            else { format!("Найдено: {} · Enter открывает первый результат", rows.len()) };
        w.set_message(status.into());
        w.set_matches(ModelRc::new(VecModel::from(rows)));
    }

    fn choose(&self, index: usize) {
        let (Some(w), Some(ui)) = (self.window.upgrade(), self.ctx.ui.upgrade()) else { return };
        let library = |page: &str| {
            if ui.get_music_mode() { ui.invoke_toggle_music(); }
            if ui.get_mode() != crate::Mode::Large { ui.invoke_set_mode(2); }
            ui.invoke_navigate(page.into());
        };
        match self.actions.get(index) {
            Some(Action::Page(i)) => { w.set_page(*i); return; }
            Some(Action::Settings(i)) => {
                if let Some(t) = self.tools.upgrade() { t.set_active_panel(*i); ui.invoke_open_tools(); }
            }
            Some(Action::Section(key)) => library(key),
            Some(Action::Artist(id)) => {
                library("artists");
                let i = self.browser.borrow().shown.artists.iter().position(|a| a.id == *id);
                if let Some(index) = i { ui.invoke_pick_artist(index as i32 + 1); }
            }
            Some(Action::Album(a)) => {
                library("albums");
                crate::open_album(&ui, &self.ctx.hub, &self.ctx.config, &a.id, &a.name, &a.artist, &a.cover_id);
            }
            Some(Action::CatalogAlbum(id, title, artist)) => {
                library("albums");
                crate::album_view::show_explore_album(&self.ctx, id, true, title, artist);
            }
            Some(Action::Playlist(id)) => crate::open_saved_playlist(&ui, &self.ctx.hub, &self.ctx.config, id),
            Some(Action::Queue(instance, token)) => {
                let q = self.ctx.queue.borrow();
                let i = q.row_index(*token).filter(|_| q.instance() == *instance);
                drop(q);
                let Some(i) = i else { w.set_message("Очередь изменилась. Повторите поиск".into()); return };
                ui.invoke_play_row(i as i32);
            }
            Some(Action::Track(item)) => crate::context_actions::place_next(&self.ctx, item.clone(), true),
            Some(Action::Bookmark(i)) => {
                let Some((song, at)) = self.marks.as_ref().ok().and_then(|b| b.entries.get(*i)) else { return };
                let same = self.ctx.queue.borrow().current().is_some_and(|item| same_recording(item, song));
                if same && !self.ctx.player.borrow().is_idle() { self.ctx.user_seek(f64::from(*at)); }
                else {
                    if !same {
                        crate::cancel_queue_load(&ui, &self.ctx.hub);
                        let mut queue = self.ctx.queue.borrow_mut();
                        if let Some(current) = queue.current() { crate::note_wave_leave(&self.ctx.player.borrow(), current, &self.ctx.hub, false); }
                        queue.play_inserted(song.clone(), "bookmark");
                        self.ctx.hub.album_id.borrow_mut().clear();
                    }
                    if let Err(error) = crate::play_current_at(&ui, &self.ctx.player, &self.ctx.queue, &self.ctx.config,
                        &self.ctx.waves, &self.ctx.hub, *at, false, queue::Start::Manual) {
                        w.set_message(error.into()); return;
                    }
                }
            }
            None => return,
        }
        let _ = w.hide();
    }

    fn mark(&mut self, remove: Option<usize>) {
        let Some(w) = self.window.upgrade() else { return };
        let Ok(marks) = &mut self.marks else { return };
        let result = if let Some(row) = remove {
            let Some(&Action::Bookmark(i)) = self.actions.get(row) else { return };
            let removed = marks.entries.remove(i);
            let result = marks.save();
            if result.is_err() { marks.entries.insert(i, removed); }
            result
        } else {
            let Some(item) = self.ctx.queue.borrow().current().cloned() else { return };
            let Some((position, true)) = self.ctx.player.borrow().playback_position() else {
                w.set_message("Для этого потока перемотка недоступна".into()); return;
            };
            marks.insert(item, position as f32)
        };
        match result {
            Ok(()) => {
                if remove.is_none() { w.set_query(Default::default()); }
                self.update(&w, false);
                // The marks callback reads this State, so release its mutable borrow first.
                let ui = self.ctx.ui.clone();
                slint::Timer::single_shot(Duration::ZERO, move || {
                    if let Some(ui) = ui.upgrade() { ui.global::<crate::SignalWave>().invoke_refresh_marks(); }
                });
            }
            Err(e) => w.set_message(e.into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bookmarks_keep_different_moments_without_storing_stream_tokens_or_crossing_accounts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("marks.json");
        let mut saved = Bookmarks::load(path.clone(), "a".into()).unwrap();
        let item = queue::Item::file("recording.flac", "New Day");
        saved.insert(item.clone(), 23.25).unwrap();
        assert!(saved.insert(item.clone(), 23.3).is_err());
        saved.insert(item, 50.).unwrap();
        assert!(saved.insert(queue::Item::file("https://example.org/live", "Radio"), 10.).is_err());
        let marks = Bookmarks::load(path.clone(), "a".into()).unwrap();
        assert_eq!(marks.entries.iter().map(|e| e.1).collect::<Vec<_>>(), [50., 23.25]);
        assert!(Bookmarks::load(path, "b".into()).is_err());
    }

    #[test]
    fn sleep_does_not_attenuate_until_the_last_fifteen_seconds() {
        assert_eq!(sleep_gain(60.), 1.);
        assert_eq!(sleep_gain(7.5), 0.25);
        assert_eq!(sleep_gain(0.), 0.);
    }
}
