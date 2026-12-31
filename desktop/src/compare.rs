//! Read-only A/B audition. Only an explicit click can pause the foreground deck.
use std::cell::RefCell;
use std::rc::Rc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use slint::{ComponentHandle, ModelRc, Timer, TimerMode, VecModel};

use crate::{feature_context::Context, hub, queue, remote_playback, Compare, CompareLine, ExploreWindow, StudioWindow};

const PAGE: i32 = 17;
const INVALID: &str = "Хаб вернул некорректные данные сравнения. Обновите Хаб и повторите.";
const BUSY: &str = "Дождитесь завершения передачи или другого прослушивания.";
const EXPIRED: &str = "Срок доступа к фрагментам истёк. Нажмите «Сравнить ещё раз».";

pub(crate) fn supported(reference: &str) -> bool {
    if let Some(id) = reference.strip_prefix("nd:") {
        !id.is_empty() && id.len() <= 64 && !id.contains(['/', '\\', ':', '\0']) && !id.contains(char::is_whitespace)
    } else {
        reference.strip_prefix("dz:").is_some_and(|id| !id.is_empty() && id.len() <= 32 && id.bytes().all(|c| c.is_ascii_digit()))
    }
}

pub(crate) fn open(ctx: &Context, w: &StudioWindow, first: &str, second: &str) {
    let Some(ui) = ctx.ui.upgrade() else { return };
    if w.window().is_visible() { w.set_page(PAGE); } else { ui.invoke_open_studio(PAGE); }
    w.global::<Compare>().invoke_prepare(first.into(), second.into());
}

fn reference(item: &queue::Item) -> Option<String> {
    if !item.listen_ref.is_empty() {
        supported(&item.listen_ref).then(|| item.listen_ref.clone())
    } else {
        (!item.id.is_empty()).then(|| format!("nd:{}", item.id))
    }
}

fn number(x: f64, places: usize) -> String { format!("{x:.places$}").replace('.', ",") }

fn pair(v: &Value) -> Option<[f64; 2]> {
    let [a, b] = v.as_array()?.as_slice() else { return None };
    Some([a.as_f64()?, b.as_f64()?])
}

fn evidence(body: &Value) -> (Vec<CompareLine>, String) {
    let mut lines = Vec::with_capacity(4);
    let mut missing = Vec::new();
    let mut has_model = false;
    for (key, title, detail, unit, direction, digits, range) in [
        ("bass_db", "Бас", "Фрагмент · 30–160 Гц к общему уровню", " дБ", "Бас сильнее", 1, -160.0..=1.0),
        ("bpm", "Ритм", "Фрагмент · измеренный темп", " уд/мин", "Темп выше", 1, 1.0..=300.0),
        ("vocals", "Вокал", "Модель · от инструментала к пению", "", "Ближе к вокалу", 3, -2.0..=2.0),
        ("mood", "Атмосфера", "Модель · от меланхолии к радости", "", "Ближе к радостной", 3, -2.0..=2.0),
    ] {
        let Some([a, b]) = pair(&body[key]).filter(|ns| ns.iter().all(|x| range.contains(x))) else {
            missing.push(title);
            continue;
        };
        let model = matches!(key, "vocals" | "mood");
        has_model |= model;
        let delta = (a - b).abs();
        let diff = number(delta, digits);
        let side = if a > b { "A" } else { "B" };
        let verdict = if diff == number(0., digits) {
            "Практически совпадают".into()
        } else if (key == "bass_db" && delta <= 1.) || (key == "bpm" && delta <= 2.) {
            format!("Близкие значения · Δ {diff}{unit}")
        } else if model && a * b > 0. {
            let both = match (key, a > 0.) {
                ("vocals", true) => "пению",
                ("vocals", false) => "инструменталу",
                (_, true) => "радости",
                (_, false) => "меланхолии",
            };
            let stronger = if a.abs() > b.abs() { "A" } else { "B" };
            format!("Оба ближе к {both}, сильнее в {stronger}")
        } else {
            format!("{direction} в {side} · Δ {diff}{unit}")
        };
        lines.push(CompareLine {
            title: title.into(), detail: detail.into(), verdict: verdict.into(),
            first: format!("{}{unit}", number(a, digits)).into(),
            second: format!("{}{unit}", number(b, digits)).into(),
        });
    }
    let mut note = if has_model {
        "Оценка модели — разница сходства с двумя описаниями трека, не вероятность.".to_string()
    } else { String::new() };
    if !missing.is_empty() {
        if !note.is_empty() { note.push(' '); }
        note.push_str(&format!("Нет данных для пары: {}.", missing.join(", ")));
    }
    (lines, note)
}

