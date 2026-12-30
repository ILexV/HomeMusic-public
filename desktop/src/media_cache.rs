//! Disposable player derivatives, separate from the user's pinned offline recordings.
//! Cache hits never refresh the write time: a server can replace art under the same ID.
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use md5::{Digest, Md5};

use crate::{navidrome::ServerConfig, CoverPixels};

const VERSION: &[u8; 4] = b"HM01";
const COVER_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
pub(super) const COVER_SIDE: u32 = 256;
const COVER_BYTES: usize = (COVER_SIDE * COVER_SIDE * 4) as usize;
// Bound both storage and the work per insertion. Each bucket keeps the newest
// entries, across accounts, so changing servers cannot grow the cache forever.
const BUCKETS: u8 = 64;
const COVERS_PER_BUCKET: usize = 8; // 128 MiB of RGBA at most.

fn root() -> Option<PathBuf> {
    let dir = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    if cfg!(windows) {
        return Some(dir("LOCALAPPDATA")?.join("HomeMusic/media"));
    }
    let root = dir("XDG_CACHE_HOME").or_else(|| dir("HOME").map(|p| p.join(".cache")))?;
    Some(root.join("homemusic/media"))
}

#[derive(Default)]
pub(super) struct Cache {
    root: Option<PathBuf>,
    account: String,
}

impl Cache {
    pub(super) fn new(config: &ServerConfig) -> Self {
        Self::at(root(), config)
    }

    pub(super) fn at(root: Option<PathBuf>, config: &ServerConfig) -> Self {
        Self { root, account: crate::playback_session::account_key(config) }
    }

    // Only a digest is used in paths. Neither the server nor the media identifiers
    // are written to an index. Lengths distinguish tuples with the same concatenation.
    pub(super) fn entry(&self, kind: &str, identity: &[&[u8]]) -> Option<Entry> {
        let root = self.root.as_ref()?;
        let mut hash = Md5::new();
        hash.update(self.account.as_bytes());
        hash.update(kind.as_bytes());
        for value in identity {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        }
        let key = hash.finalize();
        let bucket = root.join(format!("{kind}-{:02x}", key[0] % BUCKETS));
        Some(Entry { path: bucket.join(format!("{key:x}.hmc")) })
    }

    pub(super) fn cover(&self, id: &str, fetch: impl FnOnce() -> Option<Vec<u8>>) -> Option<CoverPixels> {
        let entry = self.entry("cover", &[id.as_bytes()]);
        if let Some(pixels) = entry.as_ref().and_then(Entry::read_cover) {
            return Some(pixels);
        }
        let pixels = crate::decode_cover(&fetch()?)?;
        // Save only the resized pixels, not the original image or its metadata.
        if let Some(entry) = entry {
            let _ = entry.write(&[&pixels.bytes, &pixels.width.to_le_bytes(), &pixels.height.to_le_bytes()], COVERS_PER_BUCKET);
        }
        Some(pixels)
    }
}

pub(super) struct Entry {
    path: PathBuf,
}

impl Entry {
    fn read_cover(&self) -> Option<CoverPixels> {
        let mut bytes = self.read(COVER_BYTES + 8, COVER_AGE)?;
        let length = bytes.len().checked_sub(8)?;
        let width = u32::from_le_bytes(bytes[length..length + 4].try_into().ok()?);
        let height = u32::from_le_bytes(bytes[length + 4..].try_into().ok()?);
        if !(1..=COVER_SIDE).contains(&width) || !(1..=COVER_SIDE).contains(&height)
            || length != (width * height * 4) as usize { return None; }
        bytes.truncate(length);
        Some(CoverPixels { bytes, width, height })
    }

    // Bind the checksum to this account and recording as well as the bytes.
    fn checksum(&self, parts: &[&[u8]]) -> [u8; 16] {
        let mut hash = Md5::new();
        hash.update(self.path.file_name().unwrap().as_encoded_bytes());
        for part in parts { hash.update(part); }
        hash.finalize().into()
    }

    pub(super) fn read(&self, max: usize, age: Duration) -> Option<Vec<u8>> {
        let metadata = fs::symlink_metadata(&self.path).ok()?;
        if !metadata.is_file() || metadata.modified().ok()?.elapsed().ok()? >= age { return None; }
        let len = metadata.len().checked_sub(20)?;
        if len > max as u64 { return None; }
        let mut file = File::open(&self.path).ok()?;
        let mut header = [0; 20];
        file.read_exact(&mut header).ok()?;
        if &header[..4] != VERSION { return None; }
        let mut bytes = vec![0; len as usize];
        file.read_exact(&mut bytes).ok()?;
        (self.checksum(&[&bytes]) == header[4..]).then_some(bytes)
    }

