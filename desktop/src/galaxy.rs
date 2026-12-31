//! The projection stays in one aspect-preserving coordinate system, including hit testing.
//! The map has one input surface; star sprites are shared and only two covers can be wanted.
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

use serde_json::Value;
use slint::{ComponentHandle, Image, ModelRc, Rgba8Pixel, SharedPixelBuffer, VecModel};

use crate::{feature_context::Context, hub, queue, GalaxyAction, GalaxyCard, GalaxyDot, GalaxyLine,
    MusicGalaxy, StudioWindow};

const MAX_GROUP: usize = 12;
const INVALID: &str = "Не удалось прочитать карту звучания. Обновите Хаб и повторите запрос.";

struct Star {
    track: hub::Playable,
    u: f32,
    v: f32,
    liked: bool,
    near: Option<(usize, f32)>,
}

struct Map {
    stars: Vec<Star>,
    width: f32,
    height: f32,
    summary: String,
}

fn parse(body: &Value) -> Option<Map> {
    let rows = body["stars"].as_array()?;
    let sampled = body["sampled"].as_bool()?;
    let missing = body["missing"].as_u64()?;
    let explained = body["explained"].as_f64().filter(|n| (0.0..=1.0).contains(n))?;
    if rows.is_empty() || rows.len() > 960 || missing > 960 - rows.len() as u64 { return None; }
    let mut stars = Vec::with_capacity(rows.len());
    let mut ids = HashMap::with_capacity(rows.len());
    let (mut left, mut right, mut bottom, mut top) = (f32::MAX, f32::MIN, f32::MAX, f32::MIN);
    for (i, row) in rows.iter().enumerate() {
        let id = row["nd_song_id"].as_str()?;
        let track = hub::playable(row)?;
        if id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            || id != track.nd_song_id || track.reference.strip_prefix("nd:") != Some(id) || track.title.is_empty()
            || track.duration_s == 0 || ids.insert(id, i).is_some() { return None; }
        let coordinate = |field: &str| row[field].as_f64().filter(|n| n.abs() <= 2.000001).map(|n| n as f32);
        let (u, v) = (coordinate("x")?, -coordinate("y")?);
        left = left.min(u);
        right = right.max(u);
        bottom = bottom.min(v);
        top = top.max(v);
        stars.push(Star { track, u, v, liked: row["liked"].as_bool()?, near: None });
    }
    // Never jitter overlapping songs. Repeated clicks or the keyboard reach each exact recording.
    let width = right - left;
    let height = top - bottom;
    let span = width.max(height).max(f32::EPSILON);
    for (i, row) in rows.iter().enumerate() {
        let near = match (row.get("near")?, row.get("cosine")?) {
            (Value::Null, Value::Null) => None,
            (key, value) => {
                let anchor = *ids.get(key.as_str()?)?;
                if stars[i].liked || !stars[anchor].liked { return None; }
                Some((anchor, value.as_f64().filter(|v| (0.25..=1.0).contains(v))? as f32))
            }
        };
        let star = &mut stars[i];
        star.near = near;
        star.u = (star.u - (left + right) * 0.5) / span;
        star.v = (star.v - (top + bottom) * 0.5) / span;
    }
    let mut summary = format!("{}: {}", if sampled { "Звёзд в выборке" } else { "Звёзд" }, stars.len());
    if missing != 0 { summary.push_str(&format!(" · без анализа: {missing}")); }
    if width == 0.0 && height == 0.0 {
        summary.push_str(if stars.len() == 1 { " · пока одна точка" } else { " · позиции совпали, листайте стрелками" });
    } else {
        summary.push_str(&format!(" · на плоскости видно {:.0}% различий", explained * 100.0));
    }
    Some(Map { stars, width: width / span, height: height / span, summary })
}

