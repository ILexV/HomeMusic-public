#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

mod album_view;
mod artwork;
mod track_notice;
mod ultra;
mod windows_shell;
mod history;
mod commands;
mod context_actions;
mod discography;
mod similar_tracks;
mod eq;
mod eq_presets;
mod audio_output;
mod autoeq;
mod sound;
mod home;
mod hub;
mod media_keys;
mod navidrome;
mod paths;
mod playback_session;
mod playback_flow;
mod mix_actions;
mod player;
mod queue;
mod queue_actions;
mod wave;
mod media_cache;
mod chroma;
mod vectorscope;
mod visualizer;
mod window_place;
#[cfg(any(windows, test))]
mod mini_pin;
mod audio_features;
mod feature_context;
mod lyrics;
mod offline;
mod queue_modes;
mod remote_playback;
mod smart_playlists;
mod stream_details;
mod connection_settings;
mod recommendations;
mod recordings;
mod listening_events;
mod atmosphere;
mod blend;
mod compare;
mod editor;
mod fidelity_check;
mod galaxy;
mod outputs;
mod queues;
mod upkeep;
mod worlds;
mod discover;
mod dna;
mod hifi;
mod journey;
mod memories;
mod moments;
mod privacy;
mod reco_lab;
mod resources;
mod studio;
mod statistics;
mod library_care;
mod director;
mod stage;

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use player::{Player, PlayerOptions};
use queue::Start;
use slint::ComponentHandle;
use slint::Model;
use album_view::{apply_album_result, close_album, connect_album_actions, open_album, show_explore_album};
use queue_actions::connect_queue_actions;
use mix_actions::{fetch_mix, poll_mix, rebuild_mix, save_taste, set_mix_mode, toggle_taste};

slint::include_modules!();

enum HubEvent {
    CatalogLoaded(Result<navidrome::Catalog, String>),
    ArtistCredits {
        ticket: u64,
        result: Result<HashSet<String>, String>,
    },
    LibraryFound {
        ticket: u64,
        result: Result<navidrome::Catalog, String>,
    },
    AlbumLoaded {
        ticket: u64,
        result: Result<(String, album_view::Tracks), String>,
    },
    CardAlbum {
        request: context_actions::AlbumRequest,
        result: Result<navidrome::LibraryQueue, String>,
    },
    QueueLoaded {
        ticket: u64,
        result: Result<navidrome::LibraryQueue, String>,
    },
    Marks(hub::Marks),
    Note(String),
    Hits {
        ticket: u64,
        hits: Vec<hub::CatalogHit>,
    },
    SourceChecked { ticket: u64, index: usize, reference: String, availability: hub::Availability },
    Miss {
        ticket: u64,
        message: String,
    },
    SongDislike {
        track: hub::DislikedTrack,
        result: Result<Option<hub::DislikedTrack>, String>,
    },
    Download {
        reference: String,
        message: String,
        failed: bool,
    },
    Home(hub::HomeFeed),
    HomeError(String),
    Personal(home::Event),
    Mix(mix_actions::Event),
    WaveStarted {
        ticket: u64,
        batch: hub::WaveBatch,
        personal: bool,
        origin: String,
    },
    WaveStartFailed { ticket: u64, message: String },
    WaveMore(hub::WaveBatch),
    WaveFailed {
        message: String,
        session: String,
        played: Vec<serde_json::Value>,
    },
    Lists(Vec<hub::PlaylistLine>),
    Liked(hub::LikedPage),
    LikesChanged,
    Cover { id: String, pixels: Option<CoverPixels> },
}

struct AlbumPreview {
    id: String,
    cover_id: String,
    catalog_ref: String,
    tracks: Vec<queue::Item>,
}

struct HubState {
    hub: Arc<hub::Hub>,
    offline: Arc<offline::Cache>,
    recordings: RefCell<Arc<recordings::Preferences>>,
    recording_revision: Cell<u64>,
    modes: RefCell<std::rc::Weak<queue_modes::State>>,
    marks: RefCell<hub::Marks>,
    private_mode: Cell<bool>,
    atmosphere_enabled: Cell<bool>,
    pending_dislikes: RefCell<Vec<(hub::DislikedTrack, bool)>>,
    hits: RefCell<Vec<hub::CatalogHit>>,
    album_id: RefCell<String>,
    catalog_open: Cell<bool>,
    events: Arc<Mutex<Vec<HubEvent>>>,
    hub_note: RefCell<String>,
    search_generation: Rc<Cell<u64>>,
    album_generation: Cell<u64>,
    album_preview: RefCell<Option<AlbumPreview>>,
    queue_generation: Cell<u64>,
    catalog_loading: Cell<bool>,
    catalog_error: RefCell<String>,
    playback_store: RefCell<playback_session::Store>,
    playback_ready: Cell<bool>,
    mix_control: mix_actions::State,
    ultra: ultra::Dock,
    mini_position: Cell<Option<(f32, f32)>>,
    normal_position: Cell<Option<(f32, f32)>>,
    windowed_geometry: Cell<Option<(slint::LogicalPosition, slint::LogicalSize)>>,
    user_name: String,
    pane: Cell<home::Pane>,
    feed: RefCell<hub::HomeFeed>,
    personal: home::Personal,
    mix: RefCell<hub::MixSnapshot>,
    rows: RefCell<Vec<home::Row>>,
    covers: RefCell<CoverCache>,
    cover_requests: mpsc::Sender<artwork::CoverJob>,
    collages: artwork::collage::Worker,
    home_error: RefCell<String>,
    wave: RefCell<hub::WaveLive>,
    wave_busy: Cell<bool>,
    wave_start_preferences: RefCell<serde_json::Value>,
    listening: RefCell<listening_events::State>,
    was_playing: Cell<bool>,
    playlists: RefCell<Vec<hub::PlaylistLine>>,
    liked_songs: RefCell<Vec<hub::Playable>>,
    liked_albums: RefCell<Vec<hub::HomeAlbum>>,
    taste: RefCell<Vec<hub::TasteArtist>>,
    taste_picked: RefCell<HashSet<String>>,
    mix_poll_at: Cell<Option<Instant>>,
    mix_fetching: Cell<bool>,
}

impl HubState {
    fn start(config: &navidrome::ServerConfig) -> Self {
        let hub = Arc::new(hub::Hub::from_config(config));
        let events = Arc::new(Mutex::new(Vec::new()));
        let (cover_requests, cover_jobs) = mpsc::channel();
        let collages = artwork::collage::Worker::new(config, Arc::clone(&events));
        let cover_config = config.clone();
        let cover_events = Arc::clone(&events);
        std::thread::spawn(move || {
            let cache = media_cache::Cache::new(&cover_config);
            let mut backlog = VecDeque::new();
            while let Some(id) = artwork::next_cover(&cover_jobs, &mut backlog) {
                let pixels = cache.cover(&id, || navidrome::cover_art(&cover_config, &id));
                push_event(&cover_events, HubEvent::Cover { id, pixels });
            }
        });
        let client = Arc::clone(&hub);
        let pending = Arc::clone(&events);
        std::thread::spawn(move || {
            match client.home() {
                Ok(feed) => push_event(&pending, HubEvent::Home(feed)),
                Err(message) => push_event(&pending, HubEvent::HomeError(message)),
            }
            push_event(&pending, HubEvent::Mix(mix_actions::Event::Fetched {
                ticket: 0, result: client.mix_today(),
            }));
        });
        Self {
            hub,
            offline: offline::Cache::open(config),
            recordings: RefCell::default(),
            recording_revision: Cell::new(0),
            modes: RefCell::new(std::rc::Weak::new()),
            marks: RefCell::new(hub::Marks::default()),
            private_mode: Cell::new(privacy::load(config)),
            atmosphere_enabled: Cell::new(false),
            pending_dislikes: RefCell::new(Vec::new()),
            hits: RefCell::new(Vec::new()),
            album_id: RefCell::new(String::new()),
            catalog_open: Cell::new(false),
            events,
            hub_note: RefCell::new(String::new()),
            search_generation: Rc::new(Cell::new(0)),
            album_generation: Cell::new(0),
            album_preview: RefCell::new(None),
            queue_generation: Cell::new(0),
            catalog_loading: Cell::new(true),
            catalog_error: RefCell::new(String::new()),
            playback_store: RefCell::new(playback_session::Store::new(config)),
            playback_ready: Cell::new(false),
            mix_control: mix_actions::State::default(),
            ultra: ultra::Dock::default(),
            mini_position: Cell::new(None),
            normal_position: Cell::new(None),
            windowed_geometry: Cell::new(None),
            user_name: config.user.clone(),
            pane: Cell::new(home::Pane::Home),
            feed: RefCell::new(hub::HomeFeed::default()),
            personal: home::Personal::default(),
            mix: RefCell::new(hub::MixSnapshot::default()),
            rows: RefCell::new(Vec::new()),
            covers: RefCell::new(CoverCache::default()),
            cover_requests,
            collages,
            home_error: RefCell::new(String::new()),
            wave: RefCell::new(hub::WaveLive::default()),
            wave_busy: Cell::new(false),
            wave_start_preferences: RefCell::new(hub::neutral_preferences()),
            listening: RefCell::new(listening_events::State::new(config)),
            was_playing: Cell::new(false),
            playlists: RefCell::new(Vec::new()),
            liked_songs: RefCell::new(Vec::new()),
            liked_albums: RefCell::new(Vec::new()),
            taste: RefCell::new(Vec::new()),
            taste_picked: RefCell::new(HashSet::new()),
            mix_poll_at: Cell::new(Some(Instant::now())),
            mix_fetching: Cell::new(true),
        }
    }
}

const COVER_CACHE_LIMIT: usize = 256;

struct CoverPixels {
    bytes: Vec<u8>,
    width: u32,
    height: u32,
}

#[derive(Default)]
struct CoverCache {
    explore: Option<slint::Weak<ExploreWindow>>,
    images: HashMap<String, Option<slint::Image>>,
    pending: HashSet<String>,
    order: VecDeque<String>,
}

impl CoverCache {
    fn reserve(&mut self, id: &str) -> bool {
        if id.is_empty() || self.images.contains_key(id) || self.pending.contains(id) {
            return false;
        }
        self.pending.insert(id.to_string());
        true
    }

    fn finish(&mut self, id: String, image: Option<slint::Image>) {
        self.pending.remove(&id);
        if self.images.len() >= COVER_CACHE_LIMIT {
            if let Some(oldest) = self.order.pop_front() {
                self.images.remove(&oldest);
            }
        }
        self.order.push_back(id.clone());
        self.images.insert(id, image);
    }
}

fn request_cover(hub: &HubState, id: &str) -> Option<slint::Image> {
    let mut cache = hub.covers.borrow_mut();
    if let Some(image) = cache.images.get(id) {
        return image.clone();
    }
    if cache.reserve(id) {
        if hub.cover_requests.send(artwork::CoverJob::Fetch(id.to_string())).is_err() {
            cache.pending.remove(id);
        }
    }
    None
}

fn push_event(events: &Mutex<Vec<HubEvent>>, event: HubEvent) {
    events
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .push(event);
}

fn take_events(events: &Mutex<Vec<HubEvent>>) -> Vec<HubEvent> {
    let mut guard = events.lock().unwrap_or_else(|poison| poison.into_inner());
    std::mem::take(&mut *guard)
}

