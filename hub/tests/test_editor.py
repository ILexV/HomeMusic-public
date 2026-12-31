"""Edit real temporary tagged audio and verify the files and Hub together, including rollback."""
import shutil
import subprocess
from datetime import timedelta
from types import SimpleNamespace

import httpx
import mutagen
import pytest
from fastapi import FastAPI
from mutagen.id3 import TXXX
from sqlalchemy import select

from app.api import editor, library
from app.config import get_settings
from app.db import dispose, init_engine, session_scope
from app.library import editor_files, tagger
from app.library.importer import ImportSpec, import_file
from app.matching.normalize import fingerprint
from app.models import Album, Job, PlayEvent, Session, Track, User, utcnow
from app.security import hash_token
from tests.support import app_client
from tests.test_tagger import make_wav, png_bytes


@pytest.fixture
async def fixture(hub_env, db_file, monkeypatch):
    cfg = get_settings()
    cfg.library_dir.mkdir(parents=True)
    app = FastAPI()
    app.include_router(editor.router)
    app.include_router(library.router)
    monkeypatch.setattr(editor, "_pending", editor.OrderedDict())
    monkeypatch.setattr(editor, "_covers", editor.OrderedDict())
    init_engine(db_file)
    paths = []
    try:
        async with session_scope() as s:
            for name in ("admin", "other", "listener"):
                user = User(nd_username=name, nd_password_enc="unused", is_admin=name != "listener")
                s.add(user)
                await s.flush()
                s.add(Session(id=hash_token(name), user_id=user.id, expires_at=utcnow() + timedelta(days=1)))
            for n, artist in enumerate(("Кино feat. Гость", "Гость & КИНО"), 1):
                spec = ImportSpec(artist=artist, title=f"Трек {n}", album="Диск", album_artist="Кино", year=2000,
                                  artists=["Кино", "Гость"] if n == 1 else ["Гость", "КИНО"],
                                  deezer_track_id=str(100 + n), deezer_album_id="100", isrc="US1231234567")
                track = await import_file(s, make_wav(hub_env / f"{n}.wav", seconds=0.1), spec)
                track.nd_song_id = f"nd{n}"
                paths.append(cfg.library_dir / track.path)
                audio = mutagen.File(paths[-1])
                audio.tags.add(TXXX(encoding=3, desc="PRIVATE_METRIC", text=["original"]))
                audio.save()
            s.add(PlayEvent(user_id=1, event_id="heart", kind="like", ts=utcnow(), nd_song_id="nd1", client="desktop"))
        async with app_client(app, login=None) as c:
            c.cookies.set("hm_session", "admin")
            yield c, paths
    finally:
        await dispose()


async def preview(c, ids=(1, 2), **kwargs):
    response = await c.post("/api/editor/preview", json={"ids": list(ids), **kwargs})
    assert response.status_code == 200, response.text
    return response.json()


async def confirm(c, plan, action="apply"):
    return await c.post("/api/editor/confirm", json={"token": plan["token"], "confirm": action})


async def test_merge_keeps_credits_ids_and_undo_restores_bytes(fixture):
    c, paths = fixture
    originals = [p.read_bytes() for p in paths]
    ids = [tagger.read_tags(p)["homemusic_track_id"] for p in paths]
    results = (await c.post("/api/editor/search", json={"query": "кино диск"})).json()["rows"]
    assert [item["id"] for item in results] == [1, 2] and "path" not in results[0]
    plan = await preview(c, artist="Kino", aliases=["Кино"], album="Издание", year=1990, genre="Рок")
    assert "Kino feat. Гость" in plan["rows"][0]["detail"] and [p.read_bytes() for p in paths] == originals
    assert (await confirm(c, plan)).status_code == 200
    assert (await confirm(c, plan)).status_code == 409
    async with session_scope() as s:
        for i, new_name in enumerate(("Kino feat. Гость", "Гость & Kino")):
            tags = tagger.read_tags(paths[i])
            track = await s.get(Track, i + 1)
            assert track.artist == tags["artist"] == new_name
            assert tags["artists"] == (["Kino", "Гость"] if i == 0 else ["Гость", "Kino"])
            assert tags["album"] == track.album == "Издание" and tags["album_artist"] == "Kino"
            assert tags["year"] == track.year == 1990 and tags["genre"] == track.genre == "Рок"
            assert track.fingerprint == fingerprint(new_name, track.title)
            assert track.uid == tags["homemusic_track_id"] == ids[i] and track.nd_song_id == f"nd{i + 1}"
            assert mutagen.File(paths[i]).tags["TXXX:PRIVATE_METRIC"].text == ["original"]
        assert (await s.get(Album, 1)).title == "Издание"
        assert await s.scalar(select(Job.id).where(Job.kind == "nd_scan"))
        assert (await s.get(PlayEvent, 1)).nd_song_id == "nd1"
    saved = (await c.get("/api/editor/undo")).json()
    c.cookies.set("hm_session", "other")
    assert (await confirm(c, saved, "undo")).status_code == 409
    c.cookies.set("hm_session", "admin")
    assert (await confirm(c, saved, "undo")).status_code == 200
    assert [p.read_bytes() for p in paths] == originals
    async with session_scope() as s:
        assert (await s.get(Album, 1)).title == "Диск"
        assert (await s.get(Track, 1)).artist == "Кино feat. Гость"


