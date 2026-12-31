//! Personal shelves and their actions for the large window.

mod personal;
mod pins;
pub(super) use personal::{apply, artist_art, bind, fetch_personal, request_art, Event, Personal};

use std::collections::HashSet;

use crate::hub::{self, HomeAlbum, HomeFeed, MixPhase, MixSnapshot, PlaylistLine, TasteArtist};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pane {
    Home,
    Library,
    Playlists,
    Liked,
    Mix,
    Taste,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub duration_s: u64,
    pub kind: &'static str,
    pub title: String,
    pub detail: String,
    pub key: String,
    pub cover_id: String,
    pub song_id: String,
    pub accent: bool,
}

/// Sections retain offsets into the flat action model, including preceding notes.
pub fn sections(rows: &[Row]) -> Vec<(&str, std::ops::Range<usize>)> {
    let mut groups = Vec::new();
    let mut heading = None;
    for (index, row) in rows.iter().enumerate() {
        if row.kind == "section" {
            if let Some((title, start)) = heading.take() {
                if start < index {
                    groups.push((title, start..index));
                }
            }
            heading = Some((row.title.as_str(), index + 1));
        } else if matches!(row.kind, "note" | "wave" | "mix") {
            if let Some((title, start)) = heading.take() {
                if start < index {
                    groups.push((title, start..index));
                }
            }
        }
    }
    if let Some((title, start)) = heading {
        if start < rows.len() {
            groups.push((title, start..rows.len()));
        }
    }
    groups
}

pub fn greeting(hour: u32, name: &str) -> String {
    let hello = if hour < 5 {
        "Доброй ночи"
    } else if hour < 12 {
        "Доброе утро"
    } else if hour < 18 {
        "Добрый день"
    } else {
        "Добрый вечер"
    };
    if name.is_empty() {
        hello.to_string()
    } else {
        format!("{hello}, {name}")
    }
}

pub fn local_hour() -> u32 {
    let stamp = unsafe { libc::time(std::ptr::null_mut()) };
    if stamp < 0 {
        return 12;
    }
    unsafe {
        let mut tm = std::mem::zeroed();
        #[cfg(unix)]
        {
            if libc::localtime_r(&stamp, &mut tm).is_null() {
                return 12;
            }
        }
        #[cfg(windows)]
        {
            if libc::localtime_s(&mut tm, &stamp) != 0 {
                return 12;
            }
        }
        tm.tm_hour.max(0) as u32
    }
}

pub fn wave_caption(busy: bool, personal: bool, playing: bool) -> &'static str {
    if busy {
        "Подбираем первые треки…"
    } else if personal && playing {
        "Играет — подстраивается под каждый пропуск и ♥"
    } else if personal {
        "На паузе — продолжим с того же места"
    } else {
        "Бесконечный поток под ваш вкус"
    }
}

pub(super) const NEWEST_TITLE: &str = "Новое в библиотеке";

pub(super) fn home_rows(wave_line: &str, mix: &MixSnapshot, feed: &HomeFeed, personal: &Personal, hour: u32) -> Vec<Row> {
    let mut rows = Vec::new();
    rows.push(Row {
        kind: "wave",
        title: "Моя волна".into(),
        detail: wave_line.into(),
        key: "wave".into(),
        ..Row::default()
    });
    let (title, detail) = mix_card(mix);
    rows.push(Row {
        kind: "mix",
        title,
        detail,
        key: "mix".into(),
        ..Row::default()
    });
    personal.append(&mut rows, mix, hour);
    push_albums(&mut rows, NEWEST_TITLE, &feed.newest);
    if !feed.radio.is_empty() {
        rows.push(section("Радиостанции"));
        for artist in &feed.radio {
            rows.push(Row {
                kind: "radio",
                title: artist.name.clone(),
                detail: String::new(),
                key: artist.id.clone(),
                cover_id: artist.cover_id.clone(),
                ..Row::default()
            });
        }
    }
    push_albums(&mut rows, "Недавно слушали", &feed.recent);
    push_albums(&mut rows, "Часто слушаете", &feed.frequent);
    push_albums(&mut rows, "Понравившиеся альбомы", &feed.starred);
    rows
}

pub fn playlist_rows(lists: &[PlaylistLine]) -> Vec<Row> {
    let mut rows = Vec::new();
    for list in lists {
        rows.push(Row {
            kind: "playlist",
            title: list.name.clone(),
            detail: songs_label(list.songs),
            key: list.id.clone(),
            cover_id: list.cover_id.clone(),
            duration_s: list.duration_s.into(),
            ..Row::default()
        });
    }
    rows
}

