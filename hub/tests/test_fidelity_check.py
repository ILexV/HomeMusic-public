"""In-process administration and real temporary audio; no Navidrome or provider calls."""
from __future__ import annotations

import math
import shutil
import wave
from array import array
from datetime import timedelta

import pytest
from fastapi import FastAPI
from sqlalchemy import select

from app.api import fidelity_check as api
from app.config import get_settings
from app.db import dispose, init_engine, session_scope
from app.library import fidelity_swap, tagger
from app.library.fidelity_check import edition, signal_issues
from app.library.probe import ProbeInfo, ffmpeg_bin, ffprobe_bin
from app.models import Album, Import, ImportCollection, PlayEvent, Session, Track, User, utcnow
from app.security import hash_token
from tests.support import app_client

URL = "/api/admin/fidelity-check"
DECODERS = pytest.mark.skipif(not shutil.which(ffmpeg_bin()) or not shutil.which(ffprobe_bin()), reason="ffmpeg required")


@pytest.fixture
async def client(hub_env, db_file):
    get_settings().library_dir.mkdir(parents=True)
    init_engine(db_file)
    try:
        async with session_scope() as s:
            for name in ("admin", "other", "user"):
                account = User(nd_username=name, nd_password_enc="unused", is_admin=name != "user")
                s.add(account)
                await s.flush()
                s.add(Session(id=hash_token(name), user_id=account.id, expires_at=utcnow() + timedelta(days=1)))
            s.add(Album(uid="collection", title="Альбом", album_artist="Группа"))
        app = FastAPI()
        app.include_router(api.router)
        async with app_client(app, login=None) as c:
            c.cookies.set("hm_session", "admin")
            yield c
    finally:
        await dispose()


