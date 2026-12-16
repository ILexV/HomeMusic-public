//! AutoEq by Jaakko Pasanen (MIT). Only explicit searches and profile selections
//! can contact GitHub. Search terms never leave the player.
use std::collections::BinaryHeap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Duration;

use crate::eq;

const RESULTS: &str = "https://raw.githubusercontent.com/jaakkopasanen/AutoEq/master/results/";
const INDEX_LIMIT: usize = 4 * 1024 * 1024;
const INDEX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);
const MAX_MATCHES: usize = 30;
const BAD_INDEX: &str = "Не удалось прочитать список моделей AutoEq";
const BAD_PROFILE: &str = "Профиль AutoEq повреждён или не подходит для 10-полосного эквалайзера";

#[derive(Debug)]
struct Entry {
    label: String,
    key: String,
    directory: String,
    settings: OnceLock<eq::Settings>,
}

#[derive(Debug, Clone)]
pub(crate) struct Model {
    pub label: String,
    entry: &'static Entry,
}

// Keep successes for this session, but let a later explicit action retry a failure.
fn cached<T>(cell: &OnceLock<T>, load: impl FnOnce() -> Result<T, String>) -> Result<&T, String> {
    if let Some(value) = cell.get() {
        return Ok(value);
    }
    let value = load()?;
    Ok(cell.get_or_init(|| value))
}

pub(crate) fn search(query: &str) -> Result<Vec<Model>, String> {
    static INDEX: OnceLock<Vec<Entry>> = OnceLock::new();
    let query = query.trim();
    if query.len() > 256 {
        return Err("Сократите название модели наушников".into());
    }
    let key = normalize(query);
    if key.is_empty() {
        return Err("Введите название модели наушников".into());
    }
    let entries = cached(&INDEX, load_index)?;
    Ok(matches(entries, query, &key)
        .into_iter()
        .map(|entry| Model { label: entry.label.clone(), entry })
        .collect())
}

pub(crate) fn correction(model: &Model) -> Result<eq::Settings, String> {
    let entry = model.entry;
    cached(&entry.settings, || {
        let (_, name) = entry.directory.rsplit_once('/').ok_or(BAD_INDEX)?;
        let file = format!("{}/{name}%20FixedBandEQ.txt", entry.directory);
        let text = download(&file, 4096)?;
        parse_profile(&text).ok_or_else(|| BAD_PROFILE.into())
    })
    .copied()
}

fn normalize(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

fn matches<'a>(entries: &'a [Entry], query: &str, key: &str) -> Vec<&'a Entry> {
    let words: Vec<_> = query.split_whitespace().map(normalize).filter(|s| !s.is_empty()).collect();
    // Break ties by index: AutoEq lists its preferred measurement first for each model.
    let mut best = BinaryHeap::with_capacity(MAX_MATCHES + 1);
    for (i, entry) in entries.iter().enumerate() {
        let rank = if entry.key == key {
            0
        } else if entry.key.starts_with(key) {
            1
        } else if entry.key.contains(key) {
            2
        } else if words.len() > 1 && words.iter().all(|word| entry.key.contains(word)) {
            3
        } else {
            continue;
        };
        best.push((rank, i));
        if best.len() > MAX_MATCHES {
            best.pop();
        }
    }
    best.into_sorted_vec().into_iter().map(|(_, i)| &entries[i]).collect()
}

// INDEX.md has exactly three relative path components: source, rig/form, model.
// Compare the percent-encoded UTF-8 bytes with the visible text, not just the
// hostname. Neither redirects nor an edited cache can supply another URL.
fn component(encoded: &str, text: &str) -> bool {
    if matches!(text, "" | "." | "..") || text.contains(['/', '\\', '?', '#', ':', '%']) {
        return false;
    }
    let mut bytes = encoded.bytes();
    text.bytes().all(|expected| match bytes.next() {
        Some(b'%') => {
            let hi = bytes.next().and_then(|b| (b as char).to_digit(16));
            let lo = bytes.next().and_then(|b| (b as char).to_digit(16));
            hi.zip(lo).is_some_and(|(hi, lo)| hi * 16 + lo == u32::from(expected))
        }
        byte => byte == Some(expected),
    }) && bytes.next().is_none()
}

