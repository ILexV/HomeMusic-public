//! Bridges the queue's occurrence identity and mpv's prepared media without replaying promotions.
use crate::{feature_context::Context, player::{PlaybackPhase, PlaybackState, Player}};
use crate::queue::{Queue, Repeat, Start};
use std::collections::HashSet;

pub(crate) mod beat;

/// The envelope runs ten times more often than queue preparation. An edit or
/// changed recording must revoke an old deck before either tick can start it.
pub(crate) fn guard_transition(ctx: &Context, player: &mut Player) {
    if let Some((current, next, revision)) = player.prepared_queue() {
        let queue = ctx.queue.borrow();
        if current != queue.current_token() || queue.peek_next_token() != Some(next)
            || revision != ctx.hub.recording_revision.get() {
            player.cancel_preload();
            return;
        }
    }
    if let Some(plan) = player.beat_plan() {
        if !plan.matches(&ctx.queue.borrow(), ctx.hub.listening.borrow().attempt_token(),
            ctx.hub.recording_revision.get(), ctx.hub.wave.borrow().on()) {
            player.cancel_preload();
        }
    }
}

/// A failed run follows row IDs (not track IDs or positions) across edits.
/// An explicit selection or a natural boundary starts a new run.
#[derive(Default)]
struct FailedRun {
    expected: Option<u64>,
    rows: HashSet<u64>,
}

impl FailedRun {
    fn clear(&mut self) {
        self.expected = None;
        self.rows.clear();
    }

    // None: stale event; Some(false): this attempt failed with no successor.
    fn advance(&mut self, queue: &mut Queue, attempt: Option<u64>, notice: &str) -> Option<bool> {
        let index = queue.index()?;
        if attempt.is_none() || attempt != queue.current_token() { return None; }
        queue.set_playback_error(index, Some(notice));
        if self.expected != attempt { self.clear(); }
        self.rows.insert(queue.row_token(index).unwrap());
        let next = if queue.shuffle() == crate::queue::Shuffle::NoRepeats {
            queue.unplayed_except(Some(&self.rows))
        } else {
            let end = if queue.repeat() == Repeat::All { index } else { 0 };
            (index + 1..queue.items().len()).chain(0..end)
                .find(|&i| !self.rows.contains(&queue.row_token(i).unwrap()))
        };
        if let Some(next) = next {
            queue.select(next);
            self.expected = queue.current_token();
            Some(true)
        } else {
            self.clear();
            Some(false)
        }
    }
}

struct Prepared {
    revision: u64,
    private: bool,
    offline_revision: u64,
    recording_revision: u64,
    current: Option<u64>,
    next: u64,
    target: String,
    cookie: String,
    key: String,
    same_album: bool,
    can_mix: bool,
}

#[derive(Default)]
pub(crate) struct State {
    prepared: Option<Prepared>,
    beats: beat::Worker,
    failures: FailedRun,
    observation: Option<(Option<u64>, PlaybackState)>,
    loaded_occurrence: Option<u64>,
}

