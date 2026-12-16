"""«Моя волна» (app/mixes/wave.py, api/wave.py): picking (an artist once in 8 tracks, the mode's share, the session's
skips and likes, by sound), learning from the session's events, the session over the API — the first 5, the seed
first, events into the history, «Не нравится», the quiet download, the radio of a liked track, a restart.

The generators are fakes (`fake_sources`; the real ones and the filters are the mix's: test_mix_build.py,
test_mix_sources.py); Navidrome is the mock of test_mixes.py.
"""

from __future__ import annotations

import asyncio
import uuid
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock

import pytest
import respx
from sqlalchemy import select

from app.catalog.models import CatalogTrack
from app.mixes import build, wave
from app.mixes.taste import Profile, artist_key
from tests.support import FakeDeezer, app_client
from tests.test_mixes import ND, add_user, history, user_id

NOW = datetime(2026, 10, 23, 12, 0)


def tr(n: int, artist: str | None = None) -> CatalogTrack:
    a = artist or f"Артист {n}"
    return CatalogTrack(ref=f"dz:{n}", source="dz", id=str(n), title=f"Песня {n}", artist=a, artists=[a],
                        artist_ref=f"dz:a-{a}", duration_s=200)


def cand(n: int, artist: str | None = None, *, score: float = 1.0, familiar: bool = False) -> build.Cand:
    return build.Cand(track=tr(n, artist), gens={"ytm_radio": 0}, familiar=familiar, score=score)


def state(*cands: build.Cand, played: list[str] = ()) -> wave.State:
    st = wave.State()
    st.pool = {c.track.ref: c for c in cands}
    for i, a in enumerate(played):
        c = cand(90_000 + i, a)
        st.played.append(wave._as_played(c))
    return st


def profile() -> Profile:
    return Profile(user_id=1, now=NOW)


# --- picking --------------------------------------------------------------------------------------------------------


def test_an_artist_plays_at_most_once_in_eight_tracks() -> None:
    # 3 songs of each of 8 artists; «A» and «B» played just now
    cands = [cand(i * 10 + k, f"Арт {chr(65 + i)}", score=10 - k - i / 10) for i in range(8) for k in range(3)]
    st = state(*cands, played=["Арт A", "Арт B"])

    got = wave.pick(st, profile(), "discover", {}, n=5)

    seq = ["Арт A", "Арт B", *(c.track.artist for c in got)]
    assert len(got) == 5
    assert all(len(set(seq[i:i + 8])) == len(seq[i:i + 8]) for i in range(len(seq)))  # no artist twice in 8


def test_the_gap_gives_way_when_nothing_else_is_left() -> None:
    st = state(*(cand(i, "Арт A", score=5 - i / 10) for i in range(3)), *(cand(10 + i, "Арт B") for i in range(3)),
               played=["Арт A"])

    got = [c.track.artist for c in wave.pick(st, profile(), "discover", {}, n=5)]

    assert got == ["Арт B", "Арт A", "Арт B", "Арт A", "Арт B"]  # never the same artist twice in a row


@pytest.mark.parametrize(("mode", "familiar"), [("normal", 2), ("favorites", 4), ("discover", 1)])
def test_the_mode_keeps_the_familiar_share(mode: str, familiar: int) -> None:
    st = state(*(cand(i, score=5, familiar=True) for i in range(10)), *(cand(100 + i, score=5) for i in range(10)))

    got = wave.pick(st, profile(), mode, {}, n=5)

    assert sum(c.familiar for c in got) == familiar


def test_the_artist_of_a_wave_by_an_artist_plays_once_in_three() -> None:
    cands = [cand(i, "Кино", score=10 - i / 10) for i in range(6)] + [cand(100 + i, score=5) for i in range(10)]
    st = state(*cands)
    st.seed_artist = artist_key("Кино")

    got = [c.track.artist for c in wave.pick(st, profile(), "discover", {}, n=9)]

    assert [i for i, a in enumerate(got) if a == "Кино"] == [0, 3, 6]


def test_early_skips_lower_the_artist() -> None:
    st = state(cand(1, "Скучный", score=2.0), cand(2, "Другой", score=1.6))
    st.skips[artist_key("Скучный")] = 1

    assert [c.track.ref for c in wave.pick(st, profile(), "discover", {}, n=2)] == ["dz:2", "dz:1"]


def test_sound_like_the_skipped_goes_down_like_the_liked_goes_up() -> None:
    st = state(cand(1, score=1.0), cand(2, score=1.0), cand(3, score=1.2))
    st.neg, st.pos = ["dz:skipped"], ["dz:liked"]
    vectors = {"dz:skipped": [1.0, 0.0], "dz:liked": [0.0, 1.0], "dz:1": [1.0, 0.0], "dz:2": [0.0, 1.0]}

    got = [c.track.ref for c in wave.pick(st, profile(), "discover", vectors, n=3)]

    assert got == ["dz:2", "dz:3", "dz:1"]  # dz:3 has no vector: its score only


def test_disliked_since_it_came_in_is_not_picked() -> None:
    p = profile()
    p.disliked_ids.add("dz:1")
    p.disliked_artists.add(artist_key("Нелюбимый"))
    st = state(cand(1, score=9), cand(2, "Нелюбимый", score=8), cand(3, score=1))

    assert [c.track.ref for c in wave.pick(st, p, "discover", {}, n=3)] == ["dz:3"]


def test_a_queued_track_is_not_swapped_for_a_hair_better_one() -> None:
    st = state(cand(1, score=1.0), cand(2, score=1.1))

    assert [c.track.ref for c in wave.pick(st, profile(), "discover", {}, n=1, queued={"dz:1"})] == ["dz:1"]


def test_state_survives_its_json() -> None:
    st = state(cand(1), played=["Арт A"])
    st.out["dz:2"] = cand(2)
    st.skips, st.pos, st.heard = {"x": 1}, ["dz:1"], {"fp"}

    back = wave.State.load(st.dump())

    assert back.dump() == st.dump() and back.pool["dz:1"].track == st.pool["dz:1"].track


def test_the_pool_comes_from_the_seed_or_the_mix_generators() -> None:
    p = profile()
    seed = tr(1)

    assert set(wave.generators(p, seed, None, [])) == {"ytm_radio", "lastfm_similar", "yandex_similar", "deezer_radio"}
    assert set(wave.generators(p, None, {"ref": "dz:1", "name": "Кино"}, [])) == {"deezer_radio", "favorites",
                                                                                   "ytm_radio"}
    songs = [tr(5, "Кино")]
    assert set(wave.generators(p, None, {"ref": "dz:1", "name": "Кино", "songs": songs}, [])) == {
        "deezer_radio", "favorites", "artist_songs", "ytm_radio"}
    assert set(wave.generators(p, None, {"ref": None, "name": "Кино", "songs": songs}, [])) == {
        "artist_songs", "ytm_radio"}  # no Deezer artist: the library songs and their radios
    own = wave.generators(p, None, None, [])
    assert own.keys() == build.generators(p, []).keys() and "yandex_wave" in own  # the user's own: as a mix


