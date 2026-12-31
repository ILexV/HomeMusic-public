"""Active wave controls change the next recordings, never the listener's feedback."""

from datetime import timedelta

import pytest
from sqlalchemy import select

from app.api.schemas import WaveSteerIn
from app.db import session_scope
from app.mixes import wave
from app.models import PlayEvent, User, utcnow
from tests import test_wave
from tests.test_mixes import add_event, add_user, history
from tests.test_wave import cand, ev, fake_sources, profile, state, tr

env = test_wave.env


def refs(data):
    return [song["ref"] for song in data["tracks"]]


@pytest.mark.parametrize(("action", "origin", "order"), [
    ("energetic", 0., [1, 2, 3, 4]), ("calm", 1., [4, 3, 2, 1]),
])
async def test_energy_follows_audio_in_steps_and_polling_does_not_advance_it(monkeypatch, action, origin, order):
    async def contrasts(keys, axes):
        levels = {"dz:0": origin, **{f"dz:{i}": i / 5 for i in range(1, 5)}}
        return "MuQ", {"energy": {k: levels[k] for k in keys}}

    monkeypatch.setattr(wave.embedder, "configured", lambda: True)
    monkeypatch.setattr(wave, "audio_contrasts", contrasts)
    songs = [cand(i) for i in reversed(order)]
    rt = wave.Runtime(1, "normal", state(*songs), profile=profile())
    current = wave._start(rt.state, cand(0))
    await wave._steer(rt, WaveSteerIn(action=action, ref=current.ref), current)

    async def pick():
        available = list(rt.state.pool.values())
        await wave._preferences(rt, available)
        curves = wave._transition(rt.state, available, {}, set())
        return wave.pick(rt.state, rt.profile, "normal", {}, curves=curves)

    expected = [f"dz:{i}" for i in order]
    assert [c.track.ref for c in await pick()] == expected
    rt.state = wave.State.load(rt.state.dump())
    again = await pick()
    assert [c.track.ref for c in again] == expected
    wave._start(rt.state, again[0])
    assert [c.track.ref for c in await pick()] == expected[1:]
    assert not rt.state.signals and not rt.state.skips


async def test_change_interpolates_towards_another_taste_facet_without_breaking_exclusions():
    near, bridge, far, disliked = cand(1), cand(2), cand(3), cand(4, score=10.)
    current = cand(0)
    current.direction = near.direction = "rock"
    far.direction = "jazz"
    rt = wave.Runtime(1, "normal", state(far, bridge, near, disliked), profile=profile())
    rt.profile.disliked_ids.add(disliked.track.ref)
    anchor = wave._start(rt.state, current)
    await wave._steer(rt, WaveSteerIn(action="change", ref=anchor.ref), anchor)
    vectors = {"dz:0": [1., 0.], "dz:1": [1., 0.], "dz:2": [.707, .707], "dz:3": [0., 1.]}
    curves = wave._transition(rt.state, [near, bridge, far], vectors, set())
    assert wave.pick(rt.state, rt.profile, "normal", vectors, curves=curves) == [near, bridge, far]
    rt.state.started += 3
    curves = wave._transition(rt.state, [near, bridge, far], vectors, set())
    assert wave.pick(rt.state, rt.profile, "normal", vectors, n=1, curves=curves) == [far]


async def test_more_uses_selected_radio_without_like_or_download_and_rejects_unoffered_targets(env, monkeypatch):
    await history(env["admin"])
    seen = fake_sources(monkeypatch, [tr(i) for i in range(5000, 5010)], radio=[tr(6000), tr(6001)])
    c = env["client"]
    started = (await c.post("/api/wave/start", json={})).json()
    sid = started["session_id"]
    path = f"/api/wave/{sid}/next"
    current, *queued = refs(started)
    wrong = {"steer": {"action": "more", "ref": "dz:9999"}, "played": [ev("like", current)]}
    assert (await c.post(path, json=wrong)).status_code == 409
    assert (await c.post(path, json={"steer": {"action": "no_artist"}})).status_code == 422
    assert (await c.post(path, json={"steer": {"action": "new", "enabled": "false"}})).status_code == 422
    response = await c.post(path, json={"steer": {"action": "more", "ref": current},
                                        "queued": queued, "played": [ev("start", current)]})
    assert response.status_code == 200, response.text
    assert seen["radio"] == [current]
    assert current not in refs(response.json()) and "dz:6000" in refs(response.json())
    st = wave._rt[sid].state
    assert not st.pos and not st.neg and not st.downloads and not st.skips
    async with session_scope() as s:
        kinds = await s.scalars(select(PlayEvent.kind).where(PlayEvent.context == f"wave:{sid}"))
        assert list(kinds) == ["start"]


async def test_only_new_checks_old_account_history_not_just_familiar_quota(env, monkeypatch):
    await history(env["admin"])
    old = utcnow() - timedelta(days=900)
    await add_event(env["admin"], "finish", ref="dz:5000", at=old)
    other = await add_user("other")
    await add_event(other, "finish", ref="dz:5001", at=old)
    fake_sources(monkeypatch, [tr(5000), tr(5001)])
    c = env["client"]
    started = (await c.post("/api/wave/start", json={"mode": "favorites"})).json()
    assert set(refs(started)) == {"dz:5000", "dz:5001"}
    path = f"/api/wave/{started['session_id']}/next"
    result = (await c.post(path, json={"steer": {"action": "new"}, "queued": refs(started)})).json()
    assert result["only_new"] and refs(result) == ["dz:5001"]
    await wave.reset()
    assert refs((await c.post(path, json={})).json()) == ["dz:5001"]
    restored = (await c.post(path, json={"steer": {"action": "new", "enabled": False}})).json()
    assert not restored["only_new"] and set(refs(restored)) == set(refs(started))


async def test_snooze_expires_but_artist_stays_out_including_guest_credits_only_in_this_session(env, monkeypatch):
    await history(env["admin"])
    tracks = [tr(5000, "Кино"), tr(5001), tr(5002), tr(5003)]
    tracks[1].artists.append("Кино")
    fake_sources(monkeypatch, tracks)
    c = env["client"]
    started = (await c.post("/api/wave/start", json={})).json()
    sid = started["session_id"]
    path = f"/api/wave/{sid}/next"
    async with session_scope() as s:
        other = await s.get(User, await add_user("other"))
    with pytest.raises(wave.WaveError, match="Волна закончилась"):
        await wave.next_batch(other, sid, [], [], steer=WaveSteerIn(action="no_artist", ref="dz:5003"))
    hidden = (await c.post(path, json={"steer": {"action": "not_now", "ref": "dz:5002"}})).json()
    assert set(refs(hidden)) == {"dz:5000", "dz:5001", "dz:5003"}
    muted = (await c.post(path, json={"steer": {"action": "no_artist", "ref": "dz:5000"}})).json()
    assert refs(muted) == ["dz:5003"]
    await wave.reset()
    assert refs((await c.post(path, json={})).json()) == ["dz:5003"]
    during_pause = (await c.post("/api/wave/start", json={})).json()
    assert set(refs(during_pause)) == {"dz:5000", "dz:5001", "dz:5003"}
    now = utcnow()
    monkeypatch.setattr(wave, "utcnow", lambda: now + timedelta(minutes=61))
    assert set(refs((await c.post(path, json={})).json())) == {"dz:5002", "dz:5003"}
    st = wave._rt[sid].state
    assert not st.signals and not st.skips and not st.neg and not st.played
    fresh = (await c.post("/api/wave/start", json={})).json()
    assert set(refs(fresh)) == {t.ref for t in tracks}
