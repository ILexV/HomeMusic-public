"""Private, evidence-based directions: real profile folding and controlled audio geometry."""
import json
import math

import httpx
import pytest

from app.config import get_settings
from app.mixes import worlds
from app.models import Dislike
from app.recording_models import RecordingPreference
from tests.support import cand
from tests.test_insights import NOW, add, hub, pe  # noqa: F401
from tests.test_journey import song

URL = "/api/worlds"
TUNE = {"axes": {"mood": {"high": True, "strength": 100}}}
SEEDS = [f"{prefix}{i}" for prefix in "ab" for i in range(8)]


@pytest.fixture
async def audio(hub, monkeypatch, respx_mock):  # noqa: F811
    monkeypatch.setattr(worlds, "utcnow", lambda: NOW)
    monkeypatch.setattr(get_settings(), "embedder_url", "http://audio.test")
    anna = hub["ids"]["anna"]
    await add([song(k) for k in [*SEEDS, "a-new", "a-light", "b-new", "between", "blocked", "other-cut"]],
              [pe(anna, "like" if k[0] == "a" else "finish", NOW, nd=k, duration_s=120, position_s=120)
               for k in SEEDS],
              Dislike(user_id=anna, nd_song_id="blocked", source="app", created_at=NOW),
              RecordingPreference(user_id=anna, ref="nd:other-cut",
                                  candidate_json=cand("other", "https://audio.test/t").model_dump(mode="json")))
    space = {"model": "muq", "space_id": "one", "dim": 2, "missing": [],
             "diagnostics": {"available": 22, "invalid": [], "zero_residual": []}}
    facets = [{"id": p, "weight": .5, "members": [f"nd:{k}" for k in SEEDS if k.startswith(p)], "center": c}
              for p, c in (("a", [1, 0]), ("b", [0, 1]))]
    profile = {**space, "facets": facets, "negatives": []}
    scores = {k: f["center"] for f in facets for k in f["members"]}
    scores.update({"nd:a-new": [.9, .1], "nd:b-new": [.1, .95], "nd:a-light": [.82, .2], "nd:between": [.6, .6]})

    def compare(request):
        body = json.loads(request.content)
        if request.url.path == "/contrasts":
            contrasts = {axis: {k: .2 if k.startswith("nd:b") or k == "nd:a-light" else -.2 for k in body["keys"]}
                         for axis in body["axes"]}
            return httpx.Response(200, json={"model": "muq", "contrasts": contrasts})
        assert body["space_id"] == "one"
        keys = body["candidates"]
        [facet] = body["facets"]
        index = 0 if facet["id"] == "a" else 1
        found = [{"key": k, "pos": scores[k][index], "neg": 0, "score": scores[k][index]} for k in keys if k in scores]
        return httpx.Response(200, json={**space, "results": found, "missing": [k for k in keys if k not in scores]})

    def clustered(request):
        assert {r["key"] for r in json.loads(request.content)["positives"]} == {f"nd:{k}" for k in SEEDS}
        return httpx.Response(200, json=profile)

    respx_mock.post("http://audio.test/v2/profile").mock(side_effect=clustered)
    similarity = respx_mock.post("http://audio.test/v2/similarity").mock(side_effect=compare)
    respx_mock.post("http://audio.test/contrasts").mock(side_effect=compare)
    return profile, scores, similarity


def ids(world, key="recommendations"):
    return [t["nd_song_id"] for t in world[key]]