async def test_a_refill_takes_the_next_seeds_round_and_round() -> None:
    from app.mixes.taste import TasteTrack

    p = profile()
    for i in range(9):  # more than two eligible songs per artist: the cap is per refill, not per session
        t = TasteTrack(key=f"dz:{i}", ref=f"dz:{i}", artist=f"Арт {i % 3}", title=f"Песня {i}", score=1,
                       last_event=NOW)
        p.tracks[t.key] = t
    st = wave.State(seeds_used=["dz:0"])

    rounds = [(await wave.refill_generators(p, st), list(st.seeds_used)) for _ in range(4)]

    assert set(rounds[0][0]) == {"ytm_radio", "lastfm_similar"}
    assert len(set(rounds[0][1])) == 4 and rounds[0][1][0] == "dz:0"
    assert len(set(rounds[1][1])) == 7
    assert set(rounds[2][1]) == set(p.tracks) and len(rounds[2][1]) == 9
    assert len(set(rounds[3][1])) == 3  # no repeats until every eligible seed has had a turn


# --- learning from the events ----------------------------------------------------------------------------------------


def event(kind: str, ref: str, position: float | None = None):
    from app.models import PlayEvent

    at = datetime.now(UTC).replace(tzinfo=None)
    return PlayEvent(user_id=1, event_id=uuid.uuid4().hex, ts=at, received_at=at, client="pwa", target_type="track",
                     kind=kind, ref=ref, position_s=position)


async def test_typed_subject_and_compensation_do_not_alias_a_track_in_v1_session():
    rt = wave.Runtime(user_id=1, mode="normal", state=state(), profile=profile())
    rt.state.out["dz:1"] = cand(1)
    album = event("like", "dz:1")
    album.target_type = "album"
    rollback = event("like", "dz:1")
    rollback.reverts_event_id = "failed-unlike"
    await wave.learn("s", rt, [album, rollback])
    assert not rt.state.pos and not rt.state.radios and not rt.state.played


async def test_events_start_tracks_and_early_skips_count(monkeypatch: pytest.MonkeyPatch) -> None:
    radios: list[str] = []

    async def radio_of(t):
        radios.append(t.ref)
        return []

    monkeypatch.setattr(wave, "radio_of", radio_of)
    rt = wave.Runtime(user_id=1, mode="normal", state=state(), profile=profile())
    st = rt.state
    for n, a in ((1, "Арт A"), (2, "Арт B"), (3, "Арт C")):
        st.out[f"dz:{n}"] = cand(n, a)

    await wave.learn("s", rt, [event("start", "dz:1"), event("skip", "dz:1", 12), event("start", "dz:2"),
                               event("skip", "dz:2", 95), event("like", "dz:3")])

    assert [x.ref for x in st.played] == ["dz:1", "dz:2"] and st.played[0].kind == "skip"
    assert st.skips == {artist_key("Арт A"): 1}  # left after 30 s: no penalty
    assert st.neg == ["dz:1"] and st.pos == ["dz:3"]
    assert "dz:3" in st.out  # a ♥ of a track ahead doesn't start it
    assert st.radios == radios == ["dz:3"]  # the radio of the liked one is asked


# --- the API --------------------------------------------------------------------------------------------------------


@pytest.fixture
async def env(hub_env, tmp_path: Path, monkeypatch: pytest.MonkeyPatch):
    from app import listen
    from app.main import create_app
    from app.services import svc

    monkeypatch.setattr(listen, "warm_light", lambda refs: None)

    async def prepared_audio(user_id, refs, *, timeout_s=2.0):
        # Ranking/API fixtures have no real audio; full-file validation has its own tests.
        return {ref: "ready" for ref in refs}

    monkeypatch.setattr(listen, "prepare_full", prepared_audio)
    nd = ND()
    app = create_app()
    async with app.router.lifespan_context(app):
        svc.deezer = FakeDeezer()
        with respx.mock(assert_all_called=False) as mock:
            mock.route(host="navidrome.test").mock(side_effect=nd.handler)
            async with app_client(app) as client:
                yield {"client": client, "nd": nd, "admin": await user_id("admin")}


def fake_sources(monkeypatch: pytest.MonkeyPatch, tracks: list[CatalogTrack],
                 radio: list[CatalogTrack] = ()) -> dict[str, Any]:
    """The pool's generators give `tracks`; the radio of a liked track gives `radio`."""
    seen: dict[str, Any] = {"seed": [], "radio": []}

    def gens(p, seed, seed_artist, seeds):
        seen["seed"].append(seed.ref if seed else seed_artist["ref"] if seed_artist else None)

        async def g():
            return list(tracks)

        return {"ytm_radio": g}

    async def radio_of(t):
        seen["radio"].append(t.ref)
        return list(radio)

    monkeypatch.setattr(wave, "generators", gens)
    monkeypatch.setattr(wave, "radio_of", radio_of)
    monkeypatch.setattr(wave, "refill_generators", AsyncMock(return_value={}))
    return seen


def ev(kind: str, ref: str, position: float | None = None) -> dict[str, Any]:
    return {"event_id": uuid.uuid4().hex, "ts": datetime.now(UTC).isoformat(), "kind": kind, "ref": ref,
            "position_s": position, "duration_s": 200, "client": "pwa"}


async def test_preview_preserves_active_wave_and_offers_only_the_accepted_order(env, monkeypatch):
    from app.db import session_scope
    from app.models import DownloadBatch, PlayEvent, WaveSession

    c = env["client"]
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    active = (await c.post("/api/wave/start", json={
        "seed": {"ref": "dz:100"}, "mode": "discover", "preferences": {"discovery": "familiar"},
    })).json()
    sid = active["session_id"]
    before = await wave_row(sid)
    old_refs = {t["ref"] for t in active["tracks"]}
    request = {"session_id": sid, "origin": "player", "client": "pwa-app",
               "mode": "normal", "seed": {"genre": "rock"}, "preferences": {"discovery": "new"}}
    r = await c.post("/api/wave/preview", json=request)
    assert r.status_code == 200, r.text
    draft = r.json()
    first = {t["ref"] for t in draft["tracks"]}
    assert len(first) == 5 and not first & old_refs
    assert all(draft[key] == active[key] for key in ("mode", "seed", "preferences", "title"))
    assert (await c.post(f"/api/wave/{draft['session_id']}/next", json={})).status_code == 404
    other = (await c.post("/api/wave/preview", json={**request, "avoid": list(first)})).json()
    new_refs = [t["ref"] for t in other["tracks"]]
    assert len(new_refs) == 5 and not set(new_refs) & (first | old_refs)
    new_id = other["session_id"]
    async with session_scope() as s:
        assert list(await s.scalars(select(WaveSession.id))) == [sid]
        assert not await s.scalar(select(PlayEvent.id))
        assert not await s.scalar(select(DownloadBatch.id))
    assert not await wave_items(new_id) and not await wave_items(draft["session_id"])
    unchanged = await wave_row(sid)
    assert unchanged.updated_at == before.updated_at and unchanged.state_json == before.state_json
    assert unchanged.next_calls == 0
    assert all(item.handed_count == 1 for item in await wave_items(sid))
    accepted = await c.post(f"/api/wave/{new_id}/accept", json={})
    assert accepted.status_code == 200, accepted.text
    assert accepted.json()["tracks"] == other["tracks"]
    assert accepted.json()["session_id"] == new_id
    assert [item.ref for item in await wave_items(new_id)] == new_refs
    assert (await wave_row(new_id)).client == "pwa-app"
    assert (await c.post(f"/api/wave/{new_id}/accept", json={})).status_code == 404
    await wave.reset()
    continued = await c.post(f"/api/wave/{new_id}/next", json={
        "queued": new_refs[1:], "played": [ev("start", new_refs[0])]})
    assert continued.status_code == 200 and continued.json()["recorded"]["accepted"] == 1
    assert new_refs[0] not in {t["ref"] for t in continued.json()["tracks"]}
    assert (await c.post(f"/api/wave/{draft['session_id']}/accept", json={})).status_code == 404