struct Clips {
    ticket: String,
    seconds: u32,
    expires: Instant,
    levels: String,
    ranges: [String; 2],
}

fn clips(body: &Value) -> Option<Clips> {
    let ticket = body["ticket"].as_str()?;
    if ticket.len() != 32 || !ticket.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_')) { return None; }
    let seconds = body["seconds"].as_u64().filter(|s| (4..=12).contains(s))? as u32;
    let ttl = body["ttl_s"].as_u64().filter(|s| (1..=180).contains(s))?;
    let [a, b] = pair(&body["lufs"])?;
    let level = body["target_lufs"].as_f64()?;
    if !(-100.0..=0.).contains(&level) || a.min(b) < level || a.max(b) > 12. { return None; }
    let range = |index: usize, lufs: f64| {
        let start = body["starts"][index].as_u64().filter(|n| *n <= 480 - u64::from(seconds))?;
        Some(format!("{}–{} · {} LUFS", queue::total_clock(start), queue::total_clock(start + u64::from(seconds)), number(lufs, 1)))
    };
    Some(Clips {
        ticket: ticket.into(), seconds, expires: Instant::now() + Duration::from_secs(ttl),
        ranges: [range(0, a)?, range(1, b)?],
        levels: format!("Выбраны близкие по тембру, атаке и динамике участки в пределах первых 8 минут. Громкость обоих выровнена до {} LUFS.", number(level, 1)),
    })
}

struct Playing {
    generation: u64,
    offset: f32,
    started: Instant,
}

impl Playing {
    // sample_position() is relative to this load, not the start of the original window.
    fn position(&self, relative: f32, seconds: f32) -> f32 {
        (self.offset + relative).min(seconds)
    }
}

struct State {
    ctx: Context,
    remote: Rc<remote_playback::State>,
    refs: Option<[String; 2]>,
    pending: bool,
    job: Option<JoinHandle<Result<Value, String>>>,
    recording: u64,
    clips: Option<Clips>,
    playing: Option<Playing>,
}

impl State {
    fn private(&self) -> bool {
        self.ctx.hub.private_mode.get() || self.ctx.hub.listening.borrow().private_attempt()
    }

    fn stop(&mut self, p: &Compare<'_>) {
        if let Some(playing) = self.playing.take() {
            let mut player = self.ctx.player.borrow_mut();
            if player.audition_generation() == playing.generation {
                if let Some(elapsed) = player.sample_position() {
                    p.set_elapsed(playing.position(elapsed, p.get_seconds() as f32));
                }
                player.stop_audition();
            }
        }
        p.set_playing(0);
    }

    fn clear(&mut self, p: &Compare<'_>) {
        self.stop(p);
        self.pending = false;
        self.clips = None;
        p.set_ready(false);
        p.set_busy(false);
        p.set_elapsed(0.);
        p.set_seconds(0);
        p.set_first_title(Default::default());
        p.set_second_title(Default::default());
        p.set_first_range(Default::default());
        p.set_second_range(Default::default());
        p.set_levels(Default::default());
        p.set_lines(ModelRc::default());
        p.set_note(Default::default());
        p.set_status(Default::default());
    }

    fn prepare(&mut self, p: &Compare<'_>, refs: [String; 2]) {
        self.clear(p);
        self.refs = None;
        p.set_selected(false);
        if refs[0] == refs[1] || !refs.iter().all(|r| supported(r)) {
            p.set_status("Выберите два разных трека из библиотеки или каталога Deezer.".into());
            return;
        }
        p.set_private_mode(self.private());
        p.set_selected(true);
        p.set_busy(true);
        p.set_status("Измеряем фрагменты и выравниваем громкость…".into());
        self.recording = self.ctx.hub.recording_revision.get();
        self.refs = Some(refs);
        self.pending = true;
    }

    fn response(&mut self, p: &Compare<'_>, body: &Value) -> Result<(), String> {
        let refs = self.refs.as_ref().ok_or(INVALID)?;
        if body["refs"][0] != refs[0] || body["refs"][1] != refs[1] { return Err(INVALID.into()); }
        let a = body["titles"][0].as_str().ok_or(INVALID)?;
        let b = body["titles"][1].as_str().ok_or(INVALID)?;
        let (lines, mut note) = evidence(body);
        if p.get_private_mode() { note.push_str(" В приватном режиме модель не запрашивается."); }
        p.set_first_title(a.into());
        p.set_second_title(b.into());
        p.set_lines(ModelRc::new(VecModel::from(lines)));
        p.set_note(note.into());
        let Some(clips) = clips(body) else {
            return Err(body["notice"].as_str().unwrap_or(INVALID).into());
        };
        p.set_first_range(clips.ranges[0].as_str().into());
        p.set_second_range(clips.ranges[1].as_str().into());
        p.set_levels(clips.levels.as_str().into());
        p.set_status(Default::default());
        p.set_seconds(clips.seconds as i32);
        p.set_ready(true);
        self.clips = Some(clips);
        Ok(())
    }

