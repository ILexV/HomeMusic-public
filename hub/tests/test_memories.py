"""A listening archive is not an offer log, a list of likes or a copy of all playback checkpoints."""
from datetime import date, datetime, timedelta

import pytest
from sqlalchemy import update

from app import memories
from app.api import medialib
from app.api import memories as api
from app.config import get_settings
from app.db import session_scope
from app.models import Dislike, Track
from tests.test_insights import NOW, add, attempt, hub, pe  # noqa: F401

URL = "/api/memories"


@pytest.fixture(autouse=True)
def clock(monkeypatch):
    monkeypatch.setattr(api, "utcnow", lambda: NOW)


async def test_anniversary_winter_and_timeline_count_hearings_not_starts(hub):  # noqa: F811
    uid = hub["ids"]["anna"]
    # Europe/Moscow midnight. Only the checkpoint that first crossed the threshold counts.
    midnight = datetime(2025, 3, 14, 21)
    before = attempt(uid, midnight - timedelta(seconds=41), "dz:100", "ndK")
    await add(before, attempt(uid, midnight - timedelta(seconds=20), "dz:200", "ndM"),
              pe(uid, "finish", midnight, nd="ndM", client="navidrome", superseded_scrobble=True),
              pe(uid, "finish", midnight, nd="ndK", client="qa"),
              pe(uid, "finish", midnight, nd="ndK", client="app-debug"),
              pe(hub["ids"]["boris"], "finish", midnight, nd="ndK"),
              attempt(uid, midnight, nd="ndK", heard_ms=500, position=200, end="skip"),
              pe(uid, "like", midnight, nd="ndK"),
              pe(uid, "finish", datetime(2025, 11, 30, 21), "dz:100"),
              pe(uid, "finish", datetime(2026, 2, 28, 20, 59), nd="ndK", client="navidrome"),
              pe(uid, "finish", datetime(2026, 2, 28, 21), nd="ndM"),
              pe(uid, "finish", NOW + timedelta(minutes=1), nd="ndM"))
    response = await hub["user"].get(URL, params={"user_id": hub["ids"]["boris"]})
    assert "no-store" in response.headers["cache-control"]
    data = response.json()
    assert data["first"] == "2025-03-14" and data["heard"] == 5
    assert [(r["nd_song_id"], r["count"]) for r in data["day"]["items"]] == [("ndM", 1)]
    winter = data["winter"]
    assert (winter["start"], winter["end"]) == ("2025-12-01", "2026-02-28")
    assert [(r["title"], r["count"]) for r in winter["items"]] == [("Группа крови", 2)]
    assert [(m["start"], m["heard"]) for m in data["months"]] == [
        ("2026-03-01", 1), ("2026-02-01", 1), ("2025-12-01", 1), ("2025-03-01", 2)]


async def test_leap_day_does_not_invent_an_anniversary_or_use_current_winter(hub, monkeypatch):  # noqa: F811
    monkeypatch.setattr(api, "utcnow", lambda: datetime(2028, 2, 29, 12))
    await add(pe(hub["ids"]["anna"], "finish", datetime(2027, 2, 28, 12), nd="ndM"))
    body = (await hub["user"].get(URL)).json()
    assert body["day"]["start"] is None and not body["day"]["items"]
    assert body["winter"]["end"] == "2027-02-28"
    assert body["winter"]["items"][0]["nd_song_id"] == "ndM"


async def test_genre_keeps_earliest_unavailable_song_and_forgotten_excludes_recent_alias(hub):  # noqa: F811
    uid = hub["ids"]["anna"]
    old = NOW - timedelta(days=200)
    async with session_scope() as s:
        await s.execute(update(Track).where(Track.nd_song_id == "ndK").values(genre="Рок"))
        s.add(Dislike(user_id=uid, nd_song_id="ndK", source="app"))
    await add(*(pe(uid, "finish", old + timedelta(days=i), nd="ndK") for i in range(5)),
              *(pe(uid, "finish", old + timedelta(days=i), nd="ndM") for i in range(5)),
              pe(uid, "finish", NOW, ref="dz:200"),
              pe(uid, "finish", old - timedelta(days=1), ref="dz:9",
                 track_metadata={"genre": "РОК", "title": "У истоков", "artist_credit": "Первый"}),
              pe(hub["ids"]["boris"], "finish", old - timedelta(days=5), ref="dz:9",
                 track_metadata={"genre": "Личное", "title": "Чужой"}))
    body = (await hub["user"].get(URL)).json()
    assert [(x["artist"], x["count"], x["blocked"]) for x in body["artists"]["items"]] == [("Кино", 5, True)]
    assert [(x["label"], x["title"], x["nd_song_id"]) for x in body["genres"]["items"]] == [("РОК", "У истоков", "")]
    assert body["artists"]["playable"] == body["genres"]["playable"] == 0