fn main() -> Result<(), slint::PlatformError> {
    slint::BackendSelector::new().backend_name("winit".into())
        .with_winit_window_attributes_hook(track_notice::window_attributes).select()?;
    let ui = AppWindow::new()?;
    let player = Rc::new(RefCell::new(Player::open(PlayerOptions {
        null_audio: false,
    })));
    player.borrow_mut().begin_output_probe();
    let session = window_place::load();
    if let Some(place) = session.as_ref() {
        if let Some(volume) = place.volume {
            player.borrow_mut().set_volume(volume);
        }
        player.borrow_mut().restore_eq(eq::Settings {
            enabled: place.eq_on.unwrap_or(false),
            preamp: place.preamp.unwrap_or(0.0),
            bands: place.bands.unwrap_or([0.0; 10]),
        });
    }
    show_bands(&ui, &player.borrow().eq().bands);
    ui.set_preamp(player.borrow().eq().preamp);
    ui.set_eq_on(player.borrow().eq().enabled);
    let config = Rc::new(navidrome::ServerConfig::load());
    let waves = wave::WaveHub::new(media_cache::Cache::new(&config), player.borrow().decoder.clone());
    ui.set_home_title(home::greeting(home::local_hour(), &config.user).into());
    let hub_state = Rc::new(HubState::start(&config));
    hub_state.mini_position.set(session.and_then(|place| {
        place.mini_position.or_else(|| (place.mode.unwrap_or(0) == 0).then_some((place.x, place.y)))
    }));
    hub_state.normal_position.set(session.and_then(|place| {
        place.normal_position.or_else(|| matches!(place.mode, Some(1 | 2)).then_some((place.x, place.y)))
    }));
    hub_state.ultra.position.set(session.and_then(|place| {
        place.ultra_position.or_else(|| (place.mode == Some(3)).then_some((place.x, place.y)))
    }));
    let dock_hub = hub_state.clone();
    let dock_window = ui.as_weak();
    ui.on_wake_ultra(move || {
        if let Some(ui) = dock_window.upgrade() { dock_hub.ultra.wake(&ui); }
    });
    let queue = Rc::new(RefCell::new(queue::Queue::from_tracks("", Vec::new())));
    let browser = Rc::new(RefCell::new(Browser::empty()));
    clear_track(&ui);
    let saved_playback = match hub_state.playback_store.borrow_mut().load() {
        Ok(saved) => saved,
        Err(message) => {
            *hub_state.hub_note.borrow_mut() = message;
            None
        }
    };
    let mut startup = recordings::Startup::None;
    if let Some(target) = std::env::args().nth(1) {
        let (title, meta) = track_label(&target);
        *queue.borrow_mut() = queue::Queue::from_path(&target, &title, &meta);
        queue.borrow_mut().select(0);
        let _ = play_current(&ui, &player, &queue, &config, &waves, &hub_state, Start::Manual);
    } else if let Some(saved) = saved_playback {
        *queue.borrow_mut() = saved.queue;
        *hub_state.album_id.borrow_mut() = saved.album_id;
        *hub_state.wave.borrow_mut() = saved.wave.unwrap_or_default();
        hub_state.playback_ready.set(true);
        show_queue(&ui, &queue.borrow(), &hub_state);
        if let Some(token) = queue.borrow().current_token() {
            startup = recordings::Startup::Restore { token, position: saved.position_s };
        }
    } else {
        ui.set_queue_busy(true);
        startup = recordings::Startup::Library;
    }
    ui.set_library_busy(true);
    let catalog_config = (*config).clone();
    let catalog_events = Arc::clone(&hub_state.events);
    std::thread::spawn(move || {
        let result = navidrome::load_catalog(&catalog_config);
        push_event(&catalog_events, HubEvent::CatalogLoaded(result));
    });
    let config_status = Rc::new(String::new());
    let tools = ToolsWindow::new()?;
    let feature_context = feature_context::Context {
        ui: ui.as_weak(),
        player: player.clone(),
        queue: queue.clone(),
        config: config.clone(),
        hub: hub_state.clone(),
        waves: waves.clone(),
    };
    let explore = ExploreWindow::new()?;
    artwork::bind(&ui, &tools, &explore, session.map(|place| place.appearance).unwrap_or_default());
    let music_window = ui.as_weak();
    let music_hub = hub_state.clone();
    ui.on_toggle_music(move || {
        let Some(ui) = music_window.upgrade() else { return };
        let enter = !ui.get_music_mode();
        ui.invoke_wake_ultra();
        // Volume and theme can still change while the window covers the monitor.
        music_hub.windowed_geometry.set(enter.then(|| music_hub.ultra.expanded_geometry(&ui)).flatten());
        ui.set_music_mode(enter);
        ui.window().set_fullscreen(enter);
        if !ui.global::<Theme>().get_adaptive() { ui.invoke_refresh_art(); }
    });
    context_actions::bind(&ui, &feature_context, &explore);
    let _audio_features = audio_features::bind(&feature_context, &tools);
    let _queue_modes = queue_modes::bind(&feature_context, &tools);
    bind_artwork(&ui, &hub_state);
    *hub_state.modes.borrow_mut() = Rc::downgrade(&_queue_modes);
    let stream_details = stream_details::bind(&feature_context, &tools);
    let _offline = offline::bind(&feature_context, &tools);
    let _lyrics = lyrics::bind(&feature_context, &tools);
    let _smart_playlists = smart_playlists::bind(&feature_context, &tools);
    let remote_playback = remote_playback::bind(&feature_context, &tools);
    let _samples = similar_tracks::bind_sample(&feature_context, &explore, &tools, remote_playback.clone());
    let studio_window = StudioWindow::new()?;
    let _statistics = statistics::bind(&feature_context, &studio_window);
    let _library_care = library_care::bind(&feature_context, &studio_window);
    let _director = director::bind(&feature_context, &studio_window);
    let _moments = moments::bind(&feature_context, &studio_window);
    let _dna = dna::bind(&feature_context, &studio_window);
    let _privacy = privacy::bind(&feature_context, &studio_window);
    let _journey = journey::bind(&feature_context, &studio_window);
    let _discover = discover::bind(&feature_context, &studio_window, &tools, &explore, remote_playback.clone());
    let _hifi = hifi::bind(&feature_context, &studio_window);
    let _memories = memories::bind(&feature_context, &studio_window);
    let _reco_lab = reco_lab::bind(&feature_context, &studio_window);
    let _resources = resources::bind(&feature_context, &studio_window);
    let _sound = sound::bind(&feature_context, &tools, remote_playback.clone());
    let _outputs = outputs::bind(&feature_context, &studio_window, &tools, _sound.clone(), remote_playback.clone());
    let _atmosphere = atmosphere::bind(&feature_context, &studio_window);
    let _blend = blend::bind(&feature_context, &studio_window, remote_playback.clone());
    let _compare = compare::bind(&feature_context, &studio_window, &explore, remote_playback.clone());
    let _editor = editor::bind(&feature_context, &studio_window);
    let _audit = fidelity_check::bind(&feature_context, &studio_window);
    let _galaxy = galaxy::bind(&feature_context, &studio_window);
    let _queues = queues::bind(&feature_context, &studio_window, remote_playback.clone());
    let _upkeep = upkeep::bind(&feature_context, &studio_window);
    let _worlds = worlds::bind(&feature_context, &studio_window);
    let _studio = studio::bind(&feature_context, &browser, &tools, studio_window);
    let _history = history::bind(&feature_context, &tools, remote_playback.clone());
    let _personal_home = home::bind(&feature_context, &browser);
    let _recordings = recordings::bind(&feature_context, &tools, remote_playback, startup);
    let _connection_settings = connection_settings::bind(&feature_context, &tools);
    let _recommendations = recommendations::bind(&feature_context, &tools);
    let tools_weak = tools.as_weak();
    let player_window = ui.as_weak();
    ui.on_open_tools(move || {
        if let (Some(ui), Some(tools)) = (player_window.upgrade(), tools_weak.upgrade()) {
            let _ = show_centered(&ui, &tools);
        }
    });
    show_status(&ui, &player.borrow(), &hub_state, &config_status);
    refresh_home(&ui, &hub_state, player.borrow().snapshot().playing);
    push_playback(&ui, &player.borrow().snapshot());
    apply_session(&ui, session);

    let ui_play = ui.as_weak();
    let player_play = player.clone();
    let queue_play = queue.clone();
    let config_play = config.clone();
    let status_play = config_status.clone();
    let waves_play = waves.clone();
    let hub_play = hub_state.clone();
    ui.on_play_pause(move || {
        let Some(ui) = ui_play.upgrade() else {
            return;
        };
        if queue_play.borrow().is_empty() {
            return;
        }
        if player_play.borrow().is_idle() {
            let _ = play_current(
                &ui,
                &player_play,
                &queue_play,
                &config_play,
                &waves_play,
                &hub_play,
                Start::Unknown,
            );
        } else {
            player_play.borrow_mut().toggle();
        }
        let player = player_play.borrow();
        push_playback(&ui, &player.snapshot());
        show_status(&ui, &player, &hub_play, &status_play);
    });

    let ui_stop = ui.as_weak();
    let player_stop = player.clone();
    let status_stop = config_status.clone();
    let hub_stop = hub_state.clone();
    let queue_stop = queue.clone();
    ui.on_stop(move || {
        if let Some(ui) = ui_stop.upgrade() {
            record_playback(&ui, &hub_stop, &queue_stop.borrow(), &player_stop.borrow().snapshot(), false);
        }
        player_stop.borrow_mut().stop();
        if let Some(ui) = ui_stop.upgrade() {
            let player = player_stop.borrow();
            push_playback(&ui, &player.snapshot());
            ui.set_status(player.status_or(&status_stop).into());
        }
    });

    let ui_seek = ui.as_weak();
    let player_seek = player.clone();
    let status_seek = config_status.clone();
    let hub_seek = hub_state.clone();
    ui.on_seek(move |ratio| {
        let before = player_seek.borrow().snapshot();
        hub_seek.listening.borrow_mut().seek(&before, ratio * before.duration_s);
        player_seek.borrow_mut().seek_ratio(ratio);
        if let Some(ui) = ui_seek.upgrade() {
            let player = player_seek.borrow();
            push_playback(&ui, &player.snapshot());
            ui.set_status(player.status_or(&status_seek).into());
        }
    });

    let ui_volume = ui.as_weak();
    let player_volume = player.clone();
    let status_volume = config_status.clone();
    let hub_volume = hub_state.clone();
    ui.on_set_volume(move |volume| {
        hub_volume.listening.borrow_mut().volume(&player_volume.borrow().snapshot(), volume);
        player_volume.borrow_mut().set_volume(volume);
        if let Some(ui) = ui_volume.upgrade() {
            let player = player_volume.borrow();
            push_playback(&ui, &player.snapshot());
            ui.set_status(player.status_or(&status_volume).into());
        }
    });

    eq_presets::connect(&ui, &player, paths::dir().join("eq-presets.json"));
    let ui_eq = ui.as_weak();
    ui.on_toggle_eq(move || {
        if let Some(ui) = ui_eq.upgrade() {
            set_eq_open(&ui, !ui.get_eq_open());
        }
    });
    let ui_eq_on = ui.as_weak();
    let player_eq_on = player.clone();
    ui.on_set_eq_enabled(move |enabled| {
        player_eq_on.borrow_mut().set_eq_enabled(enabled);
        if let Some(ui) = ui_eq_on.upgrade() {
            ui.set_eq_on(player_eq_on.borrow().eq().enabled);
        }
    });
    let ui_preamp = ui.as_weak();
    let player_preamp = player.clone();
    ui.on_set_preamp(move |value| {
        player_preamp.borrow_mut().set_preamp(value);
        if let Some(ui) = ui_preamp.upgrade() {
            ui.set_preamp(player_preamp.borrow().eq().preamp);
        }
    });
    let ui_band = ui.as_weak();
    let player_band = player.clone();
    ui.on_set_band(move |index, value| {
        if index < 0 {
            return;
        }
        let index = index as usize;
        player_band.borrow_mut().set_band(index, value);
        let Some(gain) = player_band.borrow().eq().bands.get(index).copied() else {
            return;
        };
        if let Some(ui) = ui_band.upgrade() {
            set_band_row(&ui, index, gain);
        }
    });
    let ui_reset = ui.as_weak();
    let player_reset = player.clone();
    ui.on_reset_eq(move || {
        player_reset.borrow_mut().reset_eq();
        if let Some(ui) = ui_reset.upgrade() {
            let eq = player_reset.borrow().eq();
            ui.set_preamp(eq.preamp);
            show_bands(&ui, &eq.bands);
        }
    });

    let ui_prev = ui.as_weak();
    let player_prev = player.clone();
    let queue_prev = queue.clone();
    let config_prev = config.clone();
    let status_prev = config_status.clone();
    let waves_prev = waves.clone();
    let hub_prev = hub_state.clone();
    ui.on_prev(move || {
        if let Some(item) = queue_prev.borrow().current().cloned() {
            note_wave_leave(&player_prev.borrow(), &item, &hub_prev, false);
        }
        let moved = queue_prev.borrow_mut().prev();
        let Some(ui) = ui_prev.upgrade() else {
            return;
        };
        jump(
            &ui,
            &player_prev,
            &queue_prev,
            &config_prev,
            &status_prev,
            &waves_prev,
            &hub_prev,
            moved,
            Start::Auto,
        );
    });

    let ui_next = ui.as_weak();
    let player_next = player.clone();
    let queue_next = queue.clone();
    let config_next = config.clone();
    let status_next = config_status.clone();
    let waves_next = waves.clone();
    let hub_next = hub_state.clone();
    ui.on_next(move || {
        if let Some(item) = queue_next.borrow().current().cloned() {
            note_wave_leave(&player_next.borrow(), &item, &hub_next, false);
        }
        let moved = queue_next.borrow_mut().next();
        let Some(ui) = ui_next.upgrade() else {
            return;
        };
        jump(
            &ui,
            &player_next,
            &queue_next,
            &config_next,
            &status_next,
            &waves_next,
            &hub_next,
            moved,
            Start::Auto,
        );
    });

    let ui_row = ui.as_weak();
    let player_row = player.clone();
    let queue_row = queue.clone();
    let config_row = config.clone();
    let status_row = config_status.clone();
    let waves_row = waves.clone();
    let hub_row = hub_state.clone();
    ui.on_play_row(move |index| {
        if index < 0 {
            return;
        }
        let index = index as usize;
        let same = queue_row.borrow().index() == Some(index);
        if !same {
            if let Some(item) = queue_row.borrow().current().cloned() {
                note_wave_leave(&player_row.borrow(), &item, &hub_row, false);
            }
        }
        let moved = queue_row.borrow_mut().select(index);
        let Some(ui) = ui_row.upgrade() else {
            return;
        };
        jump(
            &ui,
            &player_row,
            &queue_row,
            &config_row,
            &status_row,
            &waves_row,
            &hub_row,
            moved,
            Start::Manual,
        );
    });

    let search_timer = Rc::new(slint::Timer::default());
    let ui_search = ui.as_weak();
    let browser_search = browser.clone();
    let config_search = config.clone();
    let timer_search = search_timer.clone();
    let hub_search = hub_state.clone();
    ui.on_search_edited(move |text| {
        let ticket = hub_search.search_generation.get().wrapping_add(1);
        hub_search.search_generation.set(ticket);
        timer_search.stop();
        let Some(ui) = ui_search.upgrade() else {
            return;
        };
        let query = text.trim().to_string();
        if hub_search.pane.get() == home::Pane::Taste && !hub_search.catalog_open.get() {
            if hub_search.mix_control.taste_saving.get() { return; }
            let taste_ticket = mix_actions::prepare_taste_search(&hub_search);
            refresh_home(&ui, &hub_search, hub_search.was_playing.get());
            let hub = hub_search.clone();
            timer_search.start(slint::TimerMode::SingleShot, Duration::from_millis(300), move || {
                if hub.pane.get() == home::Pane::Taste
                    && hub.mix_control.taste_generation.get() == taste_ticket {
                    mix_actions::fetch_taste(&hub, taste_ticket, query.clone());
                }
            });
            return;
        }
        close_album(&ui, &hub_search);
        clear_catalog(&ui, &hub_search);
        if !hub_search.catalog_open.get() {
            show_library_pane(&ui, &hub_search);
            let mut browser = browser_search.borrow_mut();
            browser.query = query.clone();
            browser.select_artist(&ui, String::new());
            browser.shown = if query.is_empty() {
                browser.catalog.clone()
            } else {
                navidrome::Catalog { artists: Vec::new(), albums: Vec::new() }
            };
            ui.set_library_busy(!query.is_empty() || hub_search.catalog_loading.get());
            ui.set_library_error(if query.is_empty() {
                hub_search.catalog_error.borrow().clone().into()
            } else {
                String::new().into()
            });
            show_browser(&ui, &mut browser, &hub_search);
        }
        if query.is_empty() { return; }
        ui.set_catalog_busy(true);
        ui.set_catalog_note("Ищем треки…".into());
        let hub = hub_search.clone();
        let config = config_search.clone();
        timer_search.start(
            slint::TimerMode::SingleShot,
            Duration::from_millis(300),
            move || {
                if hub.search_generation.get() != ticket {
                    return;
                }
                spawn_catalog_search(&hub, ticket, query.clone());
                if !hub.catalog_open.get() {
                    let config = (*config).clone();
                    let events = Arc::clone(&hub.events);
                    let query = query.clone();
                    std::thread::spawn(move || {
                        let result = navidrome::search_catalog(&config, &query);
                        push_event(&events, HubEvent::LibraryFound { ticket, result });
                    });
                }
            },
        );
    });

    let ui_filter = ui.as_weak();
    let queue_filter = queue.clone();
    let hub_filter = hub_state.clone();
    ui.on_queue_search_edited(move |text| {
        if let Some(ui) = ui_filter.upgrade() {
            ui.set_queue_search(text);
            show_queue(&ui, &queue_filter.borrow(), &hub_filter);
        }
    });

    let ui_artist = ui.as_weak();
    let browser_artist = browser.clone();
    let hub_artist = hub_state.clone();
    let config_artist = config.clone();
    ui.on_pick_artist(move |index| {
        let Some(ui) = ui_artist.upgrade() else { return };
        let mut browser = browser_artist.borrow_mut();
        if index == 0 {
            browser.select_artist(&ui, String::new());
        } else {
            let Some(artist) = browser.shown.artists.get((index - 1) as usize).cloned() else { return };
            browser.select_artist(&ui, artist.id.clone());
            let ticket = browser.artist_ticket;
            let config = (*config_artist).clone();
            let events = Arc::clone(&hub_artist.events);
            std::thread::spawn(move || {
                let result = navidrome::credited_albums(&config, &artist);
                push_event(&events, HubEvent::ArtistCredits { ticket, result });
            });
        }
        show_browser(&ui, &mut browser, &hub_artist);
    });

    let ui_album = ui.as_weak();
    let browser_album = browser.clone();
    let config_album = config.clone();
    let hub_album = hub_state.clone();
    ui.on_open_album(move |index| {
        if index < 0 {
            return;
        }
        let album = browser_album
            .borrow()
            .visible_albums
            .get(index as usize)
            .cloned();
        let Some(album) = album else {
            return;
        };
        let Some(ui) = ui_album.upgrade() else {
            return;
        };
        open_album(
            &ui, &hub_album, &config_album,
            &album.id, &album.name, &album.artist, &album.cover_id,
        );
    });

    connect_album_actions(&ui, &hub_state, &player, &queue, &config, &config_status, &waves);
    connect_queue_actions(&ui, &hub_state, &player, &queue, &config, &config_status, &waves);

    let preview = || {
        let tools = tools.as_weak();
        move || {
            if let Some(t) = tools.upgrade() { t.invoke_recommendations_preview_wave(); }
        }
    };
    commands::bind_navigation(ui.window(), preview(), Some(ui.as_weak()), ui.as_weak());
    commands::bind_navigation(tools.window(), preview(), None, ui.as_weak());
    commands::bind_navigation(explore.window(), preview(), None, ui.as_weak());

    let ui_nav = ui.as_weak();
    let hub_nav = hub_state.clone();
    let browser_nav = browser.clone();
    let queue_nav = queue.clone();
    let player_nav = player.clone();
    ui.on_navigate(move |key| {
        if let Some(ui) = ui_nav.upgrade() {
            navigate(&ui, &hub_nav, &browser_nav, &queue_nav, &key, player_nav.borrow().snapshot().playing);
        }
    });

    ui.set_wave_genres(hub::WAVE_GENRES.map(|(_, label)| label.into()).into());
    let ui_genre = ui.as_weak();
    let hub_genre = hub_state.clone();
    ui.on_start_genre_wave(move |first, second, first_percent| {
        let Some(seed) = hub::WaveSeed::from_genre_picker(first, second, first_percent) else { return };
        if let Some(ui) = ui_genre.upgrade() {
            if !hub_genre.wave_busy.get() {
                begin_wave(&ui, &hub_genre, Some(seed), "home_card");
                refresh_home(&ui, &hub_genre, hub_genre.was_playing.get());
            }
        }
    });

    let ui_pick = ui.as_weak();
    let hub_pick = hub_state.clone();
    let player_pick = player.clone();
    let queue_pick = queue.clone();
    let config_pick = config.clone();
    let status_pick = config_status.clone();
    let waves_pick = waves.clone();
    let browser_home = browser.clone();
    let context_home = feature_context.clone();
    let history_home = Rc::downgrade(&_history);
    ui.on_pick_home(move |index| {
        if index < 0 {
            return;
        }
        let Some(row) = hub_pick.rows.borrow().get(index as usize).cloned() else {
            return;
        };
        let Some(ui) = ui_pick.upgrade() else {
            return;
        };
        match row.kind {
            "resume" => {
                if let Some(history) = history_home.upgrade() {
                    *hub_pick.hub_note.borrow_mut() = history.resume(&row.key).err().unwrap_or("").into();
                    refresh_home(&ui, &hub_pick, player_pick.borrow().snapshot().playing);
                }
                return;
            }
            "artist" => {
                if hub_pick.catalog_loading.get() {
                    ui.set_home_notice("Библиотека ещё загружается.".into());
                    return;
                }
                let index = browser_home.borrow().catalog.artists.iter().position(|artist| artist.id == row.key);
                if let Some(index) = index {
                    navigate(&ui, &hub_pick, &browser_home, &queue_pick, "artists", player_pick.borrow().snapshot().playing);
                    ui.invoke_pick_artist(index as i32 + 1);
                } else {
                    ui.set_home_notice("Исполнителя больше нет в библиотеке.".into());
                }
                return;
            }
            "release" => {
                album_view::show_explore_album(&context_home, &row.key, true, &row.title, &row.detail);
                return;
            }
            "recommend" => {
                let Ok(index) = row.key.parse::<usize>() else { return };
                let mix = hub_pick.mix.borrow();
                let mut queue = queue_from_playables(&mix.title, &mix.tracks);
                if queue.select(index) {
                    queue.set_context(format!("mix:{}", mix.id));
                    drop(mix);
                    ui.set_queue_search("".into());
                    context_home.launch_queue(queue, Start::Manual);
                }
                return;
            }
            _ => {}
        }
        pick_home_row(
            &ui,
            &hub_pick,
            &player_pick,
            &queue_pick,
            &config_pick,
            &status_pick,
            &waves_pick,
            &row,
        );
    });

    let ui_like = ui.as_weak();
    let hub_like = hub_state.clone();
    let queue_like = queue.clone();
    let player_like = player.clone();
    let status_like = config_status.clone();
    ui.on_toggle_like(move || {
        let Some(ui) = ui_like.upgrade() else {
            return;
        };
        let item = queue_like.borrow().current().cloned();
        let Some(item) = item else {
            remember_note(
                &ui,
                &player_like.borrow(),
                &hub_like,
                &status_like,
                "Нет трека",
            );
            return;
        };
        let note = offline::toggle_track(&hub_like, &item);
        refresh_track_likes(&ui, &queue_like.borrow(), &hub_like);
        remember_note(&ui, &player_like.borrow(), &hub_like, &status_like, &note);
    });

    let ui_dislike = ui.as_weak();
    let hub_dislike = hub_state.clone();
    let queue_dislike = queue.clone();
    let player_dislike = player.clone();
    let config_dislike = config.clone();
    let status_dislike = config_status.clone();
    let waves_dislike = waves.clone();
    ui.on_toggle_dislike(move || {
        let Some(ui) = ui_dislike.upgrade() else {
            return;
        };
        let queue = queue_dislike.borrow();
        let Some(item) = queue.current() else {
            remember_note(
                &ui,
                &player_dislike.borrow(),
                &hub_dislike,
                &status_dislike,
                "Нет трека",
            );
            return;
        };
        if item.id.is_empty() && item.listen_ref.is_empty() {
            remember_note(
                &ui,
                &player_dislike.borrow(),
                &hub_dislike,
                &status_dislike,
                "У трека нет идентификатора библиотеки или ссылки на каталог",
            );
            return;
        }
        if hub_dislike.pending_dislikes.borrow().iter().any(|(t, _)| t.matches(&item.id, &item.listen_ref)) {
            return;
        }
        let marks = hub_dislike.marks.borrow();
        let existing = marks.disliked.iter().find(|t| t.matches(&item.id, &item.listen_ref));
        let was = existing.is_some();
        let track = hub::DislikedTrack {
            id: if item.id.is_empty() { existing.map(|t| t.id.clone()).unwrap_or_default() } else { item.id.clone() },
            reference: if item.listen_ref.is_empty() { existing.map(|t| t.reference.clone()).unwrap_or_default() } else { item.listen_ref.clone() },
        };
        drop(marks);
        hub_dislike.pending_dislikes.borrow_mut().push((track.clone(), !was));
        let artist = item.artist.clone();
        let title = item.title.clone();
        if !was {
            note_wave_leave(&player_dislike.borrow(), item, &hub_dislike, false);
        }
        drop(queue);
        if was {
            paint_track_marks(&ui, &queue_dislike.borrow(), &hub_dislike);
        } else {
            let moved = queue_dislike.borrow_mut().next();
            if moved {
                jump(
                    &ui,
                    &player_dislike,
                    &queue_dislike,
                    &config_dislike,
                    &status_dislike,
                    &waves_dislike,
                    &hub_dislike,
                    true,
                    Start::Auto,
                );
            } else {
                paint_track_marks(&ui, &queue_dislike.borrow(), &hub_dislike);
            }
        }
        let client = Arc::clone(&hub_dislike.hub);
        let events = Arc::clone(&hub_dislike.events);
        std::thread::spawn(move || {
            let result = if was {
                client.undislike_song(&track).map(|()| None)
            } else {
                client.dislike_song(&track, &artist, &title).map(Some)
            };
            push_event(&events, HubEvent::SongDislike { track, result });
        });
    });

    let ui_album_like = ui.as_weak();
    let hub_album_like = hub_state.clone();
    let browser_album_like = browser.clone();
    let queue_album_like = queue.clone();
    ui.on_toggle_album_like(move || {
        let Some(ui) = ui_album_like.upgrade() else {
            return;
        };
        let id = hub_album_like.album_id.borrow().clone();
        if id.is_empty() {
            return;
        }
        offline::toggle_album(&hub_album_like, &id);
        show_browser(&ui, &mut browser_album_like.borrow_mut(), &hub_album_like);
        paint_track_marks(&ui, &queue_album_like.borrow(), &hub_album_like);
    });

    let ui_star_row = ui.as_weak();
    let hub_star_row = hub_state.clone();
    let browser_star_row = browser.clone();
    let queue_star_row = queue.clone();
    ui.on_star_album(move |index| {
        if index < 0 {
            return;
        }
        let Some(ui) = ui_star_row.upgrade() else {
            return;
        };
        let album = browser_star_row
            .borrow()
            .visible_albums
            .get(index as usize)
            .cloned();
        let Some(album) = album else {
            return;
        };
        offline::toggle_album(&hub_star_row, &album.id);
        show_browser(&ui, &mut browser_star_row.borrow_mut(), &hub_star_row);
        paint_track_marks(&ui, &queue_star_row.borrow(), &hub_star_row);
    });

    let ui_catalog = ui.as_weak();
    let hub_catalog = hub_state.clone();
    ui.on_toggle_catalog(move || {
        let Some(ui) = ui_catalog.upgrade() else { return };
        let open = !hub_catalog.catalog_open.get();
        hub_catalog.catalog_open.set(open);
        ui.set_catalog_open(open);
        ui.invoke_search_edited(ui.get_search());
    });

    let ui_source = ui.as_weak();
    let hub_source = hub_state.clone();
    ui.on_check_source(move |index| {
        let (Some(ui), Ok(index)) = (ui_source.upgrade(), usize::try_from(index)) else { return };
        let mut hits = hub_source.hits.borrow_mut();
        let Some(hit) = hits.get_mut(index) else { return };
        if hit.kind != hub::HitKind::Track || !hit.availability.can_check() || hit.reference.is_empty() { return; }
        update_hit_availability(&ui, index, hit, hub::Availability::Checking);
        let reference = hit.reference.clone();
        let client = Arc::clone(&hub_source.hub);
        let events = Arc::clone(&hub_source.events);
        let ticket = hub_source.search_generation.get();
        std::thread::spawn(move || {
            let availability = client.check_availability(&reference);
            push_event(&events, HubEvent::SourceChecked { ticket, index, reference, availability });
        });
    });

    let ui_hit = ui.as_weak();
    let hub_hit = hub_state.clone();
    let queue_hit = queue.clone();
    let player_hit = player.clone();
    let config_hit = config.clone();
    let status_hit = config_status.clone();
    let waves_hit = waves.clone();
    let browser_hit = browser.clone();
    ui.on_pick_hit(move |index| {
        if index < 0 {
            return;
        }
        let Some(ui) = ui_hit.upgrade() else {
            return;
        };
        let hit = hub_hit.hits.borrow().get(index as usize).cloned();
        let Some(hit) = hit else {
            return;
        };
        match hit.kind {
            hub::HitKind::Album if hit.owned => {
                let album = {
                    let browser = browser_hit.borrow();
                    let mut matching = browser.catalog.albums.iter().filter(|album| {
                        album.name.trim().eq_ignore_ascii_case(hit.title.trim())
                            && album.artist.trim().eq_ignore_ascii_case(hit.artist.trim())
                    });
                    let first = matching.next().cloned();
                    if matching.next().is_none() { first } else { None }
                };
                if let Some(album) = album {
                    open_album(&ui, &hub_hit, &config_hit, &album.id, &album.name, &album.artist, &album.cover_id);
                } else {
                    // Missing or ambiguous local editions: show library results, never guess.
                    hub_hit.catalog_open.set(false);
                    ui.set_catalog_open(false);
                    ui.set_search(hit.title.clone().into());
                    ui.invoke_set_mode(2);
                    ui.invoke_search_edited(hit.title.into());
                }
            }
            hub::HitKind::Album => {
                download_catalog_hit(&ui, &player_hit.borrow(), &hub_hit, &status_hit, hit);
            }
            hub::HitKind::Track => {
                let Some(item) = catalog_track(hit) else {
                    remember_note(
                        &ui,
                        &player_hit.borrow(),
                        &hub_hit,
                        &status_hit,
                        "Нет ссылки для прослушивания трека",
                    );
                    return;
                };
                *hub_hit.album_id.borrow_mut() = String::new();
                cancel_queue_load(&ui, &hub_hit);
                let moved = queue_hit.borrow_mut().play_inserted(item, "search");
                jump(
                    &ui,
                    &player_hit,
                    &queue_hit,
                    &config_hit,
                    &status_hit,
                    &waves_hit,
                    &hub_hit,
                    moved,
                    Start::Manual,
                );
            }
        }
    });

    let ui_download = ui.as_weak();
    let hub_download = hub_state.clone();
    let player_download = player.clone();
    let status_download = config_status.clone();
    ui.on_download_hit(move |index| {
        let Some(ui) = ui_download.upgrade() else { return };
        let hit = hub_download.hits.borrow().get(index as usize).cloned();
        if let Some(hit) = hit {
            download_catalog_hit(&ui, &player_download.borrow(), &hub_download, &status_download, hit);
        }
    });

    let ui_mode = ui.as_weak();
    let hub_mode = hub_state.clone();
    ui.on_set_mode(move |mode| {
        let mode = mode.clamp(0, 3);
        if let Some(ui) = ui_mode.upgrade() {
            if ui.get_music_mode() { return; }
            let Some((position, _)) = hub_mode.ultra.expanded_geometry(&ui) else { return };
            mode_position(&hub_mode, ui.get_mode()).set(Some((position.x, position.y)));
            ui.set_tucked(false);
            ui.set_mode(mode_from_index(mode));
            let size = preset_size(&ui, mode);
            set_window_size(&ui, size);
            let saved = mode_position(&hub_mode, ui.get_mode()).get();
            let target = saved.map_or(position, |(x, y)| slint::LogicalPosition::new(x, y));
            position_in_monitor(&ui, target, size);
        }
    });

    let ui_keys = ui.as_weak();
    let player_keys = player.clone();
    let queue_keys = queue.clone();
    let config_keys = config.clone();
    let status_keys = config_status.clone();
    let waves_keys = waves.clone();
    let hub_keys = hub_state.clone();
    ui.on_shortcut(move |text, control, alt, shift, meta| {
        let Some(command) = commands::shortcut_command(&text, control, alt, shift, meta) else {
            return false;
        };
        let Some(ui) = ui_keys.upgrade() else {
            return false;
        };
        dispatch(
            &ui,
            &player_keys,
            &queue_keys,
            &config_keys,
            &status_keys,
            &waves_keys,
            &hub_keys,
            command,
        );
        true
    });

    let (media_tx, media_rx) = mpsc::channel();
    // Linux attaches MPRIS now. Windows has no HWND until the event loop shows the window.
    #[cfg(target_os = "windows")]
    let media_tx_win = media_tx.clone();
    let media = Rc::new(RefCell::new(media_keys::attach(media_tx, None)));
    let ui_tick = ui.as_weak();
    let settings_tick = tools.as_weak();
    let player_tick = player.clone();
    let queue_tick = queue.clone();
    let config_tick = config.clone();
    let status_tick = config_status.clone();
    let waves_tick = waves.clone();
    let hub_tick = hub_state.clone();
    let browser_tick = browser.clone();
    let media_tick = media.clone();
    let place_watch = Rc::new(RefCell::new(PlaceWatch {
        started: Instant::now(),
        last: None,
        loaded_xy: session.map(|place| (place.x, place.y)),
    }));
    let watch_tick = place_watch.clone();
    let media_watch = Rc::new(RefCell::new(MediaWatch::default()));
    let media_watch_tick = media_watch.clone();
    let tray = PlayerTray::new()?;
    let studio_owner = ui.as_weak();
    tray.on_open_studio(move || {
        if let Some(ui) = studio_owner.upgrade() { ui.invoke_open_studio(0); }
    });
    tray.set_tray_icon(tray_icon());
    let mut shell = windows_shell::bind(&ui, &tray);
    let lyric_tools = tools.as_weak();
    tray.on_toggle_lyrics(move || {
        if let Some(tools) = lyric_tools.upgrade() { tools.invoke_toggle_lyrics(); }
    });
    let timer = slint::Timer::default();
    let playback_context = feature_context.clone();
    let mut playback_flow = playback_flow::State::default();
    #[cfg(target_os = "windows")]
    let mut windows_media_tried = false;
    #[cfg(windows)]
    let mut mini_pin = mini_pin::MiniPin::default();
    #[cfg(windows)]
    let mut glass_window = None;
    #[cfg(windows)]
    let mut stripped_caption = None;
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(200),
        move || {
            #[cfg(windows)]
            if let Some(ui) = ui_tick.upgrade() {
                let hwnd = if ui.window().is_visible() { window_hwnd(&ui) } else { None };
                if glass_window != hwnd {
                    glass_window = hwnd;
                    ui.set_glass(hwnd.is_some_and(enable_acrylic));
                }
                if let Some(hwnd) = hwnd.filter(|_| !ui.get_music_mode()) {
                    let ultra = ui.get_mode() == Mode::Ultra;
                    if ultra || stripped_caption == Some(hwnd) {
                        sync_ultra_caption(hwnd, ultra);
                        stripped_caption = ultra.then_some(hwnd);
                    }
                }
                mini_pin.sync(hwnd, ui.get_compact() && !ui.get_music_mode(), mini_pin::explorer::set_pinned);
                if let Some(hwnd) = hwnd.filter(|_| !windows_media_tried) {
                    windows_media_tried = true;
                    *media_tick.borrow_mut() = media_keys::attach(media_tx_win.clone(), Some(hwnd));
                }
            }
            while let Ok(command) = media_rx.try_recv() {
                if let Some(ui) = ui_tick.upgrade() {
                    dispatch(
                        &ui,
                        &player_tick,
                        &queue_tick,
                        &config_tick,
                        &status_tick,
                        &waves_tick,
                        &hub_tick,
                        command,
                    );
                }
            }
            playback_flow.tick(&playback_context);
            stream_details.tick();
            if let Some(ui) = ui_tick.upgrade() {
                hub_tick.ultra.tick(&ui);
                if ui.get_compact() {
                    use slint::winit_030::WinitWindowAccessor;
                    ui.set_settings_focused(settings_tick.upgrade().is_some_and(|dialog| {
                        dialog.window().is_visible() && dialog.window().with_winit_window(|w| w.has_focus()).unwrap_or(false)
                    }));
                }
                apply_hub_events(
                    &ui,
                    &hub_tick,
                    &browser_tick,
                    &queue_tick,
                    &player_tick,
                    &config_tick,
                    &waves_tick,
                    &status_tick,
                );
                poll_mix(&hub_tick);
                let player = player_tick.borrow();
                let snapshot = player.snapshot();
                hub_tick.listening.borrow_mut().tick(&snapshot, &queue_tick.borrow(), &hub_tick);
                ui.set_private_listening(hub_tick.private_mode.get() || hub_tick.listening.borrow().private_attempt());
                maybe_extend_wave(&hub_tick, &queue_tick.borrow());
                push_playback(&ui, &snapshot);
                shell.sync(&ui);
                show_status(&ui, &player, &hub_tick, &status_tick);
                let playing = snapshot.playing;
                if playing != hub_tick.was_playing.get() {
                    hub_tick.was_playing.set(playing);
                    refresh_home(&ui, &hub_tick, playing);
                }
                publish_media(
                    &mut media_tick.borrow_mut(),
                    &ui,
                    &player,
                    &mut media_watch_tick.borrow_mut(),
                );
                record_playback(&ui, &hub_tick, &queue_tick.borrow(), &snapshot, false);
                remember_place(&ui, &mut watch_tick.borrow_mut(), &hub_tick);
            }
        },
    );

    let click_origin = Instant::now();
    let last_click = Rc::new(Cell::new(None::<u128>));
    let ui_tray_click = ui.as_weak();
    tray.on_icon_clicked(move || {
        let now = click_origin.elapsed().as_millis();
        let (restore, next) = commands::tray_click(last_click.get(), now);
        last_click.set(next);
        if restore {
            if let Some(ui) = ui_tray_click.upgrade() {
                reveal(&ui);
            }
        }
    });
    let ui_show = ui.as_weak();
    tray.on_show_window(move || {
        if let Some(ui) = ui_show.upgrade() {
            reveal(&ui);
        }
    });
    let ui_quit = ui.as_weak();
    let tray_quit = tray.as_weak();
    let hub_quit = hub_state.clone();
    tray.on_quit(move || shutdown(&ui_quit, &tray_quit, &hub_quit));

    let ui_min = ui.as_weak();
    ui.on_minimize(move || {
        if let Some(ui) = ui_min.upgrade() {
            let _ = ui.hide();
        }
    });
    let ui_close_btn = ui.as_weak();
    let tray_close_btn = tray.as_weak();
    let hub_close_btn = hub_state.clone();
    ui.on_close_window(move || shutdown(&ui_close_btn, &tray_close_btn, &hub_close_btn));

    let ui_close = ui.as_weak();
    let tray_close = tray.as_weak();
    let hub_close = hub_state.clone();
    ui.window().on_close_requested(move || {
        shutdown(&ui_close, &tray_close, &hub_close);
        slint::CloseRequestResponse::HideWindow
    });

    if !config.loaded || config.user.is_empty() || config.password.is_empty() {
        // The primary monitor is available only after winit creates the player window.
        use slint::winit_030::WinitWindowAccessor;
        let player_window = ui.as_weak();
        let settings = tools.as_weak();
        slint::spawn_local(async move {
            if let (Some(ui), Some(tools)) = (player_window.upgrade(), settings.upgrade()) {
                if ui.window().winit_window().await.is_err() { return; }
                tools.set_active_panel(7);
                let _ = show_centered(&ui, &tools);
            }
        }).map_err(|e| slint::PlatformError::Other(e.to_string()))?;
    }
    let _track_notice = track_notice::bind(&feature_context)?;
    let result = ui.run();
    record_playback(&ui, &hub_state, &queue.borrow(), &player.borrow().snapshot(), true);
    result
}