// Only three textures for the whole sky. The favorite's warm core and diffraction rays
// are also distinct from a cool recommendation without relying on hue alone.
fn sprite(color: [u8; 3], rays: bool) -> Image {
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(80, 80);
    for (i, pixel) in pixels.make_mut_slice().iter_mut().enumerate() {
        let x = ((i % 80) as f32 - 39.5).abs() / 40.;
        let y = ((i / 80) as f32 - 39.5).abs() / 40.;
        let r = x.hypot(y);
        let spike = if rays { (-42. * x.min(y)).exp() * (1. - r).max(0.) } else { 0. };
        let hot = (1. - r * 7.).max(0.);
        let [red, green, blue] = color.map(|c| c + ((255 - c) as f32 * hot) as u8);
        let alpha = (255. * (spike + 0.68 * (-4.6 * r).exp() + (1.8 - r * 9.).max(0.))).min(255.) as u8;
        *pixel = Rgba8Pixel::new(red, green, blue, alpha);
    }
    Image::from_rgba8(pixels)
}

fn distance(star: &Star, u: f32, v: f32) -> f32 {
    (star.u - u).powi(2) + (star.v - v).powi(2)
}

fn hit(stars: &[Star], u: f32, v: f32, radius: f32, after: Option<usize>) -> Option<usize> {
    let mut best = None;
    let mut limit = radius * radius;
    for step in 0..stars.len() {
        let i = after.map_or(step, |a| (a + 1 + step) % stars.len());
        let d = distance(&stars[i], u, v);
        if d < limit {
            best = Some(i);
            limit = d;
            if d == 0. { break; }
        }
    }
    best
}

fn group(stars: &[Star], area: [f32; 4], center: Option<usize>) -> (Vec<usize>, usize) {
    let [x, y, x2, y2] = area;
    let (u, v) = ((x + x2) * 0.5, (y + y2) * 0.5);
    let mut ranked = Vec::with_capacity(MAX_GROUP + 1);
    let mut count = 0;
    for (i, star) in stars.iter().enumerate() {
        if center.is_none() && (!(x.min(x2)..=x.max(x2)).contains(&star.u)
            || !(y.min(y2)..=y.max(y2)).contains(&star.v)) { continue; }
        count += 1;
        let d = if center == Some(i) { -1. } else { distance(star, u, v) };
        let rank = ranked.partition_point(|&(other, _)| other <= d);
        if rank < MAX_GROUP {
            ranked.insert(rank, (d, i));
            ranked.truncate(MAX_GROUP);
        }
    }
    (ranked.into_iter().map(|(_, i)| i).collect(), count)
}

pub(crate) struct State {
    ctx: Context,
    loading: Option<Receiver<Result<Map, String>>>,
    stars: Vec<Star>,
    selection: Vec<usize>,
    hover: Option<usize>,
    timer: slint::Timer,
}

pub(crate) fn bind(ctx: &Context, window: &StudioWindow) -> Rc<RefCell<State>> {
    let owner = Rc::new(RefCell::new(State {
        ctx: ctx.clone(), loading: None, stars: Vec::new(), selection: Vec::new(), hover: None,
        timer: slint::Timer::default(),
    }));
    let panel = window.global::<MusicGalaxy>();
    let (state, weak) = (Rc::downgrade(&owner), window.as_weak());
    panel.on_command(move |action| {
        let (Some(owner), Some(window)) = (state.upgrade(), weak.upgrade()) else { return };
        let panel = window.global::<MusicGalaxy>();
        owner.borrow_mut().command(&window, &panel, action);
        watch(&owner, &window);
    });
    let (state, weak) = (Rc::downgrade(&owner), window.as_weak());
    panel.on_point(move |u, v, radius, pick| {
        let (Some(owner), Some(window)) = (state.upgrade(), weak.upgrade()) else { return };
        let panel = window.global::<MusicGalaxy>();
        let mut map = owner.borrow_mut();
        let current = map.selection.first().copied();
        let target = if radius > 0. { hit(&map.stars, u, v, radius, if pick { current } else { None }) } else { None };
        if pick {
            map.select(&panel, target.into_iter().collect(), 0);
        } else {
            if target == map.hover { return; }
            map.hover = target;
            panel.set_tip(target.map(|i| map.card(i)).unwrap_or_default());
        }
        drop(map);
        watch(&owner, &window);
    });
    let (state, weak) = (Rc::downgrade(&owner), window.as_weak());
    panel.on_region(move |a, b, c, d| {
        let (Some(owner), Some(window)) = (state.upgrade(), weak.upgrade()) else { return };
        let (selected, count) = group(&owner.borrow().stars, [a, b, c, d], None);
        owner.borrow_mut().select(&window.global::<MusicGalaxy>(), selected, count);
        watch(&owner, &window);
    });
    owner
}

