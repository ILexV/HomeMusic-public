"""Administrator-only, preview-bound collection edits and per-account last-batch undo."""
from __future__ import annotations

import asyncio
import logging
import secrets
import time
from collections import OrderedDict
from copy import deepcopy
from io import BytesIO
from pathlib import PurePosixPath
from typing import Literal
from urllib.parse import urlsplit

import httpx
import mutagen
from fastapi import APIRouter, Depends, HTTPException
from PIL import Image
from pydantic import BaseModel, ConfigDict, Field
from sqlalchemy import String, cast, func, or_, select, text
from sqlalchemy.exc import SQLAlchemyError

from app.auth import admin_user
from app.catalog.deezer import DeezerError
from app.db import session_scope
from app.events import bus
from app.jobs.downloads import enqueue_scan
from app.jobs.queue import notify
from app.library import editor_files as files
from app.library import editor_plan as planner
from app.library import tagger
from app.library.importer import library_lock
from app.models import Album, ListenerOption, Track, User
from app.net import make_client
from app.services import svc

router = APIRouter(prefix="/api/editor", tags=["editor"])
log = logging.getLogger(__name__)
_UNDO = "editor.undo"
_pending: OrderedDict[int, dict] = OrderedDict()
_covers: OrderedDict[int, dict] = OrderedDict()


