//! Lyrics are fetched once per playback occurrence, never from the playhead timer.
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;

use serde_json::{json, Value};
use slint::winit_030::{winit::dpi::PhysicalPosition, WinitWindowAccessor};
use slint::{CloseRequestResponse, ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::feature_context::Context;
use crate::{FloatingLyrics, LyricLine, LyricTranslation, ToolsWindow};

#[derive(Debug)]
struct Line {
    text: String,
    time_s: Option<f64>,
}

struct Reply {
    status: String,
    lines: Vec<Line>,
}

impl Reply {
    fn parse(value: Value) -> Result<Self, String> {
        let invalid = || "Неверный ответ сервиса текстов".to_string();
        let status = value["status"].as_str().ok_or_else(invalid)?.to_string();
        let rows = value["lines"].as_array().ok_or_else(invalid)?;
        if rows.len() > 3000 { return Err(invalid()); }
        let mut lines = Vec::with_capacity(rows.len());
        let mut text_size = 0;
        for row in rows {
            let text = row["text"].as_str().ok_or_else(invalid)?;
            text_size += text.len();
            if text_size > 512_000 { return Err(invalid()); }
            let time_s = if row["time_s"].is_null() { None }
                else { Some(row["time_s"].as_f64().ok_or_else(invalid)?) };
            lines.push(Line { text: text.to_string(), time_s });
        }
        Ok(Self { status, lines })
    }
}

type ResultEvent = (u64, Result<Reply, String>);
type Translation = (u64, std::thread::JoinHandle<Result<Value, String>>);

pub(crate) struct State {
    ctx: Context,
    tools: slint::Weak<ToolsWindow>,
    floating: RefCell<Option<FloatingLyrics>>,
    timer: Timer,
    token: Cell<Option<u64>>,
    generation: Cell<u64>,
    attempted: Cell<bool>,
    inflight: Cell<bool>,
    lines: RefCell<Vec<Line>>,
    request: RefCell<Option<Value>>,
    translation: RefCell<Option<Translation>>,
    sender: SyncSender<ResultEvent>,
    receiver: Receiver<ResultEvent>,
}

pub(crate) fn bind(ctx: &Context, tools: &ToolsWindow) -> Rc<State> {
    let (sender, receiver) = mpsc::sync_channel(1);
    let state = Rc::new(State {
        ctx: ctx.clone(), tools: tools.as_weak(), timer: Timer::default(),
        floating: RefCell::new(None),
        token: Cell::new(None), generation: Cell::new(0), attempted: Cell::new(true),
        inflight: Cell::new(false), lines: RefCell::new(Vec::new()), sender, receiver,
        request: RefCell::new(None), translation: RefCell::new(None),
    });
    let weak = Rc::downgrade(&state);
    let seek = move |index| {
        let Some(state) = weak.upgrade() else { return };
        if state.token.get() != state.ctx.queue.borrow().current_token() || index < 0 {
            return;
        }
        if !state.ctx.player.borrow().playback_position().is_some_and(|(_, seekable)| seekable) {
            return;
        }
        let position = state.lines.borrow().get(index as usize).and_then(|line| line.time_s);
        if let Some(seconds) = position {
            state.ctx.user_seek(seconds);
            state.tick();
        }
    };
    if let Some(ui) = ctx.ui.upgrade() {
        ui.on_lyrics_seek(seek.clone());
        // Don't show the previous song's lines until the next playhead tick.
        let weak = Rc::downgrade(&state);
        ui.on_refresh_lyrics(move || {
            if let Some(state) = weak.upgrade() {
                if state.ctx.queue.borrow().current_token() != state.token.get() {
                    state.tick();
                }
            }
        });
    }
    let weak = Rc::downgrade(&state);
    let translate = move || {
        if let Some(state) = weak.upgrade() { state.translate(); }
    };
    tools.global::<LyricTranslation>().on_toggle(translate.clone());
    if let Some(ui) = ctx.ui.upgrade() {
        ui.global::<LyricTranslation>().on_toggle(translate);
    }
    tools.on_lyrics_seek(seek);
    let weak = Rc::downgrade(&state);
    tools.on_toggle_lyrics(move || {
        let Some(state) = weak.upgrade() else { return };
        let Some(tools) = state.tools.upgrade() else { return };
        tools.set_lyrics_window_error(Default::default());
        if let Err(error) = state.toggle_floating(&tools) {
            eprintln!("Floating lyrics: {error}");
            tools.set_lyrics_window_error("Не удалось показать или скрыть плавающий текст".into());
        }
    });
    let weak = Rc::downgrade(&state);
    tools.on_toggle_lyrics_click_through(move || {
        let Some(state) = weak.upgrade() else { return };
        let Some(tools) = state.tools.upgrade() else { return };
        let floating = state.floating.borrow();
        let Some(window) = floating.as_ref() else { return };
        let pass = !tools.get_lyrics_click_through();
        if matches!(window.window().with_winit_window(|w| w.set_cursor_hittest(!pass)), Some(Ok(()))) {
            window.set_click_through(pass);
            tools.set_lyrics_click_through(pass);
            tools.set_lyrics_window_error(Default::default());
        } else {
            tools.set_lyrics_window_error("Не удалось изменить сквозные нажатия. Закройте и снова откройте плавающий текст.".into());
        }
    });
    let weak = Rc::downgrade(&state);
    tools.on_lyrics_style(move |look| {
        if let Some(state) = weak.upgrade() {
            if let Some(window) = state.floating.borrow().as_ref() { window.set_look(look); }
        }
    });
    let weak = Rc::downgrade(&state);
    tools.on_lyrics_search(move || {
        let Some(state) = weak.upgrade() else { return };
        let Some(tools) = state.tools.upgrade() else { return };
        if state.token.get() != state.ctx.queue.borrow().current_token() || !tools.get_lyrics_local() {
            return;
        }
        state.invalidate(&tools);
        state.tick();
    });
    let weak = Rc::downgrade(&state);
    state.timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        if let Some(state) = weak.upgrade() { state.tick(); }
    });
    tools.set_lyrics_active(-1);
    tools.set_lyrics_note("Выберите трек".into());
    state.tick();
    state
}

