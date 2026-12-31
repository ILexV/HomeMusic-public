"""Excerpt selection must survive real decoding, account boundaries and library changes."""
import math
import shutil
import wave
from array import array

import pytest
import respx
from sqlalchemy import select

from app.library.probe import ffmpeg_bin
from app.matching.normalize import fingerprint
from app.mixes import moment_audio as audio
from app.mixes import moments, smooth
from app.models import Dislike, Track, User
from tests.support import app_client

URL = "/api/moments"
SELECTION = {"nd_song_id": "seed", "start_s": 4, "end_s": 8}
needs_decoder = pytest.mark.skipif(shutil.which(ffmpeg_bin()) is None, reason="ffmpeg is needed")


def _tone(hz):
    return array("h", (round(9000 * math.sin(math.tau * hz * i / 8192)) for i in range(8192))).tobytes()


def _write(path, frequencies):
    with wave.open(str(path), "wb") as out:
        out.setparams((1, 2, 8192, 0, "NONE", ""))
        for hz in frequencies:
            out.writeframes(_tone(hz) * 4)


def _track(song, *, title=None, artist="Band", dz=None):
    title = title or song
    return Track(uid=song, artist=artist, title=title, duration_s=12, nd_song_id=song, path=f"{song}.wav",
                 deezer_track_id=dz, fingerprint=fingerprint(artist, title))


@pytest.fixture
async def env(hub_env):
    from app.db import session_scope
    from app.main import create_app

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
                root = hub_env / "library"
                root.mkdir(exist_ok=True)
                yield client, root, me.id, other.id


async def test_wave_marks_never_reveal_another_listener_upload_or_disabled_cues(env):
    from datetime import datetime

    from app.db import session_scope
    from app.models import PlayEvent
    from app.recording_models import RecordingPreference
    from tests.support import cand

    client, _, me, other = env
    async with session_scope() as s:
        hidden = _track("hidden")
        hidden.source, hidden.added_by = "upload", other
        s.add_all([_track("seed"), hidden])
        for user, point, duration in [(me, 7, 12), (me, 7, 12), (me, 3, 50), (other, 1, 12)]:
            s.add(PlayEvent(user_id=user, event_id=f"{user}-{point}-{len(s.new)}", nd_song_id="seed",
                            client="desktop", kind="finish", ts=datetime(2026, 1, 1), duration_s=duration,
                            listened_ms=8000, target_data={"behavior": {"rewind_s": point}}))
    for user, start in [(me, 4), (other, 5)]:
        await moments.update(user, moments.Span("seed", start, start + 4),
                             dict(SELECTION, start_s=start, end_s=start + 4, weights={"nd:other": .1}))
    url = URL + "/marks"
    body = {"nd_song_id": "seed"}
    assert (await client.post(url, json=body)).json() == {"duration_s": 12, "saved": [4], "returns": [7]}
    assert (await client.post(url, json={"nd_song_id": "hidden"})).status_code == 404
    assert (await client.post(url, json={"nd_song_id": "../path"})).status_code == 422
    assert (await client.put("/api/plays/behavior", json={"expected_user_id": me, "enabled": False})).is_success
    assert (await client.post(url, json=body)).json() == {"duration_s": 12, "saved": [4], "returns": []}
    async with session_scope() as s:
        s.add(RecordingPreference(user_id=me, ref="nd:seed",
                                  candidate_json=cand("other", "https://audio.test/t").model_dump(mode="json")))
    assert (await client.post(url, json=body)).status_code == 409