    pub(super) fn write(&self, parts: &[&[u8]], limit: usize) -> io::Result<()> {
        let bucket = self.path.parent().unwrap();
        fs::create_dir_all(bucket)?;
        if !fs::symlink_metadata(bucket)?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        let mut temp = tempfile::Builder::new().prefix(".part-").tempfile_in(bucket)?;
        temp.write_all(VERSION)?;
        temp.write_all(&self.checksum(parts))?;
        for part in parts { temp.write_all(part)?; }

        let mut others = Vec::new();
        for file in fs::read_dir(bucket)? {
            let file = file?;
            if !file.file_type()?.is_file() || file.file_name() == self.path.file_name().unwrap() { continue; }
            let name = file.file_name();
            let Some(name) = name.to_str() else { continue; };
            if name.strip_suffix(".hmc").is_some_and(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit())) {
                others.push((file.metadata()?.modified()?, file.path()));
            } else if name.starts_with(".part-") && file.metadata()?.modified()?.elapsed().is_ok_and(|age| age > Duration::from_secs(86400)) {
                // An interrupted write is never a hit. Don't race another live writer.
                let _ = fs::remove_file(file.path());
            }
        }
        if others.len() >= limit {
            others.sort_unstable();
            for (_, old) in &others[..=others.len() - limit] { fs::remove_file(old)?; }
        }
        temp.persist(&self.path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;
    use std::cell::Cell;
    use std::time::SystemTime;

    fn png(red: u8) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&[red, 20, 30, 255], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        bytes
    }

    #[test]
    fn restart_reuses_only_fresh_art_for_the_same_account() {
        let root = tempfile::tempdir().unwrap();
        let open = |user: &str| Cache::at(Some(root.path().into()), &ServerConfig {
            user: user.into(), ..ServerConfig::default()
        });
        let requests = Cell::new(0);
        let fetch = || {
            requests.set(requests.get() + 1);
            Some(png(requests.get()))
        };
        let cover = |user| open(user).cover("album", fetch).unwrap().bytes;
        assert_eq!(cover("first"), [1, 20, 30, 255]);
        assert_eq!(cover("other"), [2, 20, 30, 255]);
        assert_eq!(cover("first"), [1, 20, 30, 255]);
        assert_eq!(requests.get(), 2);
        let path = open("first").entry("cover", &[b"album"]).unwrap().path;
        File::options().write(true).open(path).unwrap()
            .set_modified(SystemTime::now() - COVER_AGE - Duration::from_secs(60)).unwrap();
        assert_eq!(cover("first"), [3, 20, 30, 255]);
        assert_eq!(requests.get(), 3);
    }

    #[test]
    fn invalid_thumbnails_are_refetched_and_write_failure_does_not_hide_art() {
        let root = tempfile::tempdir().unwrap();
        let cache = Cache::at(Some(root.path().into()), &ServerConfig::default());
        let entry = cache.entry("cover", &[b"album"]).unwrap();
        let load = |red| cache.cover("album", || Some(png(red))).unwrap().bytes[0];
        assert_eq!(load(1), 1);
        let mut bytes = fs::read(&entry.path).unwrap();
        bytes[20] ^= 1; // one changed pixel in an otherwise well-formed file
        fs::write(&entry.path, &bytes).unwrap();
        assert_eq!(load(2), 2);
        File::options().write(true).open(&entry.path).unwrap().set_len(10_000_000).unwrap();
        assert_eq!(load(3), 3);
        entry.write(&[&[1; 4], &u32::MAX.to_le_bytes(), &1u32.to_le_bytes()], COVERS_PER_BUCKET).unwrap();
        assert_eq!(load(4), 4);
        fs::write(&entry.path, b"truncated").unwrap();
        assert!(cache.cover("album", || Some(b"bad image".to_vec())).is_none());
        assert_eq!(load(5), 5);
        let unavailable = Cache::at(Some(entry.path), &ServerConfig::default());
        assert_eq!(unavailable.cover("album", || Some(png(6))).unwrap().bytes[0], 6);
    }

    #[test]
    fn full_bucket_evicts_oldest_without_touching_other_files() {
        let root = tempfile::tempdir().unwrap();
        let entry = |n| Entry { path: root.path().join(format!("{n:032x}.hmc")) };
        let unrelated = root.path().join("notes");
        fs::write(&unrelated, b"keep").unwrap();
        entry(1).write(&[b"one"], 2).unwrap();
        entry(2).write(&[b"two"], 2).unwrap();
        File::options().write(true).open(entry(2).path).unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(60)).unwrap();
        entry(3).write(&[b"three"], 2).unwrap();
        assert_eq!(entry(1).read(8, COVER_AGE).unwrap(), b"one");
        assert!(!entry(2).path.exists());
        assert_eq!(entry(3).read(8, COVER_AGE).unwrap(), b"three");
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
    }
}