impl State {
    fn toggle_floating(self: &Rc<Self>, tools: &ToolsWindow) -> Result<(), slint::PlatformError> {
        // Recreate the native window on the next open: the tray remains an escape
        // hatch even if the window manager cannot restore mouse input in place.
        if let Some(window) = self.floating.take() {
            if let Err(error) = window.hide() {
                self.floating.replace(Some(window));
                return Err(error);
            }
            tools.set_lyrics_floating(false);
            tools.set_lyrics_click_through(false);
            return Ok(());
        }

        let window = FloatingLyrics::new()?;
        let target = tools.as_weak();
        window.on_seek(move |index| {
            if let Some(tools) = target.upgrade() { tools.invoke_lyrics_seek(index); }
        });
        let target = tools.as_weak();
        window.on_dismiss(move || {
            if let Some(tools) = target.upgrade() { tools.invoke_toggle_lyrics(); }
        });
        let weak = Rc::downgrade(self);
        window.window().on_close_requested(move || {
            if let Some(state) = weak.upgrade() {
                state.floating.take();
                if let Some(tools) = state.tools.upgrade() {
                    tools.set_lyrics_floating(false);
                    tools.set_lyrics_click_through(false);
                    tools.set_lyrics_window_error(Default::default());
                }
            }
            CloseRequestResponse::HideWindow
        });
        window.set_look(tools.get_look());
        window.show()?;
        let monitor = tools.window().with_winit_window(|w| w.current_monitor()).flatten();
        window.window().with_winit_window(|w| {
            let Some(monitor) = monitor.or_else(|| w.current_monitor()) else { return };
            let origin = monitor.position();
            let screen = monitor.size();
            let size = w.outer_size();
            let margin = (72.0 * monitor.scale_factor()) as u32;
            w.set_outer_position(PhysicalPosition::new(
                origin.x + (screen.width.saturating_sub(size.width) / 2) as i32,
                origin.y + screen.height.saturating_sub(size.height + margin) as i32,
            ));
        });
        self.floating.replace(Some(window));
        tools.set_lyrics_floating(true);
        // The tray can open this window while both other lyrics views are dormant.
        self.tick();
        if let Some(window) = self.floating.borrow().as_ref() {
            window.set_track(tools.get_lyrics_title());
            window.set_note(tools.get_lyrics_note());
            window.set_lines(tools.get_lyrics_lines());
            window.set_active(tools.get_lyrics_active());
            window.set_seekable(tools.get_lyrics_seekable());
        }
        Ok(())
    }