// The regular cover worker already deduplicates requests and retains negative results.
// Debounce pointer changes; never queue artwork for every star traversed during a sweep.
fn watch(owner: &Rc<RefCell<State>>, window: &StudioWindow) {
    let state = owner.borrow();
    if state.timer.running() { return; }
    let (weak, window) = (Rc::downgrade(owner), window.as_weak());
    state.timer.start(slint::TimerMode::Repeated, Duration::from_millis(115), move || {
        let (Some(owner), Some(window)) = (weak.upgrade(), window.upgrade()) else { return };
        let panel = window.global::<MusicGalaxy>();
        let mut map = owner.borrow_mut();
        if let Some(job) = &map.loading {
            let reply = match job.try_recv() {
                Ok(result) => result,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => Err("Построение карты прервано. Повторите запрос.".into()),
            };
            map.loading = None;
            panel.set_busy(false);
            match reply {
                Ok(data) => map.install(&panel, data),
                Err(message) => panel.set_status(message.into()),
            }
        }
        if window.get_page() != 15 || !window.window().is_visible() || !map.covers(&panel) { map.timer.stop(); }
    });
}

impl State {
    fn install(&mut self, panel: &MusicGalaxy<'_>, data: Map) {
        self.stars = data.stars;
        let plain = sprite([174, 177, 255], false);
        let bright = sprite([255, 186, 74], true);
        let cool = sprite([48, 245, 241], false);
        let mut dots = Vec::with_capacity(self.stars.len());
        let mut lines = Vec::new();
        let mut favorites = 0;
        // Favorites come first from the Hub; paint them last so their cores stay visible.
        for star in self.stars.iter().rev() {
            let (glow, size) = if star.liked {
                favorites += 1;
                (&bright, 44)
            } else if let Some((i, _)) = star.near {
                let anchor = &self.stars[i];
                lines.push(GalaxyLine { u: star.u, v: star.v, end_u: anchor.u, end_v: anchor.v });
                (&cool, 34)
            } else { (&plain, 20) };
            dots.push(GalaxyDot { u: star.u, v: star.v, glow: glow.clone(), size });
        }
        panel.set_span_u(data.width);
        panel.set_span_v(data.height);
        panel.set_summary(data.summary.into());
        panel.set_likes(favorites);
        panel.set_lines(ModelRc::new(VecModel::from(lines)));
        panel.set_dots(ModelRc::new(VecModel::from(dots)));
        self.select(panel, vec![0], 0);
    }

    fn card(&self, i: usize) -> GalaxyCard {
        let star = &self.stars[i];
        let t = &star.track;
        let info = if let Some((j, cosine)) = star.near {
            let favorite = &self.stars[j].track;
            let score = format!("{cosine:.2}").replace('.', ",");
            format!("Открытие · сходство {score} с «{}»", favorite.title)
        } else if star.liked { "В избранном".into() } else { "Из библиотеки".into() };
        let artist = if t.album.is_empty() { t.artist.clone() } else { format!("{} · {}", t.artist, t.album) };
        let cover = self.ctx.hub.covers.borrow().images.get(&t.nd_song_id).cloned().flatten().unwrap_or_default();
        GalaxyCard {
            shown: true, u: star.u, v: star.v, cover, title: t.title.as_str().into(), artist: artist.into(),
            detail: format!("{} · {info}", queue::total_clock(t.duration_s.into())).into(),
        }
    }

