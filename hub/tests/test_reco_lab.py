"""Observed handouts, real later outcomes and opt-in lifetime."""
from datetime import timedelta

import pytest

from app.catalog.models import CatalogTrack
from app.db import session_scope
from app.mixes import reco_lab, reco_metrics
from app.mixes.build import Cand
from app.models import ListenerOption
from app.recommendations import Decision
from tests.test_discovery_adoption import event
from tests.test_insights import NOW, add, attempt, hub, mix_item, mix_row  # noqa: F401

DAY = timedelta(days=1)
AT = NOW - 19 * DAY
URL = "/api/recommendations/lab"


def offer(ref, *, channel="mix:1", artist="Artist", direction="A", **kw):
    return Decision(kw.get("user_id", 1), channel, ref, kw.get("nd"), kw.get("at", NOW - 80 * DAY),
                    kw.get("source", "ytm_radio"), False, "v2", {"track": {"artist": artist}, "score_parts": {
                        "direction": direction, "generator_contributions": {"ytm_radio": 3., "lastfm_similar": 1.}}})


def summary(rows, decisions, metadata=None):
    return reco_metrics.summarize(1, rows, decisions, now=NOW, metadata=metadata or {}, playlists={"auto"},
                                  shadow=reco_lab._FollowUp(None, NOW, 0))


def test_confirmed_attempts_fractional_credit_and_distinct_returns():
    decisions = [offer("dz:1", nd="lib"), offer("dz:1", channel="wave:w", nd="lib"),
                 offer("dz:2"), offer("dz:3", at=AT + DAY), offer("dz:4", user_id=2), offer("dz:5", source="seed")]
    rows = [event("dz:1", at=AT), event("dz:1", at=AT + DAY, context="wave:w"),
            event(None, at=AT + 2 * DAY, nd_song_id="lib", context="album", play_trigger="manual"),
            event("dz:1", at=AT + 3 * DAY, context="playlist:auto", play_trigger="manual"),
            event("dz:2", at=AT), event("dz:2", at=AT + DAY, context="library", play_trigger="auto"),
            event("dz:2", at=AT + 2 * DAY, context="search", play_trigger="repeat"),
            event("dz:2", at=AT + 3 * DAY, context="liked"),
            event("dz:2", at=AT + 4 * DAY, context="artist", play_trigger="manual", launch_origin="wave_page"),
            event("dz:2", at=AT + 15 * DAY, context="album", play_trigger="manual"),
            event("dz:2", at=AT + DAY, kind="like"), event("dz:3", at=AT), event("dz:4", at=AT),
            event("dz:5", at=AT), event("dz:2", at=AT, user_id=2), event("dz:2", at=AT, client="app-debug")]
    body = summary(rows, decisions)
    current = body["current"]
    assert (current["plays"], current["completed"], current["mature"], current["returned"]) == (3, 3, 2, 1)
    assert (current["discoveries"], current["liked"], current["adopted"], current["repeats"]) == (2, 1, 1, 2)
    assert [(r["manual"], r["last"]) for r in body["revisited"]] == [(1, (AT + 2 * DAY).date())]
    assert body["unknown_returns"] == 1 and body["unverified"] == 2
    assert [s["current"]["returned"] for s in body["sources"]] == [.75, .25]
    assert sum(s["current"]["plays"] for s in body["sources"]) == 3
    assert [(s["title"], s["current"]["returned"]) for s in body["algorithms"]] == [
        ("Микс дня · v2", 1), ("Моя волна · v2", 0)]


