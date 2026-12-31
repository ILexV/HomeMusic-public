"""Active time and M4 math use explicit events/clock only: no DB, network or sleeps."""
from dataclasses import replace
from datetime import UTC, datetime, timedelta

import pytest

from app.favorites import effective_decisions, fold
from app.mixes.taste import artist_key
from app.mixes.taste_math import (
    ActiveClock,
    Trace,
    calculate_baseline,
    calculate_offline,
    calculate_profile,
    saturation,
)
from app.mixes.taste_snapshot import (
    DislikedTarget,
    SavedDownload,
    Subject,
    TasteEvent,
    TasteSnapshot,
    TrackMetadata,
    calendar_cutoff,
)

NOW = datetime(2026, 10, 27, 12)


def event(eid="e", kind="finish", at=NOW, ref="dz:1", **kwargs):
    return TasteEvent(1, eid, at, kind, ref, received_at=kwargs.pop("received_at", at), **kwargs)


def profile(*events, now=NOW, timezone="Europe/Moscow", **snapshot):
    return calculate_profile(TasteSnapshot(1, tuple(events), **snapshot), now=now, timezone=timezone)


@pytest.mark.parametrize("spacing,count,tracks,age", [
    (1, 30, 5, 30), (7, 8, 5, 8), (1, 30, 2, 12), (7, 8, 2, 3.2), (1, 1, 60, 1),
], ids=["daily", "weekly", "two_per_day", "weekly_fraction", "binge_capped"])
def test_only_distinct_heard_tracks_advance_active_days(spacing, count, tracks, age):
    origin = NOW - timedelta(days=spacing * count)
    rows = [event("old", at=origin, ref="dz:old")]
    rows += [event(f"{day}-{n}", at=origin + timedelta(days=spacing * day), ref=f"dz:{n}")
             for day in range(1, count + 1) for n in range(tracks)]
    p = profile(*rows)
    assert p.clock.age(origin) == pytest.approx(age)
    assert p.tracks["dz:old"].score == pytest.approx(2 * .5 ** (age / 30))


def test_weekends_same_day_repeats_and_current_day_age_zero():
    origin = NOW - timedelta(days=28)
    rows = [event("old", at=origin)]
    rows += [event(f"{day}-{n}-{repeat}", at=origin + timedelta(days=day), ref=f"dz:{n}")
             for day in (5, 6, 12, 13, 19, 20, 26, 27) for n in range(5) for repeat in range(4)]
    p = profile(*rows)
    assert p.clock.age(origin) == 8
    assert p.clock.age(NOW) == 0


def test_45_silent_days_preserve_score_and_active_pool():
    snap = TasteSnapshot(1, (event(), event("like", "like")))
    first = calculate_profile(snap, now=NOW, timezone="Europe/Moscow")
    later = calculate_profile(snap, now=NOW + timedelta(days=45), timezone="Europe/Moscow")
    assert first.tracks["dz:1"].score == later.tracks["dz:1"].score
    assert [t.key for t in first.active_seed_pool()] == [t.key for t in later.active_seed_pool()] == ["dz:1"]


def test_alias_repeats_and_typed_actions_are_counted_once_per_local_day():
    rows = [event("old", at=NOW - timedelta(days=1), ref="dz:old"),
            event("ref", ref="dz:1"), event("nd", ref=None, nd_song_id="song"),
            event("l", "like"), event("duplicate", "like"), event("u", "unlike"),
            event("al", "like", target_type="album"), event("ar", "like", target_type="artist")]
    p = profile(*rows, subjects=(Subject("track", ("ref:dz:1", "nd:song"), "dz:1", "song"),))
    assert p.clock.units[-1] == .8  # one heard + three typed action objects
    assert len(p.tracks) == 2
    assert p.find(ref="dz:1") is p.find(nd_song_id="song")


@pytest.mark.parametrize("zone,start,end,age", [
    ("Europe/Moscow", datetime(2026, 10, 26, 20, 59), datetime(2026, 10, 26, 21, 1), .2),
    ("Europe/Berlin", datetime(2026, 10, 25, 0, 30), datetime(2026, 10, 25, 1, 30), 0),
    ("UTC", datetime(2026, 10, 26, 23, 59), datetime(2026, 10, 27, 0, 1), .2),
], ids=["local_midnight", "dst_same_local_day", "utc_midnight"])
def test_local_days_are_explicit_and_dst_safe(zone, start, end, age):
    p = profile(event("before", at=start), event("after", at=end, ref="dz:2"), now=end, timezone=zone)
    assert p.clock.age(start) == pytest.approx(age)