fn entry(line: &str) -> Option<Entry> {
    if line.len() > 1024 || line.chars().any(char::is_control) {
        return None;
    }
    let (name, link) = line.strip_prefix("- [")?.split_once("](./")?;
    let (directory, attribution) = link.rsplit_once(") by ")?;
    let (source, rest) = directory.split_once('/')?;
    let (measurement, model) = rest.split_once('/')?;
    let (author, rig) = attribution.split_once(" on ").unwrap_or((attribution, ""));
    let (equipment, form) = measurement.rsplit_once("%20").unwrap_or(("", measurement));
    if !matches!(form, "in-ear" | "over-ear" | "earbud")
        || !component(source, author)
        || !(equipment.is_empty() && rig.is_empty() || component(equipment, rig))
        || !component(model, name)
    {
        return None;
    }
    let key = normalize(name);
    if key.is_empty() {
        return None;
    }
    Some(Entry {
        label: format!("{name} — {attribution}"),
        key,
        directory: directory.to_owned(),
        settings: OnceLock::new(),
    })
}

fn parse_index(text: &str) -> Result<Vec<Entry>, String> {
    if text.lines().next() != Some("# Index") {
        return Err(BAD_INDEX.into());
    }
    let entries: Vec<_> = text.lines().filter_map(entry).collect();
    if entries.is_empty() {
        return Err(BAD_INDEX.into());
    }
    Ok(entries)
}