    fn switch(&mut self, p: &Compare<'_>, side: i32) -> Result<(), String> {
        let pause = p.get_playing() == side;
        self.stop(p);
        if pause { return Ok(()); }
        let clips = self.clips.as_ref().ok_or(EXPIRED)?;
        if Instant::now() >= clips.expires || self.recording != self.ctx.hub.recording_revision.get()
            || self.private() != p.get_private_mode() {
            return Err(EXPIRED.into());
        }
        if !self.remote.can_compare() || self.ctx.player.borrow().sample_position().is_some() { return Err(BUSY.into()); }
        let base = hub::hub_base(&self.ctx.config.server, &self.ctx.config.hub);
        let token = self.ctx.hub.hub.session_token();
        if base.is_empty() || token.is_empty() { return Err("Нет сеанса Хаба. Повторите сравнение.".into()); }
        let name = if side == 1 { "a" } else { "b" };
        let url = format!("{base}/api/compare/{}/{name}", clips.ticket);
        let seconds = clips.seconds as f32;
        let offset = if p.get_elapsed() + 0.001 >= seconds { 0. } else { p.get_elapsed() };
        let mut player = self.ctx.player.borrow_mut();
        player.audition_excerpt(&url, &token, offset, seconds - offset)?;
        self.playing = Some(Playing { generation: player.audition_generation(), offset, started: Instant::now() });
        p.set_playing(side);
        p.set_elapsed(offset);
        p.set_status(Default::default());
        Ok(())
    }

    fn action(&mut self, p: &Compare<'_>, cmd: &str) {
        match cmd {
            "A" | "B" => {
                if let Err(e) = self.switch(p, if cmd == "A" { 1 } else { 2 }) { p.set_status(e.into()); }
            }
            "reset" => {
                self.stop(p);
                p.set_elapsed(0.);
                p.set_status(Default::default());
            }
            "retry" => if let Some(refs) = self.refs.take() { self.prepare(p, refs); },
            "queue" => {
                let pair = {
                    let q = self.ctx.queue.borrow();
                    q.current().and_then(reference).zip(q.peek_next().and_then(reference))
                };
                if let Some((a, b)) = pair { self.prepare(p, [a, b]); }
                else { p.set_status("В очереди нужны текущий и следующий треки из библиотеки или каталога.".into()); }
            }
            _ => (),
        }
    }

    fn poll(&mut self, p: &Compare<'_>) {
        let Some(playing) = &self.playing else { return };
        if !self.remote.can_compare() || playing.started.elapsed() > Duration::from_secs(40) {
            self.stop(p);
            p.set_status("Воспроизведение прервано. Проверьте соединение или передачу сеанса.".into());
            return;
        }
        let seconds = p.get_seconds() as f32;
        let mut player = self.ctx.player.borrow_mut();
        let result = if player.audition_generation() == playing.generation {
            if let Some(elapsed) = player.sample_position() { p.set_elapsed(playing.position(elapsed, seconds)); }
            player.poll_audition()
        } else { Err("Воспроизведение переключено.".into()) };
        if matches!(result, Ok(true)) { return; }
        self.playing = None;
        p.set_playing(0);
        match result {
            Err(e) => p.set_status(e.into()),
            Ok(_) if p.get_elapsed() + 0.5 < seconds => p.set_status("Фрагмент прервался. Повторите сравнение.".into()),
            Ok(_) => p.set_elapsed(seconds),
        }
    }