def test_future_delayed_debug_import_and_other_users_are_not_accumulated():
    rows = (event("future", at=NOW + timedelta(minutes=1)),
            event("delayed", at=NOW - timedelta(days=1), received_at=NOW + timedelta(days=1)),
            event("debug", client="app/1.5-debug"), event("import", "like", client="import"),
            replace(event("other"), user_id=2))
    snapshot = TasteSnapshot(1, rows)
    assert not calculate_profile(snapshot, now=NOW, timezone="UTC", mode="available-at").tracks
    p = calculate_profile(snapshot, now=NOW, timezone="UTC", mode="occurred-at")
    assert p.tracks["dz:1"].score == 2
    assert not calculate_profile(replace(snapshot, excluded_user_ids=frozenset({1})),
                                 now=NOW, timezone="UTC").tracks


def test_three_calendar_year_boundary_and_old_permanent_like():
    cutoff = calendar_cutoff(NOW)
    old = event("old", "like", cutoff - timedelta(microseconds=1), "dz:old")
    p = profile(old, event("edge", at=cutoff, ref="dz:edge"),
                event("too_old", at=cutoff - timedelta(microseconds=1), ref="dz:outside"))
    assert p.tracks["dz:old"].liked and p.tracks["dz:old"].score == 0
    assert p.positive_weights()["dz:old"] == 1
    assert p.tracks["dz:edge"].score == 2
    assert "dz:outside" not in p.tracks
    assert calendar_cutoff(datetime(2024, 2, 29)) == datetime(2021, 2, 28)


def test_weight_cutoff_is_inclusive_and_activity_is_not_cut_by_weight(monkeypatch):
    # Exact threshold through a clock input, rather than 1000 synthetic full activity days.
    clock = ActiveClock.from_counts({}, "UTC")
    assert clock.weight(NOW) == 1
    monkeypatch.setattr(ActiveClock, "weight", lambda self, at: .01)
    p = profile(event())
    assert p.tracks["dz:1"].score == .02 and p.clock.units == (.2,)
    monkeypatch.setattr(ActiveClock, "weight", lambda self, at: .009999)
    p = profile(event())
    assert p.tracks["dz:1"].score == 0 and p.clock.units == (.2,)


def test_saturation_and_negative_weights_are_separate():
    assert saturation(60) == pytest.approx(8.8023947633)
    p = profile(event("skip", "skip", NOW - timedelta(minutes=1), position_s=10), *(event(str(i)) for i in range(30)))
    t = p.tracks["dz:1"]
    assert t.positive_raw == 60 and t.negative == 1
    assert t.score == pytest.approx(saturation(60) - 1)
    assert t.last_positive == t.last_heard == t.last_played == NOW


def test_current_like_is_one_contribution_and_unlike_is_neutral():
    p = profile(event("finish"), event("like", "like"), event("duplicate", "like"))
    assert p.tracks["dz:1"].positive_raw == 5
    p = profile(event("finish"), event("like", "like"),
                event("unlike", "unlike", at=NOW + timedelta(seconds=1)), now=NOW + timedelta(seconds=1))
    assert p.tracks["dz:1"].score == 2 and not p.tracks["dz:1"].liked
    assert not p.negative_keys()


def test_playback_alias_pair_also_unifies_favorite_state_and_current_vector_key():
    p = profile(event("finish", nd_song_id="song"),
                event("like-ref", "like", at=NOW - timedelta(seconds=2)),
                event("like-nd", "like", ref=None, nd_song_id="song", at=NOW - timedelta(seconds=1)))
    assert len(p.tracks) == 1 and p.tracks["nd:song"].positive_raw == 5