fn show_centered(ui: &AppWindow, dialog: &impl ComponentHandle) -> Result<(), slint::PlatformError> {
    use slint::winit_030::{winit::dpi::PhysicalPosition, WinitWindowAccessor};

    let was_visible = dialog.window().is_visible();
    dialog.show()?;
    let monitor = ui.window().with_winit_window(|window| window.current_monitor()).flatten();
    dialog.window().with_winit_window(|window| {
        if !was_visible {
            if let Some(monitor) = monitor {
                let origin = monitor.position();
                let screen = monitor.size();
                let dialog = window.outer_size();
                // Keep all coordinates physical, including negative secondary-monitor origins.
                window.set_outer_position(PhysicalPosition::new(
                    origin.x + (screen.width.saturating_sub(dialog.width) / 2) as i32,
                    origin.y + (screen.height.saturating_sub(dialog.height) / 2) as i32,
                ));
            }
        }
        window.set_minimized(false);
        window.focus_window();
    });
    Ok(())
}

struct PlaceWatch {
    started: Instant,
    last: Option<window_place::Place>,
    loaded_xy: Option<(f32, f32)>,
}

fn remember_place(ui: &AppWindow, watch: &mut PlaceWatch, hub: &HubState) {
    // The first moments report 0,0 before the window manager applies the restored position.
    if watch.started.elapsed() < Duration::from_millis(700) {
        return;
    }
    let Some(mut place) = current_place(ui, hub) else {
        return;
    };
    let pos = ui.window().position();
    if pos.x == 0 && pos.y == 0 && watch.last.is_none() {
        match watch.loaded_xy {
            Some((x, y)) => {
                place.x = x;
                place.y = y;
            }
            None => return,
        }
    }
    if watch.last.is_some_and(|last| window_place::same(last, place)) {
        return;
    }
    watch.last = Some(place);
    window_place::save(place);
}

