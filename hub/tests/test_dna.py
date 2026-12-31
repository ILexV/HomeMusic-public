"""Musical DNA: scoped settings, evidence quality and bounded terms in recommendation ranking."""
import json
from datetime import timedelta
from types import SimpleNamespace

import httpx
import pytest

from app.config import get_settings
from app.mixes import dna
from tests.test_insights import NOW, add, hub, pe  # noqa: F401

URL = "http://audio.test/contrasts"


@pytest.fixture(autouse=True)
def clock(monkeypatch):
    monkeypatch.setattr(dna, "utcnow", lambda: NOW)


@pytest.fixture
def audio(hub, monkeypatch, respx_mock):  # noqa: F811
    monkeypatch.setenv("EMBEDDER_URL", "http://audio.test")
    get_settings.cache_clear()
    return respx_mock.post(URL)


def choice(strength, high=True):
    return {"high": high, "strength": strength}


async def test_neutral_save_reset_account_isolation_and_validation(hub, monkeypatch):  # noqa: F811
    client, admin = hub["user"], hub["admin"]
    uid = hub["ids"]["anna"]

    def unexpected(*args, **kwargs):
        pytest.fail("Disabled settings must not query sound, look up files or wake a model")

    monkeypatch.setattr(dna.embedder, "configured", unexpected)
    monkeypatch.setattr(dna.smooth, "sources", unexpected)
    assert await dna.boosts(uid, ["nd:ndM"]) == {}
    neutral = {"axes": {"tempo": choice(0), "bass": choice(0, False)}}
    r = await client.put("/api/dna", json=neutral)
    assert r.json() == neutral and r.headers["cache-control"] == "no-store"
    assert await dna.boosts(uid, ["nd:ndM"]) == {}
    for body in ({"axes": {"new": choice(10)}}, {"axes": {"mood": choice(101)}},
                 {"axes": {"bass": choice(True)}}, {"axes": {"bass": choice(20, "false")}},
                 {**neutral, "user_id": hub["ids"]["admin"]}):
        assert (await client.put("/api/dna", json=body)).status_code == 422
    assert (await client.get("/api/dna")).json() == neutral
    active = {"axes": {"vocals": choice(60, False)}}
    assert (await admin.put("/api/dna", json=active)).json() == active
    assert (await client.delete("/api/dna", params={"user_id": hub["ids"]["admin"]})).json() == {"axes": {}}
    assert (await admin.get("/api/dna")).json() == active
    assert await dna.boosts(uid, ["nd:ndM"]) == {}
    client.cookies.clear()
    for verb, path in (("GET", ""), ("PUT", ""), ("DELETE", ""), ("POST", "/profile")):
        assert (await client.request(verb, "/api/dna" + path, json=neutral)).status_code == 401


async def test_measured_profile_deduplicates_aliases_excludes_imports_and_gates_no_voice(hub, audio):  # noqa: F811
    uid = hub["ids"]["anna"]
    await add(pe(uid, "like", NOW, "dz:100", "ndK"), pe(uid, "like", NOW, "dz:200", "ndM"),
              pe(uid, "finish", NOW - timedelta(minutes=2), nd="ndK", duration_s=245, position_s=245),
              pe(uid, "like", NOW, "dz:300"), pe(uid, "like", NOW, "dz:400", client="qa"),
              pe(uid, "like", NOW, "dz:500", target_data={"provenance": "import"}),
              pe(uid, "like", NOW - timedelta(hours=1), "dz:600"), pe(uid, "dislike", NOW, "dz:600"),
              pe(hub["ids"]["boris"], "like", NOW, "dz:700"))

    def compare(request):
        body = json.loads(request.content)
        assert set(body) == {"keys", "axes"}
        assert sorted(body["keys"]) == ["dz:300", "nd:ndK", "nd:ndM"]
        scores = {a: dict.fromkeys(body["keys"], .12) for a in body["axes"]}
        scores["voice"]["dz:300"] = -.2
        scores["melody"] = dict.fromkeys(body["keys"], -.1)
        return httpx.Response(200, json={"model": "muq", "contrasts": scores})

    audio.mock(side_effect=compare)
    reply = await hub["user"].post("/api/dna/profile", params={"user_id": hub["ids"]["boris"]})
    assert reply.headers["cache-control"] == "no-store"
    report = reply.json()
    assert report["total"] == report["sampled"] == report["embedded"] == 3
    assert report["axes"]["vocals"] == {"count": 2, "value": None}
    assert report["axes"]["melody"]["value"] < 0 < report["axes"]["rhythm"]["value"]
    assert report["axes"]["tempo"]["value"] > 0 and report["bpm_range"] is None
    assert await dna.boosts(uid, ["nd:ndK"]) == {} and audio.call_count == 1


