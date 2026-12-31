"""Home must use this listener's actual listens, not checkpoints or another user's likes."""
from datetime import datetime, timedelta

from app.api import personal_home
from app.api.schemas import SimilarityOut, SimilarTrackOut
from app.db import session_scope
from app.models import Dislike, PlayEvent
from tests.test_mixes import add_event, add_track, add_user, env, new_track  # noqa: F401

NOW = datetime(2026, 10, 15, 12)


async def test_repeat_counts_attempts_and_forgotten_respects_recent_aliases_and_reversals(env, monkeypatch):  # noqa: F811
    monkeypatch.setattr(personal_home, "utcnow", lambda: NOW)
    user = env["admin"]
    other = await add_user("second")
    old = NOW - timedelta(weeks=8)
    for i in range(1, 7):
        await add_track(i)
        await add_event(user, "like", ref=f"dz:{i}", at=old)
    await add_event(user, "unlike", ref="dz:2", at=NOW)
    await add_event(user, "finish", nd="nd3", at=NOW - timedelta(hours=1))
    await add_event(user, "finish", nd="nd4", at=NOW - timedelta(weeks=5))
    await add_event(other, "finish", nd="nd4", at=NOW)
    await add_event(other, "finish", nd="nd3", at=NOW)
    async with session_scope() as s:
        s.add(Dislike(user_id=user, nd_song_id="nd6", source="app", created_at=NOW))
        for index, (song, playback, ms) in enumerate([
                (1, "first", 30000), (1, "first", 60000), (1, "second", 31000),
                (5, "skipped", 1000), (5, "skipped", 1100)]):
            s.add(PlayEvent(user_id=user, event_id=f"progress-{index}", playback_id=playback,
                            ts=NOW - timedelta(minutes=10-index), kind="progress", device_id="laptop",
                            nd_song_id=f"nd{song}" if playback != "second" else None,
                            ref="dz:1" if playback == "second" else None,
                            duration_s=200, listened_ms=ms, position_s=180, client="desktop"))
    response = await env["client"].get("/api/personal-home")
    assert response.status_code == 200, response.text
    assert "no-store" in response.headers["cache-control"]
    shelves = response.json()
    assert [(x["nd_song_id"], x["listens"]) for x in shelves["repeat"]] == [("nd1", 2)]
    assert {x["nd_song_id"] for x in shelves["forgotten"]} == {"nd4", "nd5"}


async def test_discoveries_rotate_weekly_without_duplicate_familiar_or_cross_account_artists(env, monkeypatch):  # noqa: F811
    moment = NOW
    monkeypatch.setattr(personal_home, "utcnow", lambda: moment)
    for n in (1, 3):
        await add_track(n)
    await add_event(env["admin"], "finish", ref="dz:1", at=NOW - timedelta(days=800))
    await add_event(await add_user("second"), "finish", nd="nd3", at=NOW)
    async with session_scope() as s:
        s.add(PlayEvent(user_id=env["admin"], event_id="heard", ref="dz:200", ts=NOW, kind="finish",
                        track_metadata={"artists": [{"name": "Свой 2"}]}, client="desktop"))

    async def similar(*, mode, user):
        assert mode == "exact" and user.id == env["admin"]
        return [SimilarTrackOut(**new_track(n).model_dump(exclude={"artist", "artists"}),
                                artist=f"Свой {a}", artists=[f"Свой {a}"], inspiration="Песня", explanation=[],
                                similarity=SimilarityOut(sound=.75, sources=[], familiar=False, liked=False))
                for n, a in enumerate([1, 2, 3, 3, 4, 5], 10)]

    monkeypatch.setattr(personal_home, "from_likes", similar)

    async def listing():
        response = await env["client"].get("/api/personal-home/discoveries")
        assert response.status_code == 200, response.text
        return [x["artist"] for x in response.json()]

    first = await listing()
    assert sorted(first) == ["Свой 3", "Свой 4", "Свой 5"]
    moment += timedelta(hours=2)
    assert await listing() == first
    moment += timedelta(weeks=1)
    assert await listing() == first[1:] + first[:1]