    fn covers(&self, panel: &MusicGalaxy<'_>) -> bool {
        let hub = &self.ctx.hub;
        let mut pending = false;
        for (target, tip) in [(self.hover, true), (self.selection.first().copied(), false)] {
            let Some(index) = target else { continue };
            let mut card = if tip { panel.get_tip() } else { panel.get_focus_card() };
            if card.cover.size().width != 0 { continue; }
            let id = &self.stars[index].track.nd_song_id;
            let cache = hub.covers.borrow();
            if let Some(image) = cache.images.get(id) {
                if let Some(image) = image {
                    card.cover = image.clone();
                    if tip { panel.set_tip(card); } else { panel.set_focus_card(card); }
                }
            } else {
                pending = true;
                if cache.pending.len() < 8 && !cache.pending.contains(id) {
                    drop(cache);
                    crate::request_cover(hub, id);
                }
            }
        }
        pending
    }

    fn select(&mut self, panel: &MusicGalaxy<'_>, selection: Vec<usize>, total: usize) {
        self.selection = selection;
        self.hover = None;
        panel.set_tip(GalaxyCard::default());
        panel.set_focus_card(self.selection.first().map(|&i| self.card(i)).unwrap_or_default());
        let marks: Vec<_> = self.selection.iter().map(|&i| {
            let s = &self.stars[i];
            GalaxyDot { u: s.u, v: s.v, ..Default::default() }
        }).collect();
        panel.set_marks(ModelRc::new(VecModel::from(marks)));
        panel.set_status(if total > MAX_GROUP {
            format!("В рамке: {total}. Выбраны {MAX_GROUP} ближайших к центру.").into()
        } else if self.selection.is_empty() { "Здесь нет звёзд. Выберите другую область.".into() }
        else { Default::default() });
    }

