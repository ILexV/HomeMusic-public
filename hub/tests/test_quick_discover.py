"""Discovery previews must not become playback, downloads or cross-account recommendations."""
import asyncio
import math
import shutil
import wave
from array import array
from datetime import timedelta

import pytest
from sqlalchemy import func, select

from app import listen
from app.db import session_scope
from app.library.probe import ffmpeg_bin
from app.mixes import build
from app.mixes.quick_discover import excerpt_start
from app.models import Dislike, DownloadItem, ListenerOption, PlayEvent, Track, WaveSession, utcnow
from app.recommendation_models import RecommendationPause
from app.recording_models import RecordingBinding
from tests.support import app_client
from tests.test_mixes import add_event, add_track, add_user, env, new_track  # noqa: F401


def test_sustained_passage_beats_a_single_peak_and_avoids_silence():
    envelope = [(0., 0.)] * 130
    envelope[2] = (1., 1.)
    envelope[52:82] = [(.66, .3), (.8, .4)] * 15
    assert excerpt_start(envelope, 30) == 52
    assert 52 <= excerpt_start(envelope, 15) <= 67
    assert excerpt_start([(0., 0.)] * 100, 15) is None
    assert excerpt_start(envelope[:20], 30) is None


async def test_newness_outlives_taste_and_checks_catalog_aliases_and_missing_files(env):  # noqa: F811
    user = env["admin"]
    now = utcnow()
    for n in range(1, 7):
        await add_track(n, music=env["music"])
    await add_track(7)
    await add_event(user, "finish", ref="dz:1", at=now - timedelta(days=1600))
    await add_event(user, "like", nd="nd2", at=now)
    await add_event(await add_user("elsewhere"), "finish", nd="nd6", at=now)
    async with session_scope() as s:
        s.add(Dislike(user_id=user, ref="dz:3", source="app", created_at=now))
        s.add(RecommendationPause(user_id=user, action="week", label="Пауза", artist="Свой 4", artist_key="4",
                                  ref="dz:4", expires_at=now + timedelta(days=2)))
    response = await env["client"].post("/api/discover", json={"avoid": ["nd:nd5"], "private_mode": True})
    assert response.status_code == 200, response.text
    assert "no-store" in response.headers["cache-control"]
    assert [t["ref"] for t in response.json()["tracks"]] == ["nd:nd6"]
    async with session_scope() as s:
        assert await s.scalar(select(func.count()).select_from(PlayEvent)) == 3
        assert await s.get(ListenerOption, (user, "discover")) is None


async def test_catalog_offers_only_full_verified_recordings_and_never_starts_a_wave(env, monkeypatch):  # noqa: F811
    await add_track(1, music=env["music"])
    await add_event(env["admin"], "like", nd="nd1", at=utcnow())

    async def radio(profile, seeds):
        return [new_track(71), new_track(72), new_track(73)]

    async def prepare(user_id, expected, *, preview, timeout_s):
        assert preview and user_id == env["admin"]
        return {"dz:71": "pending", "dz:72": "unavailable", "dz:73": "ready"}

    monkeypatch.setattr(build, "deezer_radio", radio)
    monkeypatch.setattr(listen, "prepare_wave", prepare)
    body = (await env["client"].post("/api/discover", json={})).json()
    assert [c["ref"] for c in body["tracks"]] == ["dz:73"]
    assert "Свой 1" in body["tracks"][0]["reason"]
    assert "Проверяем" in body["notice"]
    async with session_scope() as s:
        for model in (WaveSession, DownloadItem):
            assert not await s.scalar(select(func.count()).select_from(model))


async def test_later_is_account_owned_concurrent_idempotent_and_removable_after_deletion(env):  # noqa: F811
    client = env["client"]
    for n in (1, 2):
        await add_track(n, music=env["music"])
    url = "/api/discover/later"
    results = await asyncio.gather(*(client.put(url, json={"ref": f"nd:nd{i}", "saved": True}) for i in (1, 2, 1)))
    assert all(r.status_code == 200 for r in results)
    assert sorted(x["ref"] for x in (await client.get(url)).json()) == ["nd:nd1", "nd:nd2"]
    assert not (await client.post("/api/discover", json={"private_mode": True})).json()["tracks"]
    async with app_client(env["app"], login=("another", "otherpw")) as other:
        assert (await other.get(url)).json() == []
        assert (await other.put(url, json={"ref": "nd:nd2", "saved": False})).json() == []
    async with session_scope() as s:
        await s.delete(await s.scalar(select(Track).where(Track.nd_song_id == "nd1")))
        assert not await s.scalar(select(func.count()).select_from(PlayEvent))
    removed = await client.put(url, json={"ref": "nd:nd1", "saved": False})
    assert [x["title"] for x in removed.json()] == ["Песня 2"]
    assert (await client.put(url, json={"ref": "nd:nd1", "saved": True})).status_code == 404


@pytest.mark.skipif(shutil.which(ffmpeg_bin()) is None, reason="ffmpeg is needed for real recording analysis")
async def test_audio_excerpt_moves_with_the_recording_and_sample_stream_has_no_side_effects(env):  # noqa: F811
    client = env["client"]
    tid = await add_track(1)
    path = env["music"] / "library" / "excerpt.wav"
    async with session_scope() as s:
        song = await s.get(Track, tid)
        song.path, song.duration_s = path.name, 60
    rate = 8192
    tone = array("h", (round(13000 * math.sin(math.tau * 220 * i / rate)) for i in range(rate))).tobytes()

    def write(start):
        with wave.open(str(path), "wb") as out:
            out.setparams((1, 2, rate, 0, "NONE", ""))
            out.writeframes(bytes(start * rate * 2) + tone * 20 + bytes((40 - start) * rate * 2))

    url = "/api/discover/excerpt"
    for start in (35, 5):
        write(start)
        result = await client.post(url, json={"ref": "nd:nd1", "seconds": 20})
        assert result.status_code == 200, result.text
        assert result.json()["start_s"] == start
    for invalid in (14, 31):
        assert (await client.post(url, json={"ref": "nd:nd1", "seconds": invalid})).status_code == 422
    response = await client.get("/api/listen/stream?ref=nd:nd1&full=1&sample=1", headers={"Range": "bytes=0-63"})
    assert response.status_code == 206 and response.content.startswith(b"RIFF")
    async with session_scope() as s:
        for model in (PlayEvent, DownloadItem, WaveSession, RecordingBinding):
            assert not await s.scalar(select(func.count()).select_from(model))