async def test_confirmation_scoped_and_stale_changes_rejected(fixture):
    c, paths = fixture
    originals = [p.read_bytes() for p in paths]
    assert (await c.post("/api/editor/preview", json={"ids": [1], "album": "Чужой"})).status_code == 409
    assert (await c.post("/api/editor/preview", json={"ids": [1], "path": "anything"})).status_code == 422
    plan = await preview(c, genre="Рок")
    c.cookies.set("hm_session", "listener")
    assert (await confirm(c, plan)).status_code == 403
    c.cookies.set("hm_session", "other")
    assert (await confirm(c, plan)).status_code == 409
    c.cookies.set("hm_session", "admin")
    paths[1].touch()
    assert (await confirm(c, plan)).status_code == 409
    assert [p.read_bytes() for p in paths] == originals
    paths[1].unlink()
    paths[1].symlink_to(paths[0])
    assert (await c.post("/api/editor/preview", json={"ids": [2], "genre": "Рок"})).status_code == 409


async def test_wrong_song_detaches_false_catalog_id_and_blocks_stale_undo(fixture):
    c, paths = fixture
    plan = await preview(c, ids=[1], correction=True, title="Настоящая песня", artist="Артист")
    assert (await confirm(c, plan)).status_code == 200
    tags = tagger.read_tags(paths[0])
    assert not tags["deezer_track_id"] and not tags["isrc"] and tags["deezer_album_id"] == 100
    assert tags["artist"] == "Артист feat. Гость" and tags["title"] == "Настоящая песня"
    async with session_scope() as s:
        track = await s.get(Track, 1)
        assert not track.deezer_track_id and not track.isrc and track.nd_song_id == "nd1"
        track.title = "Конкурентное изменение"
    saved = (await c.get("/api/editor/undo")).json()
    assert (await confirm(c, saved, "undo")).status_code == 409
    assert tagger.read_tags(paths[0])["title"] == "Настоящая песня"


async def test_scan_link_after_edit_survives_undo_and_ambiguous_ids_fail_closed(fixture):
    c, _ = fixture
    async with session_scope() as s:
        (await s.get(Track, 1)).nd_song_id = None
    plan = await preview(c, ids=[1], genre="Рок")
    assert (await confirm(c, plan)).status_code == 200
    async with session_scope() as s:
        (await s.get(Track, 1)).nd_song_id = "new-link"
    saved = (await c.get("/api/editor/undo")).json()
    assert (await confirm(c, saved, "undo")).status_code == 200
    async with session_scope() as s:
        assert (await s.get(Track, 1)).nd_song_id == "new-link"
        (await s.get(Track, 2)).nd_song_id = "new-link"
    assert (await c.post("/api/editor/preview", json={"ids": [1], "genre": "Рок"})).status_code == 409


async def test_second_publish_failure_restores_entire_batch(fixture, monkeypatch):
    c, paths = fixture
    originals = [p.read_bytes() for p in paths]
    plan = await preview(c, genre="Рок")
    replace = editor_files.os.replace

    def fail_second(src, dest, **kwargs):
        if str(src).endswith("1.new"):
            raise OSError("no space")
        replace(src, dest, **kwargs)

    monkeypatch.setattr(editor_files.os, "replace", fail_second)
    assert (await confirm(c, plan)).status_code == 409
    assert [p.read_bytes() for p in paths] == originals
    async with session_scope() as s:
        assert not (await s.get(Track, 1)).genre and not await s.scalar(select(Job.id))