@needs_decoder
async def test_real_excerpt_excludes_other_versions_and_dislikes_and_only_learns_by_request(env, monkeypatch):
    from app.db import session_scope

    client, root, me, other = env
    async with session_scope() as s:
        s.add_all([_track("seed", dz="1"), _track("copy", title="seed"), _track("retag", dz="1"),
                   _track("match", dz="2"), _track("skip", dz="3"), _track("blocked", artist="Bad"),
                   Dislike(user_id=me, ref="dz:3", source="app"),
                   Dislike(user_id=me, artist_ref="dz:4", artist="Bad", source="app"),
                   Dislike(user_id=other, nd_song_id="match", source="app")])
    _write(root / "seed.wav", (150, 880, 600))
    for key in ("copy", "retag", "match", "skip", "blocked"):
        _write(root / f"{key}.wav", (150, 600, 880))
    result = await client.post(URL, json=SELECTION)
    assert result.status_code == 200, result.text
    assert [(row["nd_song_id"], row["start_s"], row["end_s"]) for row in result.json()["tracks"]] == [("match", 8, 12)]
    assert await moments.boosts(me, ["nd:match"]) == {}
    intro = await client.post(URL, json={**SELECTION, "start_s": 0, "end_s": 4})
    assert intro.json()["tracks"][0]["start_s"] == 0
    continuation = await client.post(URL, json={**SELECTION, "exclude": ["match"]})
    assert continuation.json()["tracks"] == []
    remembered = await client.post(URL, json={**SELECTION, "remember": True})
    assert remembered.json()["remembered"] is True
    monkeypatch.setenv("FFMPEG_BIN", str(root / "no-decoder"))
    assert (await client.get(URL)).json()["items"][0]["start_s"] == 4
    assert await moments.saved(other) == []
    assert await moments.boosts(other, ["nd:match"]) == {}
    weights = await moments.boosts(me, ["nd:match", "dz:2", "nd:seed", "nd:skip"])
    assert weights.keys() == {"nd:match", "dz:2"}
    assert 0 < weights["nd:match"] == weights["dz:2"] <= 0.12
    assert (await client.request("DELETE", URL, json=SELECTION)).json()["items"] == []
    assert await moments.boosts(me, ["nd:match", "dz:2"]) == {}


@needs_decoder
async def test_progressive_coverage_and_cached_envelope_follow_the_file(env, monkeypatch):
    from app.db import session_scope

    client, root, _, _ = env
    monkeypatch.setattr(moments, "_NEW_FILES", 1)
    async with session_scope() as s:
        s.add_all(_track(key) for key in ("seed", "older", "newer"))
    for key in ("seed", "older", "newer"):
        _write(root / f"{key}.wav", (0, 220, 440))
    first = (await client.post(URL, json=SELECTION)).json()
    assert first["before_id"] and first["tracks"][0]["nd_song_id"] == "newer"
    second = (await client.post(URL, json={**SELECTION, "before_id": first["before_id"]})).json()
    assert [row["nd_song_id"] for row in second["tracks"]] == ["older"]
    assert second["before_id"] is None
    track = root / "newer.wav"
    old = smooth._sources({"key": track})["key"]
    monkeypatch.setenv("FFMPEG_BIN", str(root / "no-decoder"))
    levels = await audio.envelope(old)
    assert levels[0][0] == 0 < levels[5][0]
    replacement = root / "replacement.wav"
    _write(replacement, (220, 0, 440))
    replacement.replace(track)
    new = smooth._sources({"key": track})["key"]
    assert await audio.cached(old) is None
    assert await audio.cached(new) is None


async def test_only_known_library_files_and_valid_bounded_windows_are_accepted(env):
    from app.db import session_scope

    client, root, _, _ = env
    async with session_scope() as s:
        s.add(_track("seed"))
    outside = root.parent / "private.wav"
    outside.write_bytes(b"private")
    (root / "seed.wav").symlink_to(outside)
    for change in ({"nd_song_id": "../private.wav"}, {"path": str(outside)}, {"end_s": 40}, {"start_s": 5},
                   {"start_s": -1}, {"start_s": 0.5}, {"end_s": 13}, {"exclude": ["a"] * 257}):
        assert (await client.post(URL, json={**SELECTION, **change})).status_code == 422
    response = await client.post(URL, json=SELECTION)
    assert response.status_code == 404 and str(outside) not in response.text


def test_silence_cannot_be_a_match_and_order_matters():
    a, b = _tone(120), _tone(480)
    query = audio._features(a * 2 + b * 2)
    assert audio.closest(query, audio._features(b * 2 + a * 2 + b * 2)) == (2, 1.)
    assert audio.closest(query, audio._features(bytes(len(a) * 6))) is None
