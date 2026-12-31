"""Short auditions are read-only. Only explicit saves update the user's list."""
from __future__ import annotations

import asyncio
from typing import Annotated
from urllib.parse import urlsplit

import httpx
from fastapi import APIRouter, Depends, HTTPException, Path, Response
from pydantic import BaseModel, Field
from sqlalchemy import select, text

from app import listen
from app.auth import current_user
from app.catalog.models import CatalogTrack
from app.config import get_settings
from app.db import session_scope
from app.mixes import moment_audio, smooth
from app.mixes.quick_discover import Card, card, excerpt_start, shortlist
from app.mixes.resolve import catalog_track, library_track
from app.models import ListenerOption, Track, User
from app.net import make_client


def _private(response: Response) -> None:
    response.headers["Cache-Control"] = "private, no-store"


router = APIRouter(prefix="/api/discover", tags=["discover"], dependencies=[Depends(_private)])
KEY = "discover"
MAX_LATER = 100
Ref = Annotated[str, Field(pattern=r"^(nd:[^\s/]+|dz:[0-9]+)$", max_length=67)]
_active: set[int] = set()
_covers = asyncio.Semaphore(3)


class Request(BaseModel):
    avoid: list[Ref] = Field(default_factory=list, max_length=200)
    private_mode: bool = False
    turn: int = Field(default=0, ge=0, le=2**32 - 1)


class Save(BaseModel):
    ref: Ref
    saved: bool


class Excerpt(BaseModel):
    ref: Ref
    seconds: int = Field(ge=15, le=30)


async def _song(ref: str) -> CatalogTrack:
    if ref.startswith("nd:"):
        async with session_scope() as s:
            tr = await s.scalar(select(Track).where(Track.nd_song_id == ref[3:]).order_by(Track.id.desc()).limit(1))
            track = library_track(tr) if tr else None
    else:
        track = await catalog_track(ref)
        if track and track.ref != ref:
            track = None
    if not track or not track.duration_s or not 30 <= track.duration_s <= moment_audio.MAX_SECONDS:
        raise HTTPException(404, "Запись для фрагмента недоступна. Попробуйте другой трек.")
    return track


def _list(row: ListenerOption | None) -> list[Card]:
    return [Card.model_validate(item) for item in row.value["later"]] if row else []


@router.get("/later")
async def later(user: User = Depends(current_user)) -> list[Card]:
    async with session_scope() as s:
        return _list(await s.get(ListenerOption, (user.id, KEY)))


@router.put("/later")
async def save(body: Save, user: User = Depends(current_user)) -> list[Card]:
    # Never trust display data from the client. Retain the small server snapshot
    # so that even an unavailable song can still be identified and removed.
    track = await _song(body.ref) if body.saved else None
    async with session_scope() as s:
        # Serialize the read/modify/write even for simultaneous first saves.
        await s.execute(text("BEGIN IMMEDIATE"))
        row = await s.get(ListenerOption, (user.id, KEY))
        items = _list(row)
        exists = any(item.ref == body.ref for item in items)
        if exists == body.saved:
            return items
        if track:
            if len(items) >= MAX_LATER:
                raise HTTPException(409, f"Уже отложено {MAX_LATER} треков. Сначала уберите один из них.")
            nd = body.ref[3:] if body.ref.startswith("nd:") else None
            items.insert(0, card(track, "Вы сохранили этот трек на потом", nd))
        else:
            items = [item for item in items if item.ref != body.ref]
        value = {"later": [item.model_dump() for item in items]}
        if row:
            row.value = value
        else:
            s.add(ListenerOption(user_id=user.id, key=KEY, value=value))
        return items


@router.post("")
async def discover(body: Request, user: User = Depends(current_user)):
    if user.id in _active or len(_active) >= 3:
        raise HTTPException(429, "Уже идёт подборка. Повторите чуть позже.")
    _active.add(user.id)
    try:
        async with asyncio.timeout(18):
            saved = await later(user)
            avoid = set(body.avoid) | {item.ref for item in saved}
            tracks, notice = await shortlist(user.id, avoid, body.private_mode, body.turn)
            return {"tracks": tracks, "later": saved, "notice": notice}
    except TimeoutError as exc:
        raise HTTPException(503, "Хаб не успел собрать подборку. Попробуйте ещё раз.") from exc
    finally:
        _active.discard(user.id)


@router.post("/excerpt")
async def excerpt(body: Excerpt, user: User = Depends(current_user)):
    try:
        async with asyncio.timeout(12):
            song = await _song(body.ref)
            if body.ref.startswith("dz:"):
                states = await listen.prepare_wave(user.id, {body.ref: song.duration_s}, timeout_s=3, preview=True)
                if states[body.ref] != "ready":
                    raise HTTPException(409, "Полная запись пока недоступна. Попробуйте ещё раз позже.")
            source = (await smooth.sources(user.id, [body.ref])).get(body.ref)
            if not source:
                raise HTTPException(404, "Нет доступной полной записи для анализа.")
            bins = await moment_audio.envelope(source)
            if not bins:
                raise HTTPException(503, "Не удалось разобрать звук. Повторите запрос или выберите другой трек.")
            if (abs(len(bins) - song.duration_s) > get_settings().cfg.matching.duration_tolerance_s + 1
                    or (await smooth.sources(user.id, [body.ref])).get(body.ref) != source):
                raise HTTPException(409, "Запись изменилась или неполная. Обновите подборку.")
            if len(bins) > song.duration_s:
                del bins[song.duration_s:]
            start = excerpt_start(bins, body.seconds)
            if start is None:
                raise HTTPException(422, "В записи нет подходящего звукового фрагмента.")
            return {"ref": body.ref, "start_s": start, "seconds": body.seconds}
    except TimeoutError as exc:
        raise HTTPException(503, "Анализ фрагмента занял слишком много времени. Повторите запрос.") from exc


@router.get("/cover/{track_id}")
async def cover(track_id: Annotated[str, Path(pattern=r"^[0-9]{1,32}$")], user: User = Depends(current_user)):
    # Catalog art goes through the Hub: no listener IP, credentials or arbitrary
    # remote image URL ever reach a third-party host from the desktop.
    try:
        async with asyncio.timeout(5), _covers:
            song = await _song(f"dz:{track_id}")
            url = song.cover_small_url or song.cover_url
            if url and urlsplit(url).scheme == "https" and urlsplit(url).netloc.endswith(".dzcdn.net"):
                async with make_client(timeout=4) as client, client.stream("GET", url, follow_redirects=False) as r:
                    mime = r.headers.get("content-type", "").partition(";")[0].lower()
                    if r.status_code == 200 and mime in {"image/jpeg", "image/png"}:
                        data = bytearray()
                        async for chunk in r.aiter_bytes(65536):
                            if len(data) + len(chunk) > 2_000_000:
                                raise HTTPException(413, "Слишком большая обложка")
                            data.extend(chunk)
                        return Response(bytes(data), media_type=mime, headers={
                            "Cache-Control": "private, no-store", "X-Content-Type-Options": "nosniff",
                        })
    except (TimeoutError, httpx.HTTPError) as exc:
        raise HTTPException(502, "Сервис обложек недоступен.") from exc
    raise HTTPException(404, "Нет обложки в каталоге.")