async def test_preview_rechecks_blocks_and_ownership_before_promoting(env, monkeypatch):
    from app.db import session_scope
    from app.models import User

    c = env["client"]
    await history(env["admin"])
    tracks = [tr(5000 + i) for i in range(20)]
    for track in tracks:
        track.artists.append("Кино")
    fake_sources(monkeypatch, tracks)
    draft = (await c.post("/api/wave/preview", json={})).json()
    sid = draft["session_id"]
    assert draft["tracks"]
    async with session_scope() as s:
        other = await s.get(User, await add_user("other"))
    for action in (wave.poll_preview, wave.accept_preview):
        with pytest.raises(wave.WaveError) as err:
            await action(other, sid)
        assert err.value.status == 404
    res = await c.post("/api/recommendations/pauses", json={"action": "block_artist", "ref": "dz:100"})
    assert res.status_code == 201, res.text
    assert (await c.post(f"/api/wave/{sid}/accept", json={})).status_code == 409
    assert not await wave_row(sid) and not await wave_items(sid)
    new = await c.post("/api/wave/preview", json={})
    assert new.status_code == 200 and not new.json()["tracks"]


async def test_preview_rejects_an_old_mood_and_unavailable_audio_without_substitution(env, monkeypatch):
    from app import listen

    c = env["client"]
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(20)])
    first = (await c.post("/api/wave/start", json={"seed": {"ref": "dz:100"}})).json()
    sid = first["session_id"]
    old = (await c.post("/api/wave/preview", json={"session_id": sid})).json()
    await c.post(f"/api/wave/{sid}/next", json={"preferences": {"discovery": "new"}})
    assert (await c.post(f"/api/wave/{old['session_id']}/accept", json={})).status_code == 409
    assert not await wave_row(old["session_id"])
    new = (await c.post("/api/wave/preview", json={"session_id": sid})).json()
    assert new["preferences"]["discovery"] == "new"

    async def prepare(uid, refs, *, timeout_s):
        return {ref: "unavailable" if ref == new["tracks"][0]["ref"] else "ready" for ref in refs}

    monkeypatch.setattr(listen, "prepare_full", prepare)
    assert (await c.post(f"/api/wave/{new['session_id']}/accept", json={})).status_code == 409
    assert not await wave_row(new["session_id"]) and not await wave_items(new["session_id"])


async def test_pending_genre_preview_polls_without_exposures_and_consumes_once(env, monkeypatch):
    from app import listen

    c = env["client"]
    seed = {"genre": "rock", "second_genre": "pop", "first_percent": 70}
    ready = False

    async def genre_tracks(genre, page):
        return [tr((5000 if genre == "rock" else 6000) + i) for i in range(36)] if not page else []

    async def prepare(uid, refs, *, timeout_s):
        assert uid != env["admin"]  # a draft never replaces the active recording reserve
        return {ref: "ready" if ready else "pending" for ref in refs}

    monkeypatch.setattr(wave, "genre_tracks", genre_tracks)
    monkeypatch.setattr(listen, "prepare_full", prepare)
    draft = (await c.post("/api/wave/preview", json={"seed": seed})).json()
    sid = draft["session_id"]
    assert draft["pending"] and not draft["tracks"]
    assert (await c.post(f"/api/wave/{sid}/accept", json={})).status_code == 409
    ready = True
    shown = (await c.post(f"/api/wave/{sid}/preview", json={})).json()
    assert shown["seed"] == seed
    assert [t["ref"][3] for t in shown["tracks"]] == list("56555")
    assert not await wave_row(sid) and not await wave_items(sid)
    both = await asyncio.gather(*(c.post(f"/api/wave/{sid}/accept", json={}) for _ in range(2)))
    assert sorted(r.status_code for r in both) == [200, 404]
    assert [row.handed_count for row in await wave_items(sid)] == [1] * 5


async def test_nothing_to_start_from(env) -> None:
    r = await env["client"].post("/api/wave/start", json={})

    assert r.status_code == 409, r.text


@pytest.mark.parametrize("model", ["v1", "v2"])
async def test_genre_wave_feedback_and_refills_survive_restart(env, monkeypatch, model):
    from app import listen
    from app.config import get_settings

    monkeypatch.setattr(get_settings().cfg.mixes, "taste_model", model)
    c = env["client"]
    stray = fake_sources(monkeypatch, [tr(9999)], radio=[tr(9998)])
    calls = []
    first_page = [tr(i) for i in range(5000, 5004)]

    async def genre_tracks(genre, page):
        calls.append((genre, page))
        return [first_page, first_page, [tr(6000), tr(6001)], []][page]

    async def prepare(uid, refs, *, timeout_s):
        return {ref: "unavailable" if ref == "dz:5002" else "ready" for ref in refs}

    monkeypatch.setattr(wave, "genre_tracks", genre_tracks)
    monkeypatch.setattr(listen, "prepare_full", prepare)
    assert (await c.post("/api/dislikes", json={"ref": "dz:5003"})).status_code == 200
    seed = {"genre": "classical"}
    response = await c.post("/api/wave/start", json={"seed": seed})
    assert response.status_code == 200, response.text
    first = response.json()
    sid = first["session_id"]
    assert (first["seed"], first["title"]) == (seed, "Моя волна: Классика")
    assert [t["ref"] for t in first["tracks"]] == ["dz:5000", "dz:5001"]
    assert {t["generator"] for t in first["tracks"]} == {"genre"}
    assert first["preparation"]["unavailable"] == 1
    await wave.settle(sid)  # the next station only had duplicates; it does not mean EOF
    await wave.reset()

    played = [ev("start", "dz:5000"), ev("like", "dz:5000"), ev("finish", "dz:5000", 200),
              ev("start", "dz:5001"), ev("skip", "dz:5001", 10)]
    response = await c.post(f"/api/wave/{sid}/next", json={"played": played})
    assert response.status_code == 200, response.text
    assert response.json()["recorded"]["accepted"] == len(played) and response.json()["pending"]
    await wave.settle(sid)
    rt = wave._rt[sid]
    assert "dz:5000" in rt.state.pos and "dz:5001" in rt.state.neg and not rt.state.radios
    response = await c.post(f"/api/wave/{sid}/next", json={})
    assert response.status_code == 200, response.text
    more = response.json()
    assert (more["seed"], more["title"]) == (seed, first["title"])
    assert {t["ref"] for t in more["tracks"]} == {"dz:6000", "dz:6001"}
    assert {t["generator"] for t in more["tracks"]} == {"genre"}
    await wave.settle(sid)
    await wave.reset()
    end = await c.post(f"/api/wave/{sid}/next", json={"played": [ev("start", t["ref"]) for t in more["tracks"]]})
    assert end.status_code == 200, end.text
    assert not end.json()["tracks"] and not end.json()["pending"]
    assert set(wave._rt[sid].state.gens) == {"genre"}
    assert calls == [("classical", i) for i in range(4)] and stray == {"seed": [], "radio": []}