async def test_cover_search_embeds_full_resolution_and_serves_after_rename(fixture, monkeypatch):
    c, paths = fixture
    png = png_bytes((1000, 1000))

    async def search(*args, **kwargs):
        return SimpleNamespace(albums=[SimpleNamespace(cover_url="https://cdn.dzcdn.net/cover.jpg", title="Диск", artist="Кино")])

    def client(**kwargs):
        return httpx.AsyncClient(transport=httpx.MockTransport(lambda _: httpx.Response(200, content=png,
                                                                                      headers={"Content-Type": "image/png"})))

    monkeypatch.setattr(editor.svc, "deezer", SimpleNamespace(search=search))
    monkeypatch.setattr(editor, "make_client", client)
    cover = (await c.post("/api/editor/covers", json={"query": "Кино"})).json()["covers"][0]
    assert "1000 × 1000" in cover["label"]
    change = await preview(c, cover=cover["key"], album="Новый альбом")
    assert (await confirm(c, change)).status_code == 200
    sidecar = paths[0].parent / "cover.jpg"
    assert sidecar.read_bytes() == tagger.read_cover(paths[1]) == (await c.get("/api/library/albums/1/cover")).content
    assert (await c.get("/api/library/albums/1")).json()["has_cover"]
    assert (await confirm(c, (await c.get("/api/editor/undo")).json(), "undo")).status_code == 200
    assert not sidecar.exists() and not tagger.read_cover(paths[0])


async def test_full_display_alias_cannot_delete_guest_and_low_disk_never_writes(fixture, monkeypatch):
    c, paths = fixture
    first = paths[0].read_bytes()
    bad = {"ids": [1], "artist": "Kino", "aliases": ["Кино feat. Гость"]}
    assert (await c.post("/api/editor/preview", json=bad)).status_code == 409
    plan = await preview(c, ids=[1], artist="Kino")
    monkeypatch.setattr(editor_files.shutil, "disk_usage", lambda _: SimpleNamespace(free=1))
    assert (await confirm(c, plan)).status_code == 507
    assert paths[0].read_bytes() == first and not (await c.get("/api/editor/undo")).is_success


async def test_mismatched_uid_and_escaped_album_cover(fixture, tmp_path):
    c, paths = fixture
    tagger.update_tags(paths[0], track_uid="different")
    assert (await c.post("/api/editor/preview", json={"ids": [1], "genre": "Рок"})).status_code == 409
    (tmp_path / "cover.jpg").write_bytes(b"outside")
    async with session_scope() as s:
        (await s.get(Album, 1)).cover_path = "../../cover.jpg"
    assert (await c.get("/api/library/albums/1/cover")).status_code == 404


@pytest.mark.skipif(not shutil.which("ffmpeg"), reason="ffmpeg required")
@pytest.mark.parametrize(("ext", "codec"), [("mp3", "libmp3lame"), ("flac", "flac"), ("m4a", "aac"), ("opus", "libopus")])
def test_staged_tag_update_keeps_identity_and_changes_only_requested_fields(tmp_path, ext, codec):
    audio = tmp_path / f"track.{ext}"
    subprocess.run(["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i", "sine=duration=0.1", "-c:a", codec, str(audio)],
                   check=True, timeout=5)
    tags = tagger.TagData(title="Трек", artist="Тест", track_uid="song", album_uid="album", isrc="TEST",
                          deezer_track_id=123, artists=["Тест", "Гость"], genre="Рок")
    tagger.write_tags(audio, tags)
    staged = tmp_path / "0.new"
    audio.rename(staged)
    cover = tagger.prepare_cover(png_bytes())
    editor_files._patch(staged, {"ISRC": None, "DEEZER_TRACK_ID": None, "TITLE": ["Другой"]}, cover)
    written = tagger.read_tag_fields(staged)
    assert written["track_uid"] == "song" and written["album_uid"] == "album"
    assert written["cover"] == cover and written["artists"] == ["Тест", "Гость"]
    assert written["title"] == "Другой" and written["genre"] == "Рок"
    assert "isrc" not in written and "deezer_track_id" not in written