impl State {
    pub fn tick(&mut self, ctx: &Context) {
        // Drain native boundary events before changing the native playlist.
        let (ended, promoted) = {
            let mut player = ctx.player.borrow_mut();
            guard_transition(ctx, &mut player);
            (player.take_natural_end(), player.take_promoted())
        };
        if ended || promoted.is_some() {
            // A promotion can already be pending when a different occurrence
            // replaces the queue. Never advance or report a finish for that row.
            let current = ctx.queue.borrow().current_token();
            if current != ctx.hub.listening.borrow().attempt_token()
                || (promoted.is_some() && self.prepared.as_ref().is_none_or(|p| p.current != current)) {
                self.prepared = None;
                ctx.player.borrow_mut().stop();
                return;
            }
            self.failures.clear();
            let adopted = self.prepared.as_ref().is_some_and(|prepared| {
                let queue = ctx.queue.borrow();
                promoted.as_deref() == Some(prepared.key.as_str())
                    && prepared.recording_revision == ctx.hub.recording_revision.get()
                    && queue.peek_next_token() == Some(prepared.next)
            });
            {
                let queue = ctx.queue.borrow();
                if let Some(item) = queue.current() {
                    let snapshot = self.observation.as_ref()
                        .filter(|(token, _)| *token == queue.current_token())
                        .map(|(_, snapshot)| snapshot.clone())
                        .unwrap_or_else(|| ctx.player.borrow().snapshot());
                    crate::note_departure(&snapshot, item, &ctx.hub, true);
                }
            }
            let start = ctx.queue.borrow_mut().advance();
            crate::maybe_extend_wave(&ctx.hub, &ctx.queue.borrow());
            self.prepared = None;
            if let Some(start) = start {
                if adopted {
                    {
                        let mut queue = ctx.queue.borrow_mut();
                        if let Some(index) = queue.index() { queue.set_playback_error(index, None); }
                    }
                    ctx.hub.listening.borrow_mut().begin(&ctx.queue.borrow(), &ctx.hub, start);
                    self.refresh_promoted(ctx);
                } else {
                    ctx.play_current(start);
                }
            } else if promoted.is_some() {
                // The user removed the predicted successor before native promotion was observed.
                ctx.player.borrow_mut().stop();
            }
        }
        // Handle promotion first: the appended entry can fail in the same batch as
        // the previous entry's EOF. Reloading a stale prediction clears its failure.
        if ctx.player.borrow_mut().take_failed_media() {
            let attempt = ctx.hub.listening.borrow().attempt_token();
            let advanced = {
                let player = ctx.player.borrow();
                let notice = player.notice().unwrap_or("Не удалось воспроизвести трек");
                self.failures.advance(&mut ctx.queue.borrow_mut(), attempt, notice)
            };
            if let Some(advanced) = advanced {
                ctx.hub.listening.borrow_mut().failed(&ctx.hub);
                if advanced {
                    self.prepared = None;
                    ctx.play_current(Start::Auto);
                } else {
                    ctx.refresh_queue();
                }
            }
        }
        self.prepare(ctx);
        let queue = ctx.queue.borrow();
        let token = queue.current_token();
        let snapshot = ctx.player.borrow().snapshot();
        if self.starts_playing(token, ctx.hub.listening.borrow().attempt_token(), snapshot.phase) {
            if let Some(ui) = ctx.ui.upgrade() {
                if crate::track_notice::player_hidden(&ui) {
                    ui.invoke_track_started();
                } else if ui.get_visualizer_expanded() {
                    if let Some(item) = queue.current() {
                        ui.invoke_show_track_splash(item.title.trim().into(), item.artist.trim().into());
                    }
                }
            }
        }
        self.observation = Some((token, snapshot));
    }

    // Observe loaded occurrences even while collapsed. A paused restore is a
    // baseline, not a new track the next time the listener presses Play.
    fn starts_playing(&mut self, current: Option<u64>, attempt: Option<u64>, phase: PlaybackPhase) -> bool {
        if current.is_none() || current == self.loaded_occurrence || current != attempt
            || !matches!(phase, PlaybackPhase::Playing | PlaybackPhase::Paused) {
            return false;
        }
        self.loaded_occurrence = current;
        phase == PlaybackPhase::Playing
    }

    fn refresh_promoted(&self, ctx: &Context) {
        let Some(ui) = ctx.ui.upgrade() else { return; };
        let queue = ctx.queue.borrow();
        ctx.hub.offline.protect_current(queue.current());
        crate::show_queue(&ui, &queue, &ctx.hub);
        let target = crate::current_target(&queue, &ctx.config, &ctx.hub);
        crate::load_wave(&ui, &ctx.waves, &queue, &ctx.hub, target);
        crate::show_cover(&ui, &ctx.hub, queue.current().map(|item| item.id.as_str()).unwrap_or(""));
        ui.set_error("".into());
    }