@pytest.mark.parametrize("hypothesis,rows,P,N", [
    ("P1", (event("first", "skip", NOW - timedelta(seconds=10), position_s=1, context="album:1"),
             event("second", "skip", position_s=1, context="album:1")), 0, 1),
    ("P2", (event("skip", "skip", position_s=5, context="search"),), 0, .5),
    ("P4", (event("skip", "skip", position_s=20),), 0, .5),
    ("P5", (event("finish", context="wave:1"),), 1.5, 0),
])
def test_offline_hypotheses_have_explicit_weights(hypothesis, rows, P, N):
    p = calculate_offline(TasteSnapshot(1, rows), now=NOW, timezone="UTC", experiment=hypothesis)
    assert p.tracks["dz:1"].positive_raw == P and p.tracks["dz:1"].negative == N


def test_offline_p3_threshold_uses_pre_decision_score_including_own_like():
    rows = (*(event(str(i), at=NOW - timedelta(days=8)) for i in range(2)),
        event("like", "like", NOW - timedelta(seconds=1)), event("skip", "skip", position_s=5))
    p = calculate_offline(TasteSnapshot(1, rows), now=NOW, timezone="UTC", experiment="P3")
    assert p.tracks["dz:1"].negative == .5


def test_negative_tracks_are_not_explicitly_filtered_or_familiar():
    p = profile(event("skip", "skip", position_s=10), event("start", "start", ref="dz:start"),
                event("skip2", "skip", ref="dz:negative", position_s=10),
                event("skip3", "skip", ref="dz:negative", position_s=10))
    assert not p.known(ref="dz:1") and not p.known(ref="dz:start")
    assert p.tracks["dz:1"].last_heard is None
    assert not p.disliked(ref="dz:1", nd_song_id=None, artist="", artist_ref=None)
    assert p.negative_keys() == {"dz:negative"}


def test_explicit_dislike_survives_age_and_unjournalled_state_is_supported():
    old = calendar_cutoff(NOW) - timedelta(days=1)
    p = profile(event("dislike", "dislike", old),
                dislikes=(DislikedTarget(ref="dz:legacy", at=old),))
    assert p.negative_keys() == {"dz:1", "dz:legacy"}
    assert p.disliked(ref="dz:1", nd_song_id=None, artist="", artist_ref=None)
    assert not p.tracks["dz:1"].familiar
    p = profile(event("dislike", "dislike"), event("undo", "undislike", NOW + timedelta(seconds=1)),
                now=NOW + timedelta(seconds=1), dislikes=(DislikedTarget(ref="dz:1", at=NOW),))
    assert not p.negative_keys() and p.tracks["dz:1"].score == 0


def test_audio_profile_keeps_saved_likes_and_a_dislike_overrides_past_finishes():
    old = NOW - timedelta(days=90)
    rows = [event("saved", "like", old, ref="dz:saved"), event("unsaved", "like", old, ref="dz:unsaved"),
            event("removed", "unlike", ref="dz:unsaved"), event("reject", "dislike")]
    rows.extend(event(str(i), at=NOW - timedelta(seconds=i + 1)) for i in range(20))
    p = profile(*rows)
    saved = p.tracks["dz:saved"].score
    assert saved == pytest.approx(saturation(3 * p.clock.weight(old))) and p.tracks["dz:1"].score > 0
    assert p.positive_weights() == {"dz:saved": saved}
    assert p.vector_profile()["dz:1"] < 0 and p.negative_keys() == {"dz:1"}
    assert p.evidence == saved and p.maturity > 0  # the saved favorite still influences audio ranking


def test_old_dislike_journal_recovers_track_and_artist_names_without_double_counting():
    p = profile(event("track", "dislike", ref=None, nd_song_id="song"),
                event("artist", "dislike", ref="dz:artist", target_type="artist"),
                dislikes=(DislikedTarget("file:p:1", "song", artist="Band", title="Song", at=NOW),
                          DislikedTarget(artist_ref="dz:artist", artist="Other Band", at=NOW)))
    t = p.find(ref="file:p:1")
    assert (t.artist, t.title, t.score) == ("Band", "Song", -5)
    assert p.disliked(ref="hm:99", nd_song_id=None, artist="Other Band", artist_ref=None)


def test_nd_artist_dislike_can_be_removed_by_its_returned_ref():
    p = profile(event("ban", "dislike", ref=None, target_type="artist", nd_artist_id="a", target_data={"name": "Band"}),
                event("undo", "undislike", ref="nd:a", target_type="artist", at=NOW + timedelta(seconds=1)),
                now=NOW + timedelta(seconds=1))
    assert not p.disliked(ref="file:test:1", nd_song_id=None, artist="Band", artist_ref="nd:a")


