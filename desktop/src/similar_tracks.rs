//! Browsing only fetches metadata. Playback, insertion and wave launch require explicit actions.
use std::rc::Rc;

use serde_json::Value;
use slint::{ComponentHandle, ModelRc, VecModel};

use crate::{context_actions, feature_context::Context, hub, queue, DiscoveryMode, ExploreWindow, SimilarBrowser, SimilarRow};

const MISSING_ID: &str = "У трека нет идентификатора в каталоге или библиотеке";

pub(crate) struct State {
    ctx: Context,
    window: slint::Weak<ExploreWindow>,
}

pub(crate) fn bind(ctx: &Context, window: &ExploreWindow) -> Rc<State> {
    let state = Rc::new(State { ctx: ctx.clone(), window: window.as_weak() });
    let weak = Rc::downgrade(&state);
    window.global::<SimilarBrowser>().on_browse(move |mode| {
        if let Some(state) = weak.upgrade() { state.browse(mode); }
    });
    let weak = Rc::downgrade(&state);
    window.global::<SimilarBrowser>().on_choose(move |row, play_now| {
        let Some(state) = weak.upgrade() else { return };
        let Some(window) = state.window.upgrade() else { return };
        let item = row_item(&row);
        context_actions::place_next(&state.ctx, item, play_now);
        window.global::<SimilarBrowser>().set_action_note(if play_now {
            Default::default()
        } else {
            format!("Следующим: {}", row.title).into()
        });
    });
    let weak = Rc::downgrade(&state);
    window.global::<SimilarBrowser>().on_start_wave(move || {
        let Some(state) = weak.upgrade() else { return };
        let Some(window) = state.window.upgrade() else { return };
        let reference = window.global::<SimilarBrowser>().get_seed_ref();
        if !reference.is_empty() && state.launch(reference.to_string()) { let _ = window.hide(); }
    });
    state
}

pub(crate) fn bind_compare(ctx: &Context, window: &ExploreWindow, studio: &crate::StudioWindow) {
    let source = window.as_weak();
    let target = studio.as_weak();
    let ctx = ctx.clone();
    window.global::<SimilarBrowser>().on_compare(move |row| {
        let (Some(window), Some(studio)) = (source.upgrade(), target.upgrade()) else { return };
        let panel = window.global::<SimilarBrowser>();
        let Some(second) = track_ref(row_item(&row)) else { return };
        let first = panel.get_seed_ref();
        if !crate::compare::supported(&first) || !crate::compare::supported(&second) {
            panel.set_action_note("Для сравнения нужны записи библиотеки или каталога Deezer".into());
            return;
        }
        let _ = window.hide();
        crate::compare::open(&ctx, &studio, &first, &second);
    });
}

fn row_item(row: &SimilarRow) -> queue::Item {
    queue::Item { id: row.song_id.to_string(), listen_ref: row.track_ref.to_string(),
        title: row.title.to_string(), artist: row.artist.to_string(), album: row.album.to_string(),
        duration_s: row.seconds.max(0) as u32, path: String::new(), meta: String::new() }
}

/// The audition deck has no queue entry and never resumes the foreground deck on its own.
pub(crate) fn bind_sample(ctx: &Context, window: &ExploreWindow, tools: &crate::ToolsWindow,
                          remote: Rc<crate::remote_playback::State>) -> slint::Timer {
    use std::cell::Cell;
    use std::time::{Duration, Instant};
    let timer = slint::Timer::default();
    let playing = Rc::new(Cell::new(None));
    let active = playing.clone();
    let weak = window.as_weak();
    let state = ctx.clone();
    let session = remote.clone();
    window.global::<SimilarBrowser>().on_sample(move |row| {
        let Some(w) = weak.upgrade() else { return };
        let panel = w.global::<SimilarBrowser>();
        let item = row_item(&row);
        let Some((mut url, cookie)) = crate::item_target(&item, &state.config, &state.hub, false) else {
            panel.set_action_note("Поток недоступен".into()); return;
        };
        let Some(id) = track_ref(item) else { return };
        let mut player = state.player.borrow_mut();
        let same = panel.get_sample_id().as_str() == id;
        if let Some((_, _, generation)) = active.take() {
            let owned = generation == player.audition_generation();
            if owned { player.stop_audition(); }
            panel.set_sample_id(Default::default());
            panel.set_action_note(Default::default());
            if same && owned { return; }
        }
        if !session.can_compare() || player.sample_position().is_some() {
            panel.set_action_note("Дождитесь завершения передачи или сравнения".into());
            return;
        }
        if !cookie.is_empty() { url.push_str("&sample=1"); }
        match player.audition(&url, &cookie) {
            Ok(()) => {
                active.set(Some((panel.get_request_id(), Instant::now(), player.audition_generation())));
                panel.set_sample_id(id.into());
                panel.set_action_note(format!("Фрагмент · {}", row.title).into());
            }
            Err(error) => panel.set_action_note(error.into()),
        }
    });
    let weak = window.as_weak();
    let tools = tools.as_weak();
    let player = ctx.player.clone();
    timer.start(slint::TimerMode::Repeated, Duration::from_millis(100), move || {
        let Some((request, since, generation)) = playing.get() else { return };
        let Some(w) = weak.upgrade() else { return };
        let panel = w.global::<SimilarBrowser>();
        let other = tools.upgrade().is_some_and(|t| !t.get_recording_audition().is_empty()
            || t.global::<crate::SoundProfiles>().get_playing() != 0);
        let mut player = player.borrow_mut();
        let mut error = None;
        if !other && player.audition_generation() == generation {
            if w.window().is_visible() && w.get_similar() && panel.get_request_id() == request
                && remote.can_compare() && since.elapsed() < Duration::from_secs(60) {
                match player.poll_audition() {
                    Ok(true) => return,
                    Err(e) => error = Some(e),
                    Ok(false) => (),
                }
            } else { player.stop_audition(); }
        }
        playing.set(None);
        panel.set_sample_id(Default::default());
        if panel.get_request_id() == request && panel.get_action_note().starts_with("Фрагмент ·") {
            panel.set_action_note(error.unwrap_or_default().into());
        }
    });
    timer
}