def track(n, title="Запись", rate=32768):
    t = Track(uid=f"file-{n}", nd_song_id=f"nd-{n}", artist="Группа", title=title, album_id=1, album="Альбом",
              track_no=n, path=f"{n}.wav", fingerprint="group|song", duration_s=9, bitrate_kbps=rate // 64,
              codec="pcm_s16le", source="upload")
    path = get_settings().library_dir / t.path
    notes = ((256, 3000), (1024, 13000), (640, 6000), (384, 8000))
    pattern = b"".join(array("h", (round(amp * math.sin(math.tau * hz * i / rate)) for i in range(rate // 8))).tobytes()
                       for hz, amp in notes)
    with wave.open(str(path), "wb") as out:
        out.setparams((1, 2, rate, 0, "NONE", ""))
        out.writeframes(pattern * 18)
    tagger.write_tags(path, tagger.TagData(title=t.title, artist=t.artist, album=t.album, track_no=n,
                                           album_uid="collection", track_uid=t.uid, track_total=4))
    return t


async def test_admin_access_and_untrusted_parameters(client):
    assert (await client.post(URL + "/compare", json={"id": 1, "url": "file:///music"})).status_code == 422
    assert (await client.post(URL + "/scan", json={"path": "../outside"})).status_code == 422
    assert (await client.post(URL + "/apply", json={"token": "a" * 48})).status_code == 422
    client.cookies.set("hm_session", "user")
    for path in ("scan", "compare", "apply"):
        assert (await client.post(f"{URL}/{path}", json={})).status_code == 403


def test_signal_does_not_confuse_one_peak_with_clipping_or_a_band_cut():
    info = ProbeInfo(duration_s=10, channels=1, codec="flac", sample_rate=44100)
    data = array("h", (round(10000 * math.sin(math.tau * i * 10100 / 44100)) for i in range(8192)))
    data[100] = 32767
    assert signal_issues(data.tobytes(), info) == ["transcode"]
    issues = signal_issues(array("h", [32767, 32767, -23000, -23000] * 1000).tobytes(), info)
    assert "clipping" in issues and "distortion" in issues


@DECODERS
async def test_scan_cursor_audio_and_album_gaps(client, monkeypatch):
    monkeypatch.setattr(api, "_BATCH", 1)
    async with session_scope() as s:
        short = track(3, "Другое название")
        short.duration_s = 20
        s.add_all([track(1), short, Track(uid="bad", path="bad.wav", title="Шум", artist="Тест", fingerprint="t"),
                   Track(uid="link", path="link.wav", title="Ссылка", artist="Тест", fingerprint="s")])
    root = get_settings().library_dir
    (root / "bad.wav").write_bytes(b"damaged")
    (root / "link.wav").symlink_to(root / "1.wav")
    first = (await client.post(URL + "/scan", json={})).json()
    client.cookies.set("hm_session", "other")
    assert (await client.post(URL + "/scan", json={"cursor": first["cursor"]})).status_code == 409
    client.cookies.set("hm_session", "admin")
    page = first
    rows = []
    for _ in range(3):
        page = (await client.post(URL + "/scan", json={"cursor": page["cursor"]})).json()
        rows.extend(page["rows"])
    assert rows[0]["duplicate"] == 1 and "truncated" in rows[0]["issues"] and "2, 4" in rows[0]["missing"]
    assert rows[1]["issues"] == ["damaged"] and rows[2]["issues"] == ["unavailable"]
    assert page["cursor"] == ""


@DECODERS
async def test_swap_requires_fresh_confirmation_preserves_identity_and_restores_bytes(client):
    async with session_scope() as s:
        s.add_all([track(1, rate=8192), track(2)])
        saved = Import(user_id=1, source="yandex", method="profile")
        s.add(saved)
        await s.flush()
        s.add(ImportCollection(import_id=saved.id, kind="playlist", external_id="playlist", title="Мой список",
                               nd_playlist_id="list", nd_song_ids=["nd-2", "nd-1", "nd-1"]))
        for kind in ("like", "finish"):
            s.add(PlayEvent(user_id=1, event_id=kind, kind=kind, nd_song_id="nd-1", ts=utcnow(), client="desktop"))
    root = get_settings().library_dir
    old, better = root / "1.wav", root / "2.wav"
    originals = old.read_bytes(), better.read_bytes()
    report = (await client.post(URL + "/compare", json={"id": 1})).json()
    assert report["replace_with"] == 2 and report["token"], report
    body = {"token": report["token"], "confirm": "replace"}
    assert (await client.post(URL + "/apply", json={**body, "confirm": "restore"})).status_code == 409
    client.cookies.set("hm_session", "other")
    assert (await client.post(URL + "/apply", json=body)).status_code == 409
    client.cookies.set("hm_session", "admin")
    assert (old.read_bytes(), better.read_bytes()) == originals
    result = await client.post(URL + "/apply", json=body)
    assert result.status_code == 200, result.text
    assert (await client.post(URL + "/apply", json=body)).status_code == 409
    assert old.read_bytes() != originals[0] and better.read_bytes() == originals[1]
    assert tagger.read_tag_fields(old)["track_uid"] == "file-1"
    assert tagger.read_tag_fields(old)["track_no"] == 1
    async with session_scope() as s:
        t = await s.get(Track, 1)
        assert (t.nd_song_id, t.uid, t.path, t.bitrate_kbps) == ("nd-1", "file-1", "1.wav", 524)
        assert set(await s.scalars(select(PlayEvent.kind).where(PlayEvent.nd_song_id == t.nd_song_id))) == {"like", "finish"}
        assert await s.scalar(select(ImportCollection.nd_song_ids)) == ["nd-2", "nd-1", "nd-1"]
    undo = (await client.post(URL + "/compare", json={"id": 1})).json()
    assert undo["restore"] and undo["token"]
    result = await client.post(URL + "/apply", json={"token": undo["token"], "confirm": "restore"})
    assert result.status_code == 200, result.text
    assert (old.read_bytes(), better.read_bytes()) == originals
    async with session_scope() as s:
        assert (await s.get(Track, 1)).bitrate_kbps == 128


@DECODERS
async def test_conflict_low_space_and_ambiguous_versions_leave_original_intact(client, monkeypatch):
    async with session_scope() as s:
        s.add_all([track(1, rate=8192), track(2), track(3, "Запись (Live)")])
    root = get_settings().library_dir
    original = (root / "1.wav").read_bytes()
    for reason in ("changed", "space"):
        report = (await client.post(URL + "/compare", json={"id": 1})).json()
        assert report["replace_with"] == 2 and report["rows"][1]["edition"] == "Концерт"
        if reason == "changed":
            (root / "2.wav").touch()
        else:
            monkeypatch.setattr(fidelity_swap, "_space", lambda _: 0)
        result = await client.post(URL + "/apply", json={"token": report["token"], "confirm": "replace"})
        assert result.status_code == 409 and (root / "1.wav").read_bytes() == original
    async with session_scope() as s:
        s.add(track(4))
    assert not (await client.post(URL + "/compare", json={"id": 1})).json()["token"]
    assert edition(Track(title="Песня", album="Remastered 2020")) == "Ремастер"
    assert edition(Track(title="Песня (Ремикс)")) == "Ремикс"


@DECODERS
async def test_error_after_atomic_rename_restores_original_and_does_not_arm_undo(client, monkeypatch):
    async with session_scope() as s:
        s.add_all([track(1, rate=8192), track(2)])
    root = get_settings().library_dir
    old = root / "1.wav"
    original = old.read_bytes()
    report = (await client.post(URL + "/compare", json={"id": 1})).json()
    install = fidelity_swap.Swap.install

    def fail_after_rename(swap):
        install(swap)
        assert old.read_bytes() != original
        raise OSError("directory sync failed")

    monkeypatch.setattr(fidelity_swap.Swap, "install", fail_after_rename)
    result = await client.post(URL + "/apply", json={"token": report["token"], "confirm": "replace"})
    assert result.status_code == 503 and old.read_bytes() == original
    assert not list(root.glob("*.part"))
    async with session_scope() as s:
        assert (await s.get(Track, 1)).bitrate_kbps == 128
    check = (await client.post(URL + "/compare", json={"id": 1})).json()
    assert not check["restore"] and check["replace_with"] == 2