fn save_place(ui: &AppWindow, hub: &HubState) {
    if let Some(place) = current_place(ui, hub) {
        window_place::save(place);
    }
}

fn window_geometry(ui: &AppWindow) -> Option<(slint::LogicalPosition, slint::LogicalSize)> {
    let scale = ui.window().scale_factor();
    if scale <= 0.0 || ui.window().is_fullscreen() { return None; }
    let pos = ui.window().position().to_logical(scale);
    let size = ui.window().size().to_logical(scale);
    (size.width >= 1.0 && size.height >= 1.0).then_some((pos, size))
}

fn mode_position(hub: &HubState, mode: Mode) -> &Cell<Option<(f32, f32)>> {
    match mode {
        Mode::Ultra => &hub.ultra.position,
        Mode::Mini => &hub.mini_position,
        Mode::Medium | Mode::Large => &hub.normal_position,
    }
}

fn current_place(ui: &AppWindow, hub: &HubState) -> Option<window_place::Place> {
    let (pos, size) = if ui.get_music_mode() {
        hub.windowed_geometry.get()
    } else {
        hub.ultra.expanded_geometry(ui)
    }?;
    mode_position(hub, ui.get_mode()).set(Some((pos.x, pos.y)));
    Some(window_place::Place {
        x: pos.x,
        y: pos.y,
        mode: Some(mode_index(ui.get_mode())),
        width: Some(size.width),
        height: Some(size.height),
        large_queue_width: Some(ui.get_large_queue_width()),
        volume: Some(ui.get_volume()),
        eq_on: Some(ui.get_eq_on()),
        eq_open: Some(ui.get_eq_open()),
        visualizer_mode: ui.get_visualizer_mode(),
        appearance: ui.global::<Theme>().get_look(),
        preamp: Some(ui.get_preamp()),
        bands: Some(bands_from_ui(ui)),
        ultra_position: hub.ultra.position.get(),
        mini_position: hub.mini_position.get(),
        normal_position: hub.normal_position.get(),
    })
}


fn apply_session(ui: &AppWindow, session: Option<window_place::Place>) {
    let mode = session
        .and_then(|place| place.mode)
        .unwrap_or(0)
        .clamp(0, 3);
    ui.set_mode(mode_from_index(mode));
    if let Some(place) = session {
        ui.set_eq_open(place.eq_open.unwrap_or(false));
        ui.set_visualizer_mode(place.visualizer_mode);
        if let Some(width) = place.large_queue_width {
            ui.set_large_queue_width(width);
        }
    }
    if let Some((width, height)) = session.filter(|_| ui.get_mode() != Mode::Ultra)
        .and_then(|place| window_place::usable_size(place.width, place.height))
    {
        ui.window().set_size(slint::LogicalSize::new(width, height.max(ui.get_layout_min_height())));
    } else {
        ui.window().set_size(preset_size(ui, mode));
    }
    if let Some(place) = session {
        ui.window()
            .set_position(slint::LogicalPosition::new(place.x, place.y));
    }
}

fn mode_index(mode: Mode) -> i32 {
    match mode {
        Mode::Mini => 0,
        Mode::Medium => 1,
        Mode::Large => 2,
        Mode::Ultra => 3,
    }
}

fn mode_from_index(mode: i32) -> Mode {
    match mode {
        0 => Mode::Mini,
        1 => Mode::Medium,
        3 => Mode::Ultra,
        _ => Mode::Large,
    }
}

#[derive(Default)]
struct MediaWatch {
    volume: f32,
    playing: bool,
    idle: bool,
    title: String,
    ready: bool,
}

#[cfg(target_os = "windows")]
fn window_hwnd(ui: &AppWindow) -> Option<isize> {
    use raw_window_handle::HasWindowHandle;
    let handle = ui.window().window_handle();
    let raw = handle.window_handle().ok()?;
    match raw.as_raw() {
        raw_window_handle::RawWindowHandle::Win32(win) => Some(win.hwnd.get()),
        _ => None,
    }
}

#[cfg(windows)]
fn sync_ultra_caption(hwnd: isize, ultra: bool) {
    use windows_sys::Win32::{Foundation::HWND, UI::WindowsAndMessaging::{
        GetWindowLongW, SetWindowLongW, SetWindowPos, GWL_STYLE, WS_CAPTION,
        SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    }};

    // Winit hides the title bar via WM_NCCALCSIZE but keeps WS_CAPTION for Snap.
    // DWM can still paint its buttons through the acrylic strip. Winit rewrites
    // the style on topmost/fullscreen changes, so only flush actual changes.
    let hwnd = hwnd as HWND;
    // SAFETY: the visible player owns this HWND on the UI thread.
    unsafe {
        let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
        let next = if ultra { style & !WS_CAPTION } else { style | WS_CAPTION };
        if style != next {
            SetWindowLongW(hwnd, GWL_STYLE, next as i32);
            SetWindowPos(hwnd, std::ptr::null_mut(), 0, 0, 0, 0,
                SWP_FRAMECHANGED | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER);
        }
    }
}

#[cfg(windows)]
fn enable_acrylic(hwnd: isize) -> bool {
    use windows_sys::Win32::{Foundation::HWND, Graphics::Dwm::*, UI::Controls::MARGINS};

    // Winit creates a transparent, frameless surface. Only expose its alpha
    // if DWM accepts the material AND extends it behind the whole client area.
    let margins = MARGINS { cxLeftWidth: -1, cxRightWidth: -1, cyTopHeight: -1, cyBottomHeight: -1 };
    let attribute = |name: i32, value: i32| {
        // SAFETY: the visible player owns this HWND on this thread. Both DWM
        // attributes take a 32-bit value, read synchronously during the call.
        unsafe {
            DwmSetWindowAttribute(hwnd as HWND, name as u32, std::ptr::from_ref(&value).cast(),
                std::mem::size_of_val(&value) as u32) >= 0
        }
    };
    if !attribute(DWMWA_SYSTEMBACKDROP_TYPE, DWMSBT_TRANSIENTWINDOW) { return false; }
    attribute(DWMWA_USE_IMMERSIVE_DARK_MODE, 1);
    // SAFETY: same HWND, and margins lives for the duration of the call.
    unsafe { DwmExtendFrameIntoClientArea(hwnd as HWND, &margins) >= 0 }
}

fn publish_media(
    media: &mut Option<souvlaki::MediaControls>,
    ui: &AppWindow,
    player: &Player,
    watch: &mut MediaWatch,
) {
    let Some(media) = media.as_mut() else {
        return;
    };
    let volume = ui.get_volume();
    let playing = ui.get_playing();
    let idle = player.is_idle();
    let title = ui.get_track_title().to_string();
    if !watch.ready || (volume - watch.volume).abs() > 0.01 {
        if publish_volume(media, volume) {
            watch.volume = volume;
        }
    }
    if !watch.ready || playing != watch.playing || idle != watch.idle {
        let playback = if playing {
            souvlaki::MediaPlayback::Playing { progress: None }
        } else if idle {
            souvlaki::MediaPlayback::Stopped
        } else {
            souvlaki::MediaPlayback::Paused { progress: None }
        };
        if media.set_playback(playback).is_ok() {
            watch.playing = playing;
            watch.idle = idle;
        }
    }
    if title != watch.title && !title.is_empty() && title != "Нет трека" {
        let artist = ui.get_track_artist().to_string();
        let album = ui.get_track_album().to_string();
        let _ = media.set_metadata(souvlaki::MediaMetadata {
            title: Some(title.as_str()),
            artist: Some(artist.as_str()),
            album: Some(album.as_str()),
            cover_url: None,
            duration: None,
        });
        watch.title = title;
    }
    watch.ready = true;
}

/// souvlaki 0.8 publishes volume on MPRIS. Its Windows backend has no `set_volume`.
fn publish_volume(media: &mut souvlaki::MediaControls, volume: f32) -> bool {
    #[cfg(not(target_os = "windows"))]
    {
        media.set_volume(f64::from(volume)).is_ok()
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (media, volume);
        true
    }
}

fn dispatch(
    ui: &AppWindow,
    player: &Rc<RefCell<Player>>,
    queue: &Rc<RefCell<queue::Queue>>,
    config: &navidrome::ServerConfig,
    status: &str,
    waves: &std::sync::Arc<wave::WaveHub>,
    hub: &HubState,
    command: commands::Command,
) {
    use commands::Command;
    match command {
        Command::Toggle => {
            if player.borrow().is_idle() {
                let _ = play_current(ui, player, queue, config, waves, hub, Start::Unknown);
            } else {
                player.borrow_mut().toggle();
            }
        }
        Command::Play => {
            let (idle, playing) = {
                let player = player.borrow();
                (player.is_idle(), player.snapshot().playing)
            };
            if idle {
                let _ = play_current(ui, player, queue, config, waves, hub, Start::Unknown);
            } else if !playing {
                player.borrow_mut().toggle();
            }
        }
        Command::Pause => player.borrow_mut().set_paused(true),
        Command::Stop => {
            record_playback(ui, hub, &queue.borrow(), &player.borrow().snapshot(), false);
            player.borrow_mut().stop();
        }
        Command::Next => {
            if let Some(item) = queue.borrow().current().cloned() {
                note_wave_leave(&player.borrow(), &item, hub, false);
            }
            let moved = queue.borrow_mut().next();
            jump(ui, player, queue, config, status, waves, hub, moved, Start::Auto);
            return;
        }
        Command::Previous => {
            if let Some(item) = queue.borrow().current().cloned() {
                note_wave_leave(&player.borrow(), &item, hub, false);
            }
            let moved = queue.borrow_mut().prev();
            jump(ui, player, queue, config, status, waves, hub, moved, Start::Auto);
            return;
        }
        Command::VolumeUp | Command::VolumeDown | Command::SetVolume(_) => {
            let before = player.borrow().snapshot();
            if let Some(volume) = commands::volume_after(before.volume, command) {
                hub.listening.borrow_mut().volume(&before, volume);
                player.borrow_mut().set_volume(volume);
            }
        }
    }
    let player = player.borrow();
    push_playback(ui, &player.snapshot());
    show_status(ui, &player, hub, status);
}

fn shutdown(ui: &slint::Weak<AppWindow>, tray: &slint::Weak<PlayerTray>, hub: &HubState) {
    if let Some(ui) = ui.upgrade() {
        save_place(&ui, hub);
        let _ = ui.hide();
    }
    if let Some(tray) = tray.upgrade() {
        let _ = tray.hide();
    }
    let _ = slint::quit_event_loop();
}

fn reveal(ui: &AppWindow) {
    let _ = ui.show();
    ui.window().set_minimized(false);
    ui.invoke_wake_ultra();
}

fn load_wave(
    ui: &AppWindow, waves: &std::sync::Arc<wave::WaveHub>, queue: &queue::Queue,
    hub: &HubState, target: Option<(String, String)>,
) {
    let source = queue.current().zip(target).map(|(item, (target, cookie))| {
        wave::Source::new(item, target, cookie, hub.recordings.borrow().selected(item))
    });
    show_wave(ui, waves.load(source));
}

struct WaveModel { data: Arc<wave::Envelope>, spectral: bool }

impl slint::Model for WaveModel {
    type Data = f32;
    fn row_count(&self) -> usize { self.data.levels.len() }
    fn row_data(&self, row: usize) -> Option<f32> {
        if self.spectral { self.data.color.get(row).map(|&v| (f32::from(v) - 128.) / 127.) }
        else { self.data.levels.get(row).copied() }
    }
    fn model_tracker(&self) -> &dyn slint::ModelTracker { &() }
}

fn show_wave(ui: &AppWindow, update: wave::Update) {
    wave::show_parts(ui, &update);
    let (model, color, message) = match update {
        wave::Update::Loading => (Default::default(), Default::default(), "Загрузка волны…"),
        wave::Update::Cleared => (Default::default(), Default::default(), ""),
        wave::Update::Unavailable => (Default::default(), Default::default(), "Нет данных волны"),
        wave::Update::Ready(data) => (
            slint::ModelRc::new(WaveModel { data: data.clone(), spectral: false }),
            slint::ModelRc::new(WaveModel { data, spectral: true }), ""),
    };
    ui.global::<SignalWave>().set_balance(color);
    ui.set_wave(model);
    ui.set_wave_message(message.into());
}

fn tray_icon() -> slint::Image {
    let png = include_bytes!("../assets/icon.png");
    let image = image::load_from_memory(png)
        .expect("embedded app icon")
        .resize(64, 64, image::imageops::FilterType::Lanczos3)
        .into_rgba8();
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        image.as_raw(),
        image.width(),
        image.height(),
    );
    slint::Image::from_rgba8(buffer)
}

fn push_playback(ui: &AppWindow, state: &player::PlaybackState) {
    use player::PlaybackPhase;
    ui.set_playing(state.playing);
    ui.set_playback_paused(state.phase == PlaybackPhase::Paused);
    ui.set_position(state.position_s);
    ui.set_duration(state.duration_s);
    ui.set_volume(state.volume);
    ui.set_seek_enabled(state.seekable);
    ui.set_playback_busy(matches!(state.phase, PlaybackPhase::Loading | PlaybackPhase::Buffering));
    ui.set_playback_error(state.phase == PlaybackPhase::Error);
    let message = match state.phase {
        PlaybackPhase::Idle if ui.get_queue_busy() => "Загрузка очереди…",
        PlaybackPhase::Idle => "Выберите трек",
        PlaybackPhase::Loading if state.resolving_source => "Ищу файл…",
        PlaybackPhase::Loading => "Загрузка аудио…",
        PlaybackPhase::Buffering => "Загружаю аудио в буфер…",
        PlaybackPhase::Playing => "",
        PlaybackPhase::Paused => "Пауза",
        PlaybackPhase::Stopped => "Остановлено",
        PlaybackPhase::Ended => "Конец очереди",
        PlaybackPhase::Error => "Не удалось воспроизвести трек",
    };
    ui.set_playback_message(message.into());
    let position_known = matches!(state.phase,
        PlaybackPhase::Playing | PlaybackPhase::Paused | PlaybackPhase::Buffering);
    ui.set_time_label(if position_known { clock(state.position_s) } else { "—:—".into() }.into());
    let duration = state.duration_s;
    ui.set_duration_label(if duration > 0.0 { clock(duration) } else { "—:—".into() }.into());
}