pub fn liked_rows(songs: &[hub::Playable], albums: &[HomeAlbum]) -> Vec<Row> {
    let mut rows = Vec::new();
    if !songs.is_empty() {
        let mut play = action("play", "Слушать всё");
        play.detail = songs_label(songs.len() as u32);
        // Don't present a partial sum as the length of the whole collection.
        play.duration_s = songs.iter().try_fold(0_u64, |total, song| {
            (song.duration_s > 0).then_some(total + u64::from(song.duration_s))
        }).unwrap_or_default();
        rows.push(play);
        for (index, song) in songs.iter().enumerate() {
            rows.push(track_row(index, song));
        }
    }
    push_albums(&mut rows, "Альбомы", albums);
    rows
}

pub fn mix_rows(mix: &MixSnapshot) -> Vec<Row> {
    let mut rows = Vec::new();
    match mix.phase {
        MixPhase::Ready => {
            if !mix.description.is_empty() {
                rows.push(note(&mix.description));
            }
            for (mode, title) in [
                ("normal", "Обычный"),
                ("favorites", "Любимое"),
                ("discover", "Незнакомое"),
                ("exact", "Точно в мой вкус"),
            ] {
                rows.push(Row {
                    kind: "mode",
                    title: title.into(),
                    detail: mode_hint(mode).into(),
                    key: mode.into(),
                    accent: mix.mode == mode,
                    ..Row::default()
                });
            }
            rows.push(note(&format!(
                "{} · Новый микс — каждый день в {}:00",
                songs_label(mix.total), mix.hour
            )));
            if mix.ready < mix.total {
                rows.push(note(&format!("Скачано {} из {}, остальные качаются", mix.ready, mix.total)));
            }
            if !mix.tracks.is_empty() {
                rows.push(action("play", "Слушать всё"));
            } else {
                rows.push(note("В миксе пока нет песен"));
            }
            if !mix.playlist_id.is_empty() {
                rows.push(action("open-mix-playlist", "Открыть плейлист «Микс дня»"));
            }
            if mix.building {
                rows.push(note("Собираем новый микс — пока можно слушать предыдущий"));
            }
            if mix.can_rebuild {
                if mix.building {
                    let mut row = action("rebuild", "Собирается…");
                    row.kind = "disabled";
                    row.accent = false;
                    rows.push(row);
                } else {
                    rows.push(action("rebuild", "Собрать заново"));
                }
            }
            for (index, song) in mix.tracks.iter().enumerate() {
                rows.push(track_row(index, song));
            }
        }
        MixPhase::Building => rows.push(note("Подбираем 50 песен по вашему вкусу — это займёт пару минут")),
        MixPhase::Onboarding => {
            rows.push(note("Выберите 3–5 исполнителей"));
            rows.push(action("taste", "Что вы слушаете?"));
        }
        MixPhase::Waiting => rows.push(note(&format!("«Микс дня» появится в {}:00", mix.hour))),
    }
    rows
}

pub fn taste_rows(artists: &[TasteArtist], picked: &HashSet<String>) -> Vec<Row> {
    let mut rows = vec![note("Выберите 3–5 исполнителей")];
    if (3..=5).contains(&picked.len()) {
        rows.push(action("save", "Собрать микс"));
    } else {
        rows.push(note(&format!("Выберите ещё {}", 3usize.saturating_sub(picked.len()))));
    }
    if artists.is_empty() {
        rows.push(note("Никого не нашли — попробуйте другое написание"));
        return rows;
    }
    for artist in artists {
        rows.push(Row {
            kind: "taste",
            title: artist.name.clone(),
            detail: String::new(),
            key: artist.reference.clone(),
            accent: picked.contains(&artist.reference),
            ..Row::default()
        });
    }
    rows
}

pub fn mix_card(mix: &MixSnapshot) -> (String, String) {
    match mix.phase {
        MixPhase::Ready => {
            let mut detail = mix.description.clone();
            let songs = songs_label(mix.total);
            if detail.is_empty() {
                detail = songs;
            } else {
                detail = format!("{detail} · {songs}");
            }
            if mix.ready < mix.total {
                detail = format!("{detail} · качается {}", mix.total - mix.ready);
            }
            if mix.building {
                detail.push_str(" · собирается новый микс");
            }
            (mix.title.clone(), detail)
        }
        MixPhase::Building => (
            "Собираем «Микс дня»".into(),
            "Подбираем 50 песен по вашему вкусу — это займёт пару минут".into(),
        ),
        MixPhase::Onboarding => (
            "Что вы слушаете?".into(),
            "Выберите 3–5 исполнителей — соберём для вас «Микс дня»".into(),
        ),
        MixPhase::Waiting => (
            "«Микс дня»".into(),
            format!("появится в {}:00", mix.hour),
        ),
    }
}