@pytest.mark.parametrize("extra", [
    {"second_genre": "jazz"}, {"first_percent": 50}, {"second_genre": "classical", "first_percent": 50},
    {"second_genre": "unknown", "first_percent": 50}, {"second_genre": "pop", "first_percent": 0},
    {"second_genre": "pop", "first_percent": 100}, {"second_genre": "pop", "first_percent": 50.5},
    {"second_genre": "pop", "first_percent": "50"}, {"second_genre": "pop", "first_percent": True},
    {"second_genre": "pop", "first_percent": 50, "by_artist": True},
    {"second_genre": "pop", "first_percent": 50, "artist_ref": "dz:7"},
    {"second_genre": "pop", "first_percent": 50, "ref": "dz:1"},
    {"second_genre": "pop", "first_percent": 50, "genre": None},
])
async def test_genre_mix_rejects_invalid_seed(env, extra):
    res = await env["client"].post("/api/wave/start", json={"seed": {"genre": "classical", **extra}})
    assert res.status_code == 422, res.text


def test_genre_mix_extreme_percentages_still_allocate_the_minority_a_slot():
    for pct in (1, 99):
        slots = [slot for pos in range(0, 100, wave.BATCH) for slot in wave._genre_slots(pct, pos)]
        assert slots.count(wave.GENRE) == pct and slots.count(wave.SECOND_GENRE) == 100 - pct


def test_single_genre_saved_page_migrates_without_restarting_the_station():
    assert wave.State.load({"genre_page": 3}).genre_pages == {wave.GENRE: 3}
    assert wave.State.load({"genre_page": None}).genre_pages == {}


@pytest.mark.parametrize(("pct", "expected"), [
    (70, "ABAAABAABA"), (50, "ABABABABAB"), (30, "BABBABBBAB"),
])
async def test_genre_mix_orders_playback_across_batches_and_resume(env, monkeypatch, pct, expected):
    c = env["client"]
    seed = {"genre": "classical", "second_genre": "pop", "first_percent": pct}

    async def tracks(genre, page):
        start = {"classical": 5000, "pop": 6000}[genre]
        return [] if page else [tr(i) for i in range(start, start + 32)]

    def order(batch):
        assert batch["seed"] == seed
        assert batch["title"] == f"Моя волна: Классика {pct}% + Поп {100 - pct}%"
        assert all(t["generator"] == "genre" for t in batch["tracks"])
        return "".join("A" if int(t["id"]) < 6000 else "B" for t in batch["tracks"])

    monkeypatch.setattr(wave, "genre_tracks", tracks)
    res = await c.post("/api/wave/start", json={"seed": seed})
    assert res.status_code == 200, res.text
    first = res.json()
    sid = first["session_id"]
    refs = [t["ref"] for t in first["tracks"]]
    assert order(first) == expected[:5]
    await wave.settle(sid)
    await wave.reset()
    url = f"/api/wave/{sid}/next"
    # A preferences/queue refresh neither changes the immutable seed nor consumes a slot.
    again = (await c.post(url, json={"queued": refs, "seed": {"genre": "rock"},
                                     "preferences": {"discovery": "new"}})).json()
    assert order(again) == expected[:5]
    assert [t["ref"] for t in again["tracks"]] == refs
    more = (await c.post(url, json={"played": [ev("start", ref) for ref in refs]})).json()
    assert order(more) == expected[5:]
    assert not set(refs).intersection(t["ref"] for t in more["tracks"])
    await wave.settle(sid)


async def test_genre_mix_shortage_deduplication_and_independent_refill(env, monkeypatch):
    from app import listen

    c = env["client"]
    calls = []
    shared = tr(6000)

    async def tracks(genre, page):
        calls.append((genre, page))
        if genre == "pop":
            # Ample stock must not prevent the other page being fetched.
            return [shared, *(tr(i) for i in range(6001, 6050))] if not page else []
        if not page:
            return [shared, *(tr(i) for i in range(5000, 5008))]
        return [tr(5500 + i) for i in range(8)] if page == 1 else []

    async def prepare(uid, refs, *, timeout_s):
        return {ref: "unavailable" if 5000 <= int(ref.split(":")[1]) < 5500 else "ready" for ref in refs}

    monkeypatch.setattr(wave, "genre_tracks", tracks)
    monkeypatch.setattr(listen, "prepare_full", prepare)
    seed = {"genre": "classical", "second_genre": "pop", "first_percent": 99}
    res = await c.post("/api/wave/start", json={"seed": seed})
    assert res.status_code == 200, res.text
    batch = res.json()
    sid = batch["session_id"]
    refs = [t["ref"] for t in batch["tracks"]]
    assert len(set(refs)) == len(refs) == 5 and shared.ref in refs
    assert all(ref.startswith("dz:6") for ref in refs)
    await wave.settle(sid)
    assert sorted(calls) == [("classical", 0), ("classical", 1), ("pop", 0)]
    await wave.reset()
    more = (await c.post(f"/api/wave/{sid}/next", json={"played": [ev("start", ref) for ref in refs]})).json()
    assert more["seed"] == seed
    assert len(more["tracks"]) == 5 and all(t["ref"].startswith("dz:55") for t in more["tracks"])
    await wave.settle(sid)


async def test_genre_wave_late_page_stays_in_its_own_session(env, monkeypatch):
    from app.config import get_settings

    gate = asyncio.Event()
    calls = []

    async def delayed(genre, page):
        calls.append((genre, page))
        if page:
            return []
        if genre == "jazz":
            await gate.wait()
        return [tr(6000 if genre == "jazz" else 5000)]

    monkeypatch.setattr(wave, "genre_tracks", delayed)
    monkeypatch.setattr(get_settings(), "wave_wait_s", 0.02)
    c = env["client"]
    jazz = (await c.post("/api/wave/start", json={"seed": {"genre": "jazz"}})).json()
    rock = (await c.post("/api/wave/start", json={"seed": {"genre": "rock"}})).json()
    assert jazz["session_id"] != rock["session_id"] and jazz["pending"] and not jazz["tracks"]
    assert [t["ref"] for t in rock["tracks"]] == ["dz:5000"]
    jazz_url = f"/api/wave/{jazz['session_id']}/next"
    assert (await c.post(jazz_url, json={})).json()["pending"]
    gate.set()
    await wave.settle(jazz["session_id"])
    resumed = (await c.post(jazz_url, json={})).json()
    assert resumed["title"] == "Моя волна: Джаз" and [t["ref"] for t in resumed["tracks"]] == ["dz:6000"]
    await wave.settle(jazz["session_id"])
    await wave.settle(rock["session_id"])
    assert sorted(calls) == [("jazz", 0), ("jazz", 1), ("rock", 0), ("rock", 1)]