fn preset_size(ui: &AppWindow, mode: i32) -> slint::LogicalSize {
    // Presets include the title strip; the equalizer expands the same window.
    let (width, mut height) = match mode {
        0 => (560.0, 150.0),
        1 => (460.0, 668.0),
        3 => return slint::LogicalSize::new(380.0, 64.0),
        _ => (1180.0, 760.0),
    };
    if ui.get_eq_open() {
        height += ui.get_eq_panel_height();
    }
    slint::LogicalSize::new(width, height)
}

fn set_window_size(ui: &AppWindow, size: slint::LogicalSize) {
    use slint::winit_030::{winit::dpi::LogicalSize, WinitWindowAccessor};
    // Slint publishes layout constraints after this callback. Without the new
    // minimum first, the WM clamps a compact resize to the old large layout.
    let minimum = LogicalSize::new(ui.get_layout_min_width(), ui.get_layout_min_height());
    ui.window().with_winit_window(|window| window.set_min_inner_size(Some(minimum)));
    ui.window().set_size(size);
}

fn position_in_monitor(ui: &AppWindow, target: slint::LogicalPosition, size: slint::LogicalSize) {
    use slint::winit_030::{winit::dpi::PhysicalPosition, WinitWindowAccessor};
    let target = target.to_physical(ui.window().scale_factor());
    ui.window().with_winit_window(|window| {
        let monitor = window.available_monitors().find(|m| {
            let origin = m.position();
            let area = m.size();
            (origin.x..origin.x + area.width as i32).contains(&target.x)
                && (origin.y..origin.y + area.height as i32).contains(&target.y)
        }).or_else(|| window.current_monitor());
        if let Some(monitor) = monitor {
            let (origin, area) = window_place::work_area(&monitor);
            let size = size.to_physical(monitor.scale_factor() as f32);
            window.set_outer_position(PhysicalPosition::new(
                target.x.clamp(origin.x, origin.x + area.width.saturating_sub(size.width) as i32),
                target.y.clamp(origin.y, origin.y + area.height.saturating_sub(size.height) as i32),
            ));
        }
    });
}

fn set_eq_open(ui: &AppWindow, open: bool) {
    if ui.get_eq_open() == open {
        return;
    }
    let scale = ui.window().scale_factor();
    let size = ui.window().size().to_logical(scale);
    ui.set_eq_open(open);
    if scale <= 0.0 || size.height < 1.0 {
        return;
    }
    let delta = if open {
        ui.get_eq_panel_height()
    } else {
        -ui.get_eq_panel_height()
    };
    let height = (size.height + delta).clamp(ui.get_layout_min_height(), 4000.0);
    set_window_size(ui, slint::LogicalSize::new(size.width, height));
}

fn show_bands(ui: &AppWindow, bands: &[f32; 10]) {
    let model = ui.get_bands();
    if let Some(rows) = model.as_any().downcast_ref::<slint::VecModel<f32>>() {
        if rows.row_count() == bands.len() {
            for (index, gain) in bands.iter().enumerate() {
                rows.set_row_data(index, *gain);
            }
            return;
        }
    }
    ui.set_bands(slint::ModelRc::from(Rc::new(slint::VecModel::from(
        bands.to_vec(),
    ))));
}

fn set_band_row(ui: &AppWindow, index: usize, gain: f32) {
    let model = ui.get_bands();
    if let Some(rows) = model.as_any().downcast_ref::<slint::VecModel<f32>>() {
        rows.set_row_data(index, gain);
    }
}

fn bands_from_ui(ui: &AppWindow) -> [f32; 10] {
    let model = ui.get_bands();
    let mut bands = [0.0; 10];
    for (index, band) in bands.iter_mut().enumerate() {
        if let Some(gain) = model.row_data(index) {
            *band = eq::clamp_db(gain);
        }
    }
    bands
}

fn track_label(target: &str) -> (String, String) {
    let tail = target.rsplit(['/', '\\']).next().unwrap_or(target);
    let tail = tail.split('?').next().unwrap_or(tail);
    let title = if tail.is_empty() { target } else { tail };
    let ext = title
        .rsplit_once('.')
        .map(|(_, ext)| ext.to_ascii_uppercase())
        .unwrap_or_default();
    let meta =
        if !ext.is_empty() && ext.len() <= 5 && ext.chars().all(|ch| ch.is_ascii_alphanumeric()) {
            ext
        } else {
            String::new()
        };
    (title.to_string(), meta)
}

fn clock(seconds: f32) -> String {
    let total = seconds.max(0.0) as u32;
    format!("{}:{:02}", total / 60, total % 60)
}

struct Browser {
    catalog: navidrome::Catalog,
    shown: navidrome::Catalog,
    artist_id: String,
    query: String,
    artist_ticket: u64,
    credits: HashSet<String>,
    visible_albums: Vec<navidrome::Album>,
}

impl Browser {
    fn empty() -> Self {
        let empty = navidrome::Catalog {
            artists: Vec::new(),
            albums: Vec::new(),
        };
        Self {
            catalog: empty.clone(),
            shown: empty,
            artist_id: String::new(),
            query: String::new(),
            artist_ticket: 0,
            credits: HashSet::new(),
            visible_albums: Vec::new(),
        }
    }

    fn select_artist(&mut self, ui: &AppWindow, id: String) {
        self.artist_ticket = self.artist_ticket.wrapping_add(1);
        self.credits.clear();
        ui.set_artist_note(if id.is_empty() { "" } else { "Ищем совместные записи…" }.into());
        self.artist_id = id;
    }

    fn artist_name(&self) -> String {
        self.catalog
            .artists
            .iter()
            .chain(self.shown.artists.iter())
            .find(|artist| artist.id == self.artist_id)
            .map(|artist| artist.name.clone())
            .unwrap_or_default()
    }
}

fn show_status(ui: &AppWindow, player: &Player, hub: &HubState, fallback: &str) {
    let text = if player.notice().is_some() {
        player.status_or(fallback)
    } else {
        let note = hub.hub_note.borrow();
        if note.is_empty() {
            fallback.to_string()
        } else {
            note.clone()
        }
    };
    if ui.get_playback_error() {
        ui.set_playback_message(player.notice().unwrap_or("Не удалось воспроизвести трек").into());
    }
    ui.set_status(text.into());
}

fn remember_note(ui: &AppWindow, player: &Player, hub: &HubState, fallback: &str, text: &str) {
    *hub.hub_note.borrow_mut() = text.to_string();
    show_status(ui, player, hub, fallback);
}


fn spawn_catalog_search(hub: &HubState, ticket: u64, query: String) {
    let client = Arc::clone(&hub.hub);
    let events = Arc::clone(&hub.events);
    let library_only = !hub.catalog_open.get();
    std::thread::spawn(move || match client.search(&query, library_only) {
        Ok(hits) => push_event(&events, HubEvent::Hits { ticket, hits }),
        Err(message) => push_event(&events, HubEvent::Miss { ticket, message }),
    });
}

fn clear_catalog(ui: &AppWindow, hub: &HubState) {
    hub.hits.borrow_mut().clear();
    ui.set_hits(slint::ModelRc::default());
    ui.set_catalog_busy(false);
    ui.set_catalog_note("Введите название или исполнителя".into());
}

fn update_hit_availability(ui: &AppWindow, index: usize, hit: &mut hub::CatalogHit, availability: hub::Availability) {
    hit.availability = availability;
    let model = ui.get_hits();
    if let Some(mut row) = model.row_data(index) {
        row.availability = availability.label().into();
        row.can_check_source = availability.can_check();
        model.set_row_data(index, row);
    }
}

fn show_hits(ui: &AppWindow, hits: &[hub::CatalogHit]) {
    let rows = hits
        .iter()
        .enumerate()
        .map(|(index, hit)| CatalogHit {
            section: if index == 0 || hits[index - 1].kind != hit.kind {
                if hit.kind == hub::HitKind::Album { "АЛЬБОМЫ" } else { "ТРЕКИ" }
            } else {
                ""
            }.into(),
            is_album: hit.kind == hub::HitKind::Album,
            song_id: if hit.owned { hit.nd_song_id.as_str() } else { "" }.into(),
            title: hit.title.clone().into(),
            artist: hit.artist.clone().into(),
            detail: hit.detail.clone().into(),
            availability: if hit.kind == hub::HitKind::Track { hit.availability.label() } else { "" }.into(),
            can_check_source: hit.kind == hub::HitKind::Track && !hit.reference.is_empty() && hit.availability.can_check(),
            action: hit.action().into(),
            download_action: if hit.kind == hub::HitKind::Track && !hit.owned {
                if hit.downloading { "качается" } else { "скачать" }
            } else {
                ""
            }.into(),
            can_download: !hit.owned && !hit.downloading && !hit.reference.is_empty(),
        })
        .collect::<Vec<_>>();
    ui.set_hits(slint::ModelRc::from(Rc::new(slint::VecModel::from(rows))));
    let note = if hits.is_empty() {
        if ui.get_catalog_open() {
            format!("По запросу «{}» ничего не найдено.", ui.get_search().trim())
        } else {
            "Треков в библиотеке не найдено.".to_owned()
        }
    } else {
        format!("{} найдено", hits.len())
    };
    ui.set_catalog_note(note.into());
}

fn catalog_track(hit: hub::CatalogHit) -> Option<queue::Item> {
    if hit.kind != hub::HitKind::Track {
        return None;
    }
    let id = if hit.owned { hit.nd_song_id } else { String::new() };
    let listen_ref = hit.reference;
    if id.is_empty() && listen_ref.is_empty() {
        return None;
    }
    let meta = if id.is_empty() { "Поток из сети".into() } else { String::new() };
    Some(queue::Item {
        id,
        path: String::new(),
        listen_ref,
        title: hit.title,
        artist: hit.artist,
        album: hit.album,
        meta,
        duration_s: hit.duration_s,
    })
}

fn download_catalog_hit(
    ui: &AppWindow,
    player: &Player,
    hub: &HubState,
    status: &str,
    hit: hub::CatalogHit,
) {
    if hit.owned || hit.downloading {
        return;
    }
    if hit.reference.is_empty() {
        remember_note(ui, player, hub, status, "Нет ссылки для скачивания");
        return;
    }
    if let Some(row) = hub.hits.borrow_mut().iter_mut().find(|row| row.reference == hit.reference) {
        row.downloading = true;
    }
    show_hits(ui, &hub.hits.borrow());
    remember_note(ui, player, hub, status, "Отправляем в загрузки…");
    let client = Arc::clone(&hub.hub);
    let events = Arc::clone(&hub.events);
    std::thread::spawn(move || {
        let result = match hit.kind {
            hub::HitKind::Album => client.download_album(&hit.reference),
            hub::HitKind::Track => client.download_track(&hit.reference),
        };
        let failed = result.is_err();
        let message = result.unwrap_or_else(|message| message);
        push_event(&events, HubEvent::Download { reference: hit.reference, message, failed });
    });
}

fn track_liked(marks: &hub::Marks, item: &queue::Item) -> bool {
    if item.id.is_empty() {
        !item.listen_ref.is_empty() && marks.refs.contains(&item.listen_ref)
    } else {
        marks.songs.contains(&item.id)
    }
}

fn refresh_track_likes(ui: &AppWindow, queue: &queue::Queue, hub: &HubState) {
    paint_track_marks(ui, queue, hub);
    let marks = hub.marks.borrow();
    let rows = ui.get_queue();
    for (index, mut row) in rows.iter().enumerate() {
        if let Some(item) = queue.items().get(row.source as usize) {
            let liked = track_liked(&marks, item);
            if row.liked != liked {
                row.liked = liked;
                rows.set_row_data(index, row);
            }
        }
    }
    album_view::refresh_likes(ui, hub);
}

fn paint_track_marks(ui: &AppWindow, queue: &queue::Queue, hub: &HubState) {
    let item = queue.current();
    let marks = hub.marks.borrow();
    ui.set_liked(item.is_some_and(|item| track_liked(&marks, item)));
    ui.set_disliked(item.is_some_and(|item| {
        hub.pending_dislikes.borrow().iter()
            .find(|(t, _)| t.matches(&item.id, &item.listen_ref))
            .map(|(_, disliked)| *disliked)
            .unwrap_or_else(|| marks.disliked.iter().any(|t| t.matches(&item.id, &item.listen_ref)))
    }));
    let album_id = hub.album_id.borrow();
    ui.set_album_known(!album_id.is_empty());
    ui.set_album_liked(!album_id.is_empty() && marks.albums.contains(album_id.as_str()));
}