async def test_measure_separate_dna_and_tune_without_global_or_cross_account_leak(hub, audio):  # noqa: F811
    client, admin = hub["user"], hub["admin"]
    await client.put("/api/dna", json=TUNE)
    reply = await client.post(URL, params={"user_id": hub["ids"]["admin"]})
    assert reply.status_code == 200, reply.text
    assert reply.headers["cache-control"] == "no-store"
    assert "library/" not in reply.text
    assert {"nd:blocked", "nd:other-cut"}.isdisjoint(json.loads(audio[2].calls.last.request.content)["candidates"])
    a, b = reply.json()["worlds"]
    assert set(ids(a, "sources")) == set(SEEDS[:8])
    assert set(ids(b, "sources")) == set(SEEDS[8:])
    assert a["measured"]["mood"]["value"] < 0 < b["measured"]["mood"]["value"]
    assert a["measured"]["vocals"] == {"value": None, "count": 0}
    assert a["sources"][0]["title"] in a["name"] and a["sources"][0]["liked"]
    assert not b["sources"][0]["liked"]
    assert ids(a) == ["a-new", "a-light"] and ids(b) == ["b-new"]
    await client.delete("/api/dna")
    path = f"{URL}/{a['id']}"
    updated = await client.put(path, json=TUNE)
    assert updated.status_code == 200, updated.text
    tuned, untouched = updated.json()["worlds"]
    assert ids(tuned) == ["a-light", "a-new"] and untouched == b
    assert (await client.get("/api/dna")).json() == {"axes": {}}
    assert (await client.post(URL)).json()["worlds"][0] == tuned
    await add([pe(hub["ids"]["admin"], "like", NOW, nd=k) for k in SEEDS])
    assert (await admin.put(path, json=TUNE)).status_code == 409
    assert (await admin.post(URL)).json()["worlds"][0]["settings"] == {"axes": {}}
    for bad in ({"axes": {"mood": {"high": True, "strength": 101}}}, {**TUNE, "user_id": 1}):
        assert (await client.put(path, json=bad)).status_code == 422
    assert (await client.put(path, json={"axes": {}})).json()["worlds"] == [a, b]
    client.cookies.clear()
    assert (await client.post(URL)).status_code == (await client.put(path, json=TUNE)).status_code == 401


async def test_rejects_insufficient_history_single_sound_and_unusable_model(hub, audio):  # noqa: F811
    client, (profile, _, similarity) = hub["user"], audio
    assert (await hub["admin"].post(URL)).status_code == 422
    profile["model"] = "fake"
    assert (await client.post(URL)).status_code == 503
    profile["model"] = "muq"
    first, second = profile["facets"]
    first["members"][0] = "nd:unknown"
    assert (await client.post(URL)).status_code == 503
    first["members"][0] = "nd:a0"
    profile["facets"] = [first]
    profile["missing"] = second["members"]
    assert "15" in (await client.post(URL)).json()["detail"]
    first["members"].extend(profile.pop("missing"))
    profile["missing"] = []
    assert "одно направление" in (await client.post(URL)).json()["detail"]
    assert not similarity.called


async def test_small_or_ambiguous_groups_do_not_masquerade_as_interests(hub, audio):  # noqa: F811
    client, (_, scores, _) = hub["user"], audio
    for i in range(6):
        scores[f"nd:a{i}"] = [.8, .79]
    assert (await client.post(URL)).status_code == 422
    # Mutually orthogonal recordings score 1/sqrt(n) against their own center,
    # but zero once their own contribution is removed.
    for i in range(8):
        scores[f"nd:a{i}"] = [1 / math.sqrt(8), 0]
    assert (await client.post(URL)).status_code == 422


async def test_edits_survive_drift_but_not_a_split_or_stale_save(hub, audio):  # noqa: F811
    client, (_, scores, _) = hub["user"], audio
    initial = (await client.post(URL)).json()["worlds"][0]
    path = f"{URL}/{initial['id']}"
    await client.put(path, json=TUNE)
    scores["nd:a0"] = [.4, .4]
    assert (await client.put(path, json={"axes": {}})).status_code == 409
    assert (await client.post(URL)).json()["worlds"][0]["settings"] == TUNE
    for i in range(1, 4):
        scores[f"nd:a{i}"] = [.4, .4]
    assert (await client.post(URL)).json()["worlds"][0]["settings"] == {"axes": {}}