def test_debug_dislike_does_not_leak_back_through_legacy_current_row():
    p = profile(event("debug", "dislike", client="app/2-debug"),
                dislikes=(DislikedTarget(ref="dz:1", at=NOW),))
    assert not p.tracks and not p.disliked_ids and not p.negative_keys()


def test_short_completed_track_is_heard_but_incomplete_short_finish_is_not():
    p = profile(event("short", position_s=20, duration_s=20),
                event("bad", ref="dz:bad", position_s=10, duration_s=20))
    assert p.tracks["dz:1"].heard30 and not p.tracks["dz:bad"].heard30


def test_album_like_can_seed_without_fabricating_track_score():
    p = profile(event("album", "like", ref="dz:album", target_type="album", target_data={"artist": "Artist"}),
                event("artist", "like", ref="dz:artist", target_type="artist", target_data={"name": "Artist"}),
                metadata=(TrackMetadata("dz:track", "song", "Artist", "Title", 200, "dz:album"),))
    t = p.tracks["nd:song"]
    assert t.album_liked and t.familiar and not t.liked and t.score == t.positive_raw == 0
    assert p.artists[artist_key("Artist")] == 1.5
    assert p.maturity == 0 and p.active_seed_pool() == [t]
    assert not p.empty and {st.target_type for st in p.favorite_states.values() if st.liked} == {"album", "artist"}


def test_download_familiarity_maturity_and_recent_positive_are_independent():
    p = profile(event("weak", "skip", position_s=31, duration_s=200),
                downloads=(SavedDownload("dz:saved", None, NOW),))
    assert p.known(ref="dz:saved") and p.has_recent_positive and not p.active_seed_pool()
    assert 0 < p.maturity < .01
    p = profile(*(event(str(i), ref=f"dz:{i}") for i in range(10)))
    assert p.evidence == 20 and p.maturity == 1


def test_artist_score_saturates_positive_and_negative_groups_separately():
    p = profile(*(event(str(i), ref=f"dz:{i}", target_data={"artist": "A", "title": str(i)}) for i in range(3)),
                event("n1", "skip", ref="dz:n", position_s=5, target_data={"artist": "A"}),
                event("n2", "skip", ref="dz:n", position_s=5))
    assert p.artists[artist_key("A")] == pytest.approx(saturation(6) - .5 * saturation(2))


def test_effective_decisions_share_compensation_chain_and_redundancy_with_fold():
    a = event("A", "like", NOW - timedelta(days=2))
    duplicate = event("dup", "like", NOW - timedelta(days=1))
    c = event("C", "unlike", reverts_event_id="A")
    r = event("R", "like", NOW + timedelta(seconds=1), reverts_event_id="C")
    dangling = event("dangling", "like", reverts_event_id="missing")
    x = event("X", "like", reverts_event_id="Y")
    y = event("Y", "unlike", reverts_event_id="X")
    rows = [duplicate, r, c, a, dangling, x, y]
    assert [e.event_id for e in effective_decisions(rows)] == ["A"]
    st = next(iter(fold(rows).values()))
    assert st.liked and st.since == a.ts
    p = profile(*rows, now=r.ts)
    assert p.tracks["dz:1"].positive_raw == 3
    assert p.clock.units == (.2,)  # restored original day, not retry/compensation days


@pytest.mark.parametrize("hypothesis", ["P1", "P2", "P3", "P4", "P5"])
def test_offline_hypotheses_do_not_change_online_m4(hypothesis):
    rows = (event("first", "skip", NOW - timedelta(seconds=10), position_s=1, context="album:1"),
            event("second", "skip", position_s=1, context="album:1"),
            event("f", context="wave:x", ref="dz:2"))
    snap = TasteSnapshot(1, rows)
    before = calculate_profile(snap, now=NOW, timezone="UTC")
    calculate_offline(snap, now=NOW, timezone="UTC", experiment=hypothesis)
    after = calculate_profile(snap, now=NOW, timezone="UTC")
    assert before.vector_profile() == after.vector_profile() == {"dz:1": -2, "dz:2": 2}