fn apply_hub_events(
    ui: &AppWindow,
    hub: &HubState,
    browser: &RefCell<Browser>,
    queue: &RefCell<queue::Queue>,
    player: &RefCell<Player>,
    config: &navidrome::ServerConfig,
    waves: &std::sync::Arc<wave::WaveHub>,
    status: &str,
) {
    let events = take_events(&hub.events);
    if events.is_empty() {
        return;
    }
    let mut refresh_marks = false;
    let mut refresh_hits = false;
    let mut refresh_rows = false;
    for event in events {
        match event {
            HubEvent::CatalogLoaded(result) => {
                hub.catalog_loading.set(false);
                let mut browser = browser.borrow_mut();
                match result {
                    Ok(catalog) => {
                        browser.catalog = catalog;
                        hub.catalog_error.borrow_mut().clear();
                    }
                    Err(message) => *hub.catalog_error.borrow_mut() = message,
                }
                if browser.query.is_empty() {
                    browser.shown = browser.catalog.clone();
                    ui.set_library_busy(false);
                    ui.set_library_error(hub.catalog_error.borrow().clone().into());
                    show_browser(ui, &mut browser, hub);
                } else if !browser.artist_id.is_empty() {
                    show_browser(ui, &mut browser, hub);
                }
            }
            HubEvent::ArtistCredits { ticket, result } => {
                let mut browser = browser.borrow_mut();
                if browser.artist_ticket != ticket { continue; }
                match result {
                    Ok(ids) => {
                        browser.credits = ids;
                        ui.set_artist_note(Default::default());
                        show_browser(ui, &mut browser, hub);
                    }
                    Err(message) => ui.set_artist_note(format!("Не удалось проверить совместные записи. {message}").into()),
                }
            }
            HubEvent::LibraryFound { ticket, result } => {
                if ticket != hub.search_generation.get() || hub.catalog_open.get() {
                    continue;
                }
                ui.set_library_busy(false);
                match result {
                    Ok(catalog) => {
                        browser.borrow_mut().shown = catalog;
                        ui.set_library_error(String::new().into());
                        show_browser(ui, &mut browser.borrow_mut(), hub);
                    }
                    Err(message) => ui.set_library_error(message.into()),
                }
            }
            HubEvent::AlbumLoaded { ticket, result } => {
                apply_album_result(ui, hub, ticket, result);
            }
            HubEvent::CardAlbum { request, result } => {
                context_actions::apply_card_album(ui, hub, player, queue, config, status, waves, request, result);
            }
            HubEvent::QueueLoaded { ticket, result } => {
                if ticket != hub.queue_generation.get() {
                    continue;
                }
                ui.set_queue_busy(false);
                match result {
                    Ok(library) => {
                        if let Some(item) = queue.borrow().current() {
                            note_wave_leave(&player.borrow(), item, hub, false);
                        }
                        hub.album_id.borrow_mut().clear();
                        clear_wave(hub);
                        let mut next = library_to_queue(library);
                        let moved = next.select(0);
                        next.inherit_preferences(&queue.borrow());
                        *queue.borrow_mut() = next;
                        if moved {
                            jump(ui, player, queue, config, status, waves, hub, true, Start::Auto);
                        } else {
                            player.borrow_mut().stop();
                            show_wave(ui, waves.load(None));
                            clear_track(ui);
                            show_queue(ui, &queue.borrow(), hub);
                        }
                    }
                    Err(message) => ui.set_queue_error(message.into()),
                }
            }
            HubEvent::Cover { id, pixels } => {
                hub.collages.finish(&id);
                let image = pixels.map(image_from_pixels);
                hub.covers.borrow_mut().finish(id.clone(), image.clone());
                if let Some(image) = image {
                    apply_cover(ui, hub, &queue.borrow(), &id, &image);
                }
                continue;
            }
            HubEvent::Marks(mut marks) => {
                offline::overlay(hub, &mut marks);
                *hub.marks.borrow_mut() = marks;
                refresh_marks = true;
            }
            HubEvent::Note(text) => {
                *hub.hub_note.borrow_mut() = text;
            }
            HubEvent::Hits { ticket, hits } => {
                if ticket == hub.search_generation.get() {
                    *hub.hits.borrow_mut() = hits;
                    if hub.catalog_open.get() { hub.hub_note.borrow_mut().clear(); }
                    ui.set_catalog_busy(false);
                    refresh_hits = true;
                }
            }
            HubEvent::SourceChecked { ticket, index, reference, availability } => {
                if hub.catalog_open.get() && ticket == hub.search_generation.get() {
                    if let Some(hit) = hub.hits.borrow_mut().get_mut(index).filter(|hit| hit.reference == reference) {
                        update_hit_availability(ui, index, hit, availability);
                    }
                }
            }
            HubEvent::Miss { ticket, message } => {
                if ticket == hub.search_generation.get() {
                    ui.set_catalog_busy(false);
                    ui.set_catalog_note(message.into());
                }
            }
            HubEvent::LikesChanged => ui.global::<ItemActions>().invoke_likes_changed(),
            HubEvent::SongDislike { track, result } => {
                hub.pending_dislikes.borrow_mut().retain(|(t, _)| t != &track);
                match result {
                    Ok(saved) => {
                        let mut marks = hub.marks.borrow_mut();
                        marks.disliked.retain(|t| !t.matches(&track.id, &track.reference));
                        if let Some(saved) = saved { marks.disliked.push(saved); }
                    }
                    Err(message) => *hub.hub_note.borrow_mut() = message,
                }
                refresh_marks = true;
            }
            HubEvent::Home(feed) => {
                *hub.feed.borrow_mut() = feed;
                hub.home_error.borrow_mut().clear();
                home::fetch_personal(hub);
            }
            HubEvent::HomeError(message) => {
                *hub.home_error.borrow_mut() = message;
                home::fetch_personal(hub);
            }
            HubEvent::Personal(event) => home::apply(ui, hub, browser, event),
            HubEvent::Mix(event) => mix_actions::apply_event(ui, hub, event),
            HubEvent::WaveStartFailed { ticket, message } => {
                if ticket == hub.queue_generation.get() {
                    hub.wave_busy.set(false);
                    *hub.hub_note.borrow_mut() = message;
                }
            }
            HubEvent::WaveStarted {
                ticket,
                batch,
                personal,
                origin,
            } => {
                if ticket != hub.queue_generation.get() {
                    continue;
                }
                hub.wave_busy.set(false);
                if install_wave(ui, hub, queue, batch, personal, origin) {
                    jump(ui, player, queue, config, status, waves, hub, true, Start::Auto);
                }
            }
            HubEvent::WaveMore(batch) => {
                if batch.session_id != hub.wave.borrow().id || !hub.wave.borrow().on() {
                    continue;
                }
                hub.wave.borrow_mut().asking = false;
                if batch.tracks.is_empty() && !hub.wave_busy.get() {
                    hub.hub_note.borrow_mut().clone_from(&batch.notice);
                }
                hub.wave.borrow_mut().preferences = batch.preferences;
                hub.wave.borrow_mut().notice = batch.notice;
                hub.wave.borrow_mut().retry_at = Some(Instant::now() + Duration::from_secs(3));
                hub.wave.borrow_mut().exhausted = batch.tracks.is_empty() && !batch.pending;
                // A live control change superseded this refill while it was in flight.
                if hub.wave.borrow().retuning { continue; }
                let at_end = {
                    let queue = queue.borrow();
                    queue.index().map(|index| index + 1 >= queue.items().len()).unwrap_or(false)
                };
                let ended = player.borrow().snapshot().phase == player::PlaybackPhase::Ended;
                append_playables(queue, &batch.tracks);
                if ended && at_end {
                    let moved = queue.borrow_mut().next();
                    jump(ui, player, queue, config, status, waves, hub, moved, Start::Auto);
                } else {
                    show_queue(ui, &queue.borrow(), hub);
                }
            }
            HubEvent::WaveFailed { message, mut played, session } => {
                let mut wave = hub.wave.borrow_mut();
                if wave.id != session { continue; }
                wave.asking = false;
                wave.retry_at = Some(Instant::now() + Duration::from_secs(15));
                played.append(&mut wave.pending);
                listening_events::trim_feedback(&mut played);
                wave.pending = played;
                *hub.hub_note.borrow_mut() = message;
            }
            HubEvent::Lists(lists) => {
                *hub.playlists.borrow_mut() = lists;
                // A completed request updates data, never steals newer navigation.
            }
            HubEvent::Liked(page) => {
                *hub.liked_songs.borrow_mut() = page.songs;
                *hub.liked_albums.borrow_mut() = page.albums;
                // The requested pane is selected before dispatching the fetch.
            }
            HubEvent::Download {
                reference,
                message,
                failed,
            } => {
                *hub.hub_note.borrow_mut() = message;
                if failed {
                    if let Some(hit) = hub
                        .hits
                        .borrow_mut()
                        .iter_mut()
                        .find(|hit| hit.reference == reference)
                    {
                        hit.downloading = false;
                        refresh_hits = true;
                    }
                }
            }
        }
        refresh_rows = true;
    }
    if refresh_marks {
        show_browser(ui, &mut browser.borrow_mut(), hub);
        refresh_track_likes(ui, &queue.borrow(), hub);
    }
    if refresh_hits {
        show_hits(ui, &hub.hits.borrow());
    }
    if refresh_rows {
        refresh_home(ui, hub, player.borrow().snapshot().playing);
    }
}

fn clear_wave(hub: &HubState) {
    *hub.wave.borrow_mut() = hub::WaveLive::default();
    hub.wave_busy.set(false);
}

fn note_wave_leave(player: &Player, item: &queue::Item, hub: &HubState, natural_end: bool) {
    note_departure(&player.snapshot(), item, hub, natural_end);
}

fn note_departure(snap: &player::PlaybackState, item: &queue::Item, hub: &HubState, natural_end: bool) {
    hub.listening.borrow_mut().depart(snap, item, hub, natural_end);
}

fn note_wave_mark(item: &queue::Item, hub: &HubState, kind: &str) {
    if hub.private_mode.get() || hub.listening.borrow().private_attempt() { return; }
    let (session, origin) = {
        let wave = hub.wave.borrow();
        if !wave.on() {
            return;
        }
        (wave.id.clone(), wave.origin.clone())
    };
    if let Some(event) = hub::wave_event(kind, &item.id, &item.listen_ref, 0.0, 0.0, &session, &origin)
    {
        let mut wave = hub.wave.borrow_mut();
        wave.pending.push(event);
        listening_events::trim_feedback(&mut wave.pending);
    }
}

fn maybe_extend_wave(hub: &HubState, queue: &queue::Queue) {
    if hub.wave_busy.get() { return; }
    let Some(index) = queue.index() else { return };
    let left = queue.items().len().saturating_sub(index + 1);
    if left > 1 {
        return;
    }
    let (id, played) = {
        let mut wave = hub.wave.borrow_mut();
        if !wave.on() || wave.asking || wave.retuning || wave.exhausted || wave.retry_at.is_some_and(|at| Instant::now() < at) {
            return;
        }
        wave.asking = true;
        (wave.id.clone(), std::mem::take(&mut wave.pending))
    };
    let queued: Vec<String> = queue.items()[index + 1..]
        .iter()
        .filter(|item| !item.listen_ref.is_empty())
        .map(|item| item.listen_ref.clone())
        .collect();
    let client = Arc::clone(&hub.hub);
    let events = Arc::clone(&hub.events);
    let atmosphere = atmosphere::device(hub);
    std::thread::spawn(move || match client.wave_next(&id, &played, &queued, None, atmosphere.as_deref()) {
        Ok(batch) => push_event(&events, HubEvent::WaveMore(batch)),
        Err(message) => push_event(
            &events,
            HubEvent::WaveFailed {
                message,
                session: id,
                played,
            },
        ),
    });
}

fn spawn_home(hub: &HubState) {
    fetch_mix(hub);
    let client = Arc::clone(&hub.hub);
    let events = Arc::clone(&hub.events);
    std::thread::spawn(move || {
        match client.home() {
            Ok(feed) => push_event(&events, HubEvent::Home(feed)),
            Err(message) => push_event(&events, HubEvent::HomeError(message)),
        }
    });
}


fn spawn_fetch(hub: &HubState, job: impl FnOnce(&hub::Hub) -> HubEvent + Send + 'static) {
    let client = Arc::clone(&hub.hub);
    let events = Arc::clone(&hub.events);
    std::thread::spawn(move || {
        push_event(&events, job(&client));
    });
}

fn navigate(
    ui: &AppWindow,
    hub: &HubState,
    browser: &RefCell<Browser>,
    queue: &RefCell<queue::Queue>,
    key: &str,
    playing: bool,
) {
    let pane = match key {
        "home" => home::Pane::Home,
        "liked" => home::Pane::Liked,
        "playlists" => home::Pane::Playlists,
        "artists" | "albums" => home::Pane::Library,
        _ => return,
    };
    close_album(ui, hub);
    ui.set_library_busy(hub.catalog_loading.get());
    ui.set_library_error(hub.catalog_error.borrow().clone().into());
    hub.search_generation.set(hub.search_generation.get().wrapping_add(1));
    hub.catalog_open.set(false);
    ui.set_catalog_open(false);
    clear_catalog(ui, hub);
    ui.set_search(String::new().into());
    hub.pane.set(pane);
    {
        let mut browser = browser.borrow_mut();
        browser.query.clear();
        browser.select_artist(ui, String::new());
        browser.shown = browser.catalog.clone();
        show_browser(ui, &mut browser, hub);
    }
    show_queue(ui, &queue.borrow(), hub);
    refresh_home(ui, hub, playing);
    match pane {
        home::Pane::Home => spawn_home(hub),
        home::Pane::Liked => spawn_fetch(hub, |client| match client.liked() {
            Ok(page) => HubEvent::Liked(page),
            Err(message) => HubEvent::Note(message),
        }),
        home::Pane::Playlists => spawn_fetch(hub, |client| match client.playlists() {
            Ok(lists) => HubEvent::Lists(lists),
            Err(message) => HubEvent::Note(message),
        }),
        _ => {}
    }
}

fn show_library_pane(ui: &AppWindow, hub: &HubState) {
    hub.pane.set(home::Pane::Library);
    hub.catalog_open.set(false);
    ui.set_catalog_open(false);
    ui.set_home_open(false);
    ui.set_home_page("library".into());
    ui.set_home_title("Исполнители и альбомы".into());
}

fn refresh_home(ui: &AppWindow, hub: &HubState, playing: bool) {
    ui.set_wave_start_busy(hub.wave_busy.get());
    let pane = hub.pane.get();
    if pane == home::Pane::Library {
        hub.collages.request(&hub.covers.borrow(), &[]);
        ui.set_home_open(false);
        ui.set_home_page("library".into());
        ui.set_home_title("Исполнители и альбомы".into());
        return;
    }
    ui.set_home_open(true);
    let (page, title) = match pane {
        home::Pane::Home => ("home", home::greeting(home::local_hour(), &hub.user_name)),
        home::Pane::Playlists => ("playlists", "Плейлисты".into()),
        home::Pane::Liked => ("liked", "Понравившиеся".into()),
        home::Pane::Mix => {
            let mix = hub.mix.borrow();
            ("mix", if mix.title.is_empty() { "Микс дня".into() } else { mix.title.clone() })
        }
        home::Pane::Taste => ("taste", "Ваш музыкальный вкус".into()),
        home::Pane::Library => unreachable!(),
    };
    ui.set_home_page(page.into());
    ui.set_home_title(title.into());
    let personal = {
        let wave = hub.wave.borrow();
        wave.personal && wave.on()
    };
    let caption = home::wave_caption(hub.wave_busy.get(), personal, playing);
    let mut rows = match pane {
        home::Pane::Library => unreachable!(),
        home::Pane::Home => home::home_rows(caption, &hub.mix.borrow(), &hub.feed.borrow(), &hub.personal, home::local_hour()),
        home::Pane::Playlists => home::playlist_rows(&hub.playlists.borrow()),
        home::Pane::Liked => home::liked_rows(&hub.liked_songs.borrow(), &hub.liked_albums.borrow()),
        home::Pane::Mix => home::mix_rows(&hub.mix.borrow()),
        home::Pane::Taste if hub.mix_control.taste_loading.get() || hub.mix_control.taste_error.get() => Vec::new(),
        home::Pane::Taste => home::taste_rows(&hub.taste.borrow(), &hub.taste_picked.borrow()),
    };
    for row in &mut rows {
        if (hub.mix_control.mode_busy.get() && row.kind == "mode")
            || (hub.mix_control.taste_saving.get() && (row.kind == "taste" || row.key == "save")) {
            row.kind = "disabled";
        }
    }
    ui.set_home_notice(if pane == home::Pane::Home && !hub.home_error.borrow().is_empty() {
        hub.home_error.borrow().as_str().into()
    } else {
        hub.hub_note.borrow().as_str().into()
    });
    if *hub.rows.borrow() == rows {
        return;
    }
    hub.collages.request(&hub.covers.borrow(), &[]);
    let previous = ui.get_home_rows();
    let previous_rows = hub.rows.borrow();
    // Collections use virtual artwork slots, so only the home page can provide
    // reusable covers. A matching playlist ID in a collection has no image here.
    let mut prior_art = HashMap::new();
    if pane == home::Pane::Home && previous_rows.first().is_some_and(|row| row.kind == "wave") {
        for (i, row) in previous.iter().enumerate() {
            if !row.cover_id.is_empty() { prior_art.insert(row.cover_id, i); }
        }
    }
    let model: Vec<HomeRow> = rows.iter().enumerate().map(|(source, row)| {
        let mut displayed = HomeRow {
            source: source as i32,
            kind: row.kind.into(),
            album_id: if row.kind == "album" { row.key.as_str() } else { "" }.into(),
            song_id: row.song_id.as_str().into(),
            title: row.title.as_str().into(),
            detail: row.detail.as_str().into(),
            accent: row.accent,
            ..HomeRow::default()
        };
        displayed.cover_id = if row.kind == "playlist" { artwork::collage::key(row).into() }
            else if pane == home::Pane::Liked && row.kind == "track" { displayed.song_id.clone() }
            else { row.cover_id.as_str().into() };
        if matches!(pane, home::Pane::Liked | home::Pane::Playlists) {
            displayed.duration = if row.duration_s > 0 {
                queue::total_clock(row.duration_s).into()
            } else if matches!(row.kind, "track" | "album" | "playlist") {
                "—".into()
            } else {
                Default::default()
            };
            return displayed;
        }
        // Polling the mix may change captions, not artwork. Keep live images even
        // after the bounded cache evicts them; missing art is not retried per poll.
        let prior = prior_art.get(&displayed.cover_id).and_then(|index| previous.row_data(*index));
        let (cover, has_cover) = if let Some(prior) = prior {
            (prior.cover, prior.has_cover)
        } else {
            let cover = if row.kind == "playlist" {
                hub.covers.borrow().images.get(displayed.cover_id.as_str()).cloned().flatten()
            } else { home::request_art(hub, &row.cover_id) };
            let has_cover = cover.is_some();
            (cover.unwrap_or_default(), has_cover)
        };
        displayed.cover = cover;
        displayed.has_cover = has_cover;
        displayed
    }).collect();
    drop(previous_rows);
    let sections: Vec<HomeSection> = if pane == home::Pane::Home {
        home::sections(&rows).into_iter().map(|(title, range)| HomeSection {
            title: title.into(),
            newest: title == home::NEWEST_TITLE,
            items: Rc::new(slint::VecModel::from(model[range].to_vec())).into(),
        }).collect()
    } else {
        Vec::new()
    };
    let features: Vec<HomeRow> = if pane == home::Pane::Home {
        model.iter().filter(|row| row.kind == "wave" || row.kind == "mix").cloned().collect()
    } else {
        Vec::new()
    };
    *hub.rows.borrow_mut() = rows;
    ui.set_home_features(Rc::new(slint::VecModel::from(features)).into());
    ui.set_home_sections(Rc::new(slint::VecModel::from(sections)).into());
    ui.set_home_rows(Rc::new(slint::VecModel::from(model)).into());
}

