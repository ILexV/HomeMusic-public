"""The desktop listener's own history, including days on both sides of local midnight."""
from datetime import datetime, timedelta

import pytest

from app.api import statistics
from tests.test_insights import NOW, add, attempt, hub, listeners, pe, wave_item  # noqa: F401
from tests.test_insights_map import embedder_up  # noqa: F401


@pytest.fixture(autouse=True)
def clock(monkeypatch):
    monkeypatch.setattr(statistics, "utcnow", lambda: NOW)


async def test_current_week_spans_year_and_only_measured_time_counts(hub, monkeypatch):  # noqa: F811
    # Moscow 01:00 on 1 January. The week started on 29 December.
    midnight = datetime(2025, 12, 31, 21)
    monkeypatch.setattr(statistics, "utcnow", lambda: midnight + timedelta(hours=1))
    uid = hub["ids"]["anna"]
    await add(attempt(uid, midnight - timedelta(hours=1), "dz:100", "ndK"),
              attempt(uid, midnight - timedelta(seconds=15), "dz:200", "ndM"),
              pe(uid, "finish", midnight + timedelta(minutes=2), nd="ndK", client="navidrome"),
              attempt(uid, midnight + timedelta(minutes=4), "dz:100", client="qa"),
              attempt(hub["ids"]["boris"], midnight + timedelta(minutes=6), "dz:100", "ndK"))
    response = await hub["user"].get("/api/statistics", params={"period": "year", "user_id": hub["ids"]["boris"]})
    assert response.headers["cache-control"] == "no-store"
    body = response.json()
    assert body["current_ms"] == {"today": 40_000, "week": 80_000, "month": 40_000, "year": 40_000}
    assert body["by_day"] == [{"date": "2026-01-01", "heard": 2, "listened_ms": 40_000}]
    assert body["first_weekday"] == 3
    assert body["new_artists"] == 1 and body["new"][0]["artist"] == "Би-2"
    assert {x["artist"]: (x["before"], x["after"]) for x in body["changes"]} == {"Би-2": (0, .5), "Кино": (1, .5)}


async def test_empty_leap_month_and_invalid_ranges(hub):  # noqa: F811
    client = hub["user"]
    body = (await client.get("/api/statistics?period=month&offset=25")).json()
    assert body["by_day"][0]["date"] == "2024-02-01"
    assert body["by_day"][-1] == {"date": "2024-02-29", "heard": 0, "listened_ms": 0}
    assert not body["has_earlier"] and not body["changes"]
    for bad in ("offset=-1", "period=forever", "offset=99999"):
        assert (await client.get(f"/api/statistics?{bad}")).status_code == 422
    client.cookies.clear()
    for path in ("/api/statistics", "/api/statistics/map"):
        assert (await client.get(path)).status_code == 401


async def test_recommendations_need_like_or_two_deliberate_returns_and_skips_include_unheard(hub):  # noqa: F811
    await listeners(hub["ids"])
    uid = hub["ids"]["anna"]
    # The mix's like belongs to a track first heard in the wave. Only the manual album plays count as returns.
    for hours, trigger in ((8, "manual"), (7, "auto"), (6, "manual")):
        await add(attempt(uid, NOW - timedelta(hours=hours), nd="ndM", context="album", play_trigger=trigger))
    await add(attempt(uid, NOW - timedelta(hours=4), "dz:300", end="skip", heard_ms=5000, context="album"),
              attempt(uid, NOW - timedelta(hours=3), "dz:200", "ndM", end="skip", heard_ms=45_000, context="album"))
    body = (await hub["user"].get("/api/statistics")).json()
    assert body["skipped"][0] == {"artist": "Ария", "title": "Беспечный ангел", "count": 2}
    assert body["skipped"][1]["artist"] == "Би-2"
    assert body["unique_tracks"] == 2
    assert body["adopted_count"] == 2
    assert {(r["artist"], r["source"], r["reason"]) for r in body["adopted"]} == {
        ("Кино", "wave", "like"), ("Би-2", "wave", "returns")}


async def test_same_catalog_id_does_not_reveal_other_accounts_event_metadata(hub):  # noqa: F811
    uid, other = hub["ids"]["anna"], hub["ids"]["boris"]
    await add(attempt(uid, NOW - timedelta(hours=3), "dz:900"),
              attempt(other, NOW - timedelta(hours=2), "dz:900", track_metadata={"artist": "Личные", "title": "Записи"}))
    response = await hub["user"].get("/api/statistics")
    assert response.json()["top_tracks"] == [{"artist": "", "title": "Неизвестный трек", "count": 1}]
    assert response.json()["new_artists"] == 0


async def test_sound_map_projects_own_profile_without_unheard_wave_layer(hub, embedder_up):  # noqa: F811
    await listeners(hub["ids"])
    await add(wave_item(hub["ids"]["anna"], "w1", 3, ref="dz:missing", artist="Нет", title="Не слушали"))
    response = await hub["user"].get("/api/statistics/map", params={"user_id": hub["ids"]["boris"]})
    assert response.headers["cache-control"] == "no-store"
    data = response.json()
    assert data["available"] and data["missing"] == 0
    points = {p["artist"]: p for p in data["points"]}
    assert points["Кино"]["liked"] and points["Кино"]["facet_id"] == "fa"
    assert points["Би-2"]["facet_id"] == "fb"
    assert points["Кино"]["fy"] > 0 > points["Би-2"]["fy"]
    assert "layers" not in points["Кино"] and "wave_id" not in data


async def test_unconfigured_sound_analysis_is_not_an_empty_projection(hub):  # noqa: F811
    data = (await hub["user"].get("/api/statistics/map")).json()
    assert not data["available"] and data["reason"] == "embedder_off"