impl State {
    pub(crate) fn open(&self, item: queue::Item) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<SimilarBrowser>();
        panel.set_seed_title(match (item.artist.as_str(), item.title.as_str()) {
            ("", title) => title.into(),
            (artist, "") => artist.into(),
            (artist, title) => format!("{artist} — {title}").into(),
        });
        panel.set_seed_ref(track_ref(item).unwrap_or_default().into());
        self.browse(DiscoveryMode::Track);
    }

    pub(crate) fn open_liked(&self, exact: bool) {
        self.browse(if exact { DiscoveryMode::Exact } else { DiscoveryMode::Normal });
    }

    fn browse(&self, mode: DiscoveryMode) {
        let Some(window) = self.window.upgrade() else { return };
        let panel = window.global::<SimilarBrowser>();
        // A switch, a manual refresh and a newly saved like all supersede the previous request.
        let request = panel.get_request_id().wrapping_add(1);
        panel.set_request_id(request);
        panel.set_mode(mode);
        panel.set_rows(ModelRc::default());
        panel.set_action_note(Default::default());
        if mode != DiscoveryMode::Track {
            panel.set_seed_title(Default::default());
            panel.set_seed_ref(Default::default());
        }
        let Some(path) = request_path(mode, &panel.get_seed_ref()) else {
            panel.set_loading(false);
            panel.set_failed(true);
            panel.set_status(MISSING_ID.into());
            return;
        };
        panel.set_failed(false);
        panel.set_loading(true);
        panel.set_status(if mode == DiscoveryMode::Track {
            "Ищем похожие треки…"
        } else {
            "Подбираем треки по вашим лайкам…"
        }.into());
        let client = self.ctx.hub.hub.clone();
        let weak = self.window.clone();
        std::thread::spawn(move || {
            let result = client.send("GET", &path, None).and_then(|value| match value {
                Value::Array(rows) => Ok(rows),
                _ => Err("Хаб: неверный список рекомендаций".to_string()),
            });
            let _ = weak.upgrade_in_event_loop(move |window| {
                let panel = window.global::<SimilarBrowser>();
                if panel.get_request_id() != request || !window.get_similar() { return; }
                panel.set_loading(false);
                match result {
                    Ok(tracks) => {
                        let rows: Vec<_> = tracks.iter().filter_map(similar_row).collect();
                        if rows.is_empty() {
                            panel.set_status(match mode {
                                DiscoveryMode::Track => "Похожих треков пока нет. Попробуйте другой трек.",
                                DiscoveryMode::Normal => "Пока нечего предложить. Поставьте лайк любимым трекам и обновите подборку.",
                                DiscoveryMode::Exact => "Пока нет незнакомых треков, близких к понравившимся. Попробуйте первую подборку.",
                            }.into());
                        } else {
                            panel.set_status(Default::default());
                            panel.set_rows(ModelRc::new(VecModel::from(rows)));
                        }
                    }
                    Err(message) => {
                        panel.set_failed(true);
                        panel.set_status(request_error(mode, message).into());
                    }
                }
            });
        });
    }

    pub(crate) fn start_wave(&self, item: queue::Item) {
        if let Some(reference) = track_ref(item) { self.launch(reference); }
        else if let Some(ui) = self.ctx.ui.upgrade() { ui.set_queue_error(MISSING_ID.into()); }
    }

    fn launch(&self, reference: String) -> bool {
        let Some(ui) = self.ctx.ui.upgrade() else { return false };
        if self.ctx.hub.wave_busy.get() {
            if let Some(window) = self.window.upgrade() {
                window.global::<SimilarBrowser>().set_action_note("Подготовка волны уже идёт".into());
            }
            return false;
        }
        crate::remember_note(&ui, &self.ctx.player.borrow(), &self.ctx.hub, "", "Готовим волну по треку…");
        crate::begin_wave(&ui, &self.ctx.hub, Some(hub::WaveSeed::Track(reference)), "track_menu");
        true
    }
}