fn pick_home_row(
    ui: &AppWindow,
    hub: &HubState,
    player: &RefCell<Player>,
    queue: &RefCell<queue::Queue>,
    config: &navidrome::ServerConfig,
    status: &str,
    waves: &std::sync::Arc<wave::WaveHub>,
    row: &home::Row,
) {
    let playing = player.borrow().snapshot().playing;
    match row.kind {
        "section" | "note" | "disabled" => {}
        "wave" => {
            let personal = {
                let wave = hub.wave.borrow();
                wave.personal && wave.on()
            };
            if personal {
                if player.borrow().is_idle() {
                    let _ = play_current(ui, player, queue, config, waves, hub, Start::Unknown);
                } else {
                    player.borrow_mut().toggle();
                }
                let player = player.borrow();
                push_playback(ui, &player.snapshot());
                show_status(ui, &player, hub, status);
            } else if !hub.wave_busy.get() {
                begin_wave(ui, hub, None, "home_card");
            }
        }
        "mix" => {
            let onboarding = hub.mix.borrow().phase == hub::MixPhase::Onboarding;
            if onboarding {
                mix_actions::open_taste(ui, hub);
            } else {
                hub.pane.set(home::Pane::Mix);
                fetch_mix(hub);
            }
        }
        "album" => open_album(ui, hub, config, &row.key, &row.title, "", &row.cover_id),
        "radio" => {
            if !hub.wave_busy.get() {
                begin_wave(ui, hub, Some(hub::WaveSeed::Artist(row.key.clone())), "radio");
            }
        }
        "playlist" => open_saved_playlist(ui, hub, config, &row.key),
        "discovery" | "repeat" | "forgotten" => {
            let Some(index) = row.key.parse::<usize>().ok() else { return };
            hub.personal.with_songs(row.kind, |title, songs| {
                play_songs(ui, hub, player, queue, config, status, waves, title, songs, index, Start::Manual);
            });
        }
        "track" => {
            let index = row.key.parse::<usize>().unwrap_or(usize::MAX);
            let (name, songs) = if hub.pane.get() == home::Pane::Mix {
                let mix = hub.mix.borrow();
                (mix.title.clone(), mix.tracks.clone())
            } else {
                ("Понравившиеся".into(), hub.liked_songs.borrow().clone())
            };
            play_songs(ui, hub, player, queue, config, status, waves, &name, &songs, index, Start::Manual);
        }
        "mode" => set_mix_mode(hub, &row.key),
        "taste" => toggle_taste(hub, &row.key),
        "action" => match row.key.as_str() {
            "play" => {
                let (name, songs) = if hub.pane.get() == home::Pane::Mix {
                    let mix = hub.mix.borrow();
                    (mix.title.clone(), mix.tracks.clone())
                } else {
                    ("Понравившиеся".into(), hub.liked_songs.borrow().clone())
                };
                let index = songs.iter().position(hub::Playable::can_play).unwrap_or(0);
                play_songs(ui, hub, player, queue, config, status, waves, &name, &songs, index, Start::Auto);
            }
            "rebuild" => rebuild_mix(hub),
            "save" => save_taste(hub),
            "taste" => mix_actions::open_taste(ui, hub),
            "open-mix-playlist" => {
                let id = hub.mix.borrow().playlist_id.clone();
                if !id.is_empty() {
                    open_saved_playlist(ui, hub, config, &id);
                }
            }
            _ => {}
        },
        _ => {}
    }
    refresh_home(ui, hub, player.borrow().snapshot().playing || playing);
}

// Only a started or explicitly accepted session may enter the playback path.
fn install_wave(
    ui: &AppWindow, hub: &HubState, queue: &RefCell<queue::Queue>,
    batch: hub::WaveBatch, personal: bool, origin: String,
) -> bool {
    hub.hub_note.borrow_mut().clone_from(&batch.notice);
    if batch.session_id.is_empty() || batch.tracks.is_empty() { return false; }
    let mut next = queue_from_playables(&batch.title, &batch.tracks);
    if !next.select(0) { return false; }
    next.set_context(format!("wave:{}", batch.session_id));
    next.inherit_preferences(&queue.borrow());
    cancel_queue_load(ui, hub);
    *hub.wave.borrow_mut() = hub::WaveLive {
        id: batch.session_id, personal, origin, preferences: batch.preferences,
        notice: batch.notice, ..Default::default()
    };
    hub.album_id.borrow_mut().clear();
    *queue.borrow_mut() = next;
    true
}

fn begin_wave(ui: &AppWindow, hub: &HubState, seed: Option<hub::WaveSeed>, origin: &'static str) {
    cancel_queue_load(ui, hub);
    let ticket = hub.queue_generation.get();
    hub.wave_busy.set(true);
    ui.set_wave_start_busy(true);
    let client = Arc::clone(&hub.hub);
    let events = Arc::clone(&hub.events);
    let personal = seed.is_none();
    let preferences = hub.wave_start_preferences.replace(hub::neutral_preferences());
    let atmosphere = atmosphere::device(hub);
    std::thread::spawn(move || {
        let mut result = client.wave_start(seed.as_ref(), origin, &preferences, atmosphere.as_deref());
        for _ in 0..2 {
            let Ok(batch) = &result else { break };
            if !batch.tracks.is_empty() || !batch.pending || batch.session_id.is_empty() { break; }
            std::thread::sleep(Duration::from_secs(2));
            result = client.wave_next(&batch.session_id, &[], &[], None, atmosphere.as_deref());
        }
        match result {
            Ok(batch) => push_event(&events, HubEvent::WaveStarted {
                ticket, batch, personal, origin: origin.to_string(),
            }),
            Err(message) => push_event(&events, HubEvent::WaveStartFailed { ticket, message }),
        }
    });
}






fn open_saved_playlist(
    ui: &AppWindow,
    hub: &HubState,
    config: &navidrome::ServerConfig,
    playlist_id: &str,
) {
    cancel_queue_load(ui, hub);
    ui.set_queue_busy(true);
    let ticket = hub.queue_generation.get();
    let config = config.clone();
    let playlist_id = playlist_id.to_string();
    let events = Arc::clone(&hub.events);
    std::thread::spawn(move || {
        let result = navidrome::playlist_by_id(&config, &playlist_id);
        push_event(&events, HubEvent::QueueLoaded { ticket, result });
    });
}

fn play_songs(
    ui: &AppWindow,
    hub: &HubState,
    player: &RefCell<Player>,
    queue: &RefCell<queue::Queue>,
    config: &navidrome::ServerConfig,
    status: &str,
    waves: &std::sync::Arc<wave::WaveHub>,
    name: &str,
    songs: &[hub::Playable],
    index: usize,
    start: Start,
) {
    if !songs.get(index).is_some_and(hub::Playable::can_play) {
        remember_note(ui, &player.borrow(), hub, status, "Трек пока недоступен");
        return;
    }
    let mut queue_next = queue_from_playables(name, songs);
    if queue_next.is_empty() {
        remember_note(ui, &player.borrow(), hub, status, "Нет треков");
        return;
    }
    cancel_queue_load(ui, hub);
    let index = songs[..index].iter().filter(|song| song.can_play()).count();
    if let Some(item) = queue.borrow().current() {
        note_wave_leave(&player.borrow(), item, hub, false);
    }
    if hub.pane.get() == home::Pane::Liked {
        queue_next.set_context("liked");
    } else if hub.pane.get() == home::Pane::Mix {
        queue_next.set_context(format!("mix:{}", hub.mix.borrow().id));
    }
    let moved = queue_next.select(index);
    queue_next.inherit_preferences(&queue.borrow());
    *hub.album_id.borrow_mut() = String::new();
    clear_wave(hub);
    *queue.borrow_mut() = queue_next;
    jump(ui, player, queue, config, status, waves, hub, moved, start);
}

fn playable_item(song: &hub::Playable) -> queue::Item {
    queue::Item {
        id: song.nd_song_id.clone(),
        path: String::new(),
        listen_ref: song.reference.clone(),
        title: song.title.clone(),
        artist: song.artist.clone(),
        album: song.album.clone(),
        meta: String::new(),
        duration_s: song.duration_s,
    }
}

fn queue_from_playables(name: &str, songs: &[hub::Playable]) -> queue::Queue {
    let items = songs
        .iter()
        .filter(|song| song.can_play())
        .map(playable_item)
        .collect();
    queue::Queue::from_tracks(name, items)
}

fn append_playables(queue: &RefCell<queue::Queue>, songs: &[hub::Playable]) {
    let mut queue = queue.borrow_mut();
    let have: HashSet<String> = queue
        .items()
        .iter()
        .map(|item| {
            if item.listen_ref.is_empty() {
                item.id.clone()
            } else {
                item.listen_ref.clone()
            }
        })
        .collect();
    let items = songs.iter().filter(|song| song.can_play()).filter(|song| {
        let key = if song.reference.is_empty() {
            song.nd_song_id.as_str()
        } else {
            song.reference.as_str()
        };
        !have.contains(key)
    });
    queue.extend_wave(items.map(playable_item));
}

fn album_detail(album: &navidrome::Album) -> String {
    let mut parts = Vec::with_capacity(3);
    if album.year > 0 { parts.push(album.year.to_string()); }
    if album.is_single {
        parts.push("Сингл".into());
    } else if album.song_count > 0 {
        parts.push(home::songs_label(album.song_count));
    }
    if album.duration_s > 0 { parts.push(queue::total_clock(album.duration_s.into())); }
    parts.join(" · ")
}

fn show_browser(ui: &AppWindow, browser: &mut Browser, hub: &HubState) {
    let name = browser.artist_name();
    // Choosing an artist from search opens their releases, not just matching titles.
    let source = if browser.artist_id.is_empty() || browser.catalog.albums.is_empty() {
        &browser.shown.albums
    } else {
        &browser.catalog.albums
    };
    let (visible, primary) = navidrome::albums_for_artist(source, &browser.artist_id, &name, &browser.credits);
    browser.visible_albums = visible;
    let mut artists = vec![ArtistItem {
        name: "Все".into(),
        current: browser.artist_id.is_empty(),
        initial: Default::default(),
    }];
    for artist in &browser.shown.artists {
        artists.push(ArtistItem {
            name: artist.name.as_str().into(),
            initial: artist.name.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default().into(),
            current: artist.id == browser.artist_id,
        });
    }
    let marks = hub.marks.borrow();
    let albums = browser.visible_albums.iter().enumerate().map(|(index, album)| AlbumItem {
        id: album.id.as_str().into(),
        title: album.name.as_str().into(),
        artist: album.artist.as_str().into(),
        detail: album_detail(album).into(),
        guest: index >= primary,
        starred: marks.albums.contains(&album.id),
        cover_id: album.cover_id.as_str().into(),
    }).collect::<Vec<_>>();
    let portrait = browser.catalog.artists.iter().chain(&browser.shown.artists)
        .find(|artist| artist.id == browser.artist_id && !artist.cover_id.is_empty())
        .map_or("", |artist| artist.cover_id.as_str());
    artwork::select_portrait(ui.global::<Theme>(), hub, portrait);
    ui.set_artist_name(name.into());
    ui.set_artists(slint::ModelRc::new(slint::VecModel::from(artists)));
    ui.set_albums(slint::ModelRc::new(slint::VecModel::from(albums)));
}


fn matches_query(item: &queue::Item, query: &str) -> bool {
    let query = query.trim();
    if query.is_empty() {
        return true;
    }
    let query = query.to_lowercase();
    item.title.to_lowercase().contains(&query)
        || item.artist.to_lowercase().contains(&query)
        || item.album.to_lowercase().contains(&query)
}

fn visible_sources(queue: &queue::Queue, query: &str) -> Vec<usize> {
    queue
        .items()
        .iter()
        .enumerate()
        .filter(|(_, item)| matches_query(item, query))
        .map(|(index, _)| index)
        .collect()
}

fn library_item(track: navidrome::LibraryTrack) -> queue::Item {
    queue::Item {
        id: track.id,
        path: String::new(),
        listen_ref: String::new(),
        title: track.title,
        artist: track.artist,
        album: track.album,
        meta: track.meta,
        duration_s: track.duration_s,
    }
}

fn library_to_queue(library: navidrome::LibraryQueue) -> queue::Queue {
    let items = library.tracks.into_iter().map(library_item).collect();
    let mut queue = queue::Queue::from_tracks(library.name, items);
    queue.set_context(library.context);
    queue
}

fn play_current(
    ui: &AppWindow,
    player: &RefCell<Player>,
    queue: &RefCell<queue::Queue>,
    config: &navidrome::ServerConfig,
    waves: &std::sync::Arc<wave::WaveHub>,
    hub: &HubState,
    start: Start,
) -> Result<(), String> {
    play_current_at(ui, player, queue, config, waves, hub, 0.0, false, start)
}

fn play_current_at(
    ui: &AppWindow,
    player: &RefCell<Player>,
    queue: &RefCell<queue::Queue>,
    config: &navidrome::ServerConfig,
    waves: &std::sync::Arc<wave::WaveHub>,
    hub: &HubState,
    position_s: f32,
    paused: bool,
    start: Start,
) -> Result<(), String> {
    let (target, cover_id) = {
        let mut queue = queue.borrow_mut();
        if let Some(index) = queue.index() {
            queue.set_playback_error(index, None);
        }
        hub.offline.protect_current(queue.current());
        let cover_id = queue
            .current()
            .map(|item| item.id.clone())
            .unwrap_or_default();
        (current_target(&queue, config, hub), cover_id)
    };
    hub.listening.borrow_mut().begin(&queue.borrow(), hub, start);
    let loaded = match &target {
        Some((target, cookie)) => player.borrow_mut().load_cookie_at(target, cookie, position_s, paused),
        None => {
            let message = "Нет доступного адреса трека или сессии Хаба";
            player.borrow_mut().fail_to_open(message);
            Err(message.into())
        },
    };
    load_wave(ui, waves, &queue.borrow(), hub, target.filter(|_| loaded.is_ok()));
    maybe_extend_wave(hub, &queue.borrow());
    // The previous cover must not stay on the next track when this one has none.
    show_cover(ui, hub, &cover_id);
    if let Err(err) = &loaded {
        hub.listening.borrow_mut().failed(hub);
        let mut queue = queue.borrow_mut();
        if let Some(index) = queue.index() {
            queue.set_playback_error(index, Some(err));
        }
    }
    ui.set_error(loaded.as_ref().err().map_or("", String::as_str).into());
    show_queue(ui, &queue.borrow(), hub);
    loaded
}

/// Only a Hub URL may carry a session cookie.
fn current_target(
    queue: &queue::Queue,
    config: &navidrome::ServerConfig,
    hub: &HubState,
) -> Option<(String, String)> {
    let full_only = hub.wave.borrow().on() || queue.requires_full(queue.index()?);
    item_target(queue.current()?, config, hub, full_only)
}

fn item_target(
    item: &queue::Item,
    config: &navidrome::ServerConfig,
    hub: &HubState,
    full_only: bool,
) -> Option<(String, String)> {
    let prefs = hub.recordings.borrow();
    if let Some(path) = hub.offline.local_path(item, Some(&prefs)) {
        return Some((path, String::new()));
    }
    let (mut url, cookie) = stream_target(item, config, &hub.hub, full_only, prefs.selected(item).is_some())?;
    if hub.private_mode.get() && !cookie.is_empty() { url.push_str("&private=1"); }
    Some((url, cookie))
}

fn stream_target(
    item: &queue::Item,
    config: &navidrome::ServerConfig,
    hub: &hub::Hub,
    full_only: bool,
    preferred: bool,
) -> Option<(String, String)> {
    // A catalog identity survives cleanup of yesterday's mix; its library ID may not.
    // The Hub serves the library copy while it exists and resolves a source otherwise.
    if !preferred && !item.id.is_empty() && (item.listen_ref.is_empty() || item.listen_ref.starts_with("nd:")) {
        return Some((navidrome::stream_url(config, &item.id), String::new()));
    }
    if preferred || !item.listen_ref.is_empty() {
        let url = if preferred {
            hub.listen_url(&recordings::reference(item)?, true)
        } else {
            hub.listen_url(&item.listen_ref, full_only)
        };
        let cookie = hub.session_token();
        if url.is_empty() || cookie.is_empty() {
            return None;
        }
        Some((url, cookie))
    } else if !item.path.is_empty() {
        Some((item.path.clone(), String::new()))
    } else {
        None
    }
}

fn jump(
    ui: &AppWindow,
    player: &RefCell<Player>,
    queue: &RefCell<queue::Queue>,
    config: &navidrome::ServerConfig,
    status: &str,
    waves: &std::sync::Arc<wave::WaveHub>,
    hub: &HubState,
    moved: bool,
    start: Start,
) {
    if !moved {
        return;
    }
    let _ = play_current(ui, player, queue, config, waves, hub, start);
    let player = player.borrow();
    push_playback(ui, &player.snapshot());
    show_status(ui, &player, hub, status);
}

/// The timer and the end-of-file test share this. A stop leaves the index where it is.
fn take_queue_step(player: &mut Player, queue: &mut queue::Queue) -> bool {
    player.take_natural_end() && queue.next()
}