@pytest.mark.parametrize("source", ["empty", "unavailable", "error"])
async def test_genre_wave_empty_batches_stop_polling(env, monkeypatch, source):
    from app import listen

    pages = []
    stray = fake_sources(monkeypatch, [tr(9999)])

    async def genre_tracks(genre, page):
        pages.append(page)
        if source == "error":
            raise OSError("catalog unavailable")
        return [] if source == "empty" else [tr(5000 + page)]

    async def unavailable(uid, refs, *, timeout_s):
        return dict.fromkeys(refs, "unavailable")

    monkeypatch.setattr(wave, "genre_tracks", genre_tracks)
    monkeypatch.setattr(listen, "prepare_full", unavailable)
    c = env["client"]
    response = await c.post("/api/wave/start", json={"seed": {"genre": "pop"}})
    assert response.status_code == 200, response.text
    batch = response.json()
    sid = batch["session_id"]
    for _ in range(wave.REFILL_SEEDS + 2):
        assert not batch["tracks"]
        if not batch["pending"]:
            break
        await wave.settle(sid)
        batch = (await c.post(f"/api/wave/{sid}/next", json={})).json()
    assert not batch["pending"]
    await wave.reset()
    end = (await c.post(f"/api/wave/{sid}/next", json={})).json()
    assert not end["tracks"] and not end["pending"]
    attempts = wave.REFILL_SEEDS + 1
    assert pages == {"empty": [0], "error": [0] * attempts, "unavailable": list(range(attempts))}[source]
    assert stray == {"seed": [], "radio": []}


async def test_a_wave_hands_out_five_and_learns_from_what_was_played(env, monkeypatch) -> None:
    from app.db import session_scope
    from app.library.owned import quiet
    from app.models import DownloadItem, PlayEvent

    c, me = env["client"], env["admin"]
    await history(me)
    seen = fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)], radio=[tr(7000, "Из радио")])

    r = await c.post("/api/wave/start", json={})
    assert r.status_code == 200, r.text
    w = r.json()
    sid, tracks = w["session_id"], w["tracks"]
    assert w["title"] == "Моя волна" and len(tracks) == 5 and seen["seed"] == [None]
    assert len({t["artist"] for t in tracks}) == 5

    first = tracks[0]
    r = await c.post(f"/api/wave/{sid}/next", json={
        "played": [{**ev("start", first["ref"]), "play_trigger": "auto"}, {**ev("finish", first["ref"], 200), "play_trigger": "auto"}],
        "queued": [t["ref"] for t in tracks[1:]]})
    assert r.status_code == 200, r.text
    w2 = r.json()
    refs = [t["ref"] for t in w2["tracks"]]
    assert w2["recorded"]["accepted"] == 2 and len(refs) == 5
    assert first["ref"] not in refs  # played: never again
    assert seen["radio"] == [first["ref"]] and "dz:7000" in refs  # the radio of the finished track joined the pool
    assert next(t for t in w2["tracks"] if t["ref"] == "dz:7000")["generator"] == "session_radio"
    async with session_scope() as s:
        events = list((await s.execute(select(PlayEvent).where(PlayEvent.user_id == me))).scalars())
        dl = (await s.execute(select(DownloadItem).where(DownloadItem.status == "queued"))).scalar_one()
    assert {e.context for e in events if e.ref == first["ref"]} == {f"wave:{sid}"}
    assert {e.play_trigger for e in events if e.ref == first["ref"]} == {"auto"}
    # played to its end: downloaded quietly (not in «Загрузки»)
    assert dl.query_json["meta"]["track_ref"] == first["ref"] and dl.query_json["wave"] == {"session": sid}
    assert quiet(dl.query_json)


async def test_an_event_sent_through_plays_first_gets_the_wave_context(env, monkeypatch) -> None:
    from app.db import session_scope
    from app.models import PlayEvent

    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])
    w = (await c.post("/api/wave/start", json={})).json()
    e = {**ev("start", w["tracks"][0]["ref"]), "context": "other", "play_trigger": "manual"}
    assert (await c.post("/api/plays/events", json={"events": [e]})).status_code == 200

    r = await c.post(f"/api/wave/{w['session_id']}/next", json={"played": [e]})

    assert r.json()["recorded"]["duplicates"] == 1
    async with session_scope() as s:
        row = (await s.execute(select(PlayEvent).where(PlayEvent.event_id == e["event_id"]))).scalar_one()
    assert row.context == f"wave:{w['session_id']}"
    assert row.play_trigger == "manual"


async def test_the_answer_replaces_the_queue(env, monkeypatch) -> None:
    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    w = (await c.post("/api/wave/start", json={})).json()
    sid, refs = w["session_id"], [t["ref"] for t in w["tracks"]]

    # the client dropped its queue (nothing ahead): the same best tracks come again
    again = [t["ref"] for t in (await c.post(f"/api/wave/{sid}/next", json={})).json()["tracks"]]
    # it plays the first; two of the rest still queued come back, first
    played = (await c.post(f"/api/wave/{sid}/next", json={"played": [ev("start", refs[0])],
                                                        "queued": refs[3:]})).json()["tracks"]

    assert again == refs
    assert [t["ref"] for t in played][:2] == refs[3:] and refs[0] not in [t["ref"] for t in played]


async def test_dislikes_during_the_wave_keep_tracks_and_artists_out(env, monkeypatch) -> None:
    c = env["client"]
    await history(env["admin"])
    pool = [tr(5000 + i, f"Арт {i % 10}") for i in range(30)]
    fake_sources(monkeypatch, pool)
    w = (await c.post("/api/wave/start", json={})).json()
    sid, tracks = w["session_id"], w["tracks"]
    bad = tracks[1]

    # «Не нравится» the artist from the track menu, the track ahead through an event of the session
    assert (await c.post("/api/dislikes", json={"artist_ref": bad["artist_ref"], "artist": bad["artist"]})
            ).status_code == 200
    r = await c.post(f"/api/wave/{sid}/next", json={"played": [ev("dislike", tracks[2]["ref"])],
                                                     "queued": [t["ref"] for t in tracks]})

    got = r.json()["tracks"]
    assert got and all(t["artist"] != bad["artist"] for t in got)
    assert tracks[2]["ref"] not in [t["ref"] for t in got]


async def test_similar_browsing_is_seeded_read_only_and_uses_library_ids(env, monkeypatch) -> None:
    from app import listen
    from app.db import session_scope
    from app.mixes import sources
    from app.models import DownloadItem, PlayEvent, WaveItem, WaveSession
    from tests.test_mixes import add_track

    client, nd = env["client"], env["nd"]
    for n in (51, 52, 53):
        await add_track(n, deezer=n != 53)
    # A directly scanned Navidrome song has no import record of its own.
    nd.songs["external"] = {"id": "external", "artist": "Свой 51", "title": "Песня 51"}
    nd.songs["other"] = {"id": "other", "artist": "Другой", "title": "Другая"}
    calls = []

    def hit(n):
        return sources.Hit(artist=f"Свой {n}", title=f"Песня {n}", duration_s=200)

    async def radio(artist, title):
        calls.append((artist, title))
        return [hit(51), hit(52)] if title == "Песня 51" else []

    async def similar(artist, title, duration):
        calls.append((artist, title))
        return [hit(53), hit(52)] if title == "Песня 51" else []

    def forbidden(*args, **kwargs):
        pytest.fail("metadata browsing must not start a wave, prepare media or prefetch audio")

    monkeypatch.setattr(sources, "ytm_radio", radio)
    monkeypatch.setattr(sources, "yandex_similar", similar)
    monkeypatch.setattr(sources, "lastfm_configured", lambda: False)
    monkeypatch.setattr(wave, "start", forbidden)
    for name in ("prepare_full", "warm_light", "prefetch", "choose", "remember_scanned_song"):
        monkeypatch.setattr(listen, name, forbidden)

    r = await client.get("/api/wave/similar", params={"ref": "nd:external"})
    assert r.status_code == 200, r.text
    assert [(t["ref"], t["nd_song_id"]) for t in r.json()] == [("dz:52", "nd52"), ("nd:nd53", "nd53")]
    assert calls == [("Свой 51", "Песня 51")] * 2
    assert (await client.get("/api/wave/similar", params={"ref": "nd:other"})).json() == []
    assert calls[-2:] == [("Другой", "Другая")] * 2
    assert (await client.get("/api/wave/similar")).status_code == 422
    assert (await client.get("/api/wave/similar", params={"ref": "nd:missing"})).status_code == 404
    async with session_scope() as s:
        for model in (WaveSession, WaveItem, DownloadItem, PlayEvent):
            assert not (await s.scalars(select(model))).first()
    assert nd.writes == 0