    fn tick(&mut self, w: &StudioWindow) {
        let visible = w.get_page() == PAGE && w.window().is_visible();
        if !visible && self.refs.is_none() && self.job.is_none() { return; }
        let p = w.global::<Compare>();
        if !visible && self.playing.is_some() { self.stop(&p); }
        if self.refs.is_some() && (p.get_private_mode() != self.private() || (!visible && p.get_private_mode())
            || self.recording != self.ctx.hub.recording_revision.get()) {
            self.clear(&p);
            self.refs = None;
            p.set_selected(false);
            if visible { p.set_status("Режим или запись изменились. Выберите пару заново.".into()); }
        }
        if visible { p.set_private_mode(self.private()); }
        if self.job.as_ref().is_some_and(|job| job.is_finished()) {
            let result = self.job.take().unwrap().join();
            if !self.pending && p.get_busy() {
                p.set_busy(false);
                let response = result.unwrap_or_else(|_| Err(INVALID.into()));
                if let Err(e) = response.and_then(|body| self.response(&p, &body)) {
                    p.set_status(if e.contains("Method Not Allowed") || e == "Хаб: 405" {
                        "Для сравнения звучания обновите Хаб.".into()
                    } else { e.into() });
                }
            }
        }
        if !visible { return; }
        if self.pending && self.job.is_none() {
            let Some([a, b]) = &self.refs else { return };
            let body = json!({"first": a, "second": b, "private_mode": p.get_private_mode()});
            let client = self.ctx.hub.hub.clone();
            self.pending = false;
            self.job = Some(std::thread::spawn(move || client.send("POST", "/api/compare", Some(body))));
        }
        self.poll(&p);
        if self.playing.is_none() && self.clips.as_ref().is_some_and(|c| Instant::now() >= c.expires) {
            self.clips = None;
            p.set_ready(false);
            p.set_status(EXPIRED.into());
        }
    }
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow, explore: &ExploreWindow,
                   remote: Rc<remote_playback::State>) -> Timer {
    crate::similar_tracks::bind_compare(ctx, explore, window);
    let state = Rc::new(RefCell::new(State { ctx: ctx.clone(), remote, refs: None, job: None,
        pending: false, recording: 0, clips: None, playing: None }));
    let weak = window.as_weak();
    let request = state.clone();
    window.global::<Compare>().on_prepare(move |a, b| {
        if let Some(w) = weak.upgrade() {
            request.borrow_mut().prepare(&w.global::<Compare>(), [a.to_string(), b.to_string()]);
        }
    });
    let weak = window.as_weak();
    let actions = state.clone();
    window.global::<Compare>().on_action(move |cmd| {
        if let Some(w) = weak.upgrade() { actions.borrow_mut().action(&w.global::<Compare>(), cmd.as_str()); }
    });
    let timer = Timer::default();
    let weak = window.as_weak();
    timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
        if let Some(w) = weak.upgrade() { state.borrow_mut().tick(&w); }
    });
    timer
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_studio_shows_the_last_measurement_even_with_long_titles() {
        let (_player, advance) = crate::tests::offscreen_player();
        let window = StudioWindow::new().unwrap();
        window.set_page(PAGE);
        let p = window.global::<Compare>();
        p.set_first_title("Очень длинная концертная запись — оркестр, ансамбль и солисты".into());
        p.set_second_title("Второе исполнение — с длинным названием и приглашёнными артистами".into());
        p.set_selected(true);
        window.show().unwrap();
        window.window().set_size(slint::PhysicalSize::new(840, 640));
        let render = |mood: f64| {
            let (rows, _) = evidence(&json!({"bass_db": [-1., -2.], "bpm": [112, 111],
                "vocals": [-0.2, 0.1], "mood": [mood, 0.4]}));
            p.set_lines(ModelRc::new(VecModel::from(rows)));
            advance(20);
            window.window().take_snapshot().unwrap()
        };
        assert!(render(0.1).as_slice() != render(-0.2).as_slice());
    }

    #[test]
    fn incomplete_pairs_never_become_zero_or_average_and_signed_model_zero_is_valid() {
        let (rows, note) = evidence(&json!({"vocals": [0, -0.03], "mood": [null, 0.1],
            "bpm": [0, 92], "bass_db": [-3]}));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Вокал");
        assert_eq!(rows[0].first, "0,000");
        assert!(rows[0].verdict.contains("в A"));
        assert!(note.contains("Атмосфера") && note.contains("Ритм"));
    }

    #[test]
    fn successive_switches_share_one_clock_and_do_not_extend_the_clip() {
        let mut play = Playing { generation: 1, offset: 0., started: Instant::now() };
        play.offset = play.position(3.25, 12.);
        play.offset = play.position(1.5, 12.);
        assert_eq!(play.position(0., 12.), 4.75);
        assert_eq!(play.position(10., 12.), 12.);
    }

    #[test]
    fn clips_require_leveled_bounded_segments_and_cannot_redirect_the_session_cookie() {
        let mut body = json!({"ticket":"abcdef0123456789abcdef0123456789", "starts":[12, 6], "seconds":12,
            "ttl_s":180, "lufs":[-16.0, -9.0], "target_lufs":-16.0});
        let pair = clips(&body).unwrap();
        assert!(pair.ranges[0].contains("0:12–0:24"));
        body["target_lufs"] = json!(-12.);
        assert!(clips(&body).is_none());
        body["target_lufs"] = json!(-16.);
        body["ticket"] = json!("../../api/listen/stream?ref=dz:1");
        assert!(clips(&body).is_none());
    }
}