    fn set_note(&self, tools: &ToolsWindow, note: &str) {
        tools.set_lyrics_note(note.into());
        if let Some(window) = self.floating.borrow().as_ref() { window.set_note(tools.get_lyrics_note()); }
        if let Some(ui) = self.ctx.ui.upgrade() { ui.set_lyrics_note(tools.get_lyrics_note()); }
    }

    fn set_lines(&self, tools: &ToolsWindow, rows: Vec<LyricLine>) {
        let model = ModelRc::new(VecModel::from(rows));
        if let Some(ui) = self.ctx.ui.upgrade() {
            ui.set_lyrics_lines(model.clone());
            ui.set_lyrics_active(-1);
        }
        if let Some(window) = self.floating.borrow().as_ref() {
            window.set_lines(model.clone());
            window.set_active(-1);
        }
        tools.set_lyrics_lines(model);
        tools.set_lyrics_active(-1);
    }

    fn show_translation(&self, tools: &ToolsWindow, lines: Vec<slint::SharedString>, note: &str) {
        let model = ModelRc::new(VecModel::from(lines));
        let update = |panel: LyricTranslation<'_>| {
            panel.set_lines(model.clone());
            panel.set_busy(self.translation.borrow().is_some());
            panel.set_status(note.into());
        };
        update(tools.global::<LyricTranslation>());
        if let Some(ui) = self.ctx.ui.upgrade() { update(ui.global::<LyricTranslation>()); }
    }

    fn translate(&self) {
        use slint::Model;
        let Some(tools) = self.tools.upgrade() else { return };
        if self.translation.borrow().is_some() || self.lines.borrow().is_empty()
            || self.token.get() != self.ctx.queue.borrow().current_token() { return; }
        if tools.global::<LyricTranslation>().get_lines().row_count() > 0 {
            self.show_translation(&tools, Vec::new(), "");
            return;
        }
        let Some(body) = self.request.borrow().clone() else { return };
        let hub = self.ctx.hub.hub.clone();
        let job = std::thread::spawn(move || hub.send("POST", "/api/lyrics/translate", Some(body)));
        self.translation.replace(Some((self.generation.get(), job)));
        self.show_translation(&tools, Vec::new(), "Переводим с помощью ИИ…");
    }

    fn receive_translation(&self, tools: &ToolsWindow) {
        if !self.translation.borrow().as_ref().is_some_and(|(_, job)| job.is_finished()) { return; }
        let Some((generation, job)) = self.translation.take() else { return };
        if generation != self.generation.get() {
            self.show_translation(tools, Vec::new(), "");
            return;
        }
        match job.join().unwrap_or_else(|_| Err("Перевод прерван".into()))
            .and_then(|data| translated_lines(&self.lines.borrow(), &data)) {
            Ok(rows) => self.show_translation(tools, rows, "Перевод ИИ · русский"),
            Err(message) => self.show_translation(tools, Vec::new(), &message),
        }
    }

    fn invalidate(&self, tools: &ToolsWindow) {
        self.generation.set(self.generation.get().wrapping_add(1));
        self.attempted.set(false);
        self.lines.borrow_mut().clear();
        self.request.take();
        self.show_translation(tools, Vec::new(), "");
        self.set_lines(tools, Vec::new());
        self.set_note(tools, "Ищем текст в LRCLIB…");
    }

    fn tick(&self) {
        let Some(tools) = self.tools.upgrade() else { return };
        let token = self.ctx.queue.borrow().current_token();
        if token != self.token.get() {
            self.token.set(token);
            self.invalidate(&tools);
            let queue = self.ctx.queue.borrow();
            let item = queue.current();
            tools.set_lyrics_title(item.map(|item| format!("{} — {}", item.artist, item.title)).unwrap_or_default().into());
            if let Some(window) = self.floating.borrow().as_ref() { window.set_track(tools.get_lyrics_title()); }
            tools.set_lyrics_local(item.is_some_and(|item| item.id.is_empty() && item.listen_ref.is_empty()));
            tools.set_lyrics_query_title(item.map(|item| item.title.clone()).unwrap_or_default().into());
            tools.set_lyrics_query_artist(item.map(|item| item.artist.clone()).unwrap_or_default().into());
            tools.set_lyrics_query_album(item.map(|item| item.album.clone()).unwrap_or_default().into());
        }
        self.receive_translation(&tools);
        while let Ok((generation, reply)) = self.receiver.try_recv() {
            self.inflight.set(false);
            if generation != self.generation.get() { continue; }
            match reply {
                Ok(reply) => self.apply(&tools, reply),
                Err(_) => self.set_note(&tools, "Текст недоступен: проверьте подключение к Хабу"),
            }
        }
        let Some(ui) = self.ctx.ui.upgrade() else { return };
        let music_visible = ui.get_music_mode() && ui.window().is_visible() && !ui.window().is_minimized();
        let panel_visible = tools.window().is_visible() && tools.get_active_panel() == 4;
        if !music_visible && !panel_visible && self.floating.borrow().is_none() { return; }
        if !self.attempted.get() && !self.inflight.get() {
            self.fetch(&tools);
        }
        let playback = self.ctx.player.borrow().playback_position();
        let seekable = playback.is_some_and(|(_, seekable)| seekable);
        if tools.get_lyrics_seekable() != seekable {
            tools.set_lyrics_seekable(seekable);
            if let Some(window) = self.floating.borrow().as_ref() { window.set_seekable(seekable); }
        }
        let active = playback.and_then(|(position, _)| current_line(&self.lines.borrow(), position))
            .map(|index| index as i32).unwrap_or(-1);
        if tools.get_lyrics_active() != active {
            tools.set_lyrics_active(active);
            ui.set_lyrics_active(active);
            if let Some(window) = self.floating.borrow().as_ref() { window.set_active(active); }
        }
    }

    fn fetch(&self, tools: &ToolsWindow) {
        self.attempted.set(true);
        let queue = self.ctx.queue.borrow();
        let Some(item) = queue.current() else {
            self.set_note(tools, "Выберите трек");
            return;
        };
        let body = if !item.listen_ref.is_empty() {
            json!({"ref": item.listen_ref})
        } else if !item.id.is_empty() {
            json!({"nd_song_id": item.id})
        } else {
            let title = tools.get_lyrics_query_title().to_string();
            let artist = tools.get_lyrics_query_artist().to_string();
            if title.trim().is_empty() || artist.trim().is_empty() {
                self.set_note(tools, "Для локального файла укажите исполнителя и название в «Настройки → Текст песни»");
                return;
            }
            let duration = if item.duration_s > 0 { f64::from(item.duration_s) }
                else { f64::from(self.ctx.player.borrow().snapshot().duration_s) };
            json!({"title": title, "artist": artist, "album": tools.get_lyrics_query_album().as_str(),
                "duration_s": if duration.is_finite() && duration > 0.0 { Some(duration) } else { None }})
        };
        // Only one worker can be alive. A newer occurrence waits for this bounded
        // request, then replaces it; old results never reach the model or seek handler.
        self.inflight.set(true);
        self.request.replace(Some(body.clone()));
        let hub = self.ctx.hub.hub.clone();
        let sender = self.sender.clone();
        let generation = self.generation.get();
        std::thread::spawn(move || {
            let reply = hub.send("POST", "/api/lyrics", Some(body))
                .and_then(Reply::parse);
            let _ = sender.send((generation, reply));
        });
    }

    fn apply(&self, tools: &ToolsWindow, mut reply: Reply) {
        let synced = reply.status == "synced";
        let valid = reply.lines.len() <= 3000 && (!synced || (
            reply.lines.iter().all(|line| line.time_s.is_some_and(|time| time.is_finite() && time >= 0.0))
            && reply.lines.windows(2).all(|pair| pair[0].time_s < pair[1].time_s)
        ));
        if !valid {
            self.set_note(tools, "Текст недоступен: неверные временные метки");
            return;
        }
        if !synced { for line in &mut reply.lines { line.time_s = None; } }
        let note = match reply.status.as_str() {
            "synced" => "LRCLIB · нажмите на строку, чтобы перейти к ней",
            "plain" => "LRCLIB · текст без синхронизации",
            "instrumental" => "Инструментальная композиция — без слов",
            _ => "Текст подходящей версии не найден в LRCLIB",
        };
        let rows = reply.lines.iter().map(|line| LyricLine {
            text: line.text.as_str().into(), timed: line.time_s.is_some(),
        }).collect::<Vec<_>>();
        *self.lines.borrow_mut() = reply.lines;
        self.set_lines(tools, rows);
        self.set_note(tools, note);
    }
}