pub fn songs_label(count: u32) -> String {
    let word = match count % 100 {
        11..=14 => "песен",
        _ => match count % 10 {
            1 => "песня",
            2..=4 => "песни",
            _ => "песен",
        },
    };
    format!("{count} {word}")
}

fn mode_hint(mode: &str) -> &'static str {
    match mode {
        "favorites" => "В основном то, что вы любите: 80 % знакомого",
        "discover" => "Почти всё новое: 90 % песен, которых вы не слышали",
        "exact" => "Только незнакомые песни, близкие к понравившимся",
        _ => "40 % знакомого и 60 % нового",
    }
}

fn album_detail(album: &HomeAlbum) -> String {
    match (album.artist.as_str(), album.year) {
        ("", None) => String::new(),
        ("", Some(year)) => year.to_string(),
        (artist, None) => artist.to_string(),
        (artist, Some(year)) => format!("{artist} · {year}"),
    }
}

fn push_albums(rows: &mut Vec<Row>, title: &str, albums: &[HomeAlbum]) {
    if albums.is_empty() {
        return;
    }
    rows.push(section(title));
    for album in albums {
        rows.push(Row {
            kind: "album",
            title: album.title.clone(),
            detail: album_detail(album),
            key: album.id.clone(),
            cover_id: album.cover_id.clone(),
            duration_s: album.duration_s.into(),
            accent: album.starred,
            ..Row::default()
        });
    }
}

fn track_row(index: usize, song: &hub::Playable) -> Row {
    let detail = if song.album.is_empty() {
        song.artist.clone()
    } else if song.artist.is_empty() {
        song.album.clone()
    } else {
        format!("{} · {}", song.artist, song.album)
    };
    Row {
        kind: if song.can_play() { "track" } else { "disabled" },
        title: song.title.clone(),
        detail,
        key: index.to_string(),
        song_id: song.nd_song_id.clone(),
        duration_s: song.duration_s.into(),
        ..Row::default()
    }
}

fn section(title: &str) -> Row {
    Row {
        kind: "section",
        title: title.into(),
        detail: String::new(),
        key: String::new(),
        ..Row::default()
    }
}

fn note(text: &str) -> Row {
    Row {
        kind: "note",
        title: text.into(),
        detail: String::new(),
        key: String::new(),
        ..Row::default()
    }
}