class Search(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    query: str = Field(default="", max_length=512)
    song_id: str | None = Field(default=None, max_length=64, min_length=1)
    album_id: planner.TrackId | None = None
    offset: int = Field(default=0, ge=0, le=2**31 - 1)


class CoverSearch(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    query: planner.Text


class Confirmation(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    token: planner.Token
    confirm: Literal["apply", "undo"]


@router.post("/search")
async def search(body: Search, user: User = Depends(admin_user)):
    stmt = select(Track).order_by(Track.album_id.desc(), Track.disc_no, Track.track_no, Track.id)
    if body.album_id:
        stmt = stmt.where(Track.album_id == body.album_id)
    elif body.song_id:
        stmt = stmt.where(Track.nd_song_id == body.song_id)
    else:
        columns = (Track.artist, Track.title, Track.album, Track.album_artist, Track.genre, cast(Track.year, String))
        words = body.query.casefold().split()
        if len(words) > 12:
            raise HTTPException(422, "Для поиска в коллекции укажите до 12 слов.")
        for word in words:
            stmt = stmt.where(or_(*(func.unicode_casefold(col).contains(word, autoescape=True) for col in columns)))
    async with session_scope() as session:
        items = list(await session.scalars(stmt.offset(body.offset).limit(planner.MAX_TRACKS + 1)))
        rows = [{"id": t.id, "album_id": t.album_id, "artist": t.artist, "title": t.title, "album": t.album,
                 "genre": t.genre, "year": t.year, "seconds": t.duration_s} for t in items[:planner.MAX_TRACKS]]
        return {"rows": rows, "more": len(items) > len(rows)}


def _remember(cache: OrderedDict, user_id: int, value: dict) -> None:
    cache[user_id] = value
    cache.move_to_end(user_id)
    if len(cache) > 8:
        cache.popitem(last=False)


def _prepare(data: bytes, name: str) -> dict:
    with Image.open(BytesIO(data)) as image:
        if min(image.size) < 800 or max(image.size) > 3000:
            raise ValueError("unsupported dimensions")
    jpeg = tagger.prepare_cover(data, max_px=2000)
    with Image.open(BytesIO(jpeg)) as image:
        label = f"{name} · {image.width} × {image.height}"
        thumbnail = image.convert("RGB").resize((96, 96)).tobytes().hex()
    return {"label": label, "image": jpeg, "thumbnail": thumbnail, "expires": time.monotonic() + 900}


async def _download(client, album) -> dict | None:
    if not album.cover_url:
        return None
    try:
        url = urlsplit(album.cover_url)
        if url.scheme != "https" or not (url.hostname or "").endswith(".dzcdn.net"):
            return None
        async with client.stream("GET", album.cover_url, follow_redirects=False) as response:
            if response.status_code != 200 or not response.headers.get("content-type", "").startswith("image/"):
                return None
            data = bytearray()
            async for chunk in response.aiter_bytes(65536):
                if len(data) + len(chunk) > 4 * files.MIB:
                    return None
                data.extend(chunk)
            return await asyncio.to_thread(_prepare, data, f"{album.artist} — {album.title}"[:240])
    except (httpx.HTTPError, ValueError, OSError, Image.DecompressionBombError):
        return None


@router.post("/covers")
async def covers(body: CoverSearch, user: User = Depends(admin_user)):
    if not svc.deezer:
        raise HTTPException(503, "Каталог обложек сейчас недоступен.")
    try:
        async with asyncio.timeout(15):
            results = await svc.deezer.search(body.query, kinds=("album",), limit=5)
            async with make_client(timeout=7) as client:
                found = await asyncio.gather(*(_download(client, album) for album in results.albums[:5]))
    except (TimeoutError, httpx.HTTPError, DeezerError, ValueError) as exc:
        raise HTTPException(502, "Не удалось получить обложки. Попробуйте позже.") from exc
    offered = {secrets.token_hex(16): item for item in found if item}
    _remember(_covers, user.id, offered)
    return {"covers": [{"key": key, "label": item["label"], "thumbnail": item["thumbnail"]}
                       for key, item in offered.items()]}


async def _check_sidecars(session, change: dict) -> None:
    for album, prior in zip(change["after"]["albums"], change["before"]["albums"], strict=True):
        path = album["cover_path"] or prior["cover_path"]
        if not path or not any(f["path"] == path for f in change["files"]):
            continue
        folder = PurePosixPath(path).parent.as_posix() + "/"
        other = await session.scalar(select(Track.id).where(Track.path.startswith(folder, autoescape=True),
                                     Track.album_id.is_distinct_from(album["id"])).limit(1))
        shared = await session.scalar(select(Album.id).where(Album.cover_path == path, Album.id != album["id"]).limit(1))
        if other or shared:
            raise HTTPException(409, "Обложка относится сразу к нескольким альбомам. Изменение отменено.")


@router.post("/preview")
async def preview(body: planner.Change, user: User = Depends(admin_user)):
    cover = _covers.get(user.id, {}).get(body.cover)
    if body.cover and (not cover or cover["expires"] < time.monotonic()):
        raise HTTPException(409, "Выберите обложку из нового поиска.")
    async with session_scope() as session:
        before, _, _ = await planner.snapshot(session, body.ids)
        try:
            change = await asyncio.to_thread(planner.plan, before, body, cover)
        except (ValueError, OSError, mutagen.MutagenError) as exc:
            raise HTTPException(409, "Не удалось проверить файлы и метки. Проверьте доступ к библиотеке.") from exc
        await _check_sidecars(session, change)
    token = secrets.token_hex(16)
    _remember(_pending, user.id, {"token": token, "change": change, "expires": time.monotonic() + 600,
                                   "image": cover["image"] if cover else None})
    return {"token": token, "rows": change["rows"]}


@router.get("/undo")
async def undo_preview(user: User = Depends(admin_user)):
    async with session_scope() as session:
        saved = await session.get(ListenerOption, (user.id, _UNDO))
        if not saved:
            raise HTTPException(404, "У вас нет сохранённых изменений для отмены.")
        return {"token": saved.value["token"], "rows": saved.value["rows"]}


def _update(rows, before: list[dict], after: list[dict]) -> None:
    for row, old, new in zip(rows, before, after, strict=True):
        for key, value in new.items():
            if old[key] != value:
                setattr(row, key, value)


async def _commit(body: Confirmation, user_id: int) -> dict:
    undo = body.confirm == "undo"
    async with library_lock, session_scope() as session:
        previous = await session.get(ListenerOption, (user_id, _UNDO))
        old_token = previous.value["token"] if previous else None
        if undo:
            if body.token != old_token:
                raise HTTPException(409, "Отмена уже недоступна. Проверьте последнее изменение.")
            change = deepcopy(previous.value)
            change["before"], change["after"] = change["after"], change["before"]
            image = None
        else:
            pending = _pending.get(user_id)
            if not pending or pending["token"] != body.token or pending["expires"] < time.monotonic():
                raise HTTPException(409, "Откройте новый предпросмотр перед записью.")
            change, image = deepcopy(pending["change"]), pending["image"]
        ids = [track["id"] for track in change["before"]["tracks"]]
        await session.commit()
        token = secrets.token_hex(16)
        batch = files.Batch(change["files"], token)
        try:
            await asyncio.to_thread(batch.stage, image, old_token if undo else None)
            # Stage large files without blocking other SQLite writers, then compare under the write lock.
            await session.execute(text("BEGIN IMMEDIATE"))
            if not await session.scalar(select(User.is_admin).where(User.id == user_id)):
                raise HTTPException(403, "Только для администратора")
            current, tracks, albums = await planner.snapshot(session, ids)
            for track, old, new in zip(current["tracks"], change["before"]["tracks"], change["after"]["tracks"], strict=True):
                # The scan may have just linked a new import. Never undo the link itself.
                if not old["nd_song_id"]:
                    old["nd_song_id"] = new["nd_song_id"] = track["nd_song_id"]
            if current != change["before"]:
                raise HTTPException(409, files.STALE)
            await _check_sidecars(session, change)
            _update(tracks, current["tracks"], change["after"]["tracks"])
            _update(albums, current["albums"], change["after"]["albums"])
            await enqueue_scan(session)
            await session.flush()
            await asyncio.to_thread(batch.publish)
            if undo:
                await session.delete(previous)
            else:
                change["token"] = token
                if previous:
                    previous.value = change
                else:
                    session.add(ListenerOption(user_id=user_id, key=_UNDO, value=change))
            await session.commit()
        except BaseException:
            # If restoring fails, keep every remaining original for manual recovery.
            await asyncio.to_thread(batch.revert)
            await asyncio.to_thread(files.discard, token)
            raise
        if old_token:
            await asyncio.to_thread(files.discard, old_token)
        if undo:
            await asyncio.to_thread(files.discard, token)
        _pending.pop(user_id, None)
        notify()
        bus.publish(user_id, "library", {"kind": "changed", "album_id": None})
        return {"ok": True, "count": len(change["rows"])}


@router.post("/confirm")
async def confirm(body: Confirmation, user: User = Depends(admin_user)):
    # A disconnected desktop must not release the writer lock while its I/O thread is still swapping files.
    task = asyncio.create_task(_commit(body, user.id))
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError:
        await task
        raise
    except (OSError, ValueError, mutagen.MutagenError, SQLAlchemyError) as exc:
        log.exception("Editor transaction failed")
        raise HTTPException(409, "Не удалось записать изменения. Проверьте файлы, диск и доступ Хаба.") from exc