fn current_line(lines: &[Line], position: f64) -> Option<usize> {
    if !position.is_finite() || lines.first()?.time_s.is_none() { return None; }
    lines.partition_point(|line| line.time_s.is_some_and(|time| time <= position)).checked_sub(1)
}

fn translated_lines(original: &[Line], data: &Value) -> Result<Vec<slint::SharedString>, String> {
    const ERROR: &str = "Текст изменился или перевод неполный";
    let rows = data["lines"].as_array().ok_or(ERROR)?;
    let source = data["original"].as_array().ok_or(ERROR)?;
    if rows.len() != original.len() || source.len() != original.len() { return Err(ERROR.into()); }
    original.iter().zip(source).zip(rows).map(|((line, text), row)| {
        let value = row.as_str().filter(|s| s.len() <= 8000).ok_or(ERROR)?;
        if text.as_str() != Some(line.text.as_str()) { return Err(ERROR.into()); }
        Ok(if value == line.text { Default::default() } else { value.into() })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translation_never_pairs_different_lyrics_with_cues() {
        let original = [Line { text: "North".to_string(), time_s: Some(2.) }];
        assert!(translated_lines(&original, &json!({"original":["West"],"lines":["Запад"]})).is_err());
        assert!(translated_lines(&original, &json!({"original":["North"],"lines":[]})).is_err());
        let rows = translated_lines(&original, &json!({"original":["North"],"lines":["Север"]})).unwrap();
        assert_eq!(rows[0].as_str(), "Север");
    }

    fn timed(times: &[f64]) -> Vec<Line> {
        times.iter().map(|time| Line { text: String::new(), time_s: Some(*time) }).collect()
    }

    #[test]
    fn highlight_follows_exact_boundaries_and_backward_seek() {
        let lines = timed(&[2.25, 5.0, 12.125]);
        for (position, expected) in [(0.0, None), (2.249, None), (2.25, Some(0)),
            (5.0, Some(1)), (100.0, Some(2)), (3.0, Some(0)), (1.0, None)] {
            assert_eq!(current_line(&lines, position), expected);
        }
    }

    #[test]
    fn plain_empty_and_invalid_playheads_never_highlight() {
        assert_eq!(current_line(&[], 4.0), None);
        assert_eq!(current_line(&[Line { text: "Untimed".into(), time_s: None }], 4.0), None);
        assert_eq!(current_line(&timed(&[0.0]), f64::NAN), None);
        assert_eq!(current_line(&timed(&[0.0]), -1.0), None);
    }
}
