//! The playing queue. Next and previous stay inside this list.

use std::sync::atomic::{AtomicU64, Ordering};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet, VecDeque};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat { #[default] Off, All, One }

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Shuffle {
    #[default] Off = 0, Ordinary = 1, Smart = 2,
    Musical = 3, NoRepeats = 4, Forgotten = 5, Diverse = 6, Rising = 7,
}

impl Shuffle {
    pub(crate) fn from_code(code: u64) -> Self {
        match code {
            1 => Self::Ordinary, 2 => Self::Smart, 3 => Self::Musical, 4 => Self::NoRepeats,
            5 => Self::Forgotten, 6 => Self::Diverse, 7 => Self::Rising, _ => Self::Off,
        }
    }

    pub(crate) fn custom(self) -> bool {
        !matches!(self, Self::Off | Self::Ordinary | Self::Smart)
    }

    pub(crate) fn analysis(self) -> Option<&'static str> {
        match self {
            Self::Musical => Some("musical"),
            Self::Forgotten => Some("forgotten"),
            Self::Rising => Some("rising"),
            _ => None,
        }
    }
}

/// The action that started this attempt, not a property of the queued track.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start { Manual, Auto, Repeat, Unknown }

impl Start {
    pub fn trigger(self) -> Option<&'static str> {
        match self {
            Self::Manual => Some("manual"),
            Self::Auto => Some("auto"),
            Self::Repeat => Some("repeat"),
            Self::Unknown => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Recommendation {
    pub session: String,
    pub label: String,
}

fn next_revision() -> u64 {
    static REVISION: AtomicU64 = AtomicU64::new(1);
    REVISION.fetch_add(1, Ordering::Relaxed)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Item {
    pub id: String,
    pub path: String,
    /// Stable Hub ref, retained alongside a library ID for catalog tracks.
    /// The stream URL is built at play time and is not stored here.
    pub listen_ref: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub meta: String,
    pub duration_s: u32,
}

impl Item {
    pub fn file(path: &str, title: &str) -> Self {
        Self {
            id: String::new(),
            path: path.to_string(),
            listen_ref: String::new(),
            title: title.to_string(),
            artist: String::new(),
            album: String::new(),
            meta: String::new(),
            duration_s: 0,
        }
    }
}

// A journal owns only the items actually removed. All references are to
// occurrences, never a title, a filtered index, or even a song ID.
struct RemovedRow {
    item: Item,
    row: u64,
    automatic: bool,
    recommendation: Option<Recommendation>,
    source: Option<std::sync::Arc<str>>,
    playback_error: Option<String>,
    was_current: bool,
    played: bool,
}

#[derive(Default)]
struct Edit {
    order: Vec<u64>,
    original: Option<Vec<u64>>,
    removed: Vec<RemovedRow>,
    added: Vec<u64>,
    pins: Vec<u64>,
}

pub struct Queue {
    name: String,
    items: Vec<Item>,
    index: Option<usize>,
    revision: u64,
    /// Identity of the current playback occurrence, independent of row position.
    current_token: Option<u64>,
    instance: u64,
    rows: Vec<u64>,
    original: Option<Vec<u64>>,
    recommendations: HashMap<u64, Recommendation>,
    // A song inserted from a different surface does not belong to the list around it.
    sources: HashMap<u64, std::sync::Arc<str>>,
    playback_errors: HashMap<u64, String>,
    undo: VecDeque<Edit>,
    toast: Option<std::time::Instant>,
    pins: HashSet<u64>,
    automatic: HashSet<u64>,
    smart_session: String,
    workspace: Option<usize>,
    repeat: Repeat,
    shuffle: Shuffle,
    // An analysis is not an applied mode until a validated permutation arrives.
    requested: Option<Shuffle>,
    played: HashSet<u64>,
    // Preloading asks repeatedly, even when there was no edit or selection.
    next_unplayed: std::cell::Cell<(u64, Option<usize>)>,
    smart_enabled: bool,
    context: String,
}

impl Queue {
    pub fn from_tracks(name: impl Into<String>, items: Vec<Item>) -> Self {
        Self {
            instance: next_revision(),
            rows: (0..items.len()).map(|_| next_revision()).collect(),
            original: None,
            recommendations: HashMap::new(),
            sources: HashMap::new(),
            playback_errors: HashMap::new(),
            undo: VecDeque::new(),
            toast: None,
            pins: HashSet::new(),
            automatic: HashSet::new(),
            smart_session: String::new(),
            workspace: None,
            repeat: Repeat::Off,
            shuffle: Shuffle::Off,
            requested: None,
            played: HashSet::new(),
            next_unplayed: std::cell::Cell::default(),
            smart_enabled: true,
            context: String::new(),
            name: name.into(),
            items,
            index: None,
            revision: next_revision(),
            current_token: None,
        }
    }

    pub fn from_path(path: &str, title: &str, meta: &str) -> Self {
        let mut item = Item::file(path, title);
        item.meta = meta.to_string();
        Self::from_tracks(String::new(), vec![item])
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn into_items(self) -> Vec<Item> {
        self.items
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn index(&self) -> Option<usize> {
        self.index
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn current_token(&self) -> Option<u64> {
        self.current_token
    }

    pub fn current(&self) -> Option<&Item> {
        self.index.and_then(|index| self.items.get(index))
    }

    /// Play this row, including the row that is already current.
    pub fn select(&mut self, index: usize) -> bool {
        if index >= self.items.len() {
            return false;
        }
        if self.played.len() == self.rows.len() && (self.index != Some(index) || self.repeat == Repeat::All) {
            self.played.clear();
        }
        self.index = Some(index);
        self.played.insert(self.rows[index]);
        self.revision = next_revision();
        self.current_token = Some(self.revision);
        true
    }

    /// Append tracks without changing the current selection.
    pub fn extend(&mut self, items: impl IntoIterator<Item = Item>) {
        let first = self.rows.len();
        self.append(items);
        if first < self.rows.len() {
            self.remember(Edit { added: self.rows[first..].to_vec(), ..Edit::default() });
        }
    }

    pub(crate) fn extend_wave(&mut self, items: impl IntoIterator<Item = Item>) {
        let first = self.rows.len();
        self.append(items);
        if !self.context.starts_with("wave:") {
            self.automatic.extend(&self.rows[first..]);
        }
    }

    fn append(&mut self, items: impl IntoIterator<Item = Item>) {
        let previous_len = self.items.len();
        self.items.extend(items);
        if self.items.len() != previous_len {
            for _ in previous_len..self.items.len() {
                let row = next_revision();
                self.rows.push(row);
                if let Some(original) = &mut self.original { original.push(row); }
            }
            self.revision = next_revision();
        }
    }

    pub(crate) fn pinned(&self, index: usize) -> bool {
        self.rows.get(index).is_some_and(|row| self.pins.contains(row))
    }

    pub(crate) fn suggested(&self, index: usize) -> bool {
        self.rows.get(index).is_some_and(|row| {
            self.automatic.contains(row) || self.recommendations.contains_key(row)
                || !self.sources.contains_key(row) && (self.context.starts_with("wave:")
                    || self.context.starts_with("mix:") || self.context == "discover")
        })
    }

    pub(crate) fn workspace(&self) -> Option<usize> { self.workspace }
    pub(crate) fn set_workspace(&mut self, slot: usize) {
        if self.workspace != Some(slot) {
            self.workspace = Some(slot);
            self.revision = next_revision();
        }
    }

    /// A new physical load is a new occurrence, even if this parked queue has
    /// not changed since it was last active. Old requests must no longer match.
    pub(crate) fn activate(&mut self) {
        self.revision = next_revision();
        self.current_token = self.index.map(|_| self.revision);
        self.toast = None;
    }

    pub(crate) fn smart_session(&self) -> &str { &self.smart_session }
    pub(crate) fn set_smart_session(&mut self, id: &str) {
        if self.smart_session != id {
            id.clone_into(&mut self.smart_session);
            self.revision = next_revision();
        }
    }

    fn remember(&mut self, edit: Edit) {
        if self.undo.len() == 24 { self.undo.pop_front(); }
        self.undo.push_back(edit);
        self.toast = Some(std::time::Instant::now());
    }

    fn checkpoint(&self) -> Edit {
        Edit { order: self.rows.clone(), original: self.original.clone(), ..Edit::default() }
    }

    pub(crate) fn pin_rows(&mut self, selected: &HashSet<u64>, pin: bool) -> bool {
        let mut changed = Vec::new();
        for &row in &self.rows {
            if selected.contains(&row) && if pin { self.pins.insert(row) } else { self.pins.remove(&row) } {
                changed.push(row);
            }
        }
        if changed.is_empty() { return false; }
        self.remember(Edit { pins: changed, ..Edit::default() });
        self.revision = next_revision();
        true
    }

    /// Automatic wave re-ranking is not a user edit.
    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        let Some(row) = self.row_token(from) else { return false };
        self.move_rows(&HashSet::from([row]), to, false)
    }

    /// `to` is the final position of the first selected occurrence. Moving a
    /// group treats pinned slots as holes, and keeps both subsequences stable.
    pub(crate) fn move_rows(&mut self, selected: &HashSet<u64>, to: usize, user: bool) -> bool {
        if selected.is_empty() || to >= self.rows.len() || !selected.is_disjoint(&self.pins) || self.pinned(to) {
            return false;
        }
        let moving: Vec<_> = self.rows.iter().copied().filter(|id| selected.contains(id)).collect();
        if moving.len() != selected.len() { return false; }
        let mut other: Vec<_> = self.rows.iter().copied()
            .filter(|id| !selected.contains(id) && !self.pins.contains(id)).collect();
        let at = self.rows[..to].iter().filter(|&id| !self.pins.contains(id)).count().min(other.len());
        other.splice(at..at, moving.iter().copied());
        let mut free = other.into_iter();
        let order: Vec<_> = self.rows.iter().map(|id| if self.pins.contains(id) { *id } else { free.next().unwrap() }).collect();
        if order == self.rows { return false; }
        if user { self.remember(self.checkpoint()); }
        self.reorder_raw(&order);
        if let Some(original) = &mut self.original {
            // A smart recommendation must never become an own track on drag.
            let own: HashSet<_> = original.iter().copied().collect();
            original.retain(|id| !selected.contains(id));
            let before = self.rows[to..].iter().find(|&id| !selected.contains(id) && own.contains(id));
            let insert = before.and_then(|id| original.iter().position(|x| x == id)).unwrap_or(original.len());
            original.splice(insert..insert, moving.into_iter().filter(|id| own.contains(id)));
        }
        true
    }

    pub fn remove(&mut self, index: usize) -> bool {
        let Some(row) = self.row_token(index) else { return false };
        self.remove_rows(&HashSet::from([row]), false)
    }

    pub fn remove_with_undo(&mut self, index: usize) -> bool {
        let Some(row) = self.row_token(index) else { return false };
        self.remove_rows(&HashSet::from([row]), true)
    }

    pub(crate) fn can_remove(&self, selected: &HashSet<u64>) -> bool {
        !selected.is_empty() && selected.is_disjoint(&self.pins)
            && self.rows.len().checked_sub(selected.len()).is_some_and(|len|
                self.rows[len..].iter().all(|row| !self.pins.contains(row)))
    }

    pub(crate) fn remove_rows(&mut self, selected: &HashSet<u64>, user: bool) -> bool {
        if selected.is_empty() || user && !self.can_remove(selected) { return false; }
        let current = self.index.map(|i| self.rows[i]);
        let removed_current = current.is_some_and(|row| selected.contains(&row));
        let successor = if removed_current && self.shuffle == Shuffle::NoRepeats {
            self.unplayed_except(Some(selected)).map(|i| self.rows[i])
        } else { None };
        let mut edit = if user { self.checkpoint() } else { Edit::default() };
        let pins = self.fixed_slots();
        let mut rows = self.rows.iter().copied();
        let mut removed = 0;
        self.items.retain_mut(|item| {
            let row = rows.next().unwrap();
            if !selected.contains(&row) { return true; }
            removed += 1;
            let automatic = self.automatic.remove(&row);
            let recommendation = self.recommendations.remove(&row);
            let source = self.sources.remove(&row);
            let playback_error = self.playback_errors.remove(&row);
            let played = self.played.remove(&row);
            self.pins.remove(&row);
            if user {
                edit.removed.push(RemovedRow {
                    item: std::mem::take(item), row, automatic, recommendation, source, playback_error,
                    was_current: current == Some(row), played,
                });
            }
            false
        });
        if removed == 0 { return false; }
        self.rows.retain(|row| !selected.contains(row));
        if let Some(original) = &mut self.original { original.retain(|row| !selected.contains(row)); }
        let old = self.index;
        self.index = current.and_then(|id| self.row_index(id));
        self.refit_pins(pins);
        self.revision = next_revision();
        if removed_current {
            self.index = successor.and_then(|row| self.row_index(row)).or_else(||
                self.rows.len().checked_sub(1).map(|last| old.unwrap().min(last)));
            self.current_token = self.index.map(|_| self.revision);
            if let Some(i) = self.index { self.played.insert(self.rows[i]); }
        }
        if user { self.remember(edit); }
        true
    }

    pub fn has_undo(&self) -> bool {
        self.undo.back().is_some_and(|edit| self.index.is_none_or(|i| !edit.added.contains(&self.rows[i])))
    }

    pub(crate) fn show_undo(&self) -> bool {
        self.has_undo() && self.toast.is_some_and(|at| at.elapsed().as_secs() < 8)
    }

    pub fn forget_removal(&mut self) {
        self.undo.clear();
        self.toast = None;
    }

    pub fn undo_removal(&mut self) -> bool {
        if !self.has_undo() { return false; }
        let edit = self.undo.pop_back().unwrap();
        self.toast = None;
        if !edit.added.is_empty() { self.remove_rows(&edit.added.into_iter().collect(), false); }
        for row in edit.pins {
            if !self.pins.remove(&row) && self.rows.contains(&row) { self.pins.insert(row); }
        }
        let mut stopped = None;
        for removed in edit.removed {
            let row = removed.row;
            if removed.was_current { stopped = Some(row); }
            self.rows.push(row);
            self.items.push(removed.item);
            if removed.automatic { self.automatic.insert(row); }
            if removed.played { self.played.insert(row); }
            if let Some(rec) = removed.recommendation { self.recommendations.insert(row, rec); }
            if let Some(source) = removed.source { self.sources.insert(row, source); }
            if let Some(error) = removed.playback_error { self.playback_errors.insert(row, error); }
            if let Some(original) = &mut self.original { original.push(row); }
        }
        if !edit.order.is_empty() {
            // Background additions survive; policy-pruned tracks never reappear.
            let mut remaining: HashSet<_> = self.rows.iter().copied().collect();
            let mut order: Vec<_> = edit.order.into_iter().filter(|row| remaining.remove(row)).collect();
            order.extend(self.rows.iter().filter(|&row| remaining.contains(row)));
            self.reorder_raw(&order);
            if let (Some(original), Some(mut previous)) = (&self.original, edit.original) {
                let own: HashSet<_> = self.rows.iter().copied()
                    .filter(|id| !self.recommendations.contains_key(id)).collect();
                previous.retain(|row| own.contains(row));
                let restored: HashSet<_> = previous.iter().copied().collect();
                previous.extend(original.iter().filter(|&id| own.contains(id) && !restored.contains(id)));
                self.original = Some(previous);
            }
        }
        self.revision = next_revision();
        if self.index.is_none() {
            self.index = stopped.and_then(|row| self.row_index(row));
            self.current_token = self.index.map(|_| self.revision);
        }
        true
    }

    /// Move an existing row after the current one, or to the front when idle.
    pub fn play_next(&mut self, index: usize) -> bool {
        let Some(row) = self.row_token(index) else { return false };
        self.move_next(&HashSet::from([row]))
    }

    pub(crate) fn move_next(&mut self, rows: &HashSet<u64>) -> bool {
        if self.index.is_some_and(|i| rows.contains(&self.rows[i])) { return false; }
        let start = self.index.map_or(0, |i| i + 1);
        let before = if self.index.is_some_and(|i| self.pinned(i)) { 0 }
            else { self.rows[..start].iter().filter(|&id| rows.contains(id)).count() };
        let free = self.rows[..start].iter().filter(|&id| !self.pins.contains(id)).count().saturating_sub(before);
        if free + rows.len() > self.rows.len() - self.pins.len() { return false; }
        let Some(to) = (0..self.rows.len()).filter(|&i| !self.pinned(i)).nth(free) else { return false };
        self.move_rows(rows, to, true)
    }

    /// Insert after the current row, or at the front when idle, without selecting.
    pub fn insert_next(&mut self, item: Item) -> usize {
        let pins = self.fixed_slots();
        let at = self.index.map(|index| index + 1).unwrap_or(0);
        self.items.insert(at, item);
        let row = next_revision();
        self.rows.insert(at, row);
        if let Some(original) = &mut self.original {
            let after = self.index.and_then(|i| original.iter().position(|id| *id == self.rows[i]));
            original.insert(after.map_or(0, |i| i + 1), row);
        }
        self.refit_pins(pins);
        self.remember(Edit { added: vec![row], ..Edit::default() });
        self.revision = next_revision();
        if self.pins.is_empty() { at } else { self.row_index(row).unwrap() }
    }

    /// Put a track after the current one and make it current. An idle queue starts with it.
    pub fn play_inserted(&mut self, item: Item, source: &str) -> bool {
        let at = self.insert_next(item);
        self.set_source(at..at + 1, source);
        self.select(at)
    }

    fn unplayed(&self) -> Option<usize> {
        let (revision, next) = self.next_unplayed.get();
        if revision == self.revision { return next; }
        let next = self.unplayed_except(None);
        self.next_unplayed.set((self.revision, next));
        next
    }

    pub(crate) fn unplayed_except(&self, failed: Option<&HashSet<u64>>) -> Option<usize> {
        let exhausted = self.played.len() == self.rows.len();
        if exhausted && self.repeat != Repeat::All { return None; }
        // Start with distinct recordings, then second occurrences, etc. Never lose a
        // duplicate, and don't infer "heard" from the cursor after a jump or move.
        let counts = if exhausted { HashMap::new() } else { self.play_counts() };
        let current = self.index.map(|i| self.identity(i));
        let start = if exhausted { 0 } else { self.index.map_or(0, |i| i + 1) };
        let mut best = None;
        let mut score = (usize::MAX, true);
        for i in (start..self.rows.len()).chain(0..start) {
            if !exhausted && self.played.contains(&self.rows[i]) { continue; }
            if failed.is_some_and(|rows| rows.contains(&self.rows[i])) { continue; }
            if exhausted && self.rows.len() > 1 && Some(i) == self.index { continue; }
            let key = self.identity(i);
            let rank = (counts.get(&key).copied().unwrap_or(0), Some(key) == current);
            if rank < score {
                best = Some(i);
                if rank == (0, false) { break; }
                score = rank;
            }
        }
        best
    }

    fn play_counts(&self) -> HashMap<(u8, &str, u64), usize> {
        let mut counts = HashMap::with_capacity(self.played.len());
        for (i, row) in self.rows.iter().enumerate() {
            if self.played.contains(row) { *counts.entry(self.identity(i)).or_default() += 1; }
        }
        counts
    }

    fn identity(&self, i: usize) -> (u8, &str, u64) {
        let item = &self.items[i];
        if !item.id.is_empty() { (0, &item.id, 0) }
        else if let Some(id) = item.listen_ref.strip_prefix("nd:") { (0, id, 0) }
        else if !item.listen_ref.is_empty() { (1, &item.listen_ref, 0) }
        else if !item.path.is_empty() { (2, &item.path, 0) }
        else { (3, "", self.rows[i]) }
    }

    pub(crate) fn duplicates(&self) -> Vec<bool> {
        let mut seen = HashMap::new();
        let mut duplicate = vec![false; self.rows.len()];
        for (i, item) in self.items.iter().enumerate() {
            let mut register = |key| {
                if let Some(first) = seen.insert(key, i) {
                    duplicate[first] = true;
                    duplicate[i] = true;
                }
            };
            register(self.identity(i));
            // An owned catalog track has both a library and a catalog identity.
            if !item.id.is_empty() && !item.listen_ref.is_empty() && !item.listen_ref.starts_with("nd:") {
                register((1, &item.listen_ref, 0));
            }
        }
        duplicate
    }

    /// One cycle, without changing the real played set or the preload cursor.
    pub(crate) fn upcoming(&self) -> Vec<usize> {
        if self.index.is_some() && self.repeat == Repeat::One { return Vec::new(); }
        let start = self.index.map_or(0, |i| i + 1);
        if self.shuffle != Shuffle::NoRepeats {
            let wrap = if self.repeat == Repeat::All { self.index.unwrap_or(0) } else { 0 };
            return (start..self.rows.len()).chain(0..wrap).collect();
        }
        let exhausted = self.played.len() == self.rows.len();
        if exhausted && self.repeat != Repeat::All { return Vec::new(); }
        let counts = if exhausted { HashMap::new() } else { self.play_counts() };
        let mut groups = HashMap::<_, std::collections::BTreeSet<_>>::new();
        for (i, row) in self.rows.iter().enumerate() {
            if if exhausted { Some(i) != self.index } else { !self.played.contains(row) } {
                groups.entry(self.identity(i)).or_default().insert(i);
            }
        }
        // Each round plays one occurrence per distinct identity at the lowest
        // count, walking forward around the cursor exactly as unplayed_except.
        let mut rounds = std::collections::BTreeMap::<usize, Vec<_>>::new();
        for (key, indices) in groups { rounds.entry(*counts.get(&key).unwrap_or(&0)).or_default().push(indices); }
        let mut cursor = if exhausted { 0 } else { start };
        let mut previous = self.index.map(|i| self.identity(i));
        let mut order = Vec::new();
        while let Some((rank, mut groups)) = rounds.pop_first() {
            let first = |set: &std::collections::BTreeSet<usize>, from| *set.range(from..).next().or_else(|| set.first()).unwrap();
            let distance = |i: usize, from| if i >= from { i - from } else { self.rows.len() - from + i };
            if groups.len() > 1 {
                cursor = groups.iter().map(|g| first(g, cursor))
                    .min_by_key(|&i| (Some(self.identity(i)) == previous, distance(i, cursor))).unwrap();
            }
            groups.sort_by_cached_key(|g| distance(first(g, cursor), cursor));
            for mut group in groups {
                let i = first(&group, cursor);
                order.push(i);
                cursor = i + 1;
                previous = Some(self.identity(i));
                group.remove(&i);
                if !group.is_empty() { rounds.entry(rank + 1).or_default().push(group); }
            }
        }
        order
    }

    fn next_index(&self, automatic: bool) -> Option<usize> {
        if self.items.is_empty() { return None; }
        match self.index {
            Some(index) if automatic && self.repeat == Repeat::One => Some(index),
            _ if self.shuffle == Shuffle::NoRepeats => self.unplayed(),
            Some(index) if index + 1 < self.items.len() => Some(index + 1),
            Some(_) if self.repeat == Repeat::All => Some(0),
            Some(_) => None,
            None => Some(0),
        }
    }

    /// Manual next ignores repeat-one.
    pub fn next(&mut self) -> bool {
        self.next_index(false).is_some_and(|i| self.select(i))
    }

    /// Natural EOF (including preload promotion) respects repeat-one.
    pub fn advance(&mut self) -> Option<Start> {
        let next = self.next_index(true)?;
        let repeats = if self.shuffle == Shuffle::NoRepeats {
            self.played.contains(&self.rows[next])
        } else { self.index.is_some_and(|i| next <= i) };
        self.select(next);
        Some(if repeats { Start::Repeat } else { Start::Auto })
    }

    pub fn peek_next(&self) -> Option<&Item> {
        self.next_index(true).and_then(|i| self.items.get(i))
    }

    pub fn peek_next_token(&self) -> Option<u64> {
        self.next_index(true).and_then(|index| self.row_token(index))
    }

    pub fn prev(&mut self) -> bool {
        match self.index {
            Some(index) if index > 0 => self.select(index - 1),
            Some(0) if self.repeat == Repeat::All && !self.items.is_empty() => self.select(self.items.len() - 1),
            _ => false,
        }
    }

    pub fn instance(&self) -> u64 { self.instance }
    pub fn repeat(&self) -> Repeat { self.repeat }
    pub fn shuffle(&self) -> Shuffle { self.shuffle }
    pub(crate) fn requested(&self) -> Option<Shuffle> { self.requested }
    pub(crate) fn cancel_order(&mut self) {
        if self.requested.take().is_some() { self.revision = next_revision(); }
    }
    pub fn smart_enabled(&self) -> bool { self.smart_enabled }
    pub fn context(&self) -> &str { &self.context }
    pub fn row_token(&self, index: usize) -> Option<u64> { self.rows.get(index).copied() }
    pub fn row_index(&self, token: u64) -> Option<usize> { self.rows.iter().position(|id| *id == token) }

    pub fn playback_error(&self, index: usize) -> Option<&str> {
        self.playback_errors.get(self.rows.get(index)?).map(String::as_str)
    }

    pub fn set_playback_error(&mut self, index: usize, message: Option<&str>) {
        let Some(row) = self.row_token(index) else { return };
        if let Some(message) = message {
            self.playback_errors.insert(row, message.to_owned());
        } else {
            self.playback_errors.remove(&row);
        }
    }

    pub fn recommendation(&self, index: usize) -> Option<&Recommendation> {
        self.rows.get(index).and_then(|id| self.recommendations.get(id))
    }

    pub(crate) fn requires_full(&self, index: usize) -> bool {
        self.context.starts_with("mix:") || self.row_source(index).unwrap_or(&self.context) == "discover"
            || self.suggested(index)
    }

    /// Only the actual launch source may provide this, never a display title.
    pub fn set_context(&mut self, context: impl Into<String>) {
        let context = context.into();
        self.context = if valid_context(&context) { context } else { String::new() };
        self.revision = next_revision();
    }

    pub fn row_source(&self, index: usize) -> Option<&str> {
        self.sources.get(self.rows.get(index)?).map(AsRef::as_ref)
    }

    pub fn set_source(&mut self, indices: std::ops::Range<usize>, context: &str) {
        if !valid_context(context) { return; }
        let Some(rows) = self.rows.get(indices).filter(|rows| !rows.is_empty()) else { return };
        let source = std::sync::Arc::<str>::from(context);
        self.sources.extend(rows.iter().map(|&id| (id, source.clone())));
        self.revision = next_revision();
    }

    pub fn set_repeat(&mut self, repeat: Repeat) {
        if self.repeat != repeat { self.repeat = repeat; self.revision = next_revision(); }
    }

    pub fn set_smart_enabled(&mut self, enabled: bool) {
        if self.smart_enabled == enabled { return; }
        self.smart_enabled = enabled;
        if !enabled && self.shuffle == Shuffle::Smart { self.set_shuffle(Shuffle::Ordinary); }
        self.revision = next_revision();
    }

    pub(crate) fn fixed_slots(&self) -> Vec<(usize, u64)> {
        if self.pins.is_empty() { return Vec::new(); }
        self.rows.iter().copied().enumerate().filter(|(_, id)| self.pins.contains(id)).collect()
    }

    pub(crate) fn refit_pins(&mut self, mut slots: Vec<(usize, u64)>) {
        if self.pins.is_empty() { return; }
        slots.retain(|(_, id)| self.pins.contains(id));
        if slots.iter().all(|(i, id)| self.rows.get(*i) == Some(id)) { return; }
        // Mandatory policy removals may shrink the list past the last pin.
        let mut limit = self.rows.len();
        for (i, _) in slots.iter_mut().rev() { *i = (*i).min(limit - 1); limit = *i; }
        let mut free = self.rows.iter().filter(|&id| !self.pins.contains(id)).copied();
        let mut fixed = slots.into_iter().peekable();
        let order: Vec<_> = (0..self.rows.len()).map(|i| {
            if fixed.peek().is_some_and(|(at, _)| i == *at) { fixed.next().unwrap().1 } else { free.next().unwrap() }
        }).collect();
        self.reorder_raw(&order);
    }

    fn reorder(&mut self, order: &[u64]) {
        let slots = self.fixed_slots();
        self.reorder_raw(order);
        self.refit_pins(slots);
    }

    /// Reorder owned allocations, not cloned Items; preserve playback identity.
    fn reorder_raw(&mut self, order: &[u64]) {
        let current = self.index.map(|i| self.rows[i]);
        let mut rows: HashMap<_, _> = std::mem::take(&mut self.rows).into_iter()
            .zip(std::mem::take(&mut self.items)).collect();
        self.rows = Vec::with_capacity(order.len());
        self.items = Vec::with_capacity(order.len());
        for id in order {
            if let Some(item) = rows.remove(id) { self.rows.push(*id); self.items.push(item); }
        }
        debug_assert!(rows.is_empty(), "reorder must include every occurrence");
        self.index = current.and_then(|id| self.row_index(id));
        self.revision = next_revision();
    }

    fn remove_pending_recommendations(&mut self) {
        let start = self.index.map_or(0, |i| i + 1);
        let removable = self.rows.len() - self.rows.iter().rposition(|id| self.pins.contains(id)).map_or(0, |i| i + 1);
        let rows: HashSet<_> = (start..self.items.len()).rev()
            .filter(|&i| self.recommendation(i).is_some() && !self.pinned(i))
            .take(removable).map(|i| self.rows[i]).collect();
        self.remove_rows(&rows, false);
        self.smart_session.clear();
    }

    pub fn set_shuffle(&mut self, shuffle: Shuffle) {
        self.cancel_order();
        if shuffle.analysis().is_some() {
            if self.context.starts_with("wave:") { return; }
            self.requested = Some(shuffle);
            self.revision = next_revision();
            return;
        }
        if self.shuffle == shuffle { return; }
        // The saved positions refer to the old ordering.
        self.forget_removal();
        if self.shuffle == Shuffle::Smart { self.remove_pending_recommendations(); }
        if shuffle == Shuffle::Off {
            if let Some(mut order) = self.original.take() {
                // Played/current recommendations remain; only pending ones were removed.
                let own: HashSet<_> = order.iter().copied().collect();
                let retained: Vec<_> = self.rows.iter().copied().filter(|id| !own.contains(id)).collect();
                order.splice(0..0, retained);
                self.reorder(&order);
            }
        } else if !matches!((self.shuffle, shuffle),
            (Shuffle::Ordinary, Shuffle::Smart) | (Shuffle::Smart, Shuffle::Ordinary)) {
            if self.original.is_none() { self.original = Some(self.rows.clone()); }
            let mut order = self.rows.clone();
            let start = self.index.map_or(0, |i| i + 1);
            if shuffle == Shuffle::Diverse {
                spread_artists(&self.items, &self.rows, start, &mut order);
            } else {
                let start = if shuffle == Shuffle::NoRepeats {
                    if self.played.len() == self.rows.len() {
                        self.played.clear();
                        if let Some(i) = self.index { self.played.insert(self.rows[i]); }
                    }
                    start
                } else if !self.pins.is_empty() { start }
                else if let Some(index) = self.index { order.swap(0, index); 1 } else { 0 };
                let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos() as u64;
                let mut random = nanos ^ next_revision();
                for i in (start + 1..order.len()).rev() {
                    random ^= random << 13; random ^= random >> 7; random ^= random << 17;
                    let j = start + (random as usize % (i - start + 1));
                    order.swap(i, j);
                }
                if shuffle == Shuffle::NoRepeats {
                    // Show distinct songs first in the queue itself. Later user
                    // edits and explicit selections are handled by unplayed().
                    let positions: HashMap<_, _> = self.rows.iter().enumerate().map(|(i, &id)| (id, i)).collect();
                    let mut counts = self.play_counts();
                    order[start..].sort_by_cached_key(|row| {
                        if self.played.contains(row) { return usize::MAX; }
                        let count = counts.entry(self.identity(positions[row])).or_default();
                        *count += 1;
                        *count
                    });
                }
            }
            self.reorder(&order);
        }
        self.shuffle = shuffle;
        self.revision = next_revision();
    }

    pub fn inherit_preferences(&mut self, previous: &Queue) {
        self.set_repeat(previous.repeat);
        self.set_smart_enabled(previous.smart_enabled);
        let shuffle = previous.requested.unwrap_or(previous.shuffle);
        if !(self.context.starts_with("wave:") && shuffle.custom()) {
            self.set_shuffle(shuffle);
        }
    }

    pub fn song_key(item: &Item) -> &str {
        if !item.id.is_empty() { &item.id } else { &item.listen_ref }
    }

    pub fn own_keys(&self) -> Vec<String> {
        let order = self.original.as_ref().unwrap_or(&self.rows);
        let positions: HashMap<_, _> = self.rows.iter().enumerate().map(|(i, id)| (*id, i)).collect();
        order.iter().filter_map(|id| positions.get(id).copied())
            .filter(|i| self.recommendation(*i).is_none())
            .map(|i| Self::song_key(&self.items[i]).to_owned()).collect()
    }

    pub fn own_at(&self) -> Option<&str> {
        (0..=self.index?).rev().find(|i| self.recommendation(*i).is_none() && !self.automatic.contains(&self.rows[*i]))
            .map(|i| Self::song_key(&self.items[i]))
    }

    /// The Hub addresses occurrences in the suffix starting at the current song (a fixed anchor).
    pub(crate) fn apply_smooth_order(&mut self, revision: u64, indices: &[usize]) -> bool {
        let start = self.index.unwrap_or(0);
        if self.revision != revision || (self.requested.is_none() && self.shuffle != Shuffle::Off) || self.context.starts_with("wave:")
            || indices.len() != self.rows.len() - start || (self.index.is_some() && indices.first() != Some(&0))
        { return false; }
        let mut used = vec![false; indices.len()];
        let mut order = self.rows[..start].to_vec();
        for &i in indices {
            if i >= used.len() || std::mem::replace(&mut used[i], true) { return false; }
            order.push(self.rows[start + i]);
        }
        if let Some(mode) = self.requested.take() {
            // Don't discard recommendations on cancellation or an unavailable Hub.
            if self.shuffle == Shuffle::Smart { self.remove_pending_recommendations(); }
            if self.original.is_none() { self.original = Some(self.rows.clone()); }
            self.shuffle = mode;
            self.forget_removal();
            self.revision = next_revision();
        }
        if order != self.rows {
            self.forget_removal();
            self.reorder(&order);
        }
        true
    }

    /// Apply a Hub order only ahead of playback. Buckets retain duplicate occurrences.
    pub fn apply_smart_order(&mut self, own: &[String]) {
        let start = self.index.map_or(0, |i| i + 1);
        let mut order = self.rows[..start].to_vec();
        let mut used: HashSet<u64> = order.iter().copied().collect();
        for key in own {
            for i in start..self.items.len() {
                if Self::song_key(&self.items[i]) == key && used.insert(self.rows[i]) {
                    order.push(self.rows[i]);
                }
            }
        }
        for id in &self.rows[start..] { if used.insert(*id) { order.push(*id); } }
        self.reorder(&order);
    }

    pub fn insert_recommendation(&mut self, after: &str, item: Item, rec: Recommendation) -> bool {
        if self.items.iter().any(|existing| !item.listen_ref.is_empty() && existing.listen_ref == item.listen_ref
            || !item.id.is_empty() && existing.id == item.id) { return false; }
        let start = self.index.unwrap_or(0);
        let Some(at) = (start..self.items.len()).find(|i| self.recommendation(*i).is_none() && Self::song_key(&self.items[*i]) == after) else { return false };
        let row = next_revision();
        let slots = self.fixed_slots();
        self.items.insert(at + 1, item);
        self.rows.insert(at + 1, row);
        self.recommendations.insert(row, rec);
        self.refit_pins(slots);
        self.revision = next_revision();
        true
    }

    pub(crate) fn replace_suggestion(&mut self, row: u64, item: Item) -> bool {
        let Some(i) = self.row_index(row) else { return false };
        if self.pinned(i) || !self.suggested(i) || self.index.is_some_and(|current| i <= current)
            || (item.id.is_empty() && item.listen_ref.is_empty()) || self.items.iter().any(|existing|
                !item.id.is_empty() && (existing.id == item.id || existing.listen_ref.strip_prefix("nd:") == Some(item.id.as_str()))
                || !item.listen_ref.is_empty() && existing.listen_ref == item.listen_ref)
        { return false; }
        let mut edit = self.checkpoint();
        let replacement = next_revision();
        edit.added.push(replacement);
        let recommendation = self.recommendations.remove(&row);
        if let Some(rec) = &recommendation {
            if self.smart_session.is_empty() { self.smart_session.clone_from(&rec.session); }
        }
        if recommendation.is_some() || self.row_source(i) == Some("discover") {
            // Similarity browsing is not a smart-session offer: no add/hide
            // requests, nor smart feedback, may be attributed to that session.
            self.sources.insert(replacement, "discover".into());
        }
        edit.removed.push(RemovedRow {
            item: std::mem::replace(&mut self.items[i], item), row,
            automatic: self.automatic.remove(&row), recommendation,
            source: self.sources.remove(&row), playback_error: self.playback_errors.remove(&row),
            was_current: false, played: self.played.remove(&row),
        });
        self.automatic.insert(replacement);
        self.rows[i] = replacement;
        if let Some(original) = &mut self.original {
            if let Some(at) = original.iter().position(|id| *id == row) { original[at] = replacement; }
            else { original.push(replacement); }
        }
        self.remember(edit);
        self.revision = next_revision();
        true
    }

    pub fn mark_own(&mut self, row: u64) {
        if let Some(rec) = self.recommendations.remove(&row) {
            if let Some(index) = self.row_index(row) {
                if self.items[index].meta == rec.label { self.items[index].meta.clear(); }
            }
            if let Some(original) = &mut self.original {
                if !original.contains(&row) { original.push(row); }
            }
            self.revision = next_revision();
        }
    }

    /// Positions, not process-local tokens, preserve duplicate identity across restart.
    pub fn modes_snapshot(&self) -> Value {
        let original = self.original.as_ref().map(|order| {
            let positions: HashMap<_, _> = self.rows.iter().enumerate().map(|(i, &id)| (id, i)).collect();
            order.iter().filter_map(|id| positions.get(id).copied()).collect::<Vec<_>>()
        });
        json!({
            "repeat": match self.repeat { Repeat::Off => 0, Repeat::All => 1, Repeat::One => 2 },
            "shuffle": self.shuffle as u64,
            "requested": self.requested.map(|mode| mode as u64),
            "played": self.rows.iter().enumerate().filter_map(|(i, id)| self.played.contains(id).then_some(i)).collect::<Vec<_>>(),
            "smart_enabled": self.smart_enabled, "context": self.context, "smart_session": self.smart_session,
            "workspace": self.workspace,
            "pinned": self.rows.iter().enumerate().filter_map(|(i, id)| self.pins.contains(id).then_some(i)).collect::<Vec<_>>(),
            "automatic": self.rows.iter().enumerate().filter_map(|(i, id)| self.automatic.contains(id).then_some(i)).collect::<Vec<_>>(),
            "sources": self.rows.iter().enumerate().filter_map(|(i, id)| self.sources.get(id).map(|s| json!([i, &**s]))).collect::<Vec<_>>(),
            "original": original,
            "recommendations": self.rows.iter().enumerate().filter_map(|(i, id)| self.recommendations.get(id).map(|r| json!({"index": i, "session": r.session, "label": r.label}))).collect::<Vec<_>>()
        })
    }

    pub fn restore_modes(&mut self, value: &Value) {
        self.repeat = match value["repeat"].as_u64() { Some(1) => Repeat::All, Some(2) => Repeat::One, _ => Repeat::Off };
        self.shuffle = Shuffle::from_code(value["shuffle"].as_u64().unwrap_or(0));
        self.requested = value["requested"].as_u64().map(Shuffle::from_code).filter(|mode| mode.analysis().is_some());
        if let Some(played) = value["played"].as_array() {
            self.played.extend(played.iter().filter_map(|v| {
                self.rows.get(usize::try_from(v.as_u64()?).ok()?).copied()
            }));
        }
        self.smart_enabled = value["smart_enabled"].as_bool().unwrap_or(true);
        self.workspace = value["workspace"].as_u64().and_then(|v| usize::try_from(v).ok());
        if self.shuffle == Shuffle::Smart {
            self.smart_session = value["smart_session"].as_str().unwrap_or("").to_owned();
        }
        for (key, set) in [("pinned", &mut self.pins), ("automatic", &mut self.automatic)] {
            set.extend(value[key].as_array().into_iter().flatten().filter_map(|v|
                self.rows.get(usize::try_from(v.as_u64()?).ok()?).copied()));
        }
        self.set_context(value["context"].as_str().unwrap_or(""));
        if let Some(sources) = value["sources"].as_array() {
            for row in sources {
                if let (Some(i), Some(s)) = (row[0].as_u64().and_then(|v| usize::try_from(v).ok()), row[1].as_str()) {
                    if i < self.rows.len() { self.set_source(i..i+1, s); }
                }
            }
        }
        if let Some(indices) = value["original"].as_array() {
            let mut seen = HashSet::new();
            self.original = Some(indices.iter().filter_map(|v| usize::try_from(v.as_u64()?).ok())
                .filter_map(|i| self.rows.get(i).copied()).filter(|id| seen.insert(*id)).collect());
        }
        if let Some(recs) = value["recommendations"].as_array() {
            for rec in recs {
                let Some(row) = rec["index"].as_u64().and_then(|i| usize::try_from(i).ok()).and_then(|i| self.rows.get(i)).copied() else { continue };
                let Some(session) = rec["session"].as_str().filter(|s| !s.is_empty()) else { continue };
                self.recommendations.insert(row, Recommendation { session: session.into(), label: rec["label"].as_str().unwrap_or("Рекомендация").into() });
            }
        }
        if self.shuffle != Shuffle::Off && self.original.is_none() {
            self.original = Some(self.rows.iter().copied().filter(|id| !self.recommendations.contains_key(id)).collect());
        }
    }

    /// `47 треков · 2:55:19`. An unknown duration is an em dash.
    pub fn total_label(&self) -> String {
        if self.items.is_empty() {
            return count_label(0);
        }
        let seconds = self
            .items
            .iter()
            .map(|item| u64::from(item.duration_s))
            .sum::<u64>();
        if seconds == 0 {
            format!("{} · —", count_label(self.items.len()))
        } else {
            format!(
                "{} · {}",
                count_label(self.items.len()),
                total_clock(seconds)
            )
        }
    }
}

/// For m occurrences of the most common artist (t artists tied), k slots
/// between starts require (m-1)*k+t tracks. Hold artists for that many
/// positions, relaxing the gap only when the fixed history leaves no choice.
fn spread_artists(items: &[Item], rows: &[u64], start: usize, order: &mut [u64]) {
    if items.len() - start < 2 { return; }
    let artist = |item: &Item| {
        let name = item.artist.trim().to_lowercase();
        name.split(" feat. ").next().unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let mut groups = Vec::<VecDeque<usize>>::new();
    let mut ids = HashMap::new();
    for (i, item) in items.iter().enumerate().skip(start) {
        let name = artist(item);
        let group = if name.is_empty() { groups.len() } else { *ids.entry(name).or_insert(groups.len()) };
        if group == groups.len() { groups.push(VecDeque::new()); }
        groups[group].push_back(i);
    }
    let mut last = vec![None; groups.len()];
    for (i, item) in items[..start].iter().enumerate().rev() {
        if let Some(&group) = ids.get(&artist(item)) { last[group].get_or_insert(i); }
    }
    let largest = groups.iter().map(VecDeque::len).max().unwrap();
    let tied = groups.iter().filter(|g| g.len() == largest).count();
    let mut gap = if largest == 1 { groups.len() } else { (items.len() - start - tied) / (largest - 1) };
    for (i, group) in last.iter().zip(&groups) {
        if let Some(i) = i { gap = gap.min((items.len() - 1 - i) / group.len()); }
    }
    let gap = gap.max(2);
    let mut ready = BinaryHeap::new();
    let mut waiting = BinaryHeap::new();
    for (id, group) in groups.iter().enumerate() {
        let entry = (group.len(), Reverse(group[0]), id);
        if let Some(i) = last[id] { waiting.push((Reverse(i + gap), entry)); }
        else { ready.push(entry); }
    }
    for (i, slot) in order.iter_mut().enumerate().skip(start) {
        while waiting.peek().is_some_and(|(Reverse(at), _)| *at <= i || ready.is_empty()) {
            ready.push(waiting.pop().unwrap().1);
        }
        let (_, _, id) = ready.pop().unwrap();
        let group = &mut groups[id];
        *slot = rows[group.pop_front().unwrap()];
        if let Some(&first) = group.front() {
            waiting.push((Reverse(i + gap), (group.len(), Reverse(first), id)));
        }
    }
}

fn valid_context(context: &str) -> bool {
    matches!(context, "liked" | "album" | "library" | "search" | "discover")
        || ["playlist:", "mix:", "wave:"].iter().any(|prefix|
            context.strip_prefix(*prefix).is_some_and(|id| !id.is_empty() && id.len() <= 64 && !id.chars().any(char::is_whitespace)))
}

fn count_label(count: usize) -> String {
    let n = count as u64;
    let word = match n % 100 {
        11..=14 => "треков",
        _ => match n % 10 {
            1 => "трек",
            2..=4 => "трека",
            _ => "треков",
        },
    };
    format!("{n} {word}")
}

pub(super) fn total_clock(seconds: u64) -> String {
    if seconds >= 3600 {
        format!(
            "{}:{:02}:{:02}",
            seconds / 3600,
            (seconds / 60) % 60,
            seconds % 60
        )
    } else {
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn smooth_order_preserves_current_and_duplicate_occurrences_and_rejects_stale_or_invalid_orders() {
        let mut q = sample();
        q.extend([q.items()[1].clone()]);
        q.select(1);
        let current = q.current_token();
        let original = q.rows.clone();
        let rev = q.revision();
        for invalid in [&[0,2,2][..], &[0,1], &[1,0,2], &[0,1,3]] {
            assert!(!q.apply_smooth_order(rev, invalid));
            assert_eq!(q.rows, original);
        }
        assert!(q.apply_smooth_order(rev, &[0,2,1]));
        assert_eq!(q.current_token(), current);
        assert_eq!(q.rows, [original[0], original[1], original[3], original[2]]);
        q.next();
        assert!(!q.apply_smooth_order(rev, &[0,1]));
    }

    #[test]
    fn no_repeats_visits_recordings_before_duplicates_and_agrees_with_preload() {
        let mut nd = item("", "Library alias", 6);
        nd.listen_ref = "nd:a".into();
        let mut q = Queue::from_tracks("", vec![
            item("a", "A", 7), item("b", "B", 4), nd,
            Item::file("/one", "File"), Item::file("/two", "File"), Item::file("/one", "Copy"),
        ]);
        let rows = q.rows.clone();
        q.select(2);
        let token = q.current_token();
        q.set_shuffle(Shuffle::NoRepeats);
        assert_eq!(q.index(), Some(2));
        assert_eq!(q.rows[..=2], rows[..=2]);
        assert_eq!(q.current_token(), token);
        let mut seen = HashSet::from([rows[2]]);
        while let Some(next) = q.peek_next_token() {
            assert!(seen.insert(next));
            if seen.len() <= 4 {
                assert_ne!(next, rows[0], "nd:a was already heard");
                assert!(!seen.contains(&rows[3]) || !seen.contains(&rows[5]));
            }
            assert_eq!(q.advance(), Some(Start::Auto));
            assert_eq!(q.row_token(q.index().unwrap()), Some(next));
        }
        assert_eq!(seen.len(), rows.len());
        assert!(!q.next());
        q.set_repeat(Repeat::All);
        assert_ne!(q.current(), q.peek_next());
        assert_eq!(q.advance(), Some(Start::Repeat));
        assert_eq!(q.played.len(), 1);
        q.set_repeat(Repeat::One);
        assert_eq!(q.current(), q.peek_next());
        assert_eq!(q.advance(), Some(Start::Repeat));
        assert!(q.next());
        q.set_shuffle(Shuffle::Off);
        assert_eq!(q.rows, rows);
    }

    #[test]
    fn artist_spacing_accounts_for_the_current_artist_case_and_fixed_history() {
        let make = |artists: &[&str]| Queue::from_tracks("", artists.iter().enumerate().map(|(i, name)| {
            let mut song = item(&i.to_string(), name, 10);
            song.artist = name.to_string();
            song
        }).collect());
        let mut q = make(&["Past", "A", " a ", "A feat. B", "B", "C", "D"]);
        let rows = q.rows.clone();
        q.select(1);
        let token = q.current_token();
        q.set_shuffle(Shuffle::Diverse);
        assert_eq!(q.current_token(), token);
        assert_eq!(&q.rows[..2], &rows[..2]);
        let positions: Vec<_> = rows[1..4].iter().map(|&row| q.row_index(row).unwrap()).collect();
        assert!(positions.windows(2).all(|p| p[1] - p[0] >= 2));
        q.set_shuffle(Shuffle::Off);
        assert_eq!(q.rows, rows);

        let mut q = make(&["A", "A", "B", "B", "C", "D"]);
        q.set_shuffle(Shuffle::Diverse);
        assert_eq!(q.items.iter().map(|i| i.artist.as_str()).collect::<Vec<_>>(), ["A", "B", "C", "D", "A", "B"]);
        let mut q = make(&["A", "A", "A", "", ""]);
        q.set_shuffle(Shuffle::Diverse);
        assert_eq!(q.items.iter().map(|i| i.artist.as_str()).collect::<Vec<_>>(), ["A", "", "A", "", "A"]);
    }

    #[test]
    fn analysis_removes_pending_smart_recommendations_only_on_commit() {
        let mut q = sample();
        q.select(0);
        q.set_shuffle(Shuffle::Smart);
        let rec = Recommendation { session: "test".into(), label: "Recommendation".into() };
        assert!(q.insert_recommendation("a", item("r", "Suggested", 10), rec));
        q.set_shuffle(Shuffle::Musical);
        q.cancel_order();
        assert_eq!(q.shuffle(), Shuffle::Smart);
        assert!(q.recommendation(1).is_some());
        q.set_shuffle(Shuffle::Rising);
        assert!(q.apply_smooth_order(q.revision(), &[0, 1, 3, 2]));
        assert_eq!(q.shuffle(), Shuffle::Rising);
        assert!(!q.items().iter().any(|song| song.id == "r"));
        q.set_shuffle(Shuffle::Off);
        assert_eq!(q.items(), sample().items());
    }

    #[test]
    fn stale_analysis_and_cancellation_keep_the_existing_mode_and_all_rows() {
        let mut q = sample();
        q.select(0);
        q.set_shuffle(Shuffle::Diverse);
        q.set_shuffle(Shuffle::Musical);
        let revision = q.revision();
        q.insert_next(item("d", "New", 11));
        let rows = q.rows.clone();
        assert!(!q.apply_smooth_order(revision, &[0, 2, 1]));
        assert!(!q.apply_smooth_order(q.revision(), &[0, 2, 1, 1]));
        q.cancel_order();
        assert_eq!(q.shuffle(), Shuffle::Diverse);
        assert_eq!(q.rows, rows);
        let mut wave = sample();
        wave.set_context("wave:radio");
        wave.inherit_preferences(&q);
        assert_eq!(wave.shuffle(), Shuffle::Off);
    }

    #[test]
    fn repeat_boundaries_and_peek_distinguish_manual_next() {
        let mut q = sample();
        q.select(2);
        let token = q.current_token();
        assert!(q.peek_next().is_none());
        assert_eq!(q.advance(), None);
        assert_eq!(q.current_token(), token);
        q.set_repeat(Repeat::One);
        assert_eq!(q.peek_next(), q.current());
        assert_eq!(q.advance(), Some(Start::Repeat));
        assert_ne!(q.current_token(), token);
        assert!(!q.next());
        q.set_repeat(Repeat::All);
        assert_eq!(q.peek_next().unwrap().id, "a");
        assert_eq!(q.advance(), Some(Start::Repeat));
        assert_eq!(q.index(), Some(0));
        assert!(q.prev());
        assert_eq!(q.index(), Some(2));
        q.select(0);
        assert_eq!(q.advance(), Some(Start::Auto));
        let mut empty = Queue::from_tracks("", vec![]);
        empty.set_repeat(Repeat::All);
        assert!(empty.peek_next().is_none());
        assert_eq!(empty.advance(), None);
        assert!(!empty.prev());
    }

    #[test]
    fn shuffled_duplicates_traverse_once_and_restore_exact_occurrence() {
        let mut q = Queue::from_tracks("", vec![item("same", "First", 1), item("same", "Second", 2), item("same", "Third", 3)]);
        q.select(1);
        let token = q.current_token();
        q.set_shuffle(Shuffle::Ordinary);
        assert_eq!(q.index(), Some(0));
        assert_eq!(q.current_token(), token);
        assert_eq!(q.current().unwrap().title, "Second");
        let mut visited = HashSet::new();
        visited.insert(q.row_token(0).unwrap());
        while q.next() { assert!(visited.insert(q.row_token(q.index().unwrap()).unwrap())); }
        assert_eq!(visited.len(), 3);
        let last = q.current().unwrap().title.clone();
        q.prev();
        q.next();
        assert_eq!(q.current().unwrap().title, last);
        let current = q.row_token(q.index().unwrap()).unwrap();
        q.set_shuffle(Shuffle::Off);
        assert_eq!(q.items().iter().map(|i| i.title.as_str()).collect::<Vec<_>>(), ["First", "Second", "Third"]);
        assert_eq!(q.row_token(q.index().unwrap()), Some(current));
    }

    #[test]
    fn smart_order_preserves_duplicates_and_pending_only_cleanup() {
        let mut q = Queue::from_tracks("", vec![item("a", "First", 1), item("a", "Duplicate", 2), item("b", "Last", 3)]);
        q.select(0);
        q.set_shuffle(Shuffle::Smart);
        q.apply_smart_order(&["a".into(), "b".into()]);
        assert_eq!(q.items().iter().filter(|i| i.id == "a").count(), 2);
        let rec = Recommendation { session: "session".into(), label: "Recommendation".into() };
        let mut first = item("", "Playing recommendation", 1);
        first.listen_ref = "catalog:first".into();
        assert!(q.insert_recommendation("a", first, rec.clone()));
        q.next();
        let token = q.current_token();
        let mut pending = item("", "Pending recommendation", 1);
        pending.listen_ref = "catalog:pending".into();
        assert!(q.insert_recommendation("b", pending, rec));
        q.extend([item("extra", "Added", 1)]);
        q.set_shuffle(Shuffle::Off);
        assert_eq!(q.current_token(), token);
        assert_eq!(q.current().unwrap().title, "Playing recommendation");
        assert!(!q.items().iter().any(|i| i.title == "Pending recommendation"));
        assert!(q.items().iter().any(|i| i.id == "extra"));
        assert_eq!(q.items().iter().filter(|i| i.id == "a").count(), 2);
    }

    #[test]
    fn modes_roundtrip_preserves_order_and_original_duplicate_positions() {
        let mut q = sample();
        q.select(1);
        q.set_context("playlist:real-id");
        q.set_repeat(Repeat::One);
        q.set_shuffle(Shuffle::Smart);
        q.insert_next(item("b", "Duplicate", 1));
        let modes = q.modes_snapshot();
        let mut restored = Queue::from_tracks(q.name(), q.items().to_vec());
        restored.select(q.index().unwrap());
        restored.restore_modes(&modes);
        assert_eq!(restored.items(), q.items());
        assert_eq!(restored.repeat(), Repeat::One);
        assert_eq!(restored.context(), "playlist:real-id");
        restored.set_shuffle(Shuffle::Off);
        q.set_shuffle(Shuffle::Off);
        assert_eq!(restored.items(), q.items());
        assert_eq!(restored.index(), q.index());
    }


    #[test]
    fn revisions_distinguish_replacement_and_occurrences_survive_neighbor_edits() {
        let mut queue = Queue::from_tracks("same", vec![item("a", "A", 60); 3]);
        let original_revision = queue.revision();
        let replacement = Queue::from_tracks("same", vec![item("a", "A", 60); 3]);
        assert_ne!(original_revision, replacement.revision());
        queue.select(1);
        let token = queue.current_token();
        assert_ne!(queue.revision(), original_revision);
        queue.remove(0);
        assert_eq!(queue.index(), Some(0));
        assert_eq!(queue.current_token(), token);
        queue.insert_next(item("b", "B", 60));
        queue.extend([item("c", "C", 60)]);
        queue.move_item(0, 2);
        assert_eq!(queue.current_token(), token);
        assert_eq!(queue.index(), Some(2));
        queue.select(2); // Explicit replay of the same row starts a new occurrence.
        assert_ne!(queue.current_token(), token);
        let replay_token = queue.current_token();
        queue.prev();
        assert_ne!(queue.current_token(), replay_token);
        let previous_token = queue.current_token();
        queue.next();
        assert_ne!(queue.current_token(), previous_token);
        let revision = queue.revision();
        queue.extend(Vec::new());
        assert!(!queue.move_item(0, 0));
        assert!(!queue.remove(99));
        assert!(!queue.select(99));
        assert_eq!(queue.revision(), revision);
        while !queue.is_empty() {
            queue.remove(0);
        }
        assert_eq!(queue.current_token(), None);
    }

    fn item(id: &str, title: &str, duration_s: u32) -> Item {
        Item {
            id: id.into(),
            path: String::new(),
            listen_ref: String::new(),
            title: title.into(),
            artist: String::new(),
            album: String::new(),
            meta: String::new(),
            duration_s,
        }
    }

    fn sample() -> Queue {
        Queue::from_tracks(
            "Любимое",
            vec![
                item("a", "One", 129),
                item("b", "Two", 10),
                item("c", "Three", 61),
            ],
        )
    }

    #[test]
    fn next_and_prev_stay_inside_the_queue() {
        let mut queue = sample();
        assert!(queue.select(0));
        assert!(!queue.prev());
        assert_eq!(queue.index(), Some(0));
        assert!(queue.select(0), "the current row plays again");
        assert_eq!(queue.current().unwrap().id, "a");
        assert!(queue.next());
        assert_eq!(queue.current().unwrap().id, "b");
        assert!(queue.next());
        assert!(!queue.next());
        assert_eq!(queue.index(), Some(2));
        assert!(queue.prev());
        assert_eq!(queue.index(), Some(1));
        assert!(!queue.select(3));
        assert_eq!(queue.index(), Some(1));
    }

    #[test]
    fn an_inserted_track_plays_after_the_current_one() {
        let mut queue = sample();
        assert!(queue.select(0));
        assert!(queue.play_inserted(item("z", "Новый", 10), "search"));
        assert_eq!(queue.current().unwrap().id, "z");
        assert_eq!(queue.items()[0].id, "a");
        assert_eq!(queue.items()[1].id, "z");
    }

    #[test]
    fn moving_rows_up_and_down_preserves_current_identity() {
        for current in 0..3 {
            for from in 0..3 {
                for to in 0..3 {
                    let mut queue = sample();
                    queue.select(current);
                    let selected = queue.current().unwrap().clone();
                    let mut expected = queue.items().to_vec();
                    let moved = expected.remove(from);
                    expected.insert(to, moved);
                    assert_eq!(queue.move_item(from, to), from != to);
                    assert_eq!(queue.items(), expected.as_slice());
                    assert_eq!(queue.current(), Some(&selected));
                }
            }
        }
    }

    #[test]
    fn moving_rows_rejects_invalid_indexes_and_preserves_idle_selection() {
        let mut queue = sample();
        let original = queue.items().to_vec();
        assert!(!queue.move_item(3, 0));
        assert!(!queue.move_item(0, usize::MAX));
        assert!(!queue.move_item(1, 1));
        assert_eq!(queue.items(), original.as_slice());
        assert!(queue.move_item(2, 0));
        assert_eq!(queue.items()[0].id, "c");
        assert_eq!(queue.index(), None);
        let mut empty = Queue::from_tracks("", vec![]);
        assert!(!empty.move_item(0, 0));
        assert_eq!(empty.index(), None);
    }

    #[test]
    fn removing_other_rows_preserves_current_identity() {
        let mut queue = sample();
        queue.select(1);
        assert!(queue.remove(0));
        assert_eq!(queue.index(), Some(0));
        assert_eq!(queue.current().unwrap().id, "b");
        assert!(queue.remove(1));
        assert_eq!(queue.index(), Some(0));
        assert_eq!(queue.current().unwrap().id, "b");
        assert!(!queue.remove(usize::MAX));
        assert_eq!(queue.current().unwrap().id, "b");
    }

    #[test]
    fn removing_current_selects_successor_then_predecessor_then_none() {
        let mut queue = sample();
        queue.select(1);
        assert!(queue.remove(1));
        assert_eq!(queue.index(), Some(1));
        assert_eq!(queue.current().unwrap().id, "c");
        assert!(queue.remove(1));
        assert_eq!(queue.index(), Some(0));
        assert_eq!(queue.current().unwrap().id, "a");
        assert!(queue.remove(0));
        assert!(queue.is_empty());
        assert_eq!(queue.index(), None);
        assert!(!queue.remove(0));
    }

    #[test]
    fn removing_rows_from_idle_queue_never_selects() {
        let mut queue = sample();
        for index in [1, 0, 0] {
            assert!(queue.remove(index));
            assert_eq!(queue.index(), None);
        }
        assert!(queue.is_empty());
    }

    #[test]
    fn undo_filtered_duplicate_restores_source_position_and_keeps_playback() {
        let mut q = Queue::from_tracks("", vec![
            item("same", "Hidden", 10), item("same", "Match A", 11), item("same", "Match B", 12),
        ]);
        let before = q.rows.clone();
        let filtered = crate::visible_sources(&q, "match");
        assert_eq!(filtered, [1, 2]);
        q.select(2);
        let playing = q.current_token();
        assert!(q.remove_with_undo(filtered[0]));
        assert_eq!(q.index(), Some(1));
        assert!(q.undo_removal());
        assert_eq!(q.rows, before);
        assert_eq!(q.items()[1].title, "Match A");
        assert_eq!(q.index(), Some(2));
        assert_eq!(q.current_token(), playing);
        assert!(!q.undo_removal());
    }

    #[test]
    fn undo_current_removal_does_not_reselect_it_over_successor_or_predecessor() {
        for removed in 0..3 {
            let mut q = sample();
            let before = q.rows.clone();
            q.select(removed);
            assert!(q.remove_with_undo(removed));
            let now_playing = q.rows[q.index().unwrap()];
            let playing = q.current_token();
            assert_ne!(now_playing, before[removed]);
            assert!(q.undo_removal());
            assert_eq!(q.rows, before);
            assert_eq!(q.rows[q.index().unwrap()], now_playing);
            assert_eq!(q.current_token(), playing);
        }
    }

    #[test]
    fn undo_only_row_restores_idle_or_stopped_selection() {
        for selected in [true, false] {
            let mut q = Queue::from_path("file", "Only", "WAV");
            if selected { q.select(0); }
            let row = q.row_token(0);
            assert!(q.remove_with_undo(0));
            assert!(q.is_empty());
            assert!(q.undo_removal());
            assert_eq!(q.row_token(0), row);
            assert_eq!(q.index(), selected.then_some(0));
        }
    }

    #[test]
    fn undo_is_lifo_and_limited_to_its_queue() {
        let mut q = sample();
        q.remove_with_undo(1);
        q.remove_with_undo(0);
        assert!(q.undo_removal());
        assert_eq!(q.items().iter().map(|item| item.id.as_str()).collect::<Vec<_>>(), ["a", "c"]);
        assert!(q.undo_removal());
        assert_eq!(q.items(), sample().items());
        assert!(!q.undo_removal());
        q.remove_with_undo(0);
        q.forget_removal();
        assert!(!q.undo_removal());
        q.remove_with_undo(0);
        assert!(q.has_undo());
        q = sample();
        assert!(!q.has_undo());
        assert!(!q.undo_removal());
    }

    #[test]
    fn undo_preserves_shuffled_order_and_recommendation_metadata() {
        let mut q = sample();
        let original = q.rows.clone();
        q.select(0);
        q.set_shuffle(Shuffle::Smart);
        let at = q.row_index(original[2]).unwrap();
        q.remove_with_undo(at);
        assert!(q.undo_removal());
        let rec = Recommendation { session: "session".into(), label: "Для вас".into() };
        assert!(q.insert_recommendation("a", item("d", "D", 1), rec));
        let row = q.row_token(1);
        q.remove_with_undo(1);
        assert!(q.undo_removal());
        assert_eq!(q.row_token(1), row);
        assert_eq!(q.recommendation(1).unwrap().session, "session");
        q.set_shuffle(Shuffle::Off);
        assert_eq!(q.rows, original);
    }

    #[test]
    fn play_next_moves_from_either_side_without_changing_current() {
        let mut queue = sample();
        queue.select(1);
        assert!(queue.play_next(0));
        assert_eq!(queue.index(), Some(0));
        assert_eq!(queue.current().unwrap().id, "b");
        assert_eq!(queue.items()[1].id, "a");
        assert!(queue.play_next(2));
        assert_eq!(queue.current().unwrap().id, "b");
        assert_eq!(queue.items()[1].id, "c");
        let original = queue.items().to_vec();
        assert!(!queue.play_next(0));
        assert!(!queue.play_next(1));
        assert!(!queue.play_next(usize::MAX));
        assert_eq!(queue.items(), original.as_slice());
        queue.select(2);
        assert!(queue.play_next(0));
        assert_eq!(queue.current().unwrap().id, "a");
        assert_eq!(queue.index(), Some(1));
        assert_eq!(queue.items()[2].id, "b");
    }

    #[test]
    fn play_next_when_idle_moves_to_front_without_selecting() {
        let mut queue = sample();
        assert!(queue.play_next(2));
        assert_eq!(queue.items()[0].id, "c");
        assert_eq!(queue.index(), None);
        assert!(!queue.play_next(0));
        assert!(!queue.play_next(3));
        let mut empty = Queue::from_tracks("", vec![]);
        assert!(!empty.play_next(0));
        assert_eq!(empty.index(), None);
    }

    #[test]
    fn insert_next_preserves_current_or_idle_selection() {
        let mut queue = sample();
        queue.select(2);
        queue.insert_next(item("z", "New", 10));
        assert_eq!(queue.index(), Some(2));
        assert_eq!(queue.current().unwrap().id, "c");
        assert_eq!(queue.items()[3].id, "z");
        let mut idle = sample();
        idle.insert_next(item("z", "New", 10));
        assert_eq!(idle.items()[0].id, "z");
        assert_eq!(idle.index(), None);
        let mut empty = Queue::from_tracks("", vec![]);
        empty.insert_next(item("z", "New", 10));
        assert_eq!(empty.items()[0].id, "z");
        assert_eq!(empty.index(), None);
    }

    #[test]
    fn edits_preserve_duplicate_id_occurrence_not_first_matching_id() {
        let mut queue = Queue::from_tracks(
            "",
            vec![
                item("same", "First", 1),
                item("same", "Second", 2),
                item("same", "Third", 3),
            ],
        );
        queue.select(1);
        assert!(queue.move_item(0, 2));
        assert_eq!(queue.current().unwrap().title, "Second");
        assert!(queue.play_next(2));
        assert_eq!(queue.current().unwrap().title, "Second");
        assert!(queue.remove(1));
        assert_eq!(queue.current().unwrap().title, "Second");
        queue.insert_next(item("same", "Fourth", 4));
        assert_eq!(queue.current().unwrap().title, "Second");
        assert!(queue.remove(0));
        assert_eq!(queue.current().unwrap().title, "Fourth");
    }

    #[test]
    fn play_inserted_still_selects_front_when_idle_or_empty() {
        let mut idle = sample();
        assert!(idle.play_inserted(item("z", "New", 10), "search"));
        assert_eq!(idle.index(), Some(0));
        assert_eq!(idle.current().unwrap().id, "z");
        assert_eq!(idle.items()[1].id, "a");
        let mut empty = Queue::from_tracks("", vec![]);
        assert!(empty.play_inserted(item("z", "New", 10), "search"));
        assert_eq!(empty.index(), Some(0));
        assert_eq!(empty.current().unwrap().id, "z");
    }

    #[test]
    fn group_operations_skip_pinned_slots_keep_preload_identity_and_undo_across_wave_appends() {
        let mut q = sample();
        q.extend_wave([item("b", "Другая копия", 10), item("d", "Хвост", 10)]);
        let before = q.rows.clone();
        let marked = HashSet::from([before[1], before[3]]);
        q.select(0);
        let token = q.current_token();
        q.pin_rows(&HashSet::from([before[2]]), true);
        assert!(q.move_rows(&marked, 3, true));
        assert_eq!(q.rows, [before[0], before[4], before[2], before[1], before[3]]);
        assert!(q.remove_rows(&marked, true));
        assert_eq!(q.row_token(2), Some(before[2]));
        q.extend_wave([item("new", "Продолжение", 30)]);
        assert!(q.undo_removal());
        assert!(q.undo_removal());
        assert_eq!(q.rows[..5], before);
        assert_eq!(q.items[5].id, "new");
        assert_eq!(q.current_token(), token);
        assert!(q.suggested(3));
        assert_eq!(q.duplicates(), [false, true, false, true, false, false]);
        assert!(q.pinned(2));
    }

    #[test]
    fn pinned_rows_survive_insert_analysis_restart_and_unshuffle() {
        let mut q = sample();
        q.select(0);
        let pin = q.rows[1];
        q.pin_rows(&HashSet::from([pin]), true);
        let at = q.insert_next(item("d", "Вставка", 30));
        assert_eq!(at, 2);
        assert_eq!(q.row_token(1), Some(pin));
        assert!(!q.remove_with_undo(1));
        q.set_shuffle(Shuffle::Musical);
        assert!(q.apply_smooth_order(q.revision(), &[0, 3, 2, 1]));
        assert_eq!(q.row_token(1), Some(pin));
        let mut restored = Queue::from_tracks("", q.items().to_vec());
        restored.select(0);
        restored.restore_modes(&q.modes_snapshot());
        restored.set_shuffle(Shuffle::Off);
        assert!(restored.pinned(1));
        assert_eq!(restored.items()[1].id, "b");
        assert_eq!(restored.items().len(), 4);
    }

    #[test]
    fn single_replacement_is_local_undoable_and_never_changes_the_playing_wave() {
        let mut q = sample();
        q.set_context("wave:one");
        q.select(0);
        q.set_source(2..3, "search");
        let before = q.rows.clone();
        let token = q.current_token();
        let other = item("x", "Новая", 20);
        assert!(!q.replace_suggestion(before[0], other.clone()));
        assert!(!q.replace_suggestion(before[2], other.clone()));
        assert!(!q.replace_suggestion(before[1], q.items[2].clone()));
        assert!(q.replace_suggestion(before[1], other));
        assert_eq!(q.current_token(), token);
        assert_eq!(q.items[1].id, "x");
        assert_eq!(q.row_token(2), Some(before[2]));
        assert!(q.undo_removal());
        assert_eq!(q.rows, before);
        assert_eq!(q.current_token(), token);
        assert_eq!(q.context(), "wave:one");
    }

    #[test]
    fn no_repeat_start_projection_matches_the_real_traversal_after_a_jump() {
        let mut q = sample();
        q.extend([item("a", "A2", 7), item("b", "B2", 7), item("b", "B3", 7)]);
        q.select(2);
        q.set_shuffle(Shuffle::NoRepeats);
        q.select(4);
        let planned = q.upcoming();
        let mut actual = Vec::new();
        while q.advance().is_some() { actual.push(q.index().unwrap()); }
        assert_eq!(planned, actual);
    }

    #[test]
    fn total_uses_the_russian_plural_and_hours() {
        assert_eq!(count_label(1), "1 трек");
        assert_eq!(count_label(2), "2 трека");
        assert_eq!(count_label(4), "4 трека");
        assert_eq!(count_label(5), "5 треков");
        assert_eq!(count_label(11), "11 треков");
        assert_eq!(count_label(14), "14 треков");
        assert_eq!(count_label(21), "21 трек");
        assert_eq!(count_label(22), "22 трека");
        assert_eq!(count_label(47), "47 треков");
        assert_eq!(total_clock(200), "3:20");
        assert_eq!(total_clock(10519), "2:55:19");
        assert_eq!(sample().total_label(), "3 трека · 3:20");
        let long = Queue::from_tracks("n", vec![item("a", "t", 10519)]);
        assert_eq!(long.total_label(), "1 трек · 2:55:19");
        assert_eq!(Queue::from_tracks("n", Vec::new()).total_label(), "0 треков");
        assert_eq!(
            Queue::from_path("/tmp/a.wav", "a", "WAV").total_label(),
            "1 трек · —"
        );
    }
}
