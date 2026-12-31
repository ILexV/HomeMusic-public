"""Exercise the public request and use measured directions in a known, centered audio space."""
import json
import math

import httpx
import pytest
import respx

from app.db import session_scope
from app.models import Dislike
from tests.test_journey import NOW, direction, library, song  # noqa: F401

URL = "/api/blend"


def recipe(**weights):
    return {"examples": [{"nd_song_id": key, "weight": weight} for key, weight in weights.items()]}


@pytest.fixture
async def collection(library):  # noqa: F811
    client, me, other, vectors, _ = library
    vectors.update(mid=direction(45), left=direction(10), right=direction(80), opposite=direction(220),
                   blocked=direction(44), alias=direction(46), mine=direction(38), hidden=direction(45))
    mine, hidden = song("mine"), song("hidden")
    mine.source, mine.added_by = "upload", me
    hidden.source, hidden.added_by = "upload", other
    async with session_scope() as db:
        db.add_all([*(song(k) for k in ("a", "e", "mid", "left", "right", "opposite", "blocked", "missing")),
                    song("alias", artist="Artist a", title="Song a"), mine, hidden,
                    Dislike(user_id=me, nd_song_id="blocked", source="app", created_at=NOW)])

    def project(request):
        data = json.loads(request.content)
        assert "nd:hidden" not in data["keys"] and "nd:blocked" not in data["keys"]
        assert 1 <= len(data["facets"]) <= 5
        points = {key: vectors[key[3:]] for key in data["keys"] if key[3:] in vectors}
        return httpx.Response(200, json={"model": "test", "space_id": "one", "dim": 2, "basis": "global",
            "diagnostics": {"available": 12, "invalid": [], "zero_residual": []}, "explained": [.5, .5],
            "points": points, "missing": [key for key in data["keys"] if key not in points],
            "facets": {f["id"]: f["center"] for f in data["facets"]},
            "facet_cos": {key: [math.sumprod(vec, f["center"]) for f in data["facets"]] for key, vec in points.items()}})

    with respx.mock(assert_all_called=False) as stub:
        route = stub.post("http://audio.test/v2/project").mock(side_effect=project)
        def contrasts(request):
            axis, = json.loads(request.content)["axes"]
            values = {"nd:mid": .25, "nd:mine": -.2} if axis == "voice" else {"nd:mid": -.25, "nd:mine": .25}
            return httpx.Response(200, json={"model": "measured", "contrasts": {axis: values}})

        stub.post("http://audio.test/contrasts").mock(side_effect=contrasts)
        yield client, route, vectors


async def test_common_sound_reweights_without_returning_aliases_or_negative_examples(collection):
    client, _, _ = collection
    body = recipe(a=100, e=100)
    result = await client.post(URL, json=body)
    assert result.status_code == 200, result.text
    assert result.headers["cache-control"] == "no-store"
    tracks = result.json()["tracks"]
    assert [t["nd_song_id"] for t in tracks[:2]] == ["mid", "mine"]
    assert {t["nd_song_id"] for t in tracks[2:]} == {"left", "right"}
    assert tracks[0]["similarities"] == pytest.approx([math.sqrt(.5)] * 2)
    for examples, best in [(recipe(a=100, e=1), "left"), (recipe(a=1, e=100), "right"),
                           (recipe(a=100, right=-100), "left")]:
        reply = (await client.post(URL, json=examples)).json()
        assert reply["tracks"][0]["nd_song_id"] == best
        assert not set(t["nd_song_id"] for t in reply["tracks"]) & {r["nd_song_id"] for r in examples["examples"]}
    quieter = await client.post(URL, json={**body, "less_voice": True})
    assert [t["nd_song_id"] for t in quieter.json()["tracks"]] == ["mine", "mid"]
    tuning = {"axes": {"melody": {"high": True, "strength": 100}}}
    tuned = await client.post(URL, json={**body, "tuning": tuning})
    assert tuned.json()["tracks"][0]["nd_song_id"] == "mine"
    assert not (await client.get("/api/dna")).json()["axes"]
    more = await client.post(URL, json={**body, "exclude": ["mid", "left"]})
    assert [r["nd_song_id"] for r in more.json()["tracks"]] == ["mine", "right"]


async def test_no_silent_omissions_or_other_users_uploads(collection):
    client, route, _ = collection
    for data in (recipe(a=10, missing=-20), recipe(a=10, hidden=90), recipe(a=10, alias=-30),
                 recipe(a=-30), recipe(a=0), recipe(a=101), {"examples": recipe(a=40)["examples"] * 2}):
        assert (await client.post(URL, json=data)).status_code == 422
    assert not route.called
    route.respond(409)
    assert (await client.post(URL, json=recipe(a=100))).status_code == 503


async def test_twelve_examples_keep_order_even_across_projection_batches(collection):
    client, route, vectors = collection
    ids = [f"tone{i}" for i in range(12)]
    async with session_scope() as db:
        db.add_all(song(k) for k in ids)
    for i, k in enumerate(ids):
        vectors[k] = direction(1 + i * 4)
    result = await client.post(URL, json=recipe(**dict.fromkeys(ids, 100)))
    assert result.status_code == 200, result.text
    assert route.call_count == 3
    assert [t["nd_song_id"] for t in result.json()["examples"]] == ids
    row = next(t for t in result.json()["tracks"] if t["nd_song_id"] == "mid")
    assert row["similarities"] == pytest.approx([math.sumprod(vectors["mid"], vectors[k]) for k in ids])