fn bind_artwork(ui: &AppWindow, hub: &Rc<HubState>) {
    let tiles = Rc::new(slint::VecModel::default());
    let artwork = ui.global::<QueueArtwork>();
    artwork.set_tiles(tiles.clone().into());
    let window = ui.as_weak();
    let state = hub.clone();
    artwork.on_request(move |first, end| {
        let Some(ui) = window.upgrade() else { return false };
        ui.global::<QueueArtwork>().set_first(first);
        fill_artwork(&tiles, &state, first, end, ui.get_queue(), |row| row.song_id, false)
    });

    let tiles = Rc::new(slint::VecModel::default());
    let artwork = ui.global::<CollectionArtwork>();
    artwork.set_tiles(tiles.clone().into());
    let state = hub.clone();
    artwork.on_request_pins(move |first, end| {
        if state.pane.get() == home::Pane::Home {
            request_collages(&state, first, end);
        }
    });
    let window = ui.as_weak();
    let state = hub.clone();
    artwork.on_request(move |first, end, albums| {
        let Some(ui) = window.upgrade() else { return false };
        ui.global::<CollectionArtwork>().set_first(first);
        if albums {
            fill_artwork(&tiles, &state, first, end, ui.get_albums(), |row| row.cover_id, false)
        } else {
            let lists = state.pane.get() == home::Pane::Playlists;
            if lists { request_collages(&state, first, end); }
            fill_artwork(&tiles, &state, first, end, ui.get_home_rows(), |row| row.cover_id, lists)
        }
    });
}

fn request_collages(hub: &HubState, first: i32, end: i32) {
    let rows = hub.rows.borrow();
    let visible = rows.get(first as usize..(end as usize).min(rows.len())).unwrap_or_default();
    hub.collages.request(&hub.covers.borrow(), visible);
}

fn fill_artwork<T: 'static>(
    tiles: &slint::VecModel<ArtworkTile>, hub: &HubState, first: i32, end: i32,
    rows: slint::ModelRc<T>, cover_of: impl Fn(T) -> slint::SharedString, collages: bool,
) -> bool {
    let range = first as usize..(end as usize).min(rows.row_count());
    while tiles.row_count() > range.len() {
        tiles.remove(tiles.row_count() - 1);
    }
    let mut deferred = false;
    for (slot, index) in range.enumerate() {
        let Some(row) = rows.row_data(index) else { continue };
        let cover_id = cover_of(row);
        let id = cover_id.as_str();
        let prior = tiles.row_data(slot);
        let same = prior.as_ref().filter(|tile| tile.cover_id == id);
        if same.is_some_and(|tile| tile.cover.size().width > 0) {
            continue;
        }
        // Leave room for the player and reconsider the viewport before each batch.
        let cache = hub.covers.borrow();
        let cover = if id.is_empty() || cache.pending.contains(id) {
            None
        } else if let Some(image) = cache.images.get(id) {
            image.clone()
        } else if collages {
            None
        } else if cache.pending.len() >= 8 {
            deferred = true;
            None
        } else {
            drop(cache);
            request_cover(hub, id)
        };
        if same.is_some() && cover.is_none() {
            continue;
        }
        let tile = ArtworkTile { cover_id, cover: cover.unwrap_or_default() };
        if prior.is_some() {
            tiles.set_row_data(slot, tile);
        } else {
            tiles.push(tile);
        }
    }
    deferred
}

fn show_queue(ui: &AppWindow, queue: &queue::Queue, hub: &HubState) {
    stage::show_queue(ui, queue);
    ui.set_has_track(queue.current().is_some());
    ui.set_queue_undo_available(queue.show_undo());
    if !queue.is_empty() {
        hub.playback_ready.set(true);
    }
    let query = ui.get_queue_search().to_string();
    let current = queue.index();
    let mut current_row = -1;
    let marks = hub.marks.borrow();
    let rows: Vec<QueueItem> = queue
        .items()
        .iter()
        .enumerate()
        .filter(|(_, item)| matches_query(item, &query))
        .enumerate()
        .map(|(row, (index, item))| {
            let is_current = current == Some(index);
            if is_current {
                current_row = row as i32;
            }
            QueueItem {
                source: index as i32,
                number: format!("{}", index + 1).into(),
                title: item.title.clone().into(),
                meta: item.artist.clone().into(),
                playback_error: queue.playback_error(index).unwrap_or_default().into(),
                duration: row_duration(item).into(),
                current: is_current,
                liked: track_liked(&marks, item),
                song_id: item.id.as_str().into(),
                identified: !item.id.is_empty() || !item.listen_ref.is_empty(),
                can_move_next: !is_current && index != current.map_or(0, |i| i + 1),
                can_move_end: index + 1 < queue.items().len(),
            }
        })
        .collect();
    ui.set_queue(slint::ModelRc::from(Rc::new(slint::VecModel::from(rows))));
    ui.set_current_queue_row(current_row);
    let title = if queue.is_empty() || queue.name().is_empty() {
        "Очередь"
    } else {
        queue.name()
    };
    ui.set_queue_title(title.into());
    ui.set_queue_total(queue.total_label().into());
    paint_track_marks(ui, queue, hub);
    let Some(item) = queue.current() else {
        return;
    };
    ui.set_track_title(item.title.clone().into());
    ui.set_track_artist(item.artist.clone().into());
    ui.set_track_album(item.album.clone().into());
    ui.set_track_meta(item.meta.clone().into());
    ui.set_track_duration(item.duration_s as f32);
}

fn show_cover(ui: &AppWindow, hub: &HubState, song_id: &str) {
    ui.global::<Theme>().set_song_id(song_id.into());
    let cover = request_cover(hub, song_id);
    if cover.is_none() && hub.covers.borrow().pending.contains(song_id) {
        let _ = hub.cover_requests.send(artwork::CoverJob::Promote(song_id.to_owned()));
    }
    ui.set_cover(cover.unwrap_or_default());
}

fn apply_home_cover(
    model: &slint::ModelRc<HomeRow>,
    rows: &[home::Row],
    id: &str,
    image: &slint::Image,
) {
    for index in 0..model.row_count() {
        let Some(mut displayed) = model.row_data(index) else { continue };
        let Some(row) = usize::try_from(displayed.source).ok().and_then(|source| rows.get(source)) else {
            continue;
        };
        let matches = if row.kind == "playlist" { displayed.cover_id == id } else { row.cover_id == id };
        if matches && displayed.kind == row.kind && displayed.title == row.title.as_str() {
            displayed.cover = image.clone();
            displayed.has_cover = true;
            model.set_row_data(index, displayed);
        }
    }
}

fn apply_cover(
    ui: &AppWindow,
    hub: &HubState,
    queue: &queue::Queue,
    id: &str,
    image: &slint::Image,
) {
    artwork::received_portrait(ui.global::<Theme>(), id, image);
    if let Some(window) = hub.covers.borrow().explore.as_ref().and_then(slint::Weak::upgrade) {
        artwork::received_portrait(window.global::<Theme>(), id, image);
    }
    for tiles in [ui.global::<QueueArtwork>().get_tiles(), ui.global::<CollectionArtwork>().get_tiles()] {
        for (slot, mut tile) in tiles.iter().enumerate() {
            if tile.cover_id == id {
                tile.cover = image.clone();
                tiles.set_row_data(slot, tile);
            }
        }
    }
    if hub.pane.get() == home::Pane::Home {
        let rows = hub.rows.borrow();
        apply_home_cover(&ui.get_home_rows(), &rows, id, image);
        for section in ui.get_home_sections().iter() {
            apply_home_cover(&section.items, &rows, id, image);
        }
    }
    if hub.album_preview.borrow().as_ref().is_some_and(|album| album.cover_id == id) {
        ui.set_album_cover(image.clone());
        ui.set_album_has_cover(true);
    }
    if queue.current().is_some_and(|item| item.id == id) {
        ui.set_cover(image.clone());
    }
}

fn clear_track(ui: &AppWindow) {
    ui.global::<Theme>().set_song_id(Default::default());
    ui.global::<Theme>().set_held_cover(Default::default());
    ui.set_has_track(false);
    ui.set_queue_undo_available(false);
    ui.set_track_title("Нет трека".into());
    ui.set_track_artist(String::new().into());
    ui.set_track_album(String::new().into());
    ui.set_track_meta(String::new().into());
    ui.set_track_duration(0.0);
    ui.set_cover(slint::Image::default());
    ui.set_queue(slint::ModelRc::from(Rc::new(slint::VecModel::from(Vec::<
        QueueItem,
    >::new(
    )))));
    ui.set_current_queue_row(-1);
    ui.set_queue_title("Очередь".into());
    ui.set_queue_total(String::new().into());
}

fn row_duration(item: &queue::Item) -> String {
    if item.duration_s == 0 {
        "—".into()
    } else {
        clock(item.duration_s as f32)
    }
}

fn cancel_queue_load(ui: &AppWindow, hub: &HubState) {
    hub.queue_generation.set(hub.queue_generation.get().wrapping_add(1));
    hub.wave_busy.set(false);
    ui.set_wave_start_busy(false);
    ui.set_queue_busy(false);
    ui.set_queue_error(String::new().into());
}

fn record_playback(
    ui: &AppWindow,
    hub: &HubState,
    queue: &queue::Queue,
    state: &player::PlaybackState,
    force: bool,
) {
    if !hub.playback_ready.get() || hub.private_mode.get() || hub.listening.borrow().private_attempt() {
        return;
    }
    let wave = hub.wave.borrow();
    let result = hub.playback_store.borrow_mut().record(
        queue, state, &hub.album_id.borrow(), wave.on().then_some(&*wave), force,
    );
    if let Err(message) = result {
        *hub.hub_note.borrow_mut() = message.clone();
        ui.set_status(message.into());
    }
}

fn decode_cover(bytes: &[u8]) -> Option<CoverPixels> {
    use media_cache::COVER_SIDE;
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    let image = if image.width() > COVER_SIDE || image.height() > COVER_SIDE {
        image.thumbnail(COVER_SIDE, COVER_SIDE)
    } else {
        image
    }.into_rgba8();
    let (width, height) = image.dimensions();
    if width == 0 || height == 0 {
        return None;
    }
    Some(CoverPixels { bytes: image.into_raw(), width, height })
}

fn image_from_pixels(pixels: CoverPixels) -> slint::Image {
    let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
        &pixels.bytes,
        pixels.width,
        pixels.height,
    );
    slint::Image::from_rgba8(buffer)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn offscreen_player() -> (AppWindow, impl Fn(u64)) {
        use slint::platform::{self, Platform, WindowAdapter};
        use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};

        struct Offscreen(Rc<std::cell::Cell<Duration>>);
        impl Platform for Offscreen {
            fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
                Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
            }
            fn duration_since_start(&self) -> Duration { self.0.get() }
        }
        let clock = Rc::new(std::cell::Cell::new(Duration::ZERO));
        platform::set_platform(Box::new(Offscreen(clock.clone()))).unwrap();
        let advance = move |ms| {
            clock.set(clock.get() + Duration::from_millis(ms));
            platform::update_timers_and_animations();
        };
        let ui = AppWindow::new().unwrap();
        ui.show().unwrap();
        (ui, advance)
    }

    #[test]
    fn late_cover_updates_only_current_identity_and_every_duplicate() {
        let rows = vec![
            home::Row {
                kind: "album", key: "new".into(), title: "Same title".into(),
                cover_id: "new-art".into(), ..home::Row::default()
            },
            home::Row {
                kind: "album", key: "old".into(), title: "Same title".into(),
                cover_id: "old-art".into(), ..home::Row::default()
            },
        ];
        let displayed = |source| HomeRow {
            source, kind: "album".into(), title: "Same title".into(),
            ..HomeRow::default()
        };
        let model: slint::ModelRc<HomeRow> = Rc::new(slint::VecModel::from(vec![
            displayed(0), displayed(1), displayed(1), displayed(99),
        ])).into();
        apply_home_cover(&model, &rows, "old-art", &slint::Image::default());
        assert!(!model.row_data(0).unwrap().has_cover);
        assert!(model.row_data(1).unwrap().has_cover);
        assert!(model.row_data(2).unwrap().has_cover);
        assert!(!model.row_data(3).unwrap().has_cover);
    }

    #[test]
    fn cover_cache_deduplicates_pending_and_missing_art_and_bounds_images() {
        let mut cache = CoverCache::default();
        assert!(cache.reserve("missing"));
        assert!(!cache.reserve("missing"));
        cache.finish("missing".into(), None);
        assert!(!cache.reserve("missing"));
        for index in 0..COVER_CACHE_LIMIT {
            let id = format!("album-{index}");
            assert!(cache.reserve(&id));
            cache.finish(id, Some(slint::Image::default()));
        }
        assert_eq!(cache.images.len(), COVER_CACHE_LIMIT);
        assert_eq!(cache.order.len(), COVER_CACHE_LIMIT);
        assert!(cache.pending.is_empty());
        assert!(!cache.images.contains_key("missing"));
    }

    #[test]
    fn decodes_a_png_cover() {
        use image::ImageEncoder;
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[10, 20, 30, 255], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        let image = image_from_pixels(decode_cover(&bytes).expect("png"));
        let pixels = image.to_rgba8().expect("pixels");
        assert_eq!((pixels.width(), pixels.height()), (1, 1));
        assert_eq!(pixels.as_bytes(), &[10, 20, 30, 255]);
    }

    #[test]
    fn a_json_error_is_not_a_cover() {
        assert!(decode_cover(br#"{"status":"failed"}"#).is_none());
    }

    pub(super) fn tone_wav(seconds: f32) -> Vec<u8> {
        let rate = 44_100u32;
        let samples = (rate as f32 * seconds) as u32;
        let data_bytes = samples * 2;
        let mut bytes = Vec::with_capacity(44 + data_bytes as usize);
        bytes.extend(b"RIFF");
        bytes.extend((36 + data_bytes).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(rate.to_le_bytes());
        bytes.extend((rate * 2).to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend(data_bytes.to_le_bytes());
        bytes.resize(bytes.len() + data_bytes as usize, 0);
        bytes
    }

    #[test]
    fn end_of_file_moves_the_queue_index() {
        let dir = std::env::temp_dir();
        let first = dir.join("homemusic queue a.wav");
        let second = dir.join("homemusic queue b.wav");
        std::fs::write(&first, tone_wav(0.45)).unwrap();
        std::fs::write(&second, tone_wav(0.45)).unwrap();
        let mut queue = queue::Queue::from_tracks(
            "test",
            vec![
                queue::Item::file(&first.to_string_lossy(), "a"),
                queue::Item::file(&second.to_string_lossy(), "b"),
            ],
        );
        assert!(queue.select(0));
        let mut player = player::Player::open(player::PlayerOptions { null_audio: true });
        assert_eq!(player.status_or("ok"), "ok");
        player.load(queue.current().unwrap().path.as_str()).unwrap();
        let start = std::time::Instant::now();
        let mut moved = false;
        while start.elapsed() < std::time::Duration::from_secs(5) {
            if take_queue_step(&mut player, &mut queue) {
                player.load(queue.current().unwrap().path.as_str()).unwrap();
                moved = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(30));
        }
        assert!(moved, "the next file did not start");
        assert_eq!(queue.index(), Some(1));
        assert_eq!(queue.current().unwrap().title, "b");
        assert!(!player.take_natural_end());
    }

    #[test]
    fn search_hides_rows_and_keeps_the_queue_index() {
        let queue = queue::Queue::from_tracks(
            "Любимое",
            vec![
                queue::Item {
                    id: "a".into(),
                    path: String::new(),
                    listen_ref: String::new(),
                    title: "Visions".into(),
                    artist: "Damned Anthem".into(),
                    album: "Visions".into(),
                    meta: "MP3".into(),
                    duration_s: 200,
                },
                queue::Item {
                    id: "b".into(),
                    path: String::new(),
                    listen_ref: String::new(),
                    title: "За речкою".into(),
                    artist: "FOLKBEAT".into(),
                    album: "За речкою".into(),
                    meta: "MP3".into(),
                    duration_s: 197,
                },
            ],
        );
        assert_eq!(visible_sources(&queue, ""), vec![0, 1]);
        assert_eq!(visible_sources(&queue, "речк"), vec![1]);
        assert_eq!(visible_sources(&queue, "anthem"), vec![0]);
        assert!(visible_sources(&queue, "нет такого").is_empty());
    }

    #[test]
    fn catalog_listening_keeps_refs_even_for_downloaded_tracks() {
        let hits = hub::parse_search(&serde_json::json!({
            "tracks": [
                {"ref": "dz:1", "title": "Remote", "owned": false},
                {"ref": "dz:2", "title": "Downloading", "owned": false, "downloading": true},
                {"ref": "dz:3", "title": "Library", "owned": true, "nd_song_id": "nd3"},
                {"ref": "dz:4", "title": "Pending scan", "owned": true}
            ]
        }));
        let mut items = hits.into_iter().map(|hit| catalog_track(hit).unwrap());
        let remote = items.next().unwrap();
        assert!(remote.id.is_empty() && remote.path.is_empty());
        assert_eq!(remote.listen_ref, "dz:1");
        assert_eq!(items.next().unwrap().listen_ref, "dz:2");
        let library = items.next().unwrap();
        assert_eq!(library.id, "nd3");
        assert_eq!(library.listen_ref, "dz:3");
        assert_eq!(items.next().unwrap().listen_ref, "dz:4");
    }
}