@pytest.mark.parametrize("calculate", [calculate_baseline, calculate_profile])
def test_behavior_weights_are_bounded_contextual_and_respect_active_rejections(calculate):
    now = datetime(2026, 10, 27, 18)
    rows = []

    def play(n, at, trigger, source):
        common = dict(context=source, device_id="pc", playback_id=str(n), play_trigger=trigger, duration_s=180)
        rows.append(event(f"s{n}", "start", at - timedelta(minutes=3), listened_ms=0, **common))
        rows.append(event(f"f{n}", "finish", at, listened_ms=180000,
                          target_data={"behavior": {"volume_up": True, "rewind_s": 72}}, **common))

    play(1, now - timedelta(days=5), "auto", "wave:radio")
    play(2, now - timedelta(days=2), "manual", "search")
    play(3, now - timedelta(minutes=4), "manual", "library")
    play(4, now, "manual", "library")
    rows.extend([event("add1", "playlist_add", now), event("add2", "playlist_add", now)])
    snapshot = TasteSnapshot(1, tuple(rows))
    trace = Trace()
    current = calculate(snapshot, now=now, timezone="UTC", trace=trace).find(ref="dz:1")
    plain = calculate(replace(snapshot, behavior=False), now=now, timezone="UTC").find(ref="dz:1")
    extra = [c for c in trace.tracks["dz:1"] if c.kind not in ("start", "finish")]
    assert sorted(c.kind for c in extra) == ["daypart", "playlist_add", "rediscovery", "replay", "rewind", "volume_up"]
    assert sum(c.value for c in extra) == pytest.approx(.44)
    assert current.positive_raw - plain.positive_raw == pytest.approx(.44)
    assert next(c for c in extra if c.kind == "rewind").note.endswith("1:12")
    assert current.last_played == plain.last_played and not current.liked
    morning = calculate(snapshot, now=now + timedelta(hours=12), timezone="UTC").find(ref="dz:1")
    assert morning.positive_raw < current.positive_raw
    rejected = replace(snapshot, events=(*rows, event("block", "dislike", now)))
    on = calculate(rejected, now=now, timezone="UTC")
    off = calculate(replace(rejected, behavior=False), now=now, timezone="UTC")
    assert on.tracks["dz:1"].positive_raw == off.tracks["dz:1"].positive_raw
    assert on.vector_profile()["dz:1"] < 0


@pytest.mark.parametrize("calculate", [calculate_baseline, calculate_profile])
def test_intro_requires_continued_listening_and_does_not_invent_heard_time(calculate):
    skip = event("intro", "skip", playback_id="one", device_id="pc", duration_s=180, position_s=42,
                 listened_ms=20000, target_data={"behavior": {"intro_to_s": 22}})
    track = calculate(TasteSnapshot(1, (skip,)), now=NOW, timezone="UTC").tracks["dz:1"]
    assert track.score == 0 and not track.heard30
    for short in (replace(skip, listened_ms=5000), replace(skip, target_data=None)):
        assert calculate(TasteSnapshot(1, (short,)), now=NOW, timezone="UTC").tracks["dz:1"].score == -1


def test_automatic_or_intervening_plays_cannot_supply_immediate_replay_interest():
    base = NOW - timedelta(minutes=3)
    first = event("first", at=base, playback_id="a", device_id="pc", listened_ms=90000)
    begin = event("begin", "start", base + timedelta(seconds=10), playback_id="b", device_id="pc")
    end = event("end", "finish", NOW, playback_id="b", device_id="pc", listened_ms=160000)
    interrupted = event("other", "error", base + timedelta(seconds=3), ref="dz:2", playback_id="c", device_id="pc")
    for rows in [(first, begin, replace(end, play_trigger="repeat")),
                 (first, interrupted, begin, replace(end, play_trigger="manual")),
                 (first, begin, replace(end, play_trigger="manual", target_data={"no_behavior": True}))]:
        trace = Trace()
        calculate_profile(TasteSnapshot(1, rows), now=NOW, timezone="UTC", trace=trace)
        assert all(c.kind != "replay" for c in trace.tracks["dz:1"])