async def test_similar_reports_failed_sources_separately_from_an_empty_answer(env, monkeypatch) -> None:
    from app.mixes import sources

    async def unavailable(*args):
        raise sources.SourceDown("offline")

    monkeypatch.setattr(sources, "ytm_radio", unavailable)
    monkeypatch.setattr(sources, "yandex_similar", unavailable)
    monkeypatch.setattr(sources, "lastfm_configured", lambda: False)
    r = await env["client"].get("/api/wave/similar", params={"ref": "dz:100"})
    assert r.status_code == 503, r.text


async def test_similar_menu_starts_a_real_wave_for_a_directly_scanned_song(env, hub_env, monkeypatch) -> None:
    from app import listen
    from app.db import session_scope
    from app.models import WaveSession

    path = hub_env / "library" / "Live" / "Selected.flac"
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(b"selected recording")
    nd = env["nd"]
    nd.songs["scan"] = {"id": "scan", "title": "Selected", "artist": "Live", "path": "/music/Live/Selected.flac"}
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])
    requested = []

    async def prepare(user_id, refs, *, timeout_s):
        requested.extend(refs)
        choice = await listen.choose("nd:scan", full_only=True)
        assert choice.kind == "library" and choice.path == path
        return {ref: "ready" for ref in refs}

    monkeypatch.setattr(listen, "prepare_full", prepare)
    r = await env["client"].post("/api/wave/start", json={"seed": {"ref": "nd:scan"},
                                                          "origin": "track_menu", "client": "desktop"})
    assert r.status_code == 200, r.text
    w = r.json()
    assert w["session_id"] and w["seed"]["ref"] == "nd:scan" and "nd:scan" in requested
    assert (w["tracks"][0]["ref"], w["tracks"][0]["nd_song_id"]) == ("nd:scan", "scan")
    async with session_scope() as s:
        session = await s.get(WaveSession, w["session_id"])
        assert (session.origin, session.client, session.seed_json["ref"]) == ("track_menu", "desktop", "nd:scan")


def test_similar_scanned_song_rejects_paths_outside_the_library(hub_env) -> None:
    from app import listen

    library = hub_env / "library"
    library.mkdir(parents=True, exist_ok=True)
    outside = hub_env / "private.mp3"
    outside.write_bytes(b"private")
    (library / "linked.mp3").symlink_to(outside)
    for path in ("../private.mp3", "/music/../private.mp3", "linked.mp3", str(outside)):
        listen.remember_scanned_song({"id": "bad", "title": "Bad", "artist": "Bad", "path": path})
        assert "nd:bad" not in listen._choices


async def test_a_wave_by_track_starts_with_it(env, monkeypatch) -> None:
    c = env["client"]
    seen = fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])

    r = await c.post("/api/wave/start", json={"seed": {"ref": "dz:100"}, "mode": "discover"})

    assert r.status_code == 200, r.text
    w = r.json()
    assert w["title"] == "Волна по треку «Группа крови»" and w["seed"]["ref"] == "dz:100"
    assert w["tracks"][0]["ref"] == "dz:100" and w["tracks"][0]["generator"] == "seed"
    assert seen["seed"] == ["dz:100"] and len(w["tracks"]) == 5  # no history needed


async def test_a_wave_by_search_file_keeps_the_file_and_continues_after_restart(env, monkeypatch) -> None:
    from app import listen
    from app.services import svc
    from tests.support import cand as file_candidate

    c = env["client"]
    file = file_candidate("serenade", "https://hitmoz.test/audio/serenade.mp3", title="Serenade").model_copy(
        update={"artist": "Travis Scott", "cover_url": "https://hitmoz.test/cover.jpg"})
    ref = "file:hitmoz:serenade"
    await listen.remember_files([file])
    # An unreleased song can have no catalog record. Its exact file still starts the wave.
    svc.deezer = None
    seen = fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])

    response = await c.post("/api/wave/start", json={"seed": {"ref": ref}})

    assert response.status_code == 200, response.text
    out = response.json()
    first = out["tracks"][0]
    assert out["seed"]["ref"] == ref and out["title"] == "Волна по треку «Serenade»"
    assert (first["ref"], first["source"], first["artist"], first["title"]) == (
        ref, "file", "Travis Scott", "Serenade")
    assert first["cover_url"] == file.cover_url and first["generator"] == "seed"
    assert seen["seed"] == [ref]
    await wave.reset()
    response = await c.post(f"/api/wave/{out['session_id']}/next", json={
        "played": [ev("start", ref)], "queued": [t["ref"] for t in out["tracks"][1:]]})
    assert response.status_code == 200, response.text
    assert response.json()["recorded"]["accepted"] == 1
    assert response.json()["tracks"] and all(t["ref"] != ref for t in response.json()["tracks"])


async def test_a_wave_rejects_an_unknown_search_file(env) -> None:
    response = await env["client"].post("/api/wave/start", json={"seed": {"ref": "file:hitmoz:unknown"}})
    assert response.status_code == 404, response.text
    assert "повторите поиск" in response.json()["detail"]


