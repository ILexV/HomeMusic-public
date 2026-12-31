"""Library recording identity, account isolation and geometry in the listener's galaxy."""
import json
from datetime import timedelta

import httpx
import pytest
from fastapi import FastAPI

from app.api.galaxy import router
from app.config import get_settings
from app.mixes import galaxy
from app.models import Dislike
from app.recommendation_models import RecommendationPause
from app.recording_models import RecordingPreference
from tests.test_insights import NOW, add, hub, pe  # noqa: F401
from tests.test_journey import song

URL = "/api/galaxy"
BASE = "http://audio.test"
SPACE = {"model": "muq", "dim": 2, "space_id": "snapshot", "missing": [],
         "diagnostics": {"available": 10, "invalid": [], "zero_residual": []}}


@pytest.fixture
async def sky(hub, monkeypatch, respx_mock):  # noqa: F811
    monkeypatch.setattr(get_settings(), "embedder_url", BASE)
    monkeypatch.setattr(galaxy, "utcnow", lambda: NOW)
    profile = respx_mock.post(BASE + "/v2/profile").respond(json={**SPACE, "facets": [], "negatives": []})
    vectors = respx_mock.post(BASE + "/v2/vectors").respond(json={**SPACE, "vectors": {"nd:ndK": [1., 0.]}})
    xy = {"nd:ndK": [.4, .2], "nd:ndM": [.38, .21], "nd:weak": [.4, .2], "nd:old": [.41, .19]}

    def project(request):
        data = json.loads(request.content)
        keys = [k for k in data["keys"] if k in xy]
        anchors = [v["id"] for v in data["facets"]]
        return httpx.Response(200, json={
            **SPACE, "basis": "global", "explained": [.35, .21], "points": {k: xy[k] for k in keys},
            "facets": {k: xy[k] for k in anchors},
            "facet_cos": {k: [1 if k == a else .1 if k == "nd:weak" else .92 for a in anchors] for k in keys},
            "missing": [k for k in data["keys"] if k not in xy]})

    projection = respx_mock.post(BASE + "/v2/project").mock(side_effect=project)
    app = FastAPI()
    app.include_router(router)
    async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url="http://hub.test",
                                 cookies=hub["user"].cookies) as client:
        yield client, hub, profile, vectors, projection, xy


async def test_only_exact_analyzed_songs_and_personal_unheard_neighbors(sky):
    client, accounts, _, vectors, projection, _ = sky
    me, other = accounts["ids"]["anna"], accounts["ids"]["admin"]
    await add(song("weak"), song("old"), song("bad"), song("other-version"), song("unknown"),
              pe(me, "like", NOW, ref="dz:100"), pe(other, "finish", NOW, nd="ndM"),
              pe(me, "finish", NOW - timedelta(days=1600), nd="old"),
              Dislike(user_id=me, nd_song_id="bad", source="app", created_at=NOW),
              RecordingPreference(user_id=me, ref="nd:other-version", candidate_json={}))
    response = await client.get(URL, params={"user_id": other})
    assert response.status_code == 200, response.text
    assert response.headers["cache-control"] == "no-store"
    body = response.json()
    stars = {s["nd_song_id"]: s for s in body["stars"]}
    assert stars.keys() == {"ndK", "ndM", "weak", "old"}
    assert stars["ndK"]["liked"] and stars["ndM"]["near"] == "ndK" and stars["ndM"]["cosine"] == .92
    assert (stars["ndM"]["x"], stars["ndM"]["y"]) == (.38, .21)
    # Coincidence in 2D is not acoustic evidence. An old play is not a discovery either.
    assert stars["weak"]["near"] is stars["old"]["near"] is None
    assert body["missing"] == 1 and body["explained"] == pytest.approx(.56)
    sent = json.loads(projection.calls.last.request.content)
    assert set(sent["keys"]) == {"nd:ndK", "nd:ndM", "nd:weak", "nd:old", "nd:unknown"}
    assert sent["facets"] == [{"id": "nd:ndK", "center": [1., 0.]}]
    assert "library/" not in response.text and "space_id" not in response.text
    client.cookies = accounts["admin"].cookies
    body = (await client.get(URL)).json()
    assert all(not row["liked"] and row["near"] is None for row in body["stars"])
    assert vectors.call_count == 1 and not json.loads(projection.calls.last.request.content)["facets"]


async def test_incomplete_or_expired_spaces_never_produce_fake_stars(sky):
    client, _, profile, _, projection, xy = sky
    xy.clear()
    response = await client.get(URL)
    assert response.status_code == 422 and "аудиоанализом" in response.json()["detail"]
    xy["nd:ndK"] = [.4, .2]
    assert (await client.get(URL)).json()["missing"] == 1
    xy["nd:ndK"] = [99, 0]
    assert (await client.get(URL)).status_code == 503
    projection.respond(409)
    assert (await client.get(URL)).status_code == 503
    profile.respond(json={**SPACE, "model": "fake", "facets": [], "negatives": []})
    assert (await client.get(URL)).status_code == 422
    client.cookies.clear()
    assert (await client.get(URL)).status_code == 401


async def test_paused_catalog_alias_and_missing_favorite_never_generate_a_link(sky):
    client, accounts, _, vectors, projection, xy = sky
    me = accounts["ids"]["anna"]
    await add(song("another"), pe(me, "like", NOW, nd="ndK"),
              RecommendationPause(user_id=me, action="block_track", ref="dz:200", label="Би-2",
                                  artist="Би-2", artist_key="bi2"))
    vectors.respond(json={**SPACE, "vectors": {}, "missing": ["nd:ndK"]})
    del xy["nd:ndK"]
    xy["nd:another"] = [.02, .04]
    response = await client.get(URL)
    assert response.status_code == 200, response.text
    data = response.json()
    assert [(s["nd_song_id"], s["liked"], s["near"]) for s in data["stars"]] == [("another", False, None)]
    assert data["missing"] == 1
    sent = json.loads(projection.calls.last.request.content)
    assert "nd:ndM" not in sent["keys"] and not sent["facets"]
