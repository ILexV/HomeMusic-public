"""Context changes only this handout; no private, other-device or other-account history."""
from datetime import datetime, timedelta

from sqlalchemy import select

from app.db import session_scope
from app.mixes import atmosphere as atm
from app.mixes import wave
from app.mixes.taste_snapshot import TasteEvent
from app.models import ListenerOption, PlayEvent, Track, WaveSession
from tests import test_wave
from tests.test_mixes import add_track, add_user, history
from tests.test_wave import cand, ev, fake_sources, profile, state, tr

env = test_wave.env
DEVICE = "desktop-a"
FRIDAY = datetime(2026, 7, 3, 13)


def test_day_time_device_and_session_length_change_a_close_call_without_audio():
    songs = [cand(i) for i in (185, 215, 230, 245, 250, 260)]
    for c in songs:
        c.track.duration_s = int(c.track.id)
    st = state(*songs)

    def choice(when=FRIDAY, device=DEVICE, minutes=0):
        adjustment = atm._rank(songs, when, device, atm.Session(minutes, []), [], {})
        return wave.pick(st, profile(), "normal", {}, n=1, context=adjustment)[0].track.duration_s

    assert choice() == 230
    assert choice(FRIDAY.replace(hour=7)) == 215
    assert choice(FRIDAY.replace(hour=21)) == 245
    assert choice(FRIDAY + timedelta(days=1)) == 250
    assert choice(device="mobile-a") == 185
    assert choice(minutes=36) == 260
    assert wave.pick(st, profile(), "normal", {}, n=1) == [songs[0]]


def attempt(n, seconds, kind="finish", ago=0):
    return TasteEvent(user_id=1, event_id=f"{n}-{kind}", playback_id=str(n), device_id=DEVICE, kind=kind,
                      ts=FRIDAY - timedelta(seconds=ago), ref=f"dz:{n}", listened_ms=seconds * 1000, duration_s=220)


def test_checkpoints_late_failure_and_idle_time_do_not_invent_quick_switches():
    session = atm._session([attempt(3, 3, "error"), attempt(3, 2, "skip", 1), attempt(2, 10, "skip", 5),
                            attempt(1, 180, ago=20), attempt(1, 160, "progress", 40),
                            attempt(0, 220, ago=1400)], FRIDAY)
    assert session.minutes == 3
    assert [e.ref for e in session.recent] == ["dz:1", "dz:2"]
    long, short = cand(101), cand(102)
    long.track.duration_s, short.track.duration_s = 230, 185
    context = atm._rank([long, short], FRIDAY, DEVICE, session, [None, None], {})
    assert wave.pick(state(long, short), profile(), "normal", {}, n=1, context=context) == [short]


def test_mood_trend_is_ordered_but_cannot_override_a_dislike_or_queued_song():
    dark, light = cand(1), cand(2)
    songs = [dark, light]
    measured = {"mood": {"dz:1": -.055, "dz:2": .055, "dz:3": -.04, "dz:4": .04}}

    def direction(first, last):
        session = atm.Session(6, [attempt(first, 180), attempt(last, 180)])
        return atm._rank(songs, FRIDAY, DEVICE, session, [e.ref for e in session.recent], measured)

    st, p = state(*songs), profile()
    rising = direction(3, 4)
    assert wave.pick(st, p, "normal", {}, n=1, context=rising) == [light]
    assert wave.pick(st, p, "normal", {}, n=1, context=direction(4, 3)) == [dark]
    assert wave.pick(st, p, "normal", {}, n=1, context=rising, queued={dark.track.ref}) == [dark]
    p.disliked_ids.add(light.track.ref)
    assert wave.pick(st, p, "normal", {}, n=1, context=rising) == [dark]


async def test_account_opt_in_is_strict_and_cannot_be_changed_by_a_stale_panel(env):
    c, owner = env["client"], env["admin"]
    other = await add_user("other")
    path = "/api/atmosphere"
    initial = await c.get(path)
    assert initial.json() == {"user_id": owner, "enabled": False}
    assert initial.headers["cache-control"] == "no-store"
    assert (await c.put(path, json={"expected_user_id": other, "enabled": True})).status_code == 409
    assert (await c.put(path, json={"expected_user_id": owner, "enabled": "false"})).status_code == 422
    assert not (await c.get(path)).json()["enabled"]
    assert (await c.put(path, json={"expected_user_id": owner, "enabled": True})).json()["enabled"]
    async with session_scope() as s:
        assert await atm.enabled_since(s, other) is None
    assert not (await c.put(path, json={"expected_user_id": owner, "enabled": False})).json()["enabled"]
    assert not (await c.get(path)).json()["enabled"]


