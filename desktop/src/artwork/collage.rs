//! One background lane for playlist metadata and mosaics. A new viewport
//! replaces queued work; it never blocks the playing-cover worker.
use std::collections::{HashSet, VecDeque};
use std::sync::{mpsc, Arc, Mutex};

use image::{imageops, RgbaImage};

use crate::{home, media_cache, navidrome, CoverCache, CoverPixels, HubEvent};

struct Job {
    key: String,
    playlist: String,
    fallback: String,
}

pub(crate) struct Worker {
    wake: mpsc::SyncSender<()>,
    jobs: Arc<Mutex<VecDeque<Job>>>,
    pending: std::cell::RefCell<HashSet<String>>,
}

pub(crate) fn key(row: &home::Row) -> String {
    // Include the playlist identity even when two lists have no server art.
    format!("playlist-grid:{}:{}:{}:{}", row.key.len(), row.key, row.duration_s, row.cover_id)
}

impl Worker {
    pub(crate) fn new(config: &navidrome::ServerConfig, events: Arc<Mutex<Vec<HubEvent>>>) -> Self {
        let config = config.clone();
        let jobs = Arc::new(Mutex::new(VecDeque::<Job>::new()));
        let work = jobs.clone();
        let (wake, rx) = mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let cache = media_cache::Cache::new(&config);
            while rx.recv().is_ok() {
                loop {
                    let Some(job) = work.lock().unwrap().pop_front() else { break };
                    let fetch = |id: &str| cache.cover(id, || navidrome::cover_art(&config, id));
                    let tracks = navidrome::playlist_art(&config, &job.playlist);
                    let mut pictures = Vec::new();
                    for id in &tracks {
                        if let Some(pixels) = fetch(id) {
                            if !pictures.iter().any(|p: &CoverPixels| p.bytes == pixels.bytes) {
                                pictures.push(pixels);
                            }
                        }
                    }
                    let pixels = compose(pictures).or_else(|| {
                        if job.fallback.is_empty() || tracks.contains(&job.fallback) { None } else { fetch(&job.fallback) }
                    });
                    crate::push_event(&events, HubEvent::Cover { id: job.key, pixels });
                }
            }
        });
        Self { wake, jobs, pending: Default::default() }
    }

    pub(crate) fn finish(&self, key: &str) { self.pending.borrow_mut().remove(key); }

    pub(crate) fn request(&self, cache: &CoverCache, rows: &[home::Row]) {
        let mut pending = self.pending.borrow_mut();
        let mut jobs = self.jobs.lock().unwrap();
        for old in jobs.drain(..) { pending.remove(&old.key); }
        for row in rows.iter().filter(|r| r.kind == "playlist" && !r.key.is_empty()) {
            let key = key(row);
            if cache.images.contains_key(&key) || !pending.insert(key.clone()) { continue; }
            jobs.push_back(Job { key, playlist: row.key.clone(), fallback: row.cover_id.clone() });
        }
        if !jobs.is_empty() { let _ = self.wake.try_send(()); }
    }
}

// Two covers split the square; a third splits the right column. Only four
// real images make a 2×2 grid. Never repeat an image to fill an empty cell.
fn compose(mut pictures: Vec<CoverPixels>) -> Option<CoverPixels> {
    let count = pictures.len();
    if count < 2 { return pictures.pop(); }
    const HALF: u32 = 64;
    const EDGE: u32 = HALF * 2;
    let mut mosaic = RgbaImage::new(EDGE, EDGE);
    for (i, p) in pictures.into_iter().enumerate() {
        let (x, y, height) = match (count, i) {
            (2 | 3, 0) => (0, 0, EDGE),
            (2, _) => (HALF, 0, EDGE),
            (3, _) => (HALF, (i as u32 - 1) * HALF, HALF),
            _ => (i as u32 % 2 * HALF, i as u32 / 2 * HALF, HALF),
        };
        let image = RgbaImage::from_raw(p.width, p.height, p.bytes)?;
        let width = p.width.min(p.height * HALF / height).max(1);
        let crop_height = p.height.min(width * height / HALF).max(1);
        let crop = imageops::crop_imm(&image, (p.width - width) / 2, (p.height - crop_height) / 2, width, crop_height);
        let tile = imageops::thumbnail(&*crop, HALF, height);
        imageops::replace(&mut mosaic, &tile, x.into(), y.into());
    }
    Some(CoverPixels { bytes: mosaic.into_raw(), width: EDGE, height: EDGE })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn different_playlists_sharing_default_art_never_share_a_mosaic() {
        let list = |id: &str| home::Row {
            key: id.into(), kind: "playlist", title: "Микс".into(),
            cover_id: "generic".into(), ..Default::default()
        };
        assert_ne!(key(&list("a")), key(&list("b")));
    }

    #[test]
    fn missing_art_never_invents_or_repeats_a_tile() {
        let picture = |red| CoverPixels { bytes: vec![red, 0, 0, 255], width: 1, height: 1 };
        assert!(compose(vec![]).is_none());
        assert_eq!(compose(vec![picture(7)]).unwrap().bytes, [7, 0, 0, 255]);
        for (count, expected) in [(2, [1, 2, 1, 2]), (3, [1, 2, 1, 3]), (4, [1, 2, 3, 4])] {
            let grid = compose((1..=count).map(picture).collect()).unwrap();
            let last = grid.width as usize - 1;
            let red = |x, y| grid.bytes[4 * (y * grid.width as usize + x)];
            assert_eq!([red(0, 0), red(last, 0), red(0, last), red(last, last)], expected);
        }
    }
}