async def test_a_wave_by_a_navidrome_artist_takes_its_songs_and_its_deezer_artist(env, monkeypatch) -> None:
    from tests.test_mixes import add_track

    c, nd = env["client"], env["nd"]
    await add_track(100)  # nd100 is Deezer's dz:100
    nd.artists["ar1"] = {"id": "ar1", "name": "Кино", "album": [{"id": "al1"}, {"id": "al2"}]}
    nd.albums["al1"] = {"id": "al1", "song": [
        {"id": "nd100", "title": "Песня 100", "artist": "Кино", "artistId": "ar1"},
        {"id": "s2", "title": "Кукушка", "artist": "Кино", "artistId": "ar1", "duration": 400},
        {"id": "s3", "title": "Чужая", "artist": "Другой", "artistId": "ar9"}]}  # a compilation's other artist
    nd.albums["al2"] = {"id": "al2", "song": [
        {"id": "s4", "title": "Вместе", "artist": "Кино feat. Гость", "artistId": "ar7",
         "artists": [{"id": "ar1"}, {"id": "ar8"}]}]}
    from app.services import svc

    async def search(q, kinds=("artist", "album", "track"), limit=10):
        from app.catalog.models import SearchResults

        return SearchResults(artists=[svc.deezer.artist("2", "Кино-2"), svc.deezer.artist("1", "КИНО")])

    monkeypatch.setattr(svc.deezer, "search", search)
    got: list[dict[str, Any]] = []
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])
    fake = wave.generators
    monkeypatch.setattr(wave, "generators", lambda p, seed, artist, seeds: got.append(artist) or fake(
        p, seed, artist, seeds))

    r = await c.post("/api/wave/start", json={"seed": {"nd_artist_id": "ar1"}, "mode": "discover"})

    assert r.status_code == 200, r.text
    w = r.json()
    assert w["title"] == "Волна: Кино" and w["seed"] == {"artist_ref": "dz:1", "artist": "Кино", "nd_artist_id": "ar1"}
    assert got[0]["ref"] == "dz:1"  # the exact name among Deezer's artists
    assert {t.ref for t in got[0]["songs"]} == {"dz:100", "nd:s2", "nd:s4"}  # not the compilation's other artist
    st = wave._rt[w["session_id"]].state
    assert st.seed_artist == artist_key("Кино")
    assert (await c.post("/api/wave/start", json={"seed": {"nd_artist_id": "nope"}})).status_code == 404


async def test_artist_from_library_track_resolves_and_survives_restart(env, monkeypatch) -> None:
    c, nd = env["client"], env["nd"]
    nd.songs["song"] = {"id": "song", "artistId": "ar1"}
    nd.songs["noartist"] = {"id": "noartist"}
    nd.artists["ar1"] = {"id": "ar1", "name": "Кино", "album": []}
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])
    response = await c.post("/api/wave/start", json={"seed": {"nd_song_id": "song", "by_artist": True}})
    assert response.status_code == 200, response.text
    out = response.json()
    assert out["seed"]["nd_artist_id"] == "ar1"
    await wave.reset()
    next_response = await c.post(f"/api/wave/{out['session_id']}/next", json={})
    assert next_response.status_code == 200 and next_response.json()["seed"]["nd_artist_id"] == "ar1"
    for song in ("missing", "noartist"):
        assert (await c.post("/api/wave/start", json={"seed": {"nd_song_id": song, "by_artist": True}})).status_code == 404


async def test_a_session_outlives_a_restart_but_not_another_user(env, monkeypatch) -> None:
    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    w = (await c.post("/api/wave/start", json={})).json()
    sid, first = w["session_id"], w["tracks"][0]["ref"]
    await c.post(f"/api/wave/{sid}/next", json={"played": [ev("start", first)]})

    await wave.reset()  # the Hub restarted: the session loads from its row, the profile is made again
    r = await c.post(f"/api/wave/{sid}/next", json={})

    assert r.status_code == 200, r.text
    assert len(r.json()["tracks"]) == 5 and first not in [t["ref"] for t in r.json()["tracks"]]
    assert (await c.post("/api/wave/nope/next", json={})).status_code == 404
    from app.db import session_scope
    from app.models import User

    async with session_scope() as s:
        other = await s.get(User, await add_user("other"))
    for _ in range(2):  # from memory and from the row
        with pytest.raises(wave.WaveError):
            await wave.next_batch(other, sid, [], [])
        await wave.reset()


async def test_an_idle_session_is_over(env, monkeypatch) -> None:
    from app.db import session_scope
    from app.models import WaveSession

    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])
    sid = (await c.post("/api/wave/start", json={})).json()["session_id"]
    await wave.reset()
    async with session_scope() as s:
        (await s.get(WaveSession, sid)).updated_at = datetime.now(UTC).replace(tzinfo=None) - timedelta(days=2)

    assert (await c.post(f"/api/wave/{sid}/next", json={})).status_code == 404


async def test_settle_clears_finished_tasks_before_their_callbacks_run(monkeypatch):
    """A completed gather may return without yielding to scheduled discard callbacks."""
    import asyncio
    from types import SimpleNamespace

    class GuardedTasks(set):
        # Bound the old synchronous busy loop so this regression fails without hanging pytest.
        checks = 0

        def __bool__(self):
            self.checks += 1
            assert self.checks <= 2, "settle keeps revisiting completed tasks without yielding"
            return len(self) > 0

    task = asyncio.get_running_loop().create_future()
    task.set_result(None)
    tasks = GuardedTasks([task])
    task.add_done_callback(tasks.discard)
    monkeypatch.setitem(wave._rt, "finished-task-test", SimpleNamespace(tasks=tasks))

    await wave.settle("finished-task-test")

    assert len(tasks) == 0


async def test_v2_wave_refreshes_profile_pins_model_and_does_not_relearn_after_restart(env, monkeypatch):
    from app.config import get_settings
    from app.db import session_scope
    from app.models import WaveSession

    cfg = get_settings().cfg.mixes
    monkeypatch.setattr(cfg, "taste_model", "v2")
    c, me = env["client"], env["admin"]
    await history(me)
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    result = await c.post("/api/wave/start", json={})
    assert result.status_code == 200, result.text
    initial = result.json()
    sid, first = initial["session_id"], initial["tracks"][0]["ref"]
    outcome = ev("finish", first, 200)
    result = await c.post(f"/api/wave/{sid}/next", json={"played": [outcome]})
    assert result.status_code == 200, result.text
    await wave.settle(sid)
    async with session_scope() as s:
        saved = (await s.get(WaveSession, sid)).state_json
    assert saved["taste_model"] == "v2" and saved["positive_weights"] == {first: 2}
    old_profile = wave._rt[sid].profile
    # A separate menu action, not submitted through wave.next, must affect its old queued pool.
    bad = result.json()["tracks"][0]["ref"]
    assert (await c.post("/api/dislikes", json={"ref": bad})).status_code == 200
    changed = await c.post(f"/api/wave/{sid}/next", json={})
    assert changed.status_code == 200, changed.text
    assert bad not in [t["ref"] for t in changed.json()["tracks"]]
    assert wave._rt[sid].profile is not old_profile
    monkeypatch.setattr(cfg, "taste_model", "v1")
    await wave.reset()
    replay = await c.post(f"/api/wave/{sid}/next", json={"played": [outcome]})
    assert replay.status_code == 200, replay.text
    assert replay.json()["recorded"]["duplicates"] == 1
    await wave.settle(sid)
    async with session_scope() as s:
        restored = (await s.get(WaveSession, sid)).state_json
    assert restored["taste_model"] == "v2" and restored["positive_weights"] == saved["positive_weights"]


async def test_event_id_cannot_be_moved_between_wave_sessions(env, monkeypatch):
    from app.db import session_scope
    from app.models import PlayEvent

    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    first = (await c.post("/api/wave/start", json={})).json()
    second = (await c.post("/api/wave/start", json={})).json()
    e = ev("skip", first["tracks"][0]["ref"], 10)
    assert (await c.post(f"/api/wave/{first['session_id']}/next", json={"played": [e]})).status_code == 200
    assert (await c.post(f"/api/wave/{second['session_id']}/next", json={"played": [e]})).status_code == 200
    assert not wave._rt[second["session_id"]].state.skips
    async with session_scope() as s:
        row = (await s.execute(select(PlayEvent).where(PlayEvent.event_id == e["event_id"]))).scalar_one()
    assert row.context == f"wave:{first['session_id']}"


