"""A journey is a private, explicit preview of complete library recordings."""
import json
import math
from datetime import datetime

import httpx
import pytest
import respx
from sqlalchemy import select

from tests.support import app_client, cand

URL = "/api/journey"
PARAMS = {"start": "a", "end": "e", "minutes": 10, "smoothness": 80, "unfamiliar": 67}
NOW = datetime(2026, 7, 4, 12)


def song(key, seconds=120, *, title=None, artist=None, deezer=None):
    from app.matching.normalize import fingerprint
    from app.models import Track

    name, credit = title or f"Song {key}", artist or f"Artist {key}"
    return Track(uid=key, path=f"library/{key}.mp3", artist=credit, title=name, nd_song_id=key,
                 deezer_track_id=deezer, duration_s=seconds, fingerprint=fingerprint(credit, name))


def finish(user_id, key):
    from app.models import PlayEvent

    return PlayEvent(user_id=user_id, event_id=f"heard-{key}", kind="finish", nd_song_id=key, ts=NOW,
                     received_at=NOW, client="desktop", position_s=120)


def direction(degrees):
    angle = math.radians(degrees)
    return [math.cos(angle), math.sin(angle)]


@pytest.fixture
async def library(hub_env, monkeypatch):
    from app.config import get_settings
    from app.db import session_scope
    from app.main import create_app
    from app.mixes import journey
    from app.models import User

    monkeypatch.setattr(journey, "utcnow", lambda: NOW)
    app = create_app()
    async with app.router.lifespan_context(app):
        with respx.mock(assert_all_called=False) as mock:
            mock.route(host="navidrome.test").respond(200, json={"subsonic-response": {
                "status": "ok", "version": "1.16.1", "user": {"adminRole": False}}})
            async with app_client(app) as client:
                async with session_scope() as s:
                    me = await s.scalar(select(User))
                    other = User(nd_username="other", nd_password_enc="unused")
                    s.add(other)
                    await s.flush()
                monkeypatch.setattr(get_settings(), "embedder_url", "http://audio.test")
                vectors = {"a": direction(0), "e": direction(90)}
                space = {"model": "test", "space_id": "one", "dim": 2, "missing": [],
                         "diagnostics": {"available": 10, "invalid": [], "zero_residual": []}}
                mock.post("http://audio.test/v2/profile").respond(json={**space, "negatives": [], "facets": [
                    {"id": "anchors", "weight": 1, "members": ["nd:a", "nd:e"], "center": direction(45)}]})

                def measured(request):
                    keys = json.loads(request.content)["keys"]
                    available = {k: vectors[k[3:]] for k in keys if k[3:] in vectors}
                    return httpx.Response(200, json={**space, "vectors": available,
                                                     "missing": [k for k in keys if k not in available]})

                route = mock.post("http://audio.test/v2/vectors").mock(side_effect=measured)
                yield client, me.id, other.id, vectors, route


async def test_exact_endpoints_gradual_order_and_private_filters(library):
    from app.db import session_scope
    from app.models import Dislike
    from app.recording_models import RecordingPreference

    client, me, other, vectors, route = library
    async with session_scope() as s:
        s.add_all([*(song(k) for k in "abcde"), song("copy", artist="Artist a", title="Song a (Live)"),
                   song("blocked", deezer="123"), song("guest", artist="Host feat. Nope"), song("no-audio"),
                   song("different"), song("untimed", None), finish(me, "c"), finish(other, "d"),
                   Dislike(user_id=me, ref="dz:123", source="app", created_at=NOW),
                   Dislike(user_id=me, artist_ref="dz:456", artist="Nope", source="app", created_at=NOW),
                   Dislike(user_id=other, nd_song_id="b", source="app", created_at=NOW),
                   RecordingPreference(user_id=me, ref="nd:different",
                                       candidate_json=cand("other", "https://audio.test/t").model_dump(mode="json"))])
    vectors.update(b=direction(22.5), c=direction(45), d=direction(67.5))
    result = await client.post(URL, json=PARAMS)
    assert result.status_code == 200, result.text
    assert result.headers["cache-control"] == "no-store"
    data = result.json()
    assert data["duration_s"] == data["target_s"] == 600
    assert [row["nd_song_id"] for row in data["tracks"]] == list("abcde")
    assert [row["familiar"] for row in data["tracks"]] == [False, False, True, False, False]
    assert data["unfamiliar_count"] == 2
    assert data["tracks"][0]["cosine"] is None
    assert all(row["cosine"] == pytest.approx(math.cos(math.pi / 8)) for row in data["tracks"][1:])
    assert "Без аудиоанализа" in " ".join(data["notes"])
    assert set(json.loads(route.calls.last.request.content)["keys"]) == {"nd:a", "nd:b", "nd:c", "nd:d", "nd:e", "nd:no-audio"}
    assert "library/" not in result.text
    for key in ("a", "copy", "blocked", "different", "untimed", "not-in-library"):
        response = await client.post(URL, json={**PARAMS, "end": key})
        assert response.status_code == 422, response.text
    assert route.call_count == 1


async def test_tradeoff_and_actual_duration_not_a_fabricated_target(library):
    from app.db import session_scope

    client, me, _, vectors, _ = library
    async with session_scope() as s:
        s.add_all([*(song(k, 180) for k in "abce"), finish(me, "b")])
    vectors.update(b=direction(45), c=direction(-22.5))
    for novelty, smoothness, expected in [(0, 0, "b"), (100, 0, "c"), (100, 100, "b")]:
        result = await client.post(URL, json={**PARAMS, "unfamiliar": novelty, "smoothness": smoothness})
        assert result.status_code == 200, result.text
        data = result.json()
        assert [t["nd_song_id"] for t in data["tracks"]] == ["a", expected, "e"]
        assert data["duration_s"] == 540
        assert "60 с короче" in " ".join(data["notes"])
        if expected == "c":
            assert data["tracks"][-1]["cosine"] < 0
        if expected == "b" and novelty == 100:
            assert "вместо 100%" in " ".join(data["notes"])
    long = await client.post(URL, json={**PARAMS, "minutes": 12})
    assert long.json()["duration_s"] == 720
    assert len({t["nd_song_id"] for t in long.json()["tracks"]}) == 4


async def test_no_invented_audio_or_substitution_on_missing_evidence(library):
    from app.db import session_scope

    client, _, _, vectors, route = library
    async with session_scope() as s:
        s.add_all([song("a"), song("b"), song("e")])
    for key, value in [("minutes", 121), ("smoothness", -1), ("unfamiliar", 110), ("user_id", 123)]:
        response = await client.post(URL, json={**PARAMS, key: value})
        assert response.status_code == 422
    assert not route.called
    response = await client.post(URL, json=PARAMS)
    assert response.status_code == 422 and "аудиоанализом" in response.json()["detail"]
    vectors.update(b=[1., 1.], e=[0., 0.])
    response = await client.post(URL, json=PARAMS)
    assert response.status_code == 422 and "аудиоданных" in response.json()["detail"]
    del vectors["e"]
    assert (await client.post(URL, json=PARAMS)).status_code == 422
    route.respond(409)
    assert (await client.post(URL, json=PARAMS)).status_code == 503
    client.cookies.clear()
    assert (await client.post(URL, json=PARAMS)).status_code == 401