def test_manual_return_uses_resolved_attempt_not_context_and_has_one_traced_weight():
    start = NOW - timedelta(minutes=3)
    rows = (event("first", at=start - timedelta(minutes=3), nd_song_id="song", play_trigger="manual",
                  target_data={"artist": "A"}),
            event("begin", "start", start, playback_id="one", play_trigger="manual"),
            event("end", ref=None, nd_song_id="song", playback_id="one", listened_ms=180000),
            event("retry", playback_id="one", listened_ms=180000),
            event("auto", context="search", play_trigger="auto"),
            event("loop", play_trigger="repeat"), event("old", context="library"),
            event("like", "like"), event("duplicate", "like", id=1))
    trace = Trace()
    p = calculate_profile(TasteSnapshot(1, rows), now=NOW, timezone="UTC", trace=trace)
    t = p.find(nd_song_id="song")
    assert t.manual_returns == 1 and p.manual_return_events == {"end"}
    weights = {c.event_id: c.value for c in trace.tracks[t.key]}
    assert weights == {"first": 2, "begin": 0, "end": 3, "auto": 1, "loop": 1, "old": 2, "like": 3}
    assert t.positive_raw == sum(weights.values())
    assert p.artist_listens == {artist_key("A"): 5}


@pytest.mark.parametrize("playback_id,last_trigger", [(None, None), ("same", "auto"), ("same", "repeat")])
def test_ambiguous_attempt_cannot_claim_a_manual_return(playback_id, last_trigger):
    p = profile(event("first", at=NOW - timedelta(hours=1)),
                event("start", "start", NOW - timedelta(minutes=1), play_trigger="manual", playback_id=playback_id),
                event("end", play_trigger=last_trigger, playback_id=playback_id))
    t = p.find(ref="dz:1")
    assert t.manual_returns == 0 and t.positive_raw == 4


def test_a_manual_start_cannot_transfer_to_a_different_song_under_the_same_attempt_id():
    p = profile(event("heard", at=NOW - timedelta(hours=1)),
                event("start", "start", NOW - timedelta(minutes=3), ref="dz:other", playback_id="bad",
                      play_trigger="manual"),
                event("end", playback_id="bad", listened_ms=180000))
    assert not p.manual_return_events and p.tracks["dz:1"].positive_raw == 4


@pytest.mark.parametrize("trigger,value", [("auto", .2), ("repeat", .2), ("manual", .6), (None, .4)])
def test_late_skip_scales_the_curve_instead_of_adding_another_play(trigger, value):
    p = profile(event("heard", at=NOW - timedelta(hours=1)),
                event("skip", "skip", playback_id="play", listened_ms=115000, duration_s=200, play_trigger=trigger))
    t = p.tracks["dz:1"]
    assert t.positive_raw == pytest.approx(2 + value)
    assert t.manual_returns == int(trigger == "manual")


def test_incomplete_imported_failed_or_unavailable_plays_cannot_supply_manual_returns():
    then = NOW - timedelta(hours=1)
    later = NOW + timedelta(days=1)
    rows = (event("first", at=then),
            event("short", play_trigger="manual", position_s=5, duration_s=180),
            event("import", play_trigger="manual", target_data={"provenance": "import"}),
            event("failed", play_trigger="manual", playback_id="x"),
            event("error", "error", playback_id="x"),
            event("late", play_trigger="manual", received_at=later),
            replace(event("other", play_trigger="manual"), user_id=2),
            event("pending", "like", received_at=later))
    trace = Trace()
    p = calculate_profile(TasteSnapshot(1, rows), now=NOW, timezone="UTC", trace=trace)
    assert not p.manual_return_events and not p.tracks["dz:1"].liked
    assert {c.event_id for c in trace.tracks["dz:1"]} == {"first", "short"}
    assert profile(*rows, now=later).manual_return_events == {"late"}