fn track_ref(item: queue::Item) -> Option<String> {
    if !item.listen_ref.is_empty() { Some(item.listen_ref) }
    else if !item.id.is_empty() { Some(format!("nd:{}", item.id)) }
    else { None }
}

fn request_path(mode: DiscoveryMode, reference: &str) -> Option<String> {
    match mode {
        DiscoveryMode::Track => (!reference.is_empty()).then(|| similar_path(reference)),
        DiscoveryMode::Normal => Some("/api/wave/liked?mode=normal".into()),
        DiscoveryMode::Exact => Some("/api/wave/liked?mode=exact".into()),
    }
}

fn request_error(mode: DiscoveryMode, message: String) -> String {
    if mode != DiscoveryMode::Track && matches!(message.as_str(), "Хаб: 404" | "Хаб: Not Found" | "Хаб: 405" | "Хаб: Method Not Allowed") {
        "Подборки по лайкам недоступны. Обновите Хаб и попробуйте снова.".into()
    } else {
        message
    }
}

fn joined_labels(value: &Value, separator: &str) -> String {
    let mut labels = String::new();
    for label in value.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::trim) {
        if label.is_empty() { continue; }
        if !labels.is_empty() { labels.push_str(separator); }
        labels.push_str(label);
    }
    labels
}

fn similar_row(value: &Value) -> Option<SimilarRow> {
    let song = hub::playable(value)?;
    let evidence = &value["similarity"];
    // Sound is a signed cosine, not confidence. Missing data is not a zero score.
    let sound = evidence["sound"].as_f64().filter(|n| (-1.0..=1.0).contains(n))
        .map(|n| format!("{n:.2}").replace('.', ",")).unwrap_or_default();
    let bpm = |key: &str| evidence[key].as_u64().filter(|&n| n > 0);
    let tempo = match (bpm("seed_tempo_bpm"), bpm("tempo_bpm")) {
        (Some(seed), Some(track)) => format!("{seed} → {track} BPM"),
        (None, Some(track)) => format!("{track} BPM"),
        (Some(seed), None) => format!("исходный: {seed} BPM"),
        (None, None) => String::new(),
    };
    let familiarity = if evidence["liked"] == true {
        "В понравившихся"
    } else {
        match evidence["familiar"].as_bool() {
            Some(true) => "Знакомый трек",
            Some(false) => "Новое для вас",
            None => "",
        }
    };
    Some(SimilarRow {
        title: song.title.into(), artist: song.artist.into(), album: song.album.into(),
        song_id: song.nd_song_id.into(), track_ref: song.reference.into(),
        seconds: i32::try_from(song.duration_s).unwrap_or(i32::MAX),
        duration: if song.duration_s == 0 { "—".into() } else { queue::total_clock(song.duration_s.into()).into() },
        sound: sound.into(), tempo: tempo.into(), familiarity: familiarity.into(),
        explanation: joined_labels(&value["explanation"], " · ").into(),
        inspiration: value["inspiration"].as_str().unwrap_or_default().trim().into(),
        sources: joined_labels(&evidence["sources"], ", ").into(),
    })
}