async def test_current_session_uses_only_this_device_after_consent_and_accessible_recordings(env, monkeypatch):
    owner, other = env["admin"], await add_user("other")
    await add_track(11)
    hidden = await add_track(12)
    async with session_scope() as s:
        track = await s.get(Track, hidden)
        track.source, track.added_by = "upload", other
        s.add(ListenerOption(user_id=owner, key=atm.KEY, value={"enabled": True},
                             updated_at=FRIDAY - timedelta(minutes=12)))
        for i, (user, device, ago, nd) in enumerate(((owner, DEVICE, 13, "nd13"), (other, DEVICE, 8, "nd13"),
                                                   (owner, "desktop-b", 7, "nd13"), (owner, DEVICE, 5, "nd11"),
                                                   (owner, DEVICE, 1, "nd12"))):
            s.add(PlayEvent(user_id=user, device_id=device, event_id=str(i), playback_id=str(i), client="desktop",
                            ts=FRIDAY - timedelta(minutes=ago), received_at=FRIDAY, kind="finish", nd_song_id=nd,
                            duration_s=240, listened_ms=240_000))
    monkeypatch.setattr(atm, "utcnow", lambda: FRIDAY)
    monkeypatch.setattr(atm.embedder, "configured", lambda: True)
    requested = []

    async def contrasts(keys, axes):
        requested.extend(keys)
        raise TimeoutError

    monkeypatch.setattr(wave, "audio_contrasts", contrasts)
    song, inaccessible = cand(7000), cand(7001)
    inaccessible.nd_song_id = "nd12"
    context = await atm.adjust(owner, DEVICE, [song, inaccessible])
    assert set(requested) == {song.key, "nd:nd11"}
    assert "8 мин" in context.summary and "нет оценки энергии" in context.summary
    assert await atm.adjust(other, DEVICE, [song]) is None


async def test_personal_wave_applies_only_per_request_without_leaking_to_profile_or_private_play(env, monkeypatch):
    c, user = env["client"], env["admin"]
    await history(user)
    fake_sources(monkeypatch, [tr(i) for i in range(5000, 5014)])
    data = {"atmosphere": DEVICE, "client": "desktop"}
    assert (await c.post("/api/wave/start", json={"atmosphere": "desktop-x/other"})).status_code == 422
    off = (await c.post("/api/wave/start", json=data)).json()
    assert "Контекст:" not in (off["preferences_status"] or "")
    await c.put("/api/atmosphere", json={"expected_user_id": user, "enabled": True})
    monkeypatch.setattr(atm.build, "local_now", lambda now: FRIDAY)
    start = (await c.post("/api/wave/start", json=data)).json()
    assert "пятница, день" in start["preferences_status"]
    assert any("Контекст волны" in reason for track in start["tracks"] for reason in track["explanation"])
    sid = start["session_id"]
    path = f"/api/wave/{sid}/next"
    current = start["tracks"][0]["ref"]
    skipped = {**ev("skip", current, 4), "device_id": DEVICE, "playback_id": "play", "listened_ms": 4000}
    more = (await c.post(path, json={**data, "played": [skipped]})).json()
    assert "пропусков: 1 из 1" in more["preferences_status"]
    assert all(track["ref"] != current for track in more["tracks"])
    private = ev("finish", start["tracks"][0]["ref"])
    for body in ({}, {**data, "private_mode": True, "played": [private]},
                 {**data, "preferences": {"diversity": "focused"}}):
        again = (await c.post(path, json=body)).json()
        assert "Контекст:" not in (again["preferences_status"] or "")
        assert not any("Контекст волны" in r for t in again["tracks"] for r in t["explanation"])
    async with session_scope() as s:
        row = await s.get(WaveSession, sid)
        assert row.request_json == {"client": "desktop"}
        assert row.state_json["preferences"]["diversity"] == "focused"
        assert list(row.state_json["signals"]) == [skipped["event_id"]]
        assert list(await s.scalars(select(PlayEvent.kind).where(PlayEvent.context == f"wave:{sid}"))) == ["skip"]
    await c.put("/api/atmosphere", json={"expected_user_id": user, "enabled": False})
    result = (await c.post(path, json={**data, "preferences": {}})).json()
    assert result["tracks"] and "Контекст:" not in (result["preferences_status"] or "")


async def test_only_verified_wave_streams_can_steer_sound_and_revocation_stops_pending_analysis(env, monkeypatch):
    c, user = env["client"], env["admin"]
    await history(user)
    fake_sources(monkeypatch, [tr(i) for i in range(6000, 6014)])
    await c.put("/api/atmosphere", json={"expected_user_id": user, "enabled": True})
    start = (await c.post("/api/wave/start", json={"atmosphere": DEVICE})).json()
    sid = start["session_id"]
    first, second = [t["ref"] for t in start["tracks"][:2]]
    # Arbitrary uploaded journal data cannot introduce an audio anchor.
    played = [{**ev("skip", ref, 110), "device_id": DEVICE, "playback_id": str(i), "listened_ms": 110_000}
              for i, ref in enumerate((first, second, "dz:999999"))]
    result = await c.post(f"/api/wave/{sid}/next", json={"played": played})
    assert result.status_code == 200, result.text

    async def contrasts(keys, axes):
        assert set(keys) == {first, second, "dz:1", "dz:2"}
        return "MuQ", {"energy": {}, "mood": {first: -.04, second: .04, "dz:1": -.05, "dz:2": .05}}

    monkeypatch.setattr(atm.embedder, "configured", lambda: True)
    monkeypatch.setattr(wave, "audio_contrasts", contrasts)
    dark, light = cand(1), cand(2)
    context = await atm.adjust(user, DEVICE, [dark, light])
    assert "стало светлее" in context.summary
    assert wave.pick(state(dark, light), profile(), "normal", {}, n=1, context=context) == [light]

    async def revoke(keys, axes):
        await c.put("/api/atmosphere", json={"expected_user_id": user, "enabled": False})
        return await contrasts(keys, axes)

    monkeypatch.setattr(wave, "audio_contrasts", revoke)
    assert await atm.adjust(user, DEVICE, [dark, light]) is None
