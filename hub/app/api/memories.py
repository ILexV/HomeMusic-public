"""My music archive. No server-side copy of plays and no implicit playlist publication."""
from __future__ import annotations

from datetime import date
from typing import Annotated
from uuid import uuid4

from fastapi import APIRouter, Depends, HTTPException, Request, Response
from pydantic import BaseModel, ConfigDict, Field, StringConstraints
from sqlalchemy import select
from sqlalchemy.dialects.sqlite import insert

from app import memories
from app.api.medialib import nd_call
from app.auth import current_user
from app.config import get_settings
from app.db import session_scope
from app.insights.analytics import local
from app.models import ListenerOption, Track, User, utcnow


def _private(response: Response) -> None:
    response.headers["Cache-Control"] = "private, no-store"


router = APIRouter(prefix="/api/memories", tags=["memories"], dependencies=[Depends(_private)])
KEY = "memories"
PERIOD_LIMIT = 24
Name = Annotated[str, StringConstraints(strip_whitespace=True, min_length=1, max_length=64, pattern=r"^[^\x00-\x1f]+$")]


class Selection(BaseModel):
    model_config = ConfigDict(extra="forbid")
    start: date
    end: date

    def check(self, today: date):
        if not date(1900, 1, 1) <= self.start <= self.end <= today:
            raise HTTPException(400, "Проверьте даты: с 1900 года по сегодня, начало не позже конца.")


class Period(Selection):
    name: Name


class Playlist(BaseModel):
    model_config = ConfigDict(extra="forbid")
    name: Name
    song_ids: list[Annotated[str, Field(min_length=1, max_length=64)]] = Field(min_length=1, max_length=memories.LIST_LIMIT)


async def _read(request: Request, user: User, selection: Selection | None = None):
    zone, now = get_settings().timezone, utcnow()
    if selection:
        selection.check(local(now, zone).date())
    # Only on demand; don't let simultaneous refreshes multiply large history reads.
    active = getattr(request.app.state, "reading_memories", set())
    if user.id in active or len(active) >= 2:
        raise HTTPException(429, "Архив уже занят. Обновите через несколько секунд.")
    request.app.state.reading_memories = active
    active.add(user.id)
    try:
        async with session_scope() as s:
            if selection:
                return await memories.report(s, user.id, now, zone, selection.start, selection.end)
            report = await memories.report(s, user.id, now, zone)
            state = await s.get(ListenerOption, (user.id, KEY))
            report["periods"] = state.value["periods"] if state else []
            return report
    except memories.DenseRange as exc:
        raise HTTPException(422, "Слишком много событий. Укажите более короткий период.") from exc
    finally:
        active.remove(user.id)


@router.get("")
async def overview(request: Request, user: User = Depends(current_user)):
    return await _read(request, user)


@router.post("/range")
async def selection(request: Request, body: Selection, user: User = Depends(current_user)):
    return await _read(request, user, body)


async def _change(user_id, *, add: Period | None = None, remove: str | None = None):
    async with session_scope() as s:
        # Take SQLite's write lock before reading the list: concurrent changes must not lose a period.
        await s.execute(insert(ListenerOption).values(user_id=user_id, key=KEY, value={"periods": []})
                        .on_conflict_do_nothing())
        state = await s.get(ListenerOption, (user_id, KEY))
        periods = state.value["periods"]
        if add:
            if any(p["name"].casefold() == add.name.casefold() for p in periods):
                raise HTTPException(409, "Период с таким названием уже есть.")
            if len(periods) >= PERIOD_LIMIT:
                raise HTTPException(409, "Сохранено 24 периода. Уберите один перед добавлением.")
            periods = [{"id": uuid4().hex, **add.model_dump(mode="json")}, *periods]
        else:
            periods = [item for item in periods if item["id"] != remove]
            if len(periods) == len(state.value["periods"]):
                raise HTTPException(404, "Период уже удалён. Обновите архив.")
        state.value = {"periods": periods}
        return state.value


@router.post("/periods")
async def save(body: Period, user: User = Depends(current_user)):
    body.check(local(utcnow(), get_settings().timezone).date())
    return await _change(user.id, add=body)


@router.delete("/periods/{period_id}")
async def forget(period_id: str, user: User = Depends(current_user)):
    return await _change(user.id, remove=period_id)


@router.post("/playlist")
async def playlist(body: Playlist, user: User = Depends(current_user)):
    # Save exactly the preview in one Navidrome operation; never create an empty playlist first.
    async with session_scope() as s:
        ids = set(await s.scalars(select(Track.nd_song_id).where(Track.nd_song_id.in_(body.song_ids))))
    if len(ids) != len(body.song_ids):
        raise HTTPException(409, "Состав библиотеки изменился. Обновите архив.")
    created = await nd_call(user, lambda nd: nd.create_playlist(body.name, body.song_ids))
    if not created.get("id") or created.get("songCount") != len(body.song_ids):
        raise HTTPException(502, "Не удалось подтвердить состав. Проверьте плейлисты перед повтором.")
    return {"id": created["id"], "count": len(body.song_ids)}