fn action(key: &str, title: &str) -> Row {
    Row {
        kind: "action",
        title: title.into(),
        detail: String::new(),
        key: key.into(),
        accent: true,
        ..Row::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn section_sources_survive_notes_and_repeated_albums() {
        let mut feed = HomeFeed::default();
        feed.radio.push(hub::HomeArtist {
            id: "radio".into(), name: "Радио".into(), cover_id: String::new(),
        });
        feed.recent.push(album("same", "Недавний"));
        feed.frequent.push(album("same", "Частый"));
        let mut rows = home_rows("", &MixSnapshot::default(), &feed, &Personal::default(), 9);
        rows.insert(0, note("Ошибка обновления"));
        let groups = sections(&rows);
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].0, "Радиостанции");
        assert_eq!(groups[1].0, "Недавно слушали");
        assert_eq!(groups[2].0, "Часто слушаете");
        let sources: Vec<_> = groups.iter().flat_map(|(_, range)| range.clone()).collect();
        assert_eq!(rows[sources[0]].key, "radio");
        assert_eq!(rows[sources[1]].cover_id, "al-same");
        assert_eq!(rows[sources[2]].key, "same");
    }

    fn album(id: &str, title: &str) -> HomeAlbum {
        HomeAlbum {
            id: id.into(),
            cover_id: format!("al-{id}"),
            duration_s: 0,
            title: title.into(),
            artist: "V".into(),
            year: Some(2020),
            starred: false,
        }
    }

    #[test]
    fn liked_durations_follow_the_recording_and_never_sum_an_incomplete_list() {
        let page = hub::parse_liked(&serde_json::json!({
            "songs": [{"ref":"nd:a","title":"A","duration_s":201}, {"ref":"dz:9","title":"B","duration_s":null}],
            "albums": [{"id":"album","title":"Live","duration_s":3723}]
        }));
        let rows = liked_rows(&page.songs, &page.albums);
        assert_eq!((rows[0].duration_s, rows[1].duration_s, rows[2].duration_s), (0, 201, 0));
        assert_eq!(rows[1].song_id, "a");
        assert_eq!(rows[2].key, "1");
        assert_eq!(rows.last().unwrap().duration_s, 3723);
        assert_eq!(liked_rows(&page.songs[..1], &[])[0].duration_s, 201);
    }

    #[test]
    fn playlist_art_time_and_count_belong_to_the_selected_playlist() {
        let lists = hub::parse_playlists(&serde_json::json!([
            {"id":"one","name":"Утро","song_count":21,"duration_s":3710,"cover_art":"pl-one"},
            {"id":"empty","name":"Утро","song_count":0,"duration_s":-1}
        ]));
        let rows = playlist_rows(&lists);
        assert_eq!(rows[0].detail, "21 песня");
        assert_eq!(rows[0].cover_id, "pl-one");
        assert_eq!(crate::queue::total_clock(rows[0].duration_s), "1:01:50");
        assert_eq!(rows[1].key, "empty");
        assert_eq!(rows[1].duration_s, 0);
        assert!(rows[1].cover_id.is_empty());
    }

    #[test]
    fn greeting_follows_the_hour() {
        assert_eq!(greeting(4, "lex"), "Доброй ночи, lex");
        assert_eq!(greeting(11, "lex"), "Доброе утро, lex");
        assert_eq!(greeting(17, ""), "Добрый день");
        assert_eq!(greeting(18, "lex"), "Добрый вечер, lex");
    }


    #[test]
    fn a_ready_mix_counts_songs_still_downloading() {
        let mix = MixSnapshot {
            phase: MixPhase::Ready,
            title: "Четверг".into(),
            description: "Тихий".into(),
            total: 50,
            ready: 40,
            mode: "discover".into(),
            ..MixSnapshot::default()
        };
        let (title, detail) = mix_card(&mix);
        assert_eq!(title, "Четверг");
        assert_eq!(detail, "Тихий · 50 песен · качается 10");
        let rows = mix_rows(&mix);
        assert!(rows.iter().any(|row| row.kind == "mode" && row.key == "discover" && row.accent));
        assert!(!rows.iter().any(|row| row.key == "play"));
        assert_eq!(songs_label(1), "1 песня");
        assert_eq!(songs_label(2), "2 песни");
        assert_eq!(songs_label(5), "5 песен");
        assert_eq!(songs_label(11), "11 песен");
    }

    #[test]
    fn exact_setting_does_not_relabel_the_previous_mix_as_unheard() {
        let mix = MixSnapshot {
            phase: MixPhase::Ready,
            mode: "exact".into(),
            mix_mode: "favorites".into(),
            title: "Мой вечер".into(),
            description: "Любимое".into(),
            ..MixSnapshot::default()
        };
        let rows = mix_rows(&mix);
        let active = rows.iter().find(|r| r.kind == "mode" && r.accent).unwrap();
        assert_eq!(active.key, "exact");
        assert!(active.detail.contains("Только незнакомые"));
        assert!(mix_card(&mix).1.starts_with("Любимое"));
    }

    #[test]
    fn rebuilding_keeps_previous_tracks_playable_and_disables_only_rebuild() {
        let mix = MixSnapshot {
            phase: MixPhase::Ready,
            building: true,
            can_rebuild: true,
            mode: "favorites".into(),
            mix_mode: "normal".into(),
            playlist_id: "daily".into(),
            tracks: vec![hub::Playable {
                nd_song_id: String::new(), reference: "dz:44".into(),
                title: "Pending download".into(), artist: "Artist".into(),
                album: String::new(), duration_s: 120,
            }],
            ..MixSnapshot::default()
        };
        let rows = mix_rows(&mix);
        assert!(rows.iter().any(|row| row.kind == "mode" && row.key == "favorites" && row.accent));
        assert!(rows.iter().any(|row| row.kind == "action" && row.key == "play"));
        assert!(rows.iter().any(|row| row.kind == "action" && row.key == "open-mix-playlist"));
        assert!(rows.iter().any(|row| row.kind == "disabled" && row.key == "rebuild"));
        assert!(rows.iter().any(|row| row.kind == "track" && row.key == "0"));
        assert!(mix_card(&mix).1.contains("собирается новый"));
        let ordinary = MixSnapshot { can_rebuild: false, building: false, ..mix };
        assert!(!mix_rows(&ordinary).iter().any(|row| row.key == "rebuild"));
    }

    #[test]
    fn onboarding_has_a_real_action_and_taste_keeps_selected_marks() {
        let mix = MixSnapshot { phase: MixPhase::Onboarding, ..MixSnapshot::default() };
        assert!(mix_rows(&mix).iter().any(|row| row.kind == "action" && row.key == "taste"));
        let artists = vec![TasteArtist { reference: "dz:1".into(), name: "One".into() }];
        let picked = HashSet::from(["dz:1".into(), "dz:2".into(), "dz:3".into()]);
        let rows = taste_rows(&artists, &picked);
        assert!(rows.iter().any(|row| row.key == "save" && row.kind == "action"));
        assert!(rows.iter().any(|row| row.key == "dz:1" && row.accent));
    }
}