fn similar_path(reference: &str) -> String {
    let query = url::form_urlencoded::Serializer::new(String::new()).append_pair("ref", reference).finish();
    format!("/api/wave/similar?{query}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_hub_rows_remain_playable_without_claims_about_unmeasured_audio_or_history() {
        let row = similar_row(&serde_json::json!({"ref": "nd:a", "title": "Запись"})).unwrap();
        assert_eq!(row.song_id, "a");
        assert_eq!(row.duration, "—");
        assert!(row.sound.is_empty() && row.tempo.is_empty() && row.familiarity.is_empty());
        assert!(row.explanation.is_empty() && row.sources.is_empty() && row.inspiration.is_empty());
        assert!(similar_row(&serde_json::json!({"title": "Без ссылки"})).is_none());
    }

    #[test]
    fn signed_audio_and_tempo_compare_against_the_actual_inspiration() {
        let mut data = serde_json::json!({
            "ref": "dz:5", "title": "Море", "artists": ["Север", "Юг"], "duration_s": 3740,
            "explanation": [" Близкий темп ", "", "Два источника"], "inspiration": "Север — Берег",
            "similarity": {"sound": -0.24, "tempo_bpm": 122, "seed_tempo_bpm": 120,
                           "sources": ["Last.fm", null, "Deezer"], "familiar": false}
        });
        let row = similar_row(&data).unwrap();
        assert_eq!(row.artist, "Север, Юг");
        assert_eq!(row.duration, "1:02:20");
        assert_eq!(row.explanation, "Близкий темп · Два источника");
        assert_eq!(row.sources, "Last.fm, Deezer");
        assert_eq!(row.inspiration, "Север — Берег");
        assert_eq!(row.sound, "-0,24");
        assert_eq!(row.tempo, "120 → 122 BPM");
        data["similarity"] = serde_json::json!({"sound": 0, "tempo_bpm": 122, "liked": true, "familiar": true});
        let partial = similar_row(&data).unwrap();
        assert_eq!(partial.sound, "0,00");
        assert_eq!(partial.tempo, "122 BPM");
        assert_eq!(partial.familiarity, "В понравившихся");
        data["similarity"] = serde_json::json!({"sound": 92, "tempo_bpm": 0});
        let invalid = similar_row(&data).unwrap();
        assert!(invalid.sound.is_empty() && invalid.tempo.is_empty());
    }

    #[test]
    fn compact_panel_keeps_each_clue_visible_even_with_long_credits() {
        let (_player, advance) = crate::tests::offscreen_player();
        let window = ExploreWindow::new().unwrap();
        window.set_similar(true);
        let browser = window.global::<SimilarBrowser>();
        browser.set_seed_title("Север — Берег".into());
        browser.set_seed_ref("nd:seed".into());
        window.show().unwrap();
        window.window().set_size(slint::PhysicalSize::new(480, 420));
        let render = |row| {
            browser.set_rows(ModelRc::new(VecModel::from(vec![row])));
            advance(20);
            window.window().take_snapshot().unwrap()
        };
        let row = similar_row(&serde_json::json!({
            "ref": "nd:track", "title": "Вернуться домой — концертная версия с оркестром",
            "artists": ["Юг", "Гости", "Симфонический оркестр"], "duration_s": 237,
            "explanation": ["Два источника рекомендуют этот трек"], "inspiration": "Север — Берег",
            "similarity": {"sound": 0.86, "tempo_bpm": 122, "seed_tempo_bpm": 120,
                           "sources": ["Last.fm", "Deezer"], "familiar": true}
        })).unwrap();
        let frame = render(row.clone());
        for alternate in [
            SimilarRow { sound: "0,13".into(), ..row.clone() },
            SimilarRow { tempo: "120 → 101 BPM".into(), ..row.clone() },
            SimilarRow { inspiration: "Восток — Рассвет".into(), ..row.clone() },
            SimilarRow { sources: "Last.fm, Яндекс Музыка".into(), ..row.clone() },
            SimilarRow { explanation: "Похожий темп".into(), ..row },
        ] {
            let changed = render(alternate);
            assert!(frame.as_slice() != changed.as_slice(), "a recommendation clue was hidden at minimum width");
        }
    }

    #[test]
    fn liked_requests_ignore_previous_seeds_and_only_missing_collections_suggest_upgrading() {
        assert_eq!(request_path(DiscoveryMode::Normal, "nd:1").as_deref(), Some("/api/wave/liked?mode=normal"));
        assert_eq!(request_path(DiscoveryMode::Exact, "nd:1").as_deref(), Some("/api/wave/liked?mode=exact"));
        assert_eq!(request_path(DiscoveryMode::Track, ""), None);
        assert!(request_error(DiscoveryMode::Exact, "Хаб: Not Found".into()).contains("Обновите Хаб"));
        assert_eq!(request_error(DiscoveryMode::Track, "Хаб: 404".into()), "Хаб: 404");
        assert_eq!(request_error(DiscoveryMode::Normal, "Хаб: нет связи".into()), "Хаб: нет связи");
    }

    #[test]
    fn similar_requests_use_the_selected_recording_not_a_title_or_a_personal_wave() {
        let mut item = queue::Item::file("/music/Song.mp3", "Song");
        assert_eq!(track_ref(item.clone()), None);
        item.listen_ref = "file:hitmoz:a+b&c".into();
        assert_eq!(similar_path(&track_ref(item.clone()).unwrap()), "/api/wave/similar?ref=file%3Ahitmoz%3Aa%2Bb%26c");
        item.id = "library-song".into();
        assert_eq!(track_ref(item.clone()).as_deref(), Some("file:hitmoz:a+b&c"));
        item.listen_ref.clear();
        assert_eq!(track_ref(item).as_deref(), Some("nd:library-song"));
    }
}