async def test_range_observes_dst_and_does_not_recount_an_attempt_resumed_days_later(hub, monkeypatch):  # noqa: F811
    monkeypatch.setattr(get_settings(), "timezone", "Europe/Berlin")
    uid = hub["ids"]["anna"]
    rows = attempt(uid, datetime(2025, 3, 28, 12), nd="ndK")
    rows[-1].ts = datetime(2025, 3, 30, 8)
    await add(rows, pe(uid, "finish", datetime(2025, 3, 29, 23), nd="ndM"),
              pe(uid, "finish", datetime(2025, 3, 30, 21, 59), nd="ndM"),
              pe(uid, "finish", datetime(2025, 3, 30, 22), nd="ndK"))
    body = (await hub["user"].post(URL + "/range", json={"start": "2025-03-30", "end": "2025-03-30"})).json()
    assert [(x["nd_song_id"], x["count"]) for x in body["items"]] == [("ndM", 2)]


async def test_old_period_still_available_after_overview_cutoff(hub, monkeypatch):  # noqa: F811
    uid = hub["ids"]["anna"]
    monkeypatch.setattr(memories, "EVENT_LIMIT", 2)
    await add(*(pe(uid, "finish", NOW - timedelta(days=d), nd="ndK") for d in [0, 1, 2, 800]))
    data = (await hub["user"].get(URL)).json()
    assert data["since"] == "2026-03-14" and data["heard"] == 2
    day = (NOW - timedelta(days=800)).date().isoformat()
    data = (await hub["user"].post(URL + "/range", json={"start": day, "end": day})).json()
    assert data["items"][0]["date"] == day
    assert (await hub["user"].post(URL + "/range", json={"start": day, "end": str(NOW.date())})).status_code == 422


async def test_named_periods_private_even_when_empty_and_date_limits_validated(hub):  # noqa: F811
    user, other = hub["user"], hub["admin"]
    body = {"name": "  На даче  ", "start": "2024-02-29", "end": "2024-03-01"}
    path = URL + "/periods"
    period = (await user.post(path, json=body)).json()["periods"][0]
    assert period["name"] == "На даче"
    assert (await user.get(URL)).json()["periods"] == [period]
    assert not (await other.get(URL)).json()["periods"]
    assert (await other.delete(f"{path}/{period['id']}")).status_code == 404
    assert (await user.post(path, json={**body, "name": "НА ДАЧЕ"})).status_code == 409
    for fields in [{"name": " "}, {"start": "2025-02-29"}, {"end": "2023-12-31"},
                   {"end": date(2030, 1, 1).isoformat()}, {"user_id": 2}]:
        assert (await user.post(path, json={**body, **fields})).status_code in {400, 422}
    assert (await user.delete(f"{path}/{period['id']}")).json() == {"periods": []}
    user.cookies.clear()
    assert (await user.get(URL)).status_code == 401
    assert (await user.post(path, json=body)).status_code == 401


async def test_playlist_preserves_order_as_user_and_does_not_export_missing_or_duplicate_files(hub, monkeypatch):  # noqa: F811
    saved = []

    class Library:
        def __init__(self, user):
            self.owner = user.nd_username

        async def create_playlist(self, name, ids):
            saved.append((self.owner, name, ids))
            return {"id": "p1", "songCount": len(ids)}

        async def aclose(self):
            pass

    monkeypatch.setattr(medialib, "user_navidrome", Library)
    for songs in [["ndK", "ndK"], ["gone"], ["ndM", "ndK"]]:
        response = await hub["user"].post(URL + "/playlist", json={"name": "Зима", "song_ids": songs})
        assert response.status_code == (200 if songs == ["ndM", "ndK"] else 409)
    assert saved == [("anna", "Зима", ["ndM", "ndK"])]