async def test_signed_adjustments_batch_both_key_kinds_and_do_not_convert_an_instrumental_into_soft_vocals(hub, audio):  # noqa: F811
    uid, client = hub["ids"]["anna"], hub["user"]
    refs = ["dz:30", "nd:ndK", "dz:30", "nd:instrumental", "hm:missing"]
    body = {"axes": {"vocals": choice(100, False), "melody": choice(100), "mood": choice(0)}}
    await client.put("/api/dna", json=body)
    audio.respond(json={"model": "muq", "contrasts": {
        "vocals": {"dz:30": 1., "nd:ndK": -1., "nd:instrumental": -.8},
        "voice": {"dz:30": .1, "nd:ndK": .5, "nd:instrumental": -.3},
        "melody": {"nd:ndK": 1., "dz:30": -1., "nd:instrumental": -.1},
    }})
    scores = await dna.boosts(uid, refs)
    assert audio.call_count == 1
    request = json.loads(audio.calls.last.request.content)
    assert request["keys"] == ["dz:30", "nd:ndK", "nd:instrumental", "hm:missing"]
    assert set(request["axes"]) == {"vocals", "voice", "melody"}
    assert -.3 <= scores["dz:30"] < scores["nd:instrumental"] < 0 < scores["nd:ndK"] <= .3
    assert "hm:missing" not in scores
    await client.put("/api/dna", json={"axes": {"melody": choice(20, False)}})
    audio.respond(json={"model": "muq", "contrasts": {"melody": {"nd:ndK": 1.}}})
    weaker = await dna.boosts(uid, refs)
    assert weaker["nd:ndK"] == pytest.approx(-scores["nd:ndK"] / 5)


@pytest.mark.parametrize("model,values", [("fake", {"dz:30": .5}), ("muq", {"other": .5}),
                                          ("muq", {"dz:30": 2.5}), ("muq", {})])
async def test_unusable_model_does_not_silently_adjust_the_wave(hub, audio, model, values):  # noqa: F811
    await hub["user"].put("/api/dna", json={"axes": {"density": choice(50)}})
    audio.respond(json={"model": model, "contrasts": {"density": values}})
    with pytest.raises(dna.Unavailable):
        await dna.boosts(hub["ids"]["anna"], ["dz:30"])


async def test_tempo_uses_local_measurements_without_inference_or_decoding_in_ranking(hub, monkeypatch):  # noqa: F811
    uid = hub["ids"]["anna"]
    tracks = {"dz:300": 75, "dz:400": 92, "dz:500": 135, "dz:600": 180}
    await add(*(pe(uid, "like", NOW, ref) for ref in tracks))
    cached = {}

    async def sources(user_id, refs):
        assert user_id == uid
        return {k: SimpleNamespace(path=k) for k in refs if k in tracks}

    async def lookup(path):
        return cached.get(path)

    async def measure(path):
        cached[path] = SimpleNamespace(bpm=tracks[path])
        return cached[path]

    monkeypatch.setattr(dna.smooth, "sources", sources)
    monkeypatch.setattr(dna.rhythm, "cached", lookup)
    monkeypatch.setattr(dna.rhythm, "analyze", measure)
    client = hub["user"]
    report = (await client.post("/api/dna/profile")).json()
    assert report["bpm_range"] == [75, 135] and report["bpm_count"] == 4
    assert report["notes"] and report["axes"]["mood"] == {"count": 0, "value": None}
    await client.put("/api/dna", json={"axes": {"tempo": choice(100)}})
    del cached["dz:400"]
    scores = await dna.boosts(uid, list(tracks))
    assert scores["dz:300"] < 0 < scores["dz:500"] < scores["dz:600"]
    assert "dz:400" not in scores and "dz:400" not in cached