    fn command(&mut self, window: &StudioWindow, panel: &MusicGalaxy<'_>, action: GalaxyAction) {
        if self.loading.is_some() { return; }
        if action == GalaxyAction::Load {
            self.stars.clear();
            self.selection.clear();
            self.hover = None;
            panel.set_dots(ModelRc::default());
            panel.set_marks(ModelRc::default());
            panel.set_lines(ModelRc::default());
            panel.set_focus_card(GalaxyCard::default());
            panel.set_tip(GalaxyCard::default());
            panel.set_summary(Default::default());
            panel.set_status(Default::default());
            panel.set_likes(0);
            panel.set_busy(true);
            let (tx, rx) = mpsc::channel();
            self.loading = Some(rx);
            let client = self.ctx.hub.hub.clone();
            std::thread::spawn(move || {
                let result = client.send("GET", "/api/galaxy", None)
                    .and_then(|body| parse(&body).ok_or_else(|| INVALID.to_owned()));
                let _ = tx.send(result);
            });
            return;
        }
        let n = self.stars.len();
        if n == 0 { return; }
        if matches!(action, GalaxyAction::Play | GalaxyAction::Wave) {
            let preferences = self.ctx.hub.recordings.borrow();
            if self.selection.iter().any(|&i| preferences.library_file(&self.stars[i].track.nd_song_id).is_some()) {
                panel.set_status("Для песни выбрана другая запись. Обновите карту перед запуском.".into());
                return;
            }
        }
        let current = self.selection.first().copied();
        match action {
            GalaxyAction::Previous | GalaxyAction::Next | GalaxyAction::Favorite | GalaxyAction::Discovery => {
                let previous = action == GalaxyAction::Previous;
                let start = current.unwrap_or(if previous { 0 } else { n - 1 });
                let target = (1..=n).map(|step| (start + if previous { n - step } else { step }) % n)
                    .find(|&i| match action {
                        GalaxyAction::Favorite => self.stars[i].liked,
                        GalaxyAction::Discovery => self.stars[i].near.is_some(),
                        _ => true,
                    });
                if let Some(i) = target { self.select(panel, vec![i], 0); }
            }
            GalaxyAction::Neighbors => {
                let Some(i) = current else { return };
                let (u, v) = (self.stars[i].u, self.stars[i].v);
                let (selected, _) = group(&self.stars, [u, v, u, v], Some(i));
                self.select(panel, selected, 0);
            }
            GalaxyAction::Play if current.is_some() => {
                let tracks = self.selection.iter().map(|&i| crate::playable_item(&self.stars[i].track)).collect();
                let mut queue = queue::Queue::from_tracks("Музыкальная галактика", tracks);
                queue.set_context("library");
                queue.select(0);
                self.ctx.launch_queue(queue, queue::Start::Manual);
                panel.set_status("Выбранные песни открыты в плеере.".into());
            }
            GalaxyAction::Wave if current.is_some() => {
                let ids = self.selection.iter().map(|&i| self.stars[i].track.nd_song_id.clone()).collect();
                crate::blend::start_wave(&self.ctx, window, ids);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chart() -> Value {
        json!({"sampled":false, "missing":1, "explained":0.34, "stars":[
            {"nd_song_id":"a","title":"A","duration_s":210,"x":-0.5,"y":0.25,"liked":true,"near":null,"cosine":null},
            {"nd_song_id":"b","title":"B","duration_s":182,"x":0.5,"y":-0.25,"liked":false,"near":"a","cosine":0.7},
            {"nd_song_id":"c","title":"C","duration_s":190,"x":0.5,"y":-0.25,"liked":false,"near":null,"cosine":null}
        ]})
    }

    #[test]
    fn aspect_ratio_and_coincident_recordings_survive_projection_and_picking() {
        let map = parse(&chart()).unwrap();
        assert_eq!((map.width, map.height), (1., 0.5));
        assert_eq!(hit(&map.stars, 0.5, 0.25, 0.01, None), Some(1));
        assert_eq!(hit(&map.stars, 0.5, 0.25, 0.01, Some(1)), Some(2));
        assert_eq!(hit(&map.stars, 0.5, 0.25, 0.01, Some(2)), Some(1));
        assert_eq!(hit(&map.stars, 0.4, 0.25, 0.01, None), None);
        let (selection, _) = group(&map.stars, [0.6, 0.3, 0.4, 0.1], None);
        assert_eq!(selection, [1, 2]);
        assert!(group(&map.stars, [-0.1, -0.1, 0.1, 0.1], None).0.is_empty());
    }

    #[test]
    fn region_is_limited_by_center_not_response_order_and_neighbors_keep_the_seed_first() {
        let mut body = chart();
        body["stars"] = Value::Array((0..25).map(|i| json!({
            "nd_song_id": format!("s{i}"), "title":"Название", "duration_s":180, "x": i as f64 / 25.,
            "y":0., "liked":false, "near":null, "cosine":null,
        })).collect());
        let map = parse(&body).unwrap();
        let (pick, total) = group(&map.stars, [-0.5, -1., 0.5, 1.], None);
        assert_eq!(total, 25);
        assert_eq!(pick.len(), 12);
        assert_eq!(pick[0], 12);
        assert!(pick.iter().all(|i| (6..=18).contains(i)));
        let (neighbors, _) = group(&map.stars, [0.5, 0., 0.5, 0.], Some(24));
        assert_eq!(neighbors, (13..25).rev().collect::<Vec<_>>());
    }

    #[test]
    fn rejects_unverified_links_or_substituted_playback_identity() {
        for (field, invalid) in [("near", json!("c")), ("near", json!("unknown")), ("ref", json!("dz:8")),
            ("nd_song_id", json!("a")), ("nd_song_id", json!("nd:b")), ("cosine", json!(1.5)), ("x", json!(9))] {
            let mut body = chart();
            body["stars"][1][field] = invalid;
            assert!(parse(&body).is_none(), "{field}");
        }
    }
}