async def test_legacy_state_bootstraps_seen_journal_without_replaying_old_skip(env, monkeypatch):
    from app.db import session_scope
    from app.models import WaveSession

    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    first = (await c.post("/api/wave/start", json={})).json()
    sid = first["session_id"]
    e = ev("skip", first["tracks"][0]["ref"], 10)
    assert (await c.post(f"/api/wave/{sid}/next", json={"played": [e]})).status_code == 200
    await wave.settle(sid)
    before = dict(wave._rt[sid].state.skips)
    async with session_scope() as s:
        row = await s.get(WaveSession, sid)
        row.state_json = {k: v for k, v in row.state_json.items() if k not in ("seen", "version", "taste_model")}
    await wave.reset()
    again = await c.post(f"/api/wave/{sid}/next", json={"played": [e]})
    assert again.status_code == 200, again.text
    assert wave._rt[sid].state.skips == before and wave._rt[sid].state.taste_model == "v1"


# --- analytics (INSIGHTS.md 6.2–6.5): what is kept of a session, never read by the wave --------------------------


async def wave_row(sid: str):
    from app.db import session_scope
    from app.models import WaveSession

    async with session_scope() as s:
        return await s.get(WaveSession, sid)


async def wave_items(sid: str) -> list:
    from app.db import session_scope
    from app.models import WaveItem

    async with session_scope() as s:
        return list((await s.execute(select(WaveItem).where(WaveItem.session_id == sid)
                                     .order_by(WaveItem.position))).scalars())


async def test_a_start_keeps_where_and_by_what_client_it_was_started(env, monkeypatch) -> None:
    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])
    body = {"mode": "discover", "origin": "home_card", "client": "pwa-app", "restart_of": "0123456789abcdef"}

    r = await c.post("/api/wave/start", json=body)
    plain = await c.post("/api/wave/start", json={})

    assert r.status_code == 200 and plain.status_code == 200, r.text
    row = await wave_row(r.json()["session_id"])
    assert (row.origin, row.client, row.restart_of, row.taste_model) == ("home_card", "pwa-app",
                                                                         "0123456789abcdef", "v1")
    assert row.request_json == body and row.next_calls == 0 and row.cleared_at is None
    old = await wave_row(plain.json()["session_id"])
    assert (old.origin, old.client, old.restart_of, old.request_json) == (None, None, None, {})


@pytest.mark.parametrize("origin", ["home card", "Home_card", "1home", "a" * 33, ""],
                         ids=["space", "capitals", "digit_first", "too_long", "empty"])
async def test_a_bad_origin_is_refused(env, origin: str) -> None:
    r = await env["client"].post("/api/wave/start", json={"origin": origin})

    assert r.status_code == 422, r.text


async def test_an_old_session_is_cleared_to_a_summary_not_deleted(env, monkeypatch) -> None:
    from app.db import session_scope
    from app.models import WaveSession

    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    old = (await c.post("/api/wave/start", json={})).json()["session_id"]
    fresh = (await c.post("/api/wave/start", json={})).json()["session_id"]
    async with session_scope() as s:
        row = await s.get(WaveSession, old)
        row.updated_at = datetime.now(UTC).replace(tzinfo=None) - timedelta(days=8)
        row.state_json = {**row.state_json, "started": 3, "skips": {"a": 1}}

    assert (await c.post("/api/wave/start", json={})).status_code == 200  # a start clears the old ones

    cleared = await wave_row(old)
    assert cleared is not None and cleared.cleared_at is not None
    assert cleared.state_json["cleared"] is True and cleared.state_json["started"] == 3
    assert not {"pool", "out", "played", "seen", "signals"} & set(cleared.state_json)
    assert len(await wave_items(old)) == 5  # what it handed out stays
    assert "pool" in (await wave_row(fresh)).state_json and (await wave_row(fresh)).cleared_at is None
    # over, from memory as from the row; its summary still loads
    assert (await c.post(f"/api/wave/{old}/next", json={})).status_code == 404
    await wave.reset()
    assert (await c.post(f"/api/wave/{old}/next", json={})).status_code == 404
    assert wave.State.load(cleared.state_json).started == 3


async def test_handed_out_tracks_are_recorded_once_and_queue_sync_is_not_an_offer(env, monkeypatch) -> None:
    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])
    w = (await c.post("/api/wave/start", json={})).json()
    sid, first = w["session_id"], [t["ref"] for t in w["tracks"]]

    items = await wave_items(sid)
    assert [x.ref for x in items] == first and [x.position for x in items] == [0, 1, 2, 3, 4]
    assert all(x.handed_count == 1 and x.generator == "ytm_radio" and x.value is not None and x.user_id == env["admin"]
               for x in items)
    assert all(x.title == f"Песня {x.ref[3:]}" and x.key == x.ref and x.gens == {"ytm_radio": int(x.ref[3:]) - 5000}
               for x in items)

    r = await c.post(f"/api/wave/{sid}/next", json={"played": [ev("skip", first[0], 5)], "queued": first[1:]})
    assert r.status_code == 200, r.text
    second = [t["ref"] for t in r.json()["tracks"]]

    items = {x.ref: x for x in await wave_items(sid)}
    again = set(second) & set(first)
    assert again and all(items[ref].handed_count == 1 for ref in again)
    assert items[first[0]].handed_count == 1  # played: not handed out again
    assert sorted(items[ref].position for ref in set(second) - set(first)) == list(range(5, 5 + len(set(second) - set(first))))
    assert (await wave_row(sid)).next_calls == 1


async def test_a_failing_analytics_write_does_not_break_the_wave(env, monkeypatch) -> None:
    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(30)])

    async def broken(*args, **kwargs):
        raise RuntimeError("disk full")

    monkeypatch.setattr(wave, "save_items", broken)
    r = await c.post("/api/wave/start", json={})

    assert r.status_code == 200, r.text
    sid = r.json()["session_id"]
    assert len(r.json()["tracks"]) == 5 and len((await wave_row(sid)).state_json["out"]) == 5
    assert await wave_items(sid) == []
    nxt = await c.post(f"/api/wave/{sid}/next", json={})
    assert nxt.status_code == 200 and len(nxt.json()["tracks"]) == 5, nxt.text


async def test_launch_fields_of_the_wave_events_are_stored(env, monkeypatch) -> None:
    from app.db import session_scope
    from app.models import PlayEvent

    c = env["client"]
    await history(env["admin"])
    fake_sources(monkeypatch, [tr(5000 + i) for i in range(10)])
    w = (await c.post("/api/wave/start", json={})).json()
    sid = w["session_id"]
    e = {**ev("start", w["tracks"][0]["ref"]), "launch_id": f"wave:{sid}", "launch_origin": "wave"}

    r = await c.post(f"/api/wave/{sid}/next", json={"played": [e, {**ev("start", w["tracks"][1]["ref"]),
                                                                    "launch_origin": "Bad origin"}]})

    assert r.status_code == 200 and r.json()["recorded"]["accepted"] == 1, r.text
    async with session_scope() as s:
        row = (await s.execute(select(PlayEvent).where(PlayEvent.event_id == e["event_id"]))).scalar_one()
    assert (row.context, row.launch_id, row.launch_origin) == (f"wave:{sid}", f"wave:{sid}", "wave")
