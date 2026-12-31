"""The maintenance panel sees Hub-owned recording bytes, never an arbitrary path or another admin's scan."""
from __future__ import annotations

import math
import os
import shutil
import time
import wave
from array import array
from datetime import date, timedelta
from types import SimpleNamespace

import pytest
from pydantic import ValidationError

from app import light, listen
from app.api import library_care
from app.config import get_settings
from app.db import dispose, init_engine, session_scope
from app.library import care, storage
from app.library.probe import ffmpeg_bin, ffprobe_bin
from app.main import create_app
from app.models import Session, Track, User, utcnow
from app.security import hash_token
from tests.support import app_client

API = "/api/admin/library-care"
DECODERS = pytest.mark.skipif(not shutil.which(ffmpeg_bin()) or not shutil.which(ffprobe_bin()), reason="ffmpeg required")


@pytest.fixture
async def client(hub_env, db_file):
    cfg = get_settings()
    for folder in (cfg.library_dir, cfg.staging_dir, cfg.trash_dir):
        folder.mkdir(parents=True)
    init_engine(db_file)
    try:
        async with session_scope() as session:
            for name in ("admin", "second", "listener"):
                user = User(nd_username=name, nd_password_enc="unused", is_admin=name != "listener")
                session.add(user)
                await session.flush()
                session.add(Session(id=hash_token(name), user_id=user.id, expires_at=utcnow() + timedelta(days=1)))
        async with app_client(create_app(), login=None) as client:
            client.cookies.set("hm_session", "admin")
            yield client
    finally:
        await dispose()


def _track(name: str, seconds: int = 8) -> Track:
    return Track(uid=name, path=name, artist="Группа", title=name, fingerprint="same", duration_s=seconds)