    fn prepare(&mut self, ctx: &Context) {
        let snapshot = ctx.player.borrow().snapshot();
        if matches!(snapshot.phase, crate::player::PlaybackPhase::Idle | crate::player::PlaybackPhase::Stopped
            | crate::player::PlaybackPhase::Error | crate::player::PlaybackPhase::Ended) {
            ctx.player.borrow_mut().cancel_preload();
            ctx.waves.prepare(None);
            self.prepared = None;
            return;
        }
        let queue = ctx.queue.borrow();
        let Some(next) = queue.peek_next_token() else {
            ctx.player.borrow_mut().cancel_preload();
            ctx.waves.prepare(None);
            self.prepared = None;
            return;
        };
        let current = queue.current_token();
        let recording_revision = ctx.hub.recording_revision.get();
        let private = ctx.hub.private_mode.get();
        let offline_revision = ctx.hub.offline.revision();
        let changed = self.prepared.as_mut().is_none_or(|prepared| {
            if prepared.private != private || prepared.revision != queue.revision() || prepared.recording_revision != recording_revision
                || prepared.current != current || prepared.next != next { return true; }
            // A completed lookahead download replaces the network preload, not the
            // playing deck. Unrelated cache writes must not restart a prepared song.
            if prepared.offline_revision == offline_revision { return false; }
            prepared.offline_revision = offline_revision;
            queue.peek_next().is_some_and(|item| ctx.hub.offline.source_changed(item, &ctx.hub.recordings.borrow(), &prepared.target))
        });
        if changed {
            let Some(item) = queue.peek_next() else { return; };
            let next_index = queue.row_index(next).unwrap();
            let wave = ctx.hub.wave.borrow().on();
            let full_only = wave || queue.requires_full(next_index);
            let Some((target, cookie)) = crate::item_target(item, &ctx.config, &ctx.hub, full_only) else {
                self.prepared = None;
                ctx.player.borrow_mut().cancel_preload();
                ctx.waves.prepare(None);
                return;
            };
            // Warm the playing-art cache too, so a normal handoff fades directly
            // between covers instead of flashing the missing-art icon.
            crate::request_cover(&ctx.hub, &item.id);
            ctx.waves.prepare(Some(crate::wave::Source::new(item, target.clone(), cookie.clone(),
                ctx.hub.recordings.borrow().selected(item))));
            let same_album = queue.current().is_some_and(|current| !current.album.is_empty()
                && current.album == item.album && (queue.context() == "album"
                    || (!current.artist.is_empty() && current.artist == item.artist)));
            let can_mix = beat::eligible(&queue, wave, next_index);
            self.prepared = Some(Prepared { revision: queue.revision(), private, recording_revision, offline_revision, current, next,
                key: format!("{}:{next}:{recording_revision}:{offline_revision}", current.unwrap_or(0)), target, cookie, same_album, can_mix });
        }
        if let Some(prepared) = self.prepared.as_ref() {
            // Idempotent in Player; still re-prepares after crossfade settings invalidated its deck.
            let mut player = ctx.player.borrow_mut();
            if player.prepare_next(&prepared.target, &prepared.cookie, &prepared.key, prepared.same_album).is_ok() {
                player.bind_prepared_queue(prepared.current, prepared.next, prepared.recording_revision);
                if let Some(item) = queue.peek_next() {
                    player.bind_prepared_audio(&prepared.target, &prepared.cookie, ||
                        crate::audio_features::media_key(item, &ctx.hub.recordings.borrow()));
                }
                if prepared.can_mix {
                    player.prepare_beat_mix(&snapshot, |window| self.beats.request(&ctx.hub, &queue, window));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::Item;

    fn queue(repeat: Repeat, current: usize) -> Queue {
        let mut queue = Queue::from_tracks("test", vec![Item::file("duplicate", "duplicate"); 3]);
        queue.select(current);
        queue.set_repeat(repeat);
        queue
    }

    #[test]
    fn splash_follows_loaded_occurrences_not_labels_or_refreshes() {
        let mut flow = State::default();
        let mut q = queue(Repeat::Off, 0); // all three rows have identical metadata
        let a = q.current_token();
        assert!(!flow.starts_playing(a, a, PlaybackPhase::Paused));
        assert!(!flow.starts_playing(a, a, PlaybackPhase::Playing));
        assert_eq!(q.advance(), Some(Start::Auto));
        let b = q.current_token();
        assert!(!flow.starts_playing(b, a, PlaybackPhase::Playing));
        assert!(!flow.starts_playing(b, b, PlaybackPhase::Loading));
        assert!(flow.starts_playing(b, b, PlaybackPhase::Playing));
        assert!(!flow.starts_playing(b, b, PlaybackPhase::Playing));
        assert!(!flow.starts_playing(b, b, PlaybackPhase::Paused));
        assert!(!flow.starts_playing(b, b, PlaybackPhase::Playing));
        assert!(q.next());
        let c = q.current_token();
        assert!(!flow.starts_playing(c, c, PlaybackPhase::Error));
        assert!(flow.starts_playing(c, c, PlaybackPhase::Playing));
    }

    fn fail(run: &mut FailedRun, queue: &mut Queue) -> bool {
        let current = queue.current_token();
        run.advance(queue, current, "Файл недоступен").unwrap()
    }

    #[test]
    fn failed_media_skips_repeat_one_but_never_wraps_without_repeat_all() {
        for repeat in [Repeat::Off, Repeat::One] {
            let mut q = queue(repeat, 1);
            let mut failures = FailedRun::default();
            assert!(fail(&mut failures, &mut q));
            assert_eq!(q.index(), Some(2));
            assert!(!fail(&mut failures, &mut q));
            assert_eq!(q.index(), Some(2));
            assert_eq!(q.repeat(), repeat);
        }
    }

    #[test]
    fn failed_media_visits_each_row_once_across_wrap_and_reorder() {
        let mut q = queue(Repeat::All, 2);
        let mut failures = FailedRun::default();
        let stale = q.current_token();
        assert!(fail(&mut failures, &mut q));
        assert_eq!(q.index(), Some(0));
        assert_eq!(failures.advance(&mut q, stale, "Устаревшая ошибка"), None);
        assert_eq!(q.playback_error(0), None);
        assert_eq!(q.playback_error(2), Some("Файл недоступен"));
        let last_untried = q.row_token(1);
        q.move_item(2, 1);
        assert_eq!(q.playback_error(1), Some("Файл недоступен"));
        assert_eq!(q.playback_error(2), None);
        assert!(fail(&mut failures, &mut q));
        assert_eq!(q.row_token(q.index().unwrap()), last_untried);
        assert!(!fail(&mut failures, &mut q));
        // A fresh explicit attempt may retry the other rows.
        assert!(fail(&mut failures, &mut q));
    }

    #[test]
    fn failed_no_repeats_wraps_to_unvisited_rows_but_never_spins_on_errors() {
        for repeat in [Repeat::One, Repeat::All] {
            let mut q = queue(repeat, 2);
            q.set_shuffle(crate::queue::Shuffle::NoRepeats);
            let mut failures = FailedRun::default();
            assert!(fail(&mut failures, &mut q));
            assert_eq!(q.index(), Some(0));
            assert!(fail(&mut failures, &mut q));
            assert_eq!(q.index(), Some(1));
            assert!(!fail(&mut failures, &mut q));
        }
    }

    #[test]
    fn failed_media_singleton_repeat_all_stops() {
        let mut q = Queue::from_path("missing", "missing", "");
        q.select(0);
        q.set_repeat(Repeat::All);
        let token = q.current_token();
        assert!(!fail(&mut FailedRun::default(), &mut q));
        assert_eq!(q.current_token(), token);
    }
}