fn parse_profile(text: &str) -> Option<eq::Settings> {
    fn db(text: &str) -> Option<f32> {
        let value = text.parse::<f32>().ok()?;
        value.is_finite().then(|| eq::clamp_db(value))
    }
    let mut lines = text.trim().lines();
    let preamp = db(lines.next()?.strip_prefix("Preamp: ")?.strip_suffix(" dB")?)?;
    let mut bands = [0.0; 10];
    let frequencies = [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
    for (i, hz) in frequencies.into_iter().enumerate() {
        let (number, filter) = lines.next()?.strip_prefix("Filter ")?.split_once(": ON PK Fc ")?;
        let (frequency, gain) = filter.split_once(" Hz Gain ")?;
        if number.parse::<usize>().ok()? != i + 1 || frequency.parse::<u32>().ok()? != hz {
            return None;
        }
        bands[i] = db(gain.strip_suffix(" dB Q 1.41")?)?;
    }
    lines.next().is_none().then_some(eq::Settings { enabled: true, preamp, bands })
}

fn read_text(reader: impl Read, limit: usize) -> Result<String, String> {
    let mut text = String::new();
    reader.take(limit as u64 + 1).read_to_string(&mut text)
        .map_err(|_| "Не удалось прочитать данные AutoEq")?;
    if text.len() > limit {
        return Err("Слишком большой ответ AutoEq".into());
    }
    Ok(text)
}

fn download(file: &str, limit: usize) -> Result<String, String> {
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(Duration::from_secs(15)).build();
    let response = match agent.get(&format!("{RESULTS}{file}")).call() {
        Ok(response) if response.status() == 200 => response,
        Ok(response) | Err(ureq::Error::Status(_, response)) => {
            return Err(format!("Данные AutoEq недоступны на GitHub (HTTP {})", response.status()));
        }
        Err(ureq::Error::Transport(_)) => {
            return Err("Не удалось подключиться к GitHub за данными AutoEq. Проверьте сеть".into());
        }
    };
    read_text(response.into_reader(), limit)
}

fn index_path() -> Option<PathBuf> {
    let dir = |name| std::env::var_os(name).map(PathBuf::from).filter(|p| p.is_absolute());
    if cfg!(windows) {
        return Some(dir("LOCALAPPDATA")?.join("HomeMusic/autoeq/INDEX.md"));
    }
    let root = dir("XDG_CACHE_HOME").or_else(|| dir("HOME").map(|p| p.join(".cache")))?;
    Some(root.join("homemusic/autoeq/INDEX.md"))
}

fn read_cache(path: &Path) -> Option<(Vec<Entry>, bool)> {
    let file = File::open(path).ok()?;
    let age = file.metadata().ok()?.modified().ok()?.elapsed().ok()?;
    let entries = parse_index(&read_text(file, INDEX_LIMIT).ok()?).ok()?;
    Some((entries, age < INDEX_AGE))
}

fn write_cache(path: &Path, text: &str) -> std::io::Result<()> {
    let parent = path.parent().unwrap();
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(text.as_bytes())?;
    temp.persist(path)?;
    Ok(())
}

fn load_index() -> Result<Vec<Entry>, String> {
    let path = index_path();
    let local = path.as_deref().and_then(read_cache);
    if let Some((entries, true)) = local {
        return Ok(entries);
    }
    let update = download("INDEX.md", INDEX_LIMIT).and_then(|text| {
        let entries = parse_index(&text)?;
        if let Some(path) = path {
            // A read-only cache shouldn't prevent using the downloaded index.
            let _ = write_cache(&path, &text);
        }
        Ok(entries)
    });
    update.or_else(|error| local.map(|(entries, _)| entries).ok_or(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = "# Index\n\
        - [1MORE Aero (ANC Off)](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20Off)) by HypetheSonics on GRAS RA0045\n\
        - [1MORE Aero (ANC On)](./HypetheSonics/GRAS%20RA0045%20in-ear/1MORE%20Aero%20(ANC%20On)) by HypetheSonics on GRAS RA0045\n\
        - [1MORE Quad Driver](./oratory1990/in-ear/1MORE%20Quad%20Driver) by oratory1990\n\
        - [1MORE Quad Driver](./crinacle/711%20in-ear/1MORE%20Quad%20Driver) by crinacle on 711\n\
        - [Vision Ears PHöNIX](./HypetheSonics/GRAS%20RA0045%20in-ear/Vision%20Ears%20PH%C3%B6NIX) by HypetheSonics on GRAS RA0045";

    const PROFILE: &str = "Preamp: -10.9 dB\n\
        Filter 1: ON PK Fc 31 Hz Gain -0.9 dB Q 1.41\n\
        Filter 2: ON PK Fc 62 Hz Gain -2.6 dB Q 1.41\n\
        Filter 3: ON PK Fc 125 Hz Gain -2.4 dB Q 1.41\n\
        Filter 4: ON PK Fc 250 Hz Gain -3.2 dB Q 1.41\n\
        Filter 5: ON PK Fc 500 Hz Gain 3.0 dB Q 1.41\n\
        Filter 6: ON PK Fc 1000 Hz Gain -2.6 dB Q 1.41\n\
        Filter 7: ON PK Fc 2000 Hz Gain -0.8 dB Q 1.41\n\
        Filter 8: ON PK Fc 4000 Hz Gain 2.8 dB Q 1.41\n\
        Filter 9: ON PK Fc 8000 Hz Gain 4.2 dB Q 1.41\n\
        Filter 10: ON PK Fc 16000 Hz Gain 10.8 dB Q 1.41";

    #[test]
    fn local_search_preserves_measurement_order_and_distinguishes_modes() {
        let index = parse_index(INDEX).unwrap();
        let find = |query: &str| matches(&index, query, &normalize(query));
        let drivers = find("1more quad-driver");
        assert_eq!(drivers[0].label, "1MORE Quad Driver — oratory1990");
        assert_eq!(drivers[1].label, "1MORE Quad Driver — crinacle on 711");
        let anc = find("Aero on");
        assert_eq!(anc.len(), 1);
        assert!(anc[0].directory.ends_with("1MORE%20Aero%20(ANC%20On)"));
        assert_eq!(find("PHÖNIX")[0].key, "visionearsphönix");
    }

    #[test]
    fn malformed_or_untrusted_links_cannot_supply_a_profile_path() {
        for line in [
            "- [X](https://example.org/X) by example.org",
            "- [X](./%2e%2e/in-ear/X) by ..",
            "- [X](./source/in-ear/%2fX) by source",
            "- [X](./source/in-ear/X?other) by source",
            "- [X](./source/in-ear/Y) by source",
            "- [X](./source/in-ear/../X) by source",
        ] {
            assert!(entry(line).is_none(), "{line}");
        }
        assert!(parse_index("<html>Bad Gateway</html>").is_err());
        assert!(read_text(INDEX.as_bytes(), INDEX.len() - 1).is_err());
    }

    #[test]
    fn fixed_band_import_preserves_preamp_and_limits_extreme_gains() {
        let profile = parse_profile(&PROFILE.replace("10.8", "14.0")).unwrap();
        assert!(profile.enabled);
        assert_eq!(profile.preamp, -10.9);
        assert_eq!(profile.bands, [-0.9, -2.6, -2.4, -3.2, 3.0, -2.6, -0.8, 2.8, 4.2, 12.0]);
    }

    #[test]
    fn partial_or_incompatible_filters_never_produce_partial_settings() {
        assert!(parse_profile(PROFILE.lines().next().unwrap()).is_none());
        for (from, to) in [("10.8", "NaN"), ("-10.9", "inf"), ("31 Hz", "62 Hz"),
            ("ON PK", "OFF PK"), ("Q 1.41", "Q 0.7"), ("Filter 9:", "Filter 8:")] {
            assert!(parse_profile(&PROFILE.replace(from, to)).is_none(), "{to}");
        }
    }
}