def _audio(path, rate=32768, pitch=256):
    # Changes of both colour and loudness across the track; integer periods at either sample rate.
    notes = [(pitch, 3000), (1024, 13000), (640, 6000), (384, 8000)]
    half_second = b"".join(array("h", (round(amplitude * math.sin(math.tau * hz * i / rate))
                                      for i in range(rate // 8))).tobytes() for hz, amplitude in notes)
    with wave.open(str(path), "wb") as out:
        out.setparams((1, 2, rate, 0, "NONE", ""))
        out.writeframes(half_second * 16)


async def test_admin_only_and_no_path_inputs(client):
    limits = {"stream_mib": 64, "light_mib": 64, "trash_days": 7}
    change = {"previous": limits, "limits": limits, "confirm": "apply-retention"}
    client.cookies.clear()
    assert (await client.get(API + "/disk")).status_code == 401
    client.cookies.set("hm_session", "listener")
    assert (await client.get(API + "/disk")).status_code == 403
    assert (await client.post(API + "/limits", json=change)).status_code == 403
    assert (await client.post(API + "/scan", json={})).status_code == 403
    client.cookies.set("hm_session", "admin")
    assert (await client.post(API + "/scan", json={"path": "../outside"})).status_code == 422
    assert (await client.post(API + "/limits", json={**change, "path": "../outside"})).status_code == 422
    assert storage.read_limits() is None


@DECODERS
async def test_duplicate_across_pages_and_audio_quality_not_titles(client, monkeypatch):
    library = get_settings().library_dir
    _audio(library / "first.wav", rate=8192)
    _audio(library / "better.wav")
    _audio(library / "different.wav", pitch=1792)
    shutil.copyfile(library / "better.wav", library / "copy.wav")
    (library / "first.lrc").write_text("[00:00]слова")
    (library / "cover.jpg").write_bytes(b"cover")
    originals = {f.name: f.read_bytes() for f in library.iterdir()}
    async with session_scope() as s:
        s.add_all([_track(name) for name in ("first.wav", "better.wav", "different.wav", "copy.wav")])
    monkeypatch.setattr(library_care, "_BATCH", 1)
    page = (await client.post(API + "/scan", json={})).json()
    low = page["findings"][0]
    assert low["issues"] == ["low"] and page["cursor"]
    client.cookies.set("hm_session", "second")
    assert (await client.post(API + "/scan", json={"cursor": page["cursor"]})).status_code == 409
    client.cookies.set("hm_session", "admin")
    page = (await client.post(API + "/scan", json={"cursor": page["cursor"]})).json()
    better = page["findings"][0]
    assert better["duplicate"]["id"] == low["id"] and not better["duplicate"]["exact"]
    assert better["suggestion"] == better["id"] and "lyrics" in better["issues"]
    page = (await client.post(API + "/scan", json={"cursor": page["cursor"]})).json()
    assert page["findings"][0]["issues"] == ["lyrics"]
    page = (await client.post(API + "/scan", json={"cursor": page["cursor"]})).json()
    assert page["findings"][0]["duplicate"]["exact"]
    assert page["processed"] == 4 and not page["cursor"]
    assert {f.name: f.read_bytes() for f in library.iterdir()} == originals


@DECODERS
async def test_truncation_damage_and_skips_are_distinct(client):
    library = get_settings().library_dir
    _audio(library / "short.wav")
    (library / "broken.mp3").write_bytes(b"not audio")
    (library / "outside.wav").symlink_to(library / "short.wav")
    with (library / "huge.wav").open("wb") as fp:
        fp.truncate(care._MAX_FILE + 1)
    async with session_scope() as s:
        s.add_all([_track("short.wav", seconds=48), _track("broken.mp3"), _track("outside.wav"),
                   _track("../outside.wav"), _track("huge.wav")])
    page = (await client.post(API + "/scan", json={})).json()
    short, broken, link, escaped, huge = page["findings"]
    assert set(short["issues"]) == {"truncated", "lyrics", "cover"}
    assert "0:08" in short["duration"] and "0:48" in short["duration"]
    assert broken["issues"] == ["damaged"]
    assert link["issues"] == escaped["issues"] == ["unavailable"]
    assert huge["issues"] == ["skipped"]


async def test_changes_require_fresh_confirmation_and_only_evict_generated_copies(client):
    cfg = get_settings()
    source = cfg.library_dir / "song.opus"
    source.write_bytes(b"original")
    cache = cfg.staging_dir / listen.LOCAL_DIR
    copy = cache / listen._local_name("saved") / "source.mp3"
    opus = light.copy_path(light.key_of("saved"))
    for path in (copy, opus):
        path.parent.mkdir(parents=True)
        with path.open("wb") as fp:
            fp.truncate(65 * storage.MIB)
    (cache / "not-a-cache").mkdir()
    (cache / "not-a-cache" / "live.mp3").write_bytes(b"keep")
    (light.root() / "original.opus").write_bytes(b"keep")
    (cache / listen._local_name("link")).symlink_to(cfg.library_dir, target_is_directory=True)
    (light.root() / (light.key_of("link") + ".opus")).symlink_to(source)
    for name in ("2000-01-01", "other", date.today().isoformat()):
        folder = cfg.trash_dir / name
        folder.mkdir()
        (folder / "recording").write_bytes(b"trash")
        os.utime(folder, (1, 1))
    (cfg.trash_dir / "2000-01-02").symlink_to(cfg.library_dir, target_is_directory=True)
    info = (await client.get(API + "/disk")).json()
    assert info["usage"]["library"]["bytes"] == len(b"original")
    assert info["usage"]["trash"]["bytes"] == 3 * len(b"trash")
    assert info["usage"]["stream"]["bytes"] == info["usage"]["light"]["bytes"] == 65 * storage.MIB + 4
    limits = {"stream_mib": 64, "light_mib": 64, "trash_days": 7}
    body = {"previous": info["limits"], "limits": limits}
    assert (await client.post(API + "/limits", json=body)).status_code == 422
    body["confirm"] = "apply-retention"
    for invalid in ({"trash_days": 0}, {"trash_days": True}, {"stream_mib": -1}, {"light_mib": 65537}):
        assert (await client.post(API + "/limits", json={**body, "limits": {**limits, **invalid}})).status_code == 422
    assert storage.read_limits() is None
    assert (await client.post(API + "/limits", json=body)).status_code == 200
    assert (await client.post(API + "/limits", json=body)).status_code == 409
    assert (await client.get(API + "/disk")).json()["limits"] == limits
    assert copy.exists() and opus.exists() and (cfg.trash_dir / "2000-01-01").is_dir()
    await listen.trim_cache()
    await light.trim_cache()
    assert not copy.exists() and not opus.exists()
    assert (cache / "not-a-cache" / "live.mp3").read_bytes() == b"keep"
    assert (light.root() / "original.opus").read_bytes() == b"keep"
    assert storage.purge_expired_trash() == 1
    assert not (cfg.trash_dir / "2000-01-01").exists()
    assert (cfg.trash_dir / "other").exists() and (cfg.trash_dir / date.today().isoformat()).exists()
    assert source.read_bytes() == b"original"


async def test_low_space_and_redirected_storage_roots(client, monkeypatch):
    cfg = get_settings()
    monkeypatch.setattr(shutil, "disk_usage", lambda path: SimpleNamespace(
        free=(10 if path == cfg.music_root else 1024) * storage.MIB, total=10_000 * storage.MIB))
    # Even a cache-shaped name in the original library is not a cache when the root has been redirected.
    source = cfg.library_dir / (light.key_of("original") + ".opus")
    source.write_bytes(b"music")
    light.root().symlink_to(cfg.library_dir, target_is_directory=True)
    cfg.trash_dir.rmdir()
    cfg.trash_dir.symlink_to(cfg.library_dir, target_is_directory=True)
    dated = cfg.library_dir / "2001-01-01"
    dated.mkdir()
    os.utime(dated, (1, 1))
    info = (await client.get(API + "/disk")).json()
    assert info["disk"]["music"]["status"] == "low" and info["disk"]["data"]["status"] == "ok"
    assert info["usage"]["light"]["partial"] and info["usage"]["trash"]["partial"]
    light.prune(light.root(), 0)
    assert storage.purge_expired_trash() == 0
    assert dated.exists() and source.read_bytes() == b"music"


async def test_failed_policy_read_never_falls_back_to_shorter_retention(client):
    cfg = get_settings()
    folder = cfg.trash_dir / "2001-01-01"
    folder.mkdir()
    old = time.time() - 100 * 86400
    os.utime(folder, (old, old))
    (cfg.data_dir / "library-limits.json").write_bytes(b"{}")
    assert (await client.get(API + "/disk")).status_code == 503
    with pytest.raises(ValidationError):
        storage.purge_expired_trash()
    assert folder.exists()