def test_adjacent_windows_coverage_and_incomplete_follow_up():
    decisions = [offer(str(i), direction="X" if i < 4 else "Y") for i in range(6)]
    rows = [event("0", at=NOW - 42 * DAY), event("1", at=NOW - 28 * DAY), event("2", at=NOW - 14 * DAY),
            event("3", at=NOW - DAY), event("4", at=NOW, kind="skip", listened_ms=3000),
            event("5", at=NOW, kind="error", playback_id="bad"), event("5", at=NOW, playback_id="bad"),
            event("0", at=NOW - 28 * DAY, kind="like"), event("2", at=NOW - DAY, kind="like"),
            event("2", at=NOW, kind="unlike"), event("3", at=NOW, kind="like")]
    body = summary(rows, decisions, {"2": ("artist", "Pop"), "3": ("artist", "pop")})
    current, previous = body["current"], body["previous"]
    assert (current["plays"], current["early"], previous["plays"]) == (3, 1, 2)
    assert current["genres"] == {"known": 2, "distinct": 1, "diversity": 0.}
    assert current["directions"]["diversity"] == pytest.approx(2 / 3)
    assert previous["genres"]["diversity"] is None
    assert (current["mature"], current["liked"], previous["mature"], previous["liked"], body["pending"]) == (2, 0, 1, 1, 1)


def candidate(i, base, audio):
    track = CatalogTrack(ref=f"dz:{i}", source="dz", id=str(i), title="Private title", artist="Private artist")
    return Cand(track=track, score=base, sim=audio, parts={"sound": audio, "like_sound": 0.})


async def test_comparison_uses_frozen_values_only_on_verified_outcomes_and_erases_on_opt_out(hub, monkeypatch):  # noqa: F811
    clock = [AT]
    monkeypatch.setattr(reco_lab, "utcnow", lambda: clock[0])
    client, uid = hub["user"], hub["ids"]["anna"]
    await add(mix_row(uid, 1, AT - DAY))
    await add(*(mix_item(1, i, ref=f"dz:{i}") for i in range(6)))
    pool = [candidate(0, 1., 1.), candidate(1, .8, 0.), *[candidate(i, .6, 0.) for i in range(2, 6)]]
    reco_lab.observe(uid, pool, pool[:2], "mix:1")
    await reco_lab.settle()
    async with session_scope() as session:
        assert await session.get(ListenerOption, (uid, "reco-lab")) is None
    assert (await client.put(URL, json={"enabled": True, "user_id": uid})).status_code == 422
    assert (await client.put(URL, json={"enabled": "true"})).status_code == 422
    assert (await client.put(URL, json={"enabled": True})).json() == {"enabled": True}
    reco_lab.observe(uid, pool, pool[:2], "mix:1")
    pool[0].parts["sound"] = 0.
    pool[0].score = .1
    pool.clear()
    await reco_lab.settle()
    await client.put(URL, json={"enabled": True})  # Idempotent retry must not reset the experiment.
    async with session_scope() as session:
        option = await session.get(ListenerOption, (uid, "reco-lab"))
        assert all(token not in str(option.value) for token in ("dz:", "mix:1", "Private"))
    clock[0] = NOW
    await add(attempt(uid, AT - timedelta(hours=1), ref="dz:0", end="skip", heard_ms=1000, context="mix:1"),
              attempt(uid, AT + DAY, ref="dz:0", context="mix:1"),
              attempt(uid, AT + 2 * DAY, ref="dz:1", end="skip", heard_ms=1000, context="mix:1"),
              attempt(uid, AT + 3 * DAY, ref="dz:0", context="mix:1"),
              attempt(uid, AT + DAY, ref="dz:2", context="mix:1"))
    response = await client.get(URL)
    assert response.headers["cache-control"] == "no-store"
    data = response.json()["shadow"]
    assert (data["batches"], data["played"], data["labels"], data["completed"]) == (1, 2, 2, 1)
    assert [row["auc"] for row in data["variants"]] == [1., 0., 1.]
    assert data["variants"][1]["changes"] == 1
    assert all(token not in response.text for token in ("user_id", "mix:1", "dz:", "Private"))
    other = (await hub["admin"].get(URL, params={"user_id": uid})).json()
    assert not other["shadow"]["enabled"] and not other["current"]["plays"]
    await client.put(URL, json={"enabled": False})
    async with session_scope() as session:
        assert await session.get(ListenerOption, (uid, "reco-lab")) is None
    client.cookies.clear()
    assert (await client.put(URL, json={"enabled": True})).status_code == 401
    assert (await client.get(URL)).status_code == 401