def test_fatigue_is_track_only_recovers_in_wall_time_and_never_becomes_negative():
    start = NOW - timedelta(hours=2)
    rows = (event("liked", "like", start, target_data={"artist": "A"}),
            event("heard", at=start + timedelta(minutes=1), nd_song_id="song"),
            event("skip1", "skip", NOW - timedelta(minutes=5), position_s=4),
            event("skip2", "skip", ref=None, nd_song_id="song", playback_id="skipped",
                  listened_ms=2000, position_s=170, id=4),
            event("retry", "skip", playback_id="skipped", listened_ms=2000, id=5))
    initial = profile(*rows[:2])
    one = profile(*rows[:3]).find(ref="dz:1")
    trace = Trace()
    p = calculate_profile(TasteSnapshot(1, rows), now=NOW, timezone="UTC", trace=trace)
    t = p.find(ref="dz:1")
    assert 0 < one.fatigue < t.fatigue <= 1
    assert t.liked and not t.negative and not p.negative_keys()
    assert p.fatigue_skips == {"skip1", "skip2"}
    assert p.artists == initial.artists and p.vector_profile() == initial.vector_profile()
    skips = [c for c in trace.tracks[t.key] if c.kind == "skip"]
    assert len(skips) == 2 and all(c.side == "0" and c.value == 0 and "без штрафа" in c.note for c in skips)
    later = profile(*rows, now=NOW + timedelta(days=3))
    assert 0 < later.tracks[t.key].fatigue < t.fatigue
    rested = profile(*rows, now=NOW + timedelta(days=30))
    assert rested.tracks[t.key].fatigue == 0 and rested.negative_keys() == set()
    assert rested.fatigue_skips == p.fatigue_skips and rested.artists == initial.artists


def test_only_a_deliberate_replay_lifts_rest_and_explicit_rejection_still_wins():
    at = NOW - timedelta(minutes=5)
    rows = (event("one", at=NOW - timedelta(days=4)), event("two", at=NOW - timedelta(days=2)),
            event("skip", "skip", at, position_s=3))
    for trigger in (None, "auto", "repeat"):
        assert profile(*rows, event("replay", play_trigger=trigger)).tracks["dz:1"].fatigue > 0
    manual = event("return", play_trigger="manual")
    p = profile(*rows, manual)
    assert p.tracks["dz:1"].fatigue == 0 and p.tracks["dz:1"].manual_returns == 1
    assert not p.negative_keys() and p.fatigue_skips == {"skip"}
    ban = event("ban", "dislike", at + timedelta(seconds=1))
    rejected = profile(*rows, ban, manual)
    assert rejected.negative_keys() == {"dz:1"} and rejected.tracks["dz:1"].negative == 5
    assert not rejected.positive_weights() and not rejected.active_seed_pool()


def test_like_at_the_skip_not_the_later_cut_controls_rest():
    heard = event("heard", at=NOW - timedelta(days=3))
    skip = event("skip", "skip", NOW - timedelta(hours=1), position_s=5)
    liked_then = profile(heard, event("like", "like", NOW - timedelta(days=2)), skip, event("undo", "unlike"))
    liked_later = profile(heard, skip, event("like", "like"))
    assert liked_then.fatigue_skips == {"skip"} and liked_then.tracks["dz:1"].negative == 0
    assert not liked_later.fatigue_skips and liked_later.tracks["dz:1"].negative > 0


def test_a_fresh_like_alone_or_old_hearing_does_not_excuse_skips_or_renew_rest():
    older = NOW - timedelta(days=8)
    p = profile(event("liked", "like", older),
                event("before", "skip", older, position_s=4),
                event("heard", at=older + timedelta(minutes=1)),
                event("tired", "skip", older + timedelta(minutes=3), position_s=2),
                event("now", "skip", position_s=3))
    t = p.find(ref="dz:1")
    assert p.fatigue_skips == {"tired"} and t.fatigue == 0
    assert t.negative == 2 and "dz:1" in p.negative_keys()


def test_v1_rollback_retains_calendar_weights_and_ordinary_skip_after_repetition():
    rows = (event("like", "like", NOW - timedelta(minutes=3)),
            event("auto", at=NOW - timedelta(minutes=2), play_trigger="auto"),
            event("manual", at=NOW - timedelta(minutes=1), play_trigger="manual"),
            event("skip", "skip", position_s=3))
    p = calculate_baseline(TasteSnapshot(1, rows), now=NOW, timezone="UTC")
    t = p.tracks["dz:1"]
    assert t.score == pytest.approx(4, abs=.001) and t.negative == 1
    assert not t.fatigue and not t.manual_returns


def test_timezone_aware_input_is_normalized_to_utc():
    p = profile(event(at=NOW.replace(tzinfo=UTC)), now=NOW.replace(tzinfo=UTC))
    assert p.now == NOW and p.tracks["dz:1"].score == 2
