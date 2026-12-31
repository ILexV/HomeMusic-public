//! Hub session for likes, dislikes, catalog search, and downloads.
//! The Navidrome password is sent only to `/api/auth/login` and is never put in an error.

use std::collections::HashSet;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde_json::Value;

const CLIENT: &str = "desktop";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Marks {
    pub songs: HashSet<String>,
    pub albums: HashSet<String>,
    pub refs: HashSet<String>,
    pub disliked: Vec<DislikedTrack>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DislikedTrack {
    pub id: String,
    pub reference: String,
}

impl DislikedTrack {
    fn from_row(row: &Value) -> Option<Self> {
        let id = text(row, "nd_song_id");
        let reference = text(row, "ref");
        (!id.is_empty() || !reference.is_empty()).then_some(Self { id, reference })
    }

    pub fn matches(&self, id: &str, reference: &str) -> bool {
        (!id.is_empty() && self.id == id) || (!reference.is_empty() && self.reference == reference)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitKind {
    Track,
    Album,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Availability {
    Unknown, Checking, Library, Full, Preview, CheckFailed,
}

impl Availability {
    pub fn label(self) -> &'static str {
        match self {
            Self::Unknown => "Источник не определён",
            Self::Checking => "Проверяем источник…",
            Self::Library => "В библиотеке",
            Self::Full => "Полная запись",
            Self::Preview => "Только превью · до 30 с",
            Self::CheckFailed => "Не удалось проверить источник",
        }
    }

    pub fn can_check(self) -> bool {
        matches!(self, Self::Unknown | Self::CheckFailed)
    }

    fn from_listen(body: &Value) -> Self {
        match body["kind"].as_str() {
            Some("library") => Self::Library,
            Some("full") => Self::Full,
            Some("preview") => Self::Preview,
            _ => Self::Unknown,
        }
    }
}

pub(super) const WAVE_GENRES: [(&str, &str); 6] = [
    ("classical", "Классика"), ("pop", "Поп"), ("rock", "Рок"),
    ("jazz", "Джаз"), ("electronic", "Электроника"), ("hiphop", "Хип-хоп"),
];

pub(super) enum WaveSeed {
    Track(String),  // stable catalog, provider-file, or nd:<song> ref
    Artist(String), // Navidrome artist id
    Genre(&'static str),
    GenreMix { first: &'static str, second: &'static str, first_percent: u8 },
}

impl WaveSeed {
    pub(super) fn from_genre_picker(first: i32, second: i32, first_percent: i32) -> Option<Self> {
        let &(first, _) = WAVE_GENRES.get(usize::try_from(first).ok()?)?;
        if second == -1 {
            return Some(Self::Genre(first));
        }
        let &(second, _) = WAVE_GENRES.get(usize::try_from(second).ok()?)?;
        if first == second || !(1..=99).contains(&first_percent) {
            return None;
        }
        Some(Self::GenreMix { first, second, first_percent: first_percent as u8 })
    }

    fn json(&self) -> Value {
        match self {
            Self::Track(reference) => serde_json::json!({ "ref": reference }),
            Self::Artist(id) => serde_json::json!({ "nd_artist_id": id }),
            Self::Genre(slug) => serde_json::json!({ "genre": slug }),
            Self::GenreMix { first, second, first_percent } => serde_json::json!({
                "genre": first, "second_genre": second, "first_percent": first_percent,
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogHit {
    pub kind: HitKind,
    pub reference: String,
    pub nd_song_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub detail: String,
    pub duration_s: u32,
    pub owned: bool,
    pub availability: Availability,
    pub downloading: bool,
}

impl CatalogHit {
    pub fn action(&self) -> &'static str {
        match self.kind {
            HitKind::Album if self.owned => "открыть",
            HitKind::Album if self.downloading => "качается",
            HitKind::Album => "скачать",
            HitKind::Track if self.owned => "играть",
            HitKind::Track => "слушать",
        }
    }
}

pub struct Hub {
    base: String,
    user: String,
    password: String,
    cookie: Mutex<String>,
    is_admin: AtomicBool,
}

impl Hub {
    pub fn from_config(config: &crate::navidrome::ServerConfig) -> Self {
        Self {
            base: hub_base(&config.server, &config.hub),
            user: config.user.clone(),
            password: config.password.clone(),
            cookie: Mutex::new(String::new()),
            is_admin: AtomicBool::new(false),
        }
    }

    pub(crate) fn load_stars(&self) -> Result<Marks, String> {
        let starred = self.send("GET", "/api/starred", None)?;
        if !starred["song_ids"].is_array() || !starred["album_ids"].is_array() {
            return Err("Хаб не вернул список лайков".into());
        }
        let mut marks = parse_starred(&starred);
        // Once a catalog favorite is mirrored into Navidrome its ref disappears
        // from `refs`. Keep the heart on catalog-only queue rows as well.
        for row in starred["subjects"].as_array().into_iter().flatten() {
            if row["target_type"] == "track" && row["liked"] == true {
                if let Some(reference) = row["ref"].as_str().filter(|s| !s.is_empty()) {
                    marks.refs.insert(reference.into());
                }
            }
        }
        Ok(marks)
    }

    pub fn load_marks(&self) -> Result<Marks, String> {
        let mut marks = self.load_stars()?;
        if let Ok(dislikes) = self.send("GET", "/api/dislikes", None) {
            marks.disliked = parse_dislikes(&dislikes);
        }
        Ok(marks)
    }

    pub(crate) fn send_star(&self, mut body: Value, event: &str, ts: &str) -> Result<(), String> {
        body["event_id"] = event.into();
        body["ts"] = ts.into();
        let reply = self.send("POST", "/api/star", Some(body))?;
        if reply["ok"] != true { return Err("Хаб не подтвердил изменение лайка".into()); }
        Ok(())
    }

    pub fn star_song(&self, id: &str, unstar: bool, event: &str, ts: &str) -> Result<(), String> {
        self.send_star(star_body(&[id], &[], unstar), event, ts)
    }

    pub fn star_reference(&self, reference: &str, unstar: bool, event: &str, ts: &str) -> Result<String, String> {
        if unstar {
            self.send_star(serde_json::json!({
                "refs": [reference],
                "unstar": true,
                "client": CLIENT,
            }), event, ts)?;
            Ok("Лайк снят".into())
        } else {
            let body = self.send("POST", "/api/downloads", Some(serde_json::json!({
                "track_refs": [reference], "star": true, "favorite_event_id": event,
                "favorite_ts": ts, "favorite_client": CLIENT,
            })))?;
            if body["batch_id"].as_u64().is_none() { return Err("Хаб не подтвердил лайк".into()); }
            Ok(format!("Лайк сохранён. {}", download_summary(&body)))
        }
    }

    pub fn star_album(&self, id: &str, unstar: bool, event: &str, ts: &str) -> Result<(), String> {
        self.send_star(star_body(&[], &[id], unstar), event, ts)
    }

    pub fn dislike_song(&self, track: &DislikedTrack, artist: &str, title: &str) -> Result<DislikedTrack, String> {
        let mut body = serde_json::json!({ "artist": artist, "title": title, "client": CLIENT });
        if !track.id.is_empty() { body["nd_song_id"] = Value::from(track.id.as_str()); }
        if !track.reference.is_empty() { body["ref"] = Value::from(track.reference.as_str()); }
        let row = self.send("POST", "/api/dislikes", Some(body))?;
        DislikedTrack::from_row(&row).ok_or_else(|| "Хаб: в ответе на дизлайк нет трека".into())
    }

    pub fn undislike_song(&self, track: &DislikedTrack) -> Result<(), String> {
        let mut query = url::form_urlencoded::Serializer::new(String::new());
        query.append_pair("client", CLIENT);
        if !track.id.is_empty() { query.append_pair("nd_song_id", &track.id); }
        if !track.reference.is_empty() { query.append_pair("ref", &track.reference); }
        let path = format!("/api/dislikes?{}", query.finish());
        self.send("DELETE", &path, None)?;
        Ok(())
    }

    pub fn search(&self, query: &str, library_only: bool) -> Result<Vec<CatalogHit>, String> {
        let scope = if library_only { "&library_only=1" } else { "" };
        let path = format!("/api/search?q={}{scope}", encode(query.trim()));
        let mut body = self.send("GET", &path, None)?;
        // Older Hubs may ignore the scope. Never offer online downloads in the library pane.
        if library_only {
            if let Some(map) = body.as_object_mut() { map.retain(|k, _| k == "library"); }
        }
        Ok(parse_search(&body))
    }

    pub(super) fn catalog_album(&self, reference: &str) -> Result<Value, String> {
        self.send("GET", &format!("/api/catalog/album/{}", encode(reference)), None)
    }

    pub fn check_availability(&self, reference: &str) -> Availability {
        // Resolve only the selected track, with the same preview policy as the Play button.
        self.send("GET", &format!("/api/listen?ref={}", encode(reference)), None)
            .map(|body| Availability::from_listen(&body)).unwrap_or(Availability::CheckFailed)
    }

    pub fn download_track(&self, reference: &str) -> Result<String, String> {
        let body = self.send(
            "POST",
            "/api/downloads",
            Some(serde_json::json!({ "track_refs": [reference] })),
        )?;
        Ok(download_summary(&body))
    }

    pub(super) fn library_album(&self, id: &str) -> Result<Value, String> {
        self.send("GET", &format!("/api/nd/albums/{}?catalog=true", encode(id)), None)
    }

    pub fn download_album(&self, reference: &str) -> Result<String, String> {
        let body = self.send(
            "POST",
            "/api/downloads",
            Some(serde_json::json!({ "album_ref": reference })),
        )?;
        Ok(download_summary(&body))
    }

    pub fn home(&self) -> Result<HomeFeed, String> {
        Ok(parse_home(&self.send("GET", "/api/nd/home", None)?))
    }

    pub fn mix_today(&self) -> Result<MixSnapshot, String> {
        let mut mix = parse_mix_today(&self.send("GET", "/api/mixes/today", None)?);
        mix.can_rebuild = self.is_admin.load(Ordering::Relaxed);
        Ok(mix)
    }

    pub fn set_mix_mode(&self, mode: &str) -> Result<MixSettings, String> {
        let value = self.send(
            "PUT",
            "/api/mixes/settings",
            Some(serde_json::json!({ "mode": mode })),
        )?;
        Ok(parse_mix_settings(&value))
    }

    pub fn rebuild_mix(&self) -> Result<bool, String> {
        let value = self.send("POST", "/api/mixes/rebuild", Some(serde_json::json!({})))?;
        Ok(value.get("queued").and_then(Value::as_bool).unwrap_or(false))
    }


    pub fn playlists(&self) -> Result<Vec<PlaylistLine>, String> {
        Ok(parse_playlists(&self.send("GET", "/api/playlists", None)?))
    }

    pub fn liked(&self) -> Result<LikedPage, String> {
        Ok(parse_liked(&self.send("GET", "/api/nd/liked", None)?))
    }

    pub fn taste(&self, query: &str) -> Result<TastePage, String> {
        let path = format!("/api/taste/onboarding?q={}", encode(query.trim()));
        Ok(parse_taste(&self.send("GET", &path, None)?))
    }

    pub fn pick_taste(&self, refs: &[String]) -> Result<MixSettings, String> {
        let value = self.send(
            "POST",
            "/api/taste/artists",
            Some(serde_json::json!({ "artist_refs": refs })),
        )?;
        Ok(parse_mix_settings(&value))
    }

    pub(super) fn wave_start(&self, seed: Option<&WaveSeed>, origin: &str, preferences: &Value,
                             atmosphere: Option<&str>) -> Result<WaveBatch, String> {
        let body = self.send(
            "POST",
            "/api/wave/start",
            Some(serde_json::json!({
                "seed": seed.map(WaveSeed::json),
                "atmosphere": atmosphere,
                "origin": origin,
                "client": CLIENT,
                "preferences": preferences,
            })),
        )?;
        Ok(parse_wave(&body))
    }

    pub fn wave_next(
        &self,
        session_id: &str,
        played: &[Value],
        queued: &[String],
        preferences: Option<&Value>,
        atmosphere: Option<&str>,
    ) -> Result<WaveBatch, String> {
        let path = format!("/api/wave/{}/next", encode(session_id));
        let body = self.send(
            "POST",
            &path,
            Some(serde_json::json!({
                "played": played,
                "queued": queued,
                "atmosphere": atmosphere,
                "preferences": preferences,
            })),
        )?;
        Ok(parse_wave(&body))
    }

    /// Stream URL for a catalog ref. Wave playback requires a full recording;
    /// explicit listening may keep the Hub's preview fallback. No session in URLs.
    pub fn listen_url(&self, reference: &str, full_only: bool) -> String {
        if self.base.is_empty() || reference.is_empty() {
            return String::new();
        }
        let policy = if full_only { "&full=1" } else { "" };
        format!("{}/api/listen/stream?ref={}{}", self.base, encode(reference), policy)
    }

    pub fn session_token(&self) -> String {
        self.cookie_value()
    }

    /// Full recording only; redirects cannot carry the account cookie elsewhere.
    pub(crate) fn full_stream(&self, reference: &str) -> Result<ureq::Response, String> {
        let url = self.listen_url(reference, true);
        if url.is_empty() {
            return Err("Хаб: нет адреса или трека".into());
        }
        for attempt in 0..2 {
            if self.cookie_value().is_empty() {
                self.login()?;
            }
            let response = ureq::AgentBuilder::new()
                .redirects(0)
                .timeout_connect(Duration::from_secs(5))
                .timeout_read(Duration::from_secs(25))
                .build()
                .get(&url)
                .set("Cookie", &format!("hm_session={}", self.cookie_value()))
                .set("X-HomeMusic-Prefetch", "1")
                .call();
            match response {
                Ok(response) if response.status() == 200
                    && response.header("X-HomeMusic-Listen-Kind") != Some("preview") => {
                    return Ok(response);
                }
                Ok(_) => return Err("Хаб: полная запись недоступна".into()),
                Err(ureq::Error::Status(401, _)) if attempt == 0 => self.set_cookie(String::new()),
                Err(error) => return Err(http_err(error)),
            }
        }
        Err("Хаб: требуется вход".into())
    }

    pub(crate) fn send(&self, method: &str, path: &str, body: Option<Value>) -> Result<Value, String> {
        if self.base.is_empty() {
            return Err("Хаб: нет адреса".into());
        }
        let mut relogin = false;
        loop {
            if self.cookie_value().is_empty() {
                self.login()?;
            }
            let url = format!("{}{path}", self.base);
            let request = match method {
                "POST" => agent().post(&url),
                "PUT" => agent().put(&url),
                "DELETE" => agent().delete(&url),
                _ => agent().get(&url),
            };
            let request = request.set("Cookie", &format!("hm_session={}", self.cookie_value()));
            let result = if let Some(body) = &body {
                request.send_json(body.clone())
            } else {
                request.call()
            };
            match result {
                Ok(response) => {
                    let text = response.into_string().unwrap_or_default();
                    if text.trim().is_empty() {
                        return Ok(Value::Null);
                    }
                    return serde_json::from_str(&text).map_err(|_| "Хаб: ответ не json".into());
                }
                Err(ureq::Error::Status(401, response)) if !relogin => {
                    let _ = response.into_string();
                    self.set_cookie(String::new());
                    relogin = true;
                }
                Err(err) => return Err(http_err(err)),
            }
        }
    }

    fn login(&self) -> Result<(), String> {
        if self.user.is_empty() || self.password.is_empty() {
            return Err("Хаб: нет логина".into());
        }
        let response = agent()
            .post(&format!("{}/api/auth/login", self.base))
            .send_json(serde_json::json!({
                "username": self.user,
                "password": self.password,
            }))
            .map_err(http_err)?;
        let header = response.header("set-cookie").unwrap_or("").to_string();
        let body: Value = response.into_json().map_err(|_| "Хаб: ответ не json".to_string())?;
        self.is_admin.store(body.get("is_admin").and_then(Value::as_bool).unwrap_or(false), Ordering::Relaxed);
        let cookie = session_cookie(&header).ok_or_else(|| "Хаб: нет сессии".to_string())?;
        self.set_cookie(cookie);
        Ok(())
    }

    fn cookie_value(&self) -> String {
        self.cookie
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    fn set_cookie(&self, value: String) {
        *self
            .cookie
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = value;
    }
}

fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .redirects(0)
        .timeout(Duration::from_secs(40))
        .timeout_write(Duration::from_secs(10))
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(25))
        .build()
}

pub fn hub_base(server: &str, hub: &str) -> String {
    let hub = hub.trim().trim_end_matches('/');
    if !hub.is_empty() {
        return hub.to_string();
    }
    let server = server.trim().trim_end_matches('/');
    let (scheme, rest) = if let Some(rest) = server.strip_prefix("https://") {
        ("https", rest)
    } else if let Some(rest) = server.strip_prefix("http://") {
        ("http", rest)
    } else {
        return String::new();
    };
    let host = rest.split('/').next().unwrap_or(rest);
    let host = host.split(':').next().unwrap_or(host);
    if host.is_empty() {
        return String::new();
    }
    format!("{scheme}://{host}:8080")
}

pub fn session_cookie(header: &str) -> Option<String> {
    for part in header.split(';') {
        let part = part.trim();
        let (name, value) = part.split_once('=')?;
        if name.eq_ignore_ascii_case("hm_session") && !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

pub fn star_body(song_ids: &[&str], album_ids: &[&str], unstar: bool) -> Value {
    serde_json::json!({
        "song_ids": song_ids,
        "album_ids": album_ids,
        "unstar": unstar,
        "client": CLIENT,
    })
}

pub fn parse_starred(value: &Value) -> Marks {
    let ids = |name: &str| {
        value
            .get(name)
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(Value::as_str)
                    .filter(|id| !id.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    Marks {
        songs: ids("song_ids"),
        albums: ids("album_ids"),
        refs: ids("refs"),
        disliked: Vec::new(),
    }
}

fn parse_dislikes(value: &Value) -> Vec<DislikedTrack> {
    value.as_array().into_iter().flatten().filter_map(DislikedTrack::from_row).collect()
}

pub fn parse_search(value: &Value) -> Vec<CatalogHit> {
    let mut hits = Vec::new();
    let mut seen = HashSet::new();
    if let Some(albums) = value.get("albums").and_then(Value::as_array) {
        for album in albums.iter().take(8) {
            let Some(hit) = album_hit(album) else {
                continue;
            };
            if seen.insert(hit.reference.clone()) {
                hits.push(hit);
            }
        }
    }
    // The library is independently ranked by the Hub (including corrected
    // queries). Never hide those results just because the catalog also replied.
    let mut songs = HashSet::new();
    let mut refs = HashSet::new();
    for section in ["library", "tracks"] {
        for track in value[section].as_array().into_iter().flatten().take(25) {
            let Some(mut hit) = track_hit(track) else { continue };
            if !hit.nd_song_id.is_empty() && !songs.insert(hit.nd_song_id.clone()) { continue; }
            if !hit.reference.is_empty() && !refs.insert(hit.reference.clone()) && section == "tracks" { continue; }
            if section == "library" {
                hit.owned = true;
                hit.availability = Availability::Library;
            }
            hits.push(hit);
        }
    }
    hits
}

fn album_hit(album: &Value) -> Option<CatalogHit> {
    let reference = text(album, "ref");
    if reference.is_empty() {
        return None;
    }
    let count = album.get("nb_tracks").and_then(Value::as_u64).unwrap_or(0);
    let owned = album.get("owned_status").and_then(Value::as_str) == Some("full");
    Some(CatalogHit {
        kind: HitKind::Album,
        reference,
        nd_song_id: String::new(),
        title: text(album, "title"),
        artist: text(album, "artist"),
        album: String::new(),
        detail: if count == 0 {
            "альбом".into()
        } else {
            format!("{count} треков")
        },
        duration_s: 0,
        owned,
        availability: Availability::Unknown,
        downloading: false,
    })
}

fn track_hit(track: &Value) -> Option<CatalogHit> {
    let reference = text(track, "ref");
    let nd_song_id = text(track, "nd_song_id");
    if reference.is_empty() && nd_song_id.is_empty() {
        return None;
    }
    let duration_s = track
        .get("duration_s")
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(u64::from(u32::MAX)) as u32;
    let album = text(track, "album_title");
    let album = if album.is_empty() {
        text(track, "album")
    } else {
        album
    };
    let detail = match (duration_s, album.is_empty()) {
        (0, true) => String::new(),
        (0, false) => album.clone(),
        (seconds, true) => clock(seconds),
        (seconds, false) => format!("{} · {album}", clock(seconds)),
    };
    let owned = track.get("owned").and_then(Value::as_bool).unwrap_or(!nd_song_id.is_empty());
    Some(CatalogHit {
        kind: HitKind::Track,
        reference,
        nd_song_id,
        title: {
            let title = text(track, "title");
            if title.is_empty() {
                "Без названия".into()
            } else {
                title
            }
        },
        artist: text(track, "artist"),
        album,
        detail,
        duration_s,
        owned,
        availability: if owned { Availability::Library } else { Availability::Unknown },
        downloading: track
            .get("downloading")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    })
}

pub fn download_summary(value: &Value) -> String {
    let queued = value.get("queued").and_then(Value::as_u64).unwrap_or(0);
    let owned = value
        .get("already_owned")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if queued == 0 && owned > 0 {
        "Уже в библиотеке".into()
    } else if queued == 0 {
        "Загрузка не запустилась".into()
    } else if queued == 1 {
        "В загрузке: 1".into()
    } else {
        format!("В загрузке: {queued}")
    }
}

fn text(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string()
}

fn clock(seconds: u32) -> String {
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

pub(super) fn encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

fn http_err(err: ureq::Error) -> String {
    match err {
        ureq::Error::Status(code, response) => {
            let body = response.into_string().unwrap_or_default();
            let detail = detail_message(&body);
            if detail.is_empty() {
                format!("Хаб: {code}")
            } else {
                format!("Хаб: {detail}")
            }
        }
        ureq::Error::Transport(_) => "Хаб: нет связи".into(),
    }
}

fn detail_message(body: &str) -> String {
    let detail = serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("detail")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .unwrap_or_default();
    if detail.len() > 180
        || detail.contains("://")
        || detail.to_ascii_lowercase().contains("password")
    {
        return String::new();
    }
    detail
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeAlbum {
    pub id: String,
    pub cover_id: String,
    pub duration_s: u32,
    pub title: String,
    pub artist: String,
    pub year: Option<u32>,
    pub starred: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HomeArtist {
    pub id: String,
    pub cover_id: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct HomeFeed {
    pub recent: Vec<HomeAlbum>,
    pub frequent: Vec<HomeAlbum>,
    pub newest: Vec<HomeAlbum>,
    pub starred: Vec<HomeAlbum>,
    pub radio: Vec<HomeArtist>,
}

/// A song the Hub named. `reference` is the catalog ref. No cover and no stream URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Playable {
    pub nd_song_id: String,
    pub reference: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_s: u32,
}

impl Playable {
    pub fn can_play(&self) -> bool {
        !self.nd_song_id.is_empty() || !self.reference.is_empty()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaveBatch {
    pub session_id: String,
    pub title: String,
    pub tracks: Vec<Playable>,
    pub pending: bool,
    pub preferences: Value,
    pub notice: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MixPhase {
    Ready,
    Building,
    Onboarding,
    Waiting,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MixSnapshot {
    pub phase: MixPhase,
    pub id: i64,
    pub title: String,
    pub description: String,
    pub total: u32,
    pub ready: u32,
    pub hour: u32,
    pub mode: String,
    pub mix_mode: String,
    pub building: bool,
    pub can_rebuild: bool,
    pub playlist_id: String,
    pub tracks: Vec<Playable>,
    pub poll: bool,
}

impl Default for MixSnapshot {
    fn default() -> Self {
        Self {
            phase: MixPhase::Waiting,
            id: 0,
            title: String::new(),
            description: String::new(),
            total: 0,
            ready: 0,
            hour: 0,
            mode: "normal".into(),
            mix_mode: "normal".into(),
            building: false,
            can_rebuild: false,
            playlist_id: String::new(),
            tracks: Vec::new(),
            poll: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaylistLine {
    pub id: String,
    pub name: String,
    pub songs: u32,
    pub cover_id: String,
    pub duration_s: u32,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LikedPage {
    pub songs: Vec<Playable>,
    pub albums: Vec<HomeAlbum>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TasteArtist {
    pub reference: String,
    pub name: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TastePage {
    pub selected: Vec<TasteArtist>,
    pub suggestions: Vec<TasteArtist>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MixSettings {
    pub mode: String,
    pub hour: u32,
}

fn parse_mix_settings(value: &Value) -> MixSettings {
    let mode = text(value, "mode");
    MixSettings {
        mode: if mode.is_empty() { "normal".into() } else { mode },
        hour: number(value, "mix_hour").clamp(0, 23) as u32,
    }
}


#[derive(Clone, Debug, Default)]
pub struct WaveLive {
    pub id: String,
    pub personal: bool,
    pub origin: String,
    pub pending: Vec<Value>,
    pub asking: bool,
    pub retuning: bool, // A newer mood is waiting for the current request or the sliders to settle.
    pub preferences: Value,
    pub notice: String,
    pub retry_at: Option<std::time::Instant>,
    pub exhausted: bool,
}

impl WaveLive {
    pub fn on(&self) -> bool {
        !self.id.is_empty()
    }
}

pub fn parse_home(value: &Value) -> HomeFeed {
    HomeFeed {
        recent: albums_of(value, "recent"),
        frequent: albums_of(value, "frequent"),
        newest: albums_of(value, "newest"),
        starred: albums_of(value, "starred"),
        radio: value
            .get("radio")
            .and_then(Value::as_array)
            .map(|rows| {
                rows.iter()
                    .filter_map(|row| {
                        let id = text(row, "id");
                        if id.is_empty() {
                            return None;
                        }
                        let name = text(row, "name");
                        let name = if name.is_empty() { text(row, "title") } else { name };
                        Some(HomeArtist { id, name, cover_id: home_cover_id(row) })
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

pub fn parse_mix_today(value: &Value) -> MixSnapshot {
    let settings = parse_mix_settings(value.get("settings").unwrap_or(value));
    let building = value
        .get("building")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let onboarding = value
        .get("onboarding")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let Some(mix) = value.get("mix").filter(|mix| mix.is_object()) else {
        return MixSnapshot {
            phase: if building {
                MixPhase::Building
            } else if onboarding {
                MixPhase::Onboarding
            } else {
                MixPhase::Waiting
            },
            hour: settings.hour,
            mode: settings.mode,
            building,
            poll: building,
            ..MixSnapshot::default()
        };
    };
    let total = number(mix, "total") as u32;
    let ready = number(mix, "ready") as u32;
    let mix_mode = text(mix, "mode");
    MixSnapshot {
        phase: MixPhase::Ready,
        id: number(mix, "id"),
        title: text(mix, "title"),
        description: text(mix, "description"),
        total,
        ready,
        hour: settings.hour,
        mode: settings.mode,
        mix_mode: if mix_mode.is_empty() { "normal".into() } else { mix_mode },
        building,
        can_rebuild: false,
        playlist_id: text(mix, "nd_playlist_id"),
        tracks: playables(mix.get("tracks")),
        poll: building || ready < total,
    }
}

pub fn parse_wave(value: &Value) -> WaveBatch {
    let title = value["title"].as_str().filter(|s| !s.is_empty()).unwrap_or("Моя волна");
    let tracks = playables(value.get("tracks"));
    let pending = value["pending"].as_bool().unwrap_or(false);
    let availability = if !tracks.is_empty() { "" } else if pending {
        " — записи ещё готовятся"
    } else {
        " — нет доступных полных записей"
    };
    WaveBatch {
        session_id: text(value, "session_id"),
        title: title.into(),
        tracks,
        preferences: value.get("preferences").cloned().unwrap_or_else(neutral_preferences),
        notice: wave_notice(value, title, availability),
        pending,
    }
}

pub fn neutral_preferences() -> Value {
    serde_json::json!({"energy": "any", "vocals": "any", "discovery": "balanced", "diversity": "balanced"})
}

fn wave_notice(value: &Value, title: &str, availability: &str) -> String {
    let p = &value["preparation"];
    let compatibility = if value["preferences"]["diversity"].is_null() {
        " Обновите Хаб, чтобы управлять разнообразием."
    } else { "" };
    format!("{title}{availability}. Полные записи: готово {}, ожидают {}, недоступны {}. {}{compatibility}",
        p["ready"].as_u64().unwrap_or(0), p["pending"].as_u64().unwrap_or(0),
        p["unavailable"].as_u64().unwrap_or(0), value["preferences_status"].as_str().unwrap_or(""))
}

pub fn parse_playlists(value: &Value) -> Vec<PlaylistLine> {
    value
        .as_array()
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = text(row, "id");
                    if id.is_empty() {
                        return None;
                    }
                    Some(PlaylistLine {
                        id,
                        name: text(row, "name"),
                        songs: unsigned(row, "song_count"),
                        cover_id: text(row, "cover_art"),
                        duration_s: unsigned(row, "duration_s"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_liked(value: &Value) -> LikedPage {
    LikedPage {
        songs: playables(value.get("songs")),
        albums: albums_of(value, "albums"),
    }
}

pub fn parse_taste(value: &Value) -> TastePage {
    TastePage {
        selected: taste_artists(value.get("selected")),
        suggestions: taste_artists(value.get("suggestions")),
    }
}

fn taste_artists(value: Option<&Value>) -> Vec<TasteArtist> {
    value
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let reference = text(row, "ref");
                    if reference.is_empty() {
                        return None;
                    }
                    Some(TasteArtist {
                        reference,
                        name: text(row, "name"),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// One wave event. `None` when the track has neither a library id nor a catalog ref.
pub fn wave_event(
    kind: &str,
    nd_song_id: &str,
    reference: &str,
    position_s: f32,
    duration_s: f32,
    session_id: &str,
    origin: &str,
) -> Option<Value> {
    if nd_song_id.is_empty() && reference.is_empty() {
        return None;
    }
    let mut event = serde_json::json!({
        "event_id": event_id(),
        "ts": rfc3339_now(),
        "kind": kind,
        "target_type": "track",
        "client": CLIENT,
        "context": format!("wave:{session_id}"),
        "launch_id": format!("wave:{session_id}"),
        "launch_origin": origin,
    });
    if !reference.is_empty() {
        event["ref"] = Value::String(reference.to_string());
    }
    if !nd_song_id.is_empty() {
        event["nd_song_id"] = Value::String(nd_song_id.to_string());
    }
    if kind == "skip" || kind == "finish" {
        event["position_s"] = json_tenth(position_s);
        event["duration_s"] = json_tenth(duration_s);
    }
    Some(event)
}

// Keep the Subsonic identity, not a URL or an arbitrary remote image endpoint.
pub(crate) fn home_cover_id(row: &Value) -> String {
    let url = text(row, "cover_url");
    let Some(path) = url.strip_prefix("/api/nd/cover/") else {
        return String::new();
    };
    let encoded = path.split('?').next().unwrap_or_default();
    let mut bytes = Vec::with_capacity(encoded.len());
    let mut chars = encoded.as_bytes().iter().copied();
    while let Some(byte) = chars.next() {
        if byte == b'%' {
            let Some(high) = chars.next().and_then(|c| (c as char).to_digit(16)) else {
                return String::new();
            };
            let Some(low) = chars.next().and_then(|c| (c as char).to_digit(16)) else {
                return String::new();
            };
            bytes.push((high * 16 + low) as u8);
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes).unwrap_or_default()
}

fn albums_of(value: &Value, key: &str) -> Vec<HomeAlbum> {
    value
        .get(key)
        .and_then(Value::as_array)
        .map(|rows| {
            rows.iter()
                .filter_map(|row| {
                    let id = text(row, "id");
                    if id.is_empty() {
                        return None;
                    }
                    let title = {
                        let title = text(row, "title");
                        if title.is_empty() { text(row, "name") } else { title }
                    };
                    Some(HomeAlbum {
                        id,
                        cover_id: home_cover_id(row),
                        duration_s: unsigned(row, "duration_s"),
                        title,
                        artist: text(row, "artist"),
                        year: row.get("year").and_then(Value::as_u64).map(|year| year as u32),
                        starred: row.get("starred").and_then(Value::as_bool).unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

fn playables(value: Option<&Value>) -> Vec<Playable> {
    value
        .and_then(Value::as_array)
        .map(|rows| rows.iter().filter_map(playable).collect())
        .unwrap_or_default()
}

pub(super) fn playable(row: &Value) -> Option<Playable> {
    let mut nd_song_id = text(row, "nd_song_id");
    let mut reference = text(row, "ref");
    if nd_song_id.is_empty() && reference.starts_with("nd:") {
        nd_song_id = reference.trim_start_matches("nd:").to_string();
    }
    if reference.is_empty() && !nd_song_id.is_empty() {
        reference = format!("nd:{nd_song_id}");
    }
    if nd_song_id.is_empty() && reference.is_empty() {
        return None;
    }
    // Keep guests in the queue credit even if the catalog also supplies a
    // primary artist. Prepared recommendation checks submit this display credit.
    let names = row.get("artists").and_then(Value::as_array);
    let artist = if let Some(names) = names.filter(|names| names.len() > 1 || row["artist"].as_str().unwrap_or("").trim().is_empty()) {
        names.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(", ")
    } else { text(row, "artist") };
    let title = text(row, "title");
    if title.is_empty() && artist.is_empty() {
        return None;
    }
    Some(Playable {
        nd_song_id,
        reference,
        title,
        artist,
        album: text(row, "album_title"),
        duration_s: unsigned(row, "duration_s"),
    })
}

fn unsigned(value: &Value, name: &str) -> u32 {
    u32::try_from(number(value, name)).unwrap_or_default()
}

fn number(value: &Value, name: &str) -> i64 {
    value.get(name).and_then(Value::as_i64).unwrap_or(0)
}

fn json_tenth(value: f32) -> Value {
    let tenths = (value * 10.0).round() as i64;
    serde_json::json!(tenths as f64 / 10.0)
}

pub(crate) fn event_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("d{secs:x}-{:x}-{n:x}", std::process::id())
}

pub(crate) fn rfc3339_now() -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let secs = now.as_secs();
    let days = (secs / 86_400) as i64;
    let tod = secs % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:06}Z",
        tod / 3600,
        (tod / 60) % 60,
        tod % 60,
        now.subsec_micros()
    )
}

/// Howard Hinnant's civil_from_days, days since 1970-01-01.
fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if month <= 2 { y + 1 } else { y };
    (year as i32, month as u32, day as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn genre_wave_sends_only_the_selected_genre_and_keeps_the_empty_response_title() {
        for (index, (slug, label)) in WAVE_GENRES.into_iter().enumerate() {
            let seed = WaveSeed::from_genre_picker(index as i32, -1, 50).unwrap().json();
            assert_eq!(seed, serde_json::json!({"genre": slug}));
            let title = format!("Моя волна: {label}");
            let empty = parse_wave(&serde_json::json!({
                "title": title, "session_id": "selected", "seed": seed, "tracks": [], "pending": false,
            }));
            assert!(empty.tracks.is_empty() && !empty.pending);
            assert_eq!(empty.title, title);
            assert!(empty.notice.starts_with(&format!("{title} — нет доступных полных записей.")));
        }
    }

    #[test]
    fn mixed_genre_picker_preserves_the_order_and_first_weight() {
        for percent in [1, 50, 70, 99] {
            let seed = WaveSeed::from_genre_picker(1, 0, percent).unwrap().json();
            assert_eq!(seed, serde_json::json!({
                "genre": "pop", "second_genre": "classical", "first_percent": percent,
            }));
        }
    }

    #[test]
    fn invalid_genre_picker_input_does_not_start_a_wave() {
        for (first, second, percent) in [
            (0, 0, 50), (0, 1, 0), (0, 1, 100), (-1, 0, 50), (0, -2, 50),
            (WAVE_GENRES.len() as i32, -1, 50), (0, WAVE_GENRES.len() as i32, 50),
        ] {
            assert!(WaveSeed::from_genre_picker(first, second, percent).is_none());
        }
    }

    #[test]
    fn similar_track_wave_sends_a_recording_seed_not_an_artist_or_a_personal_seed() {
        assert_eq!(WaveSeed::Track("nd:chosen".into()).json(), serde_json::json!({"ref": "nd:chosen"}));
        assert_eq!(WaveSeed::Track("dz:2".into()).json(), serde_json::json!({"ref": "dz:2"}));
        assert_eq!(WaveSeed::Artist("chosen".into()).json(), serde_json::json!({"nd_artist_id": "chosen"}));
    }

    #[test]
    fn catalog_queue_plays_after_its_library_file_was_removed() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Instant;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(Instant::now() < deadline, "no catalog stream request");
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut request = String::new();
            loop {
                let mut line = String::new();
                assert!(reader.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" { break; }
                request.push_str(&line);
            }
            let allowed = request.starts_with("GET /api/listen/stream?ref=dz%3A2190239&full=1 ")
                && request.to_ascii_lowercase().contains("cookie: hm_session=test-session\r\n");
            let (status, body) = if allowed {
                ("200 OK", crate::tests::tone_wav(2.0))
            } else {
                ("404 Not Found", Vec::new())
            };
            write!(socket, "HTTP/1.1 {status}\r\nContent-Type: audio/wav\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            socket.write_all(&body).unwrap();
        });
        let config = crate::navidrome::ServerConfig {
            server: base.clone(), hub: base, user: "test".into(), password: "test".into(), loaded: true,
        };
        let hub = Hub::from_config(&config);
        hub.set_cookie("test-session".into());
        let mut item = crate::queue::Item::file("", "Diamond Baby");
        item.id = "removed-library-id".into();
        item.listen_ref = "dz:2190239".into();
        let (target, cookie) = crate::stream_target(&item, &config, &hub, true, false).unwrap();
        let mut player = crate::player::Player::open(crate::player::PlayerOptions { null_audio: true });
        player.load_cookie(&target, &cookie).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            player.take_natural_end();
            let state = player.snapshot();
            if state.playing && state.position_s > 0.05 {
                assert!(state.duration_s > 1.9);
                break;
            }
            assert_ne!(state.phase, crate::player::PlaybackPhase::Error);
            assert!(Instant::now() < deadline, "catalog track did not play");
            std::thread::sleep(Duration::from_millis(10));
        }
        player.stop();
        server.join().unwrap();
    }

    #[test]
    fn wave_response_preserves_preference_and_verified_reserve_status() {
        let batch = parse_wave(&serde_json::json!({
            "session_id": "s", "tracks": [], "pending": true,
            "preferences": {"energy": "calm", "vocals": "instrumental", "discovery": "new"},
            "preferences_status": "Audio model unavailable",
            "preparation": {"ready": 2, "pending": 3, "unavailable": 1}
        }));
        assert_eq!(batch.preferences["energy"], "calm");
        assert!(batch.pending);
        assert!(batch.notice.contains("готово 2"));
        assert!(batch.notice.contains("Audio model unavailable"));
        assert!(batch.notice.contains("Обновите Хаб"));
        assert_eq!(parse_wave(&serde_json::json!({})).preferences, neutral_preferences());
    }

    #[test]
    fn hub_address_follows_the_navidrome_host() {
        assert_eq!(
            hub_base("http://192.168.1.51:4533", ""),
            "http://192.168.1.51:8080"
        );
        assert_eq!(
            hub_base("http://192.168.1.51:4533/", "http://127.0.0.1:8080/"),
            "http://127.0.0.1:8080"
        );
        assert_eq!(hub_base("not a url", ""), "");
    }

    #[test]
    fn library_choice_uses_authenticated_hub_but_reset_returns_to_navidrome() {
        let config = crate::navidrome::ServerConfig { hub: "https://hub.test".into(), ..Default::default() };
        let hub = Hub::from_config(&config);
        hub.set_cookie("session".into());
        let mut item = crate::queue::Item::file("", "Track");
        item.id = "A&B".into();
        let (url, cookie) = crate::stream_target(&item, &config, &hub, false, true).unwrap();
        assert_eq!(url, "https://hub.test/api/listen/stream?ref=nd%3AA%26B&full=1");
        assert_eq!(cookie, "session");
        let (url, cookie) = crate::stream_target(&item, &config, &hub, false, false).unwrap();
        assert!(url.starts_with(&config.server));
        assert!(cookie.is_empty());
    }

    #[test]
    fn wave_stream_requires_full_audio_without_changing_explicit_listening() {
        let mut hub = Hub {
            base: "http://hub.test".into(),
            user: String::new(),
            password: "private-password".into(),
            cookie: Mutex::new("private-session".into()),
            is_admin: AtomicBool::new(false),
        };
        assert_eq!(
            hub.listen_url("dz:370418141", true),
            "http://hub.test/api/listen/stream?ref=dz%3A370418141&full=1"
        );
        assert_eq!(
            hub.listen_url("dz:370418141", false),
            "http://hub.test/api/listen/stream?ref=dz%3A370418141"
        );
        assert_eq!(
            hub.listen_url("file:hitmoz:a&full=0", true),
            "http://hub.test/api/listen/stream?ref=file%3Ahitmoz%3Aa%26full%3D0&full=1"
        );
        assert!(hub.listen_url("", true).is_empty());
        hub.base.clear();
        assert!(hub.listen_url("dz:370418141", true).is_empty());
    }

    #[test]
    fn session_cookie_is_the_token_only() {
        assert_eq!(
            session_cookie("hm_session=abc.def; HttpOnly; Path=/; SameSite=lax"),
            Some("abc.def".into())
        );
        assert_eq!(session_cookie("Path=/; HttpOnly"), None);
    }

    #[test]
    fn starred_and_dislikes_recognize_catalog_and_library_tracks() {
        let marks = parse_starred(&serde_json::json!({
            "song_ids": ["s1", ""],
            "album_ids": ["a1"],
            "refs": ["dz:1"]
        }));
        assert_eq!(marks.songs, HashSet::from(["s1".into()]));
        assert_eq!(marks.albums, HashSet::from(["a1".into()]));
        assert_eq!(marks.refs, HashSet::from(["dz:1".into()]));
        let disliked = parse_dislikes(&serde_json::json!([
            {"nd_song_id": "s1", "ref": "dz:1"},
            {"ref": "dz:9"},
            {"nd_song_id": "s2"},
            {"artist_ref": "dz:artist"}
        ]));
        let marked = |id, reference| disliked.iter().any(|track| track.matches(id, reference));
        assert!(marked("", "dz:9"));
        assert!(marked("s2", ""));
        assert!(marked("", "dz:1") && marked("s1", ""));
        assert!(!marked("", "") && !marked("dz:9", "") && !marked("", "dz:artist"));
    }

    #[test]
    fn search_keeps_albums_and_owned_tracks_without_urls() {
        let hits = parse_search(&serde_json::json!({
            "albums": [{
                "ref": "dz:a",
                "title": "Альбом",
                "artist": "V",
                "nb_tracks": 10,
                "owned_status": "none",
                "cover_url": "https://example.test/secret"
            }],
            "tracks": [{
                "ref": "dz:t",
                "title": "Трек",
                "artist": "V",
                "album_title": "Альбом",
                "duration_s": 75,
                "owned": true,
                "nd_song_id": "nd1",
                "cover_url": "https://example.test/secret"
            }]
        }));
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].action(), "скачать");
        assert_eq!(hits[1].action(), "играть");
        assert_eq!(hits[1].detail, "1:15 · Альбом");
        let dumped = format!("{hits:?}");
        assert!(!dumped.contains("example.test"));
        assert!(!dumped.contains("secret"));
    }

    #[test]
    fn corrected_library_hits_keep_their_order_and_do_not_repeat_in_catalog_results() {
        let hits = parse_search(&serde_json::json!({
            "library": [
                {"title":"Первый","nd_song_id":"song1","ref":"dz:1"},
                {"title":"Второй","nd_song_id":"song2"}
            ],
            "tracks":[
                {"title":"Duplicate","ref":"dz:1"},
                {"title":"Also duplicate","ref":"dz:2","owned":true,"nd_song_id":"song2"},
                {"title":"Catalog","ref":"dz:3"}
            ]
        }));
        assert_eq!(hits.iter().map(|h| h.title.as_str()).collect::<Vec<_>>(), ["Первый","Второй","Catalog"]);
        assert_eq!(hits[1].action(), "играть");
        assert_eq!(hits[1].nd_song_id, "song2");
    }

    #[test]
    fn availability_uses_the_resolved_recording_not_a_catalog_preview_url() {
        let hits = parse_search(&serde_json::json!({"tracks": [
            {"ref": "dz:1", "duration_s": 30, "preview_url": "https://example.test"},
            {"ref": "dz:2", "owned": true, "nd_song_id": "song2"}
        ]}));
        assert_eq!(hits[0].availability, Availability::Unknown);
        assert_eq!(hits[1].availability, Availability::Library);
        for (kind, expected) in [("full", Availability::Full), ("preview", Availability::Preview),
            ("library", Availability::Library), ("unexpected", Availability::Unknown)] {
            assert_eq!(Availability::from_listen(&serde_json::json!({"kind": kind})), expected);
        }
    }

    #[test]
    fn star_and_download_bodies_have_no_password() {
        let star = star_body(&["song"], &["album"], false).to_string();
        assert!(star.contains("\"client\":\"desktop\""));
        assert!(!star.contains("password"));
        let summary = download_summary(&serde_json::json!({"queued": 1, "already_owned": 0}));
        assert_eq!(summary, "В загрузке: 1");
        assert_eq!(
            download_summary(&serde_json::json!({"queued": 0, "already_owned": 2})),
            "Уже в библиотеке"
        );
    }

    #[test]
    fn a_secret_detail_is_dropped() {
        assert_eq!(detail_message(r#"{"detail":"Нет трека"}"#), "Нет трека");
        assert_eq!(
            detail_message(r#"{"detail":"see https://example.test/?password=secret"}"#),
            ""
        );
    }

    #[test]
    fn home_keeps_cover_identity_and_radio_order_without_remote_urls() {
        let feed = parse_home(&serde_json::json!({
            "recent": [{
                "id": "a1",
                "title": "Ночной",
                "artist": "V",
                "year": 2024,
                "starred": true,
                "cover_url": "/api/nd/cover/al-a1%2Fart?size=300"
            }],
            "frequent": [],
            "newest": [{"id": "", "title": "Пустой"}],
            "starred": [],
            "radio": [
                {"id": "r1", "name": "Первый", "cover_url": "https://example.test/a"},
                {"id": "r2", "name": "Второй"}
            ]
        }));
        assert_eq!(feed.recent.len(), 1);
        assert_eq!(feed.recent[0].year, Some(2024));
        assert_eq!(feed.recent[0].cover_id, "al-a1/art");
        assert!(feed.recent[0].starred);
        assert!(feed.newest.is_empty());
        assert_eq!(feed.radio[0].name, "Первый");
        assert_eq!(feed.radio[1].id, "r2");
        let dumped = format!("{feed:?}");
        assert!(!dumped.contains("example.test"));
        assert!(!dumped.contains("secret"));
        assert!(feed.radio[0].cover_id.is_empty());
        assert_eq!(home_cover_id(&serde_json::json!({"cover_url": "/api/nd/cover/a%ZZ"})), "");
    }

    #[test]
    fn mix_card_states_and_wave_tracks_keep_no_stream() {
        let waiting = parse_mix_today(&serde_json::json!({
            "mix": null,
            "building": false,
            "onboarding": false,
            "settings": {"mode": "favorites", "mix_hour": 7}
        }));
        assert_eq!(waiting.phase, MixPhase::Waiting);
        assert_eq!(waiting.hour, 7);
        assert_eq!(waiting.mode, "favorites");
        assert!(!waiting.poll);

        let building = parse_mix_today(&serde_json::json!({
            "mix": null,
            "building": true,
            "onboarding": false,
            "settings": {"mix_hour": 9}
        }));
        assert_eq!(building.phase, MixPhase::Building);
        assert!(building.poll);

        let ready = parse_mix_today(&serde_json::json!({
            "mix": {
                "id": 4,
                "title": "Четверг",
                "description": "Тихий",
                "mode": "discover",
                "ready": 3,
                "total": 5,
                "tracks": [{
                    "ref": "dz:1",
                    "title": "Песня",
                    "artist": "V",
                    "album_title": "Альбом",
                    "duration_s": 80,
                    "owned": true,
                    "nd_song_id": "s1",
                    "cover_url": "https://example.test/secret"
                }]
            },
            "building": false,
            "settings": {"mix_hour": 6, "mode": "normal"}
        }));
        assert_eq!(ready.phase, MixPhase::Ready);
        assert_eq!(ready.tracks[0].nd_song_id, "s1");
        assert_eq!(ready.tracks[0].reference, "dz:1");
        assert!(ready.poll);
        let dumped = format!("{ready:?}");
        assert!(!dumped.contains("example.test"));
        assert!(!dumped.contains("http"));

        let wave = parse_wave(&serde_json::json!({
            "session_id": "w1",
            "title": "Моя волна",
            "pending": false,
            "tracks": [{
                "ref": "nd:s2",
                "title": "Только библиотека",
                "artist": "A",
                "artists": ["A", "B"],
                "duration_s": 10,
                "stream_url": "https://example.test/stream?token=secret"
            }]
        }));
        assert_eq!(wave.tracks[0].nd_song_id, "s2");
        assert_eq!(wave.tracks[0].artist, "A, B");
        assert!(!format!("{wave:?}").contains("stream"));
    }

    #[test]
    fn mix_settings_are_not_the_previous_mix_mode_and_rebuild_keeps_tracks() {
        let mut payload = serde_json::json!({
            "settings": {"mode": "favorites", "mix_hour": 8},
            "building": true,
            "onboarding": false,
            "mix": {
                "id": 70, "mode": "normal", "title": "Yesterday",
                "nd_playlist_id": "daily-playlist", "ready": 2, "total": 3,
                "tracks": [
                    {"position": 0, "ref": "dz:55", "nd_song_id": "local-55",
                     "title": "Owned catalog", "artist": "One", "duration_s": 101},
                    {"position": 1, "ref": "dz:77", "nd_song_id": null,
                     "title": "Downloading", "artist": "Two", "downloading": true},
                    {"position": 2, "ref": "nd:local-only", "nd_song_id": null,
                     "title": "Library only", "artist": "Three", "owned": true}
                ]
            }
        });
        let old = parse_mix_today(&payload);
        assert_eq!(old.phase, MixPhase::Ready);
        assert_eq!(old.mode, "favorites");
        assert_eq!(old.mix_mode, "normal");
        assert_eq!(old.playlist_id, "daily-playlist");
        assert!(old.building && old.poll);
        assert_eq!(old.tracks.len(), 3);
        assert!(old.tracks.iter().all(Playable::can_play));
        assert_eq!(old.tracks[0].nd_song_id, "local-55");
        assert_eq!(old.tracks[0].reference, "dz:55");
        assert!(old.tracks[1].nd_song_id.is_empty());
        assert_eq!(old.tracks[1].reference, "dz:77");
        assert_eq!(old.tracks[2].nd_song_id, "local-only");

        payload["building"] = Value::Bool(false);
        payload["mix"]["id"] = serde_json::json!(71);
        payload["mix"]["mode"] = serde_json::json!("favorites");
        payload["mix"]["ready"] = serde_json::json!(3);
        let replacement = parse_mix_today(&payload);
        assert_eq!(replacement.id, 71);
        assert_eq!(replacement.mix_mode, replacement.mode);
        assert!(!replacement.building && !replacement.poll);
        assert_eq!(replacement.playlist_id, old.playlist_id);
    }

    #[test]
    fn taste_returns_saved_selection_separately_from_search_results() {
        let page = parse_taste(&serde_json::json!({
            "selected": [{"ref": "dz:1", "name": "Saved"}, {"ref": "", "name": "Invalid"}],
            "suggestions": [{"ref": "dz:2", "name": "Search result", "source": "dz", "id": "2"}]
        }));
        assert_eq!(page.selected, vec![TasteArtist { reference: "dz:1".into(), name: "Saved".into() }]);
        assert_eq!(page.suggestions, vec![TasteArtist { reference: "dz:2".into(), name: "Search result".into() }]);
        assert!(parse_taste(&serde_json::json!({})).selected.is_empty());
    }

    #[test]
    fn a_wave_event_names_the_track_and_hides_nothing_secret() {
        let event = wave_event("skip", "s1", "dz:1", 12.34, 40.0, "w1", "home_card").unwrap();
        assert_eq!(event["kind"], "skip");
        assert_eq!(event["context"], "wave:w1");
        assert_eq!(event["launch_origin"], "home_card");
        assert_eq!(event["position_s"], 12.3);
        assert!(wave_event("finish", "", "", 0.0, 0.0, "w1", "radio").is_none());
        let dumped = event.to_string();
        assert!(!dumped.contains("password"));
        assert!(!dumped.contains("://"));
        let _ = rfc3339_now();
        assert_eq!(civil_from_days(0), (1970, 1, 1));
    }
}
