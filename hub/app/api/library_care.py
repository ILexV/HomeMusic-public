"""Administrator-only, read-only media diagnostics and explicit retention changes."""
from __future__ import annotations

import asyncio
import secrets
import time
from dataclasses import dataclass, field
from typing import Literal

from fastapi import APIRouter, Depends, HTTPException, Request
from pydantic import BaseModel, ConfigDict, Field
from sqlalchemy import func, select
from sqlalchemy.orm import load_only

from app.auth import admin_user
from app.db import session_scope
from app.library import care, storage
from app.models import Track, User

router = APIRouter(prefix="/api/admin/library-care", tags=["admin"], dependencies=[Depends(admin_user)])
_BATCH = 16


class ChangeLimits(BaseModel):
    model_config = ConfigDict(extra="forbid")

    previous: storage.Limits
    limits: storage.Limits
    confirm: Literal["apply-retention"]


@router.get("/disk")
async def disk(request: Request):
    state = request.app.state
    if getattr(state, "measuring_library", False):
        raise HTTPException(409, "Подсчёт уже идёт. Обновите через несколько секунд.")
    state.measuring_library = True
    try:
        return await asyncio.to_thread(storage.overview)
    except (OSError, ValueError) as exc:
        raise HTTPException(503, "Не удалось прочитать настройки хранения на Хабе") from exc
    finally:
        state.measuring_library = False


@router.post("/limits")
async def change_limits(body: ChangeLimits):
    try:
        saved = await asyncio.to_thread(storage.save_limits, body.previous, body.limits)
    except (OSError, ValueError) as exc:
        raise HTTPException(503, "Не удалось сохранить настройки хранения на Хабе") from exc
    if not saved:
        raise HTTPException(409, "Настройки уже изменены. Обновите данные и проверьте лимиты.")
    return {"limits": body.limits}


class ScanIn(BaseModel):
    model_config = ConfigDict(extra="forbid")

    cursor: str = Field(default="", max_length=64)


@dataclass
class _Scan:
    total: int
    last: int
    after: int = 0
    processed: int = 0
    cursor: str = ""
    index: care.Index = field(default_factory=care.Index)


@router.post("/scan")
async def scan(request: Request, body: ScanIn, user: User = Depends(admin_user)):
    """One bounded page, only while a client is asking. No background job to leak across accounts or shutdown."""
    state = request.app.state
    if getattr(state, "scanning_library", False):
        raise HTTPException(409, "Хаб уже проверяет записи. Повторите через несколько секунд.")
    state.scanning_library = True
    try:
        scans: dict[int, _Scan] = getattr(state, "library_scans", {})
        state.library_scans = scans
        task = scans.get(user.id)
        if body.cursor and (not task or body.cursor != task.cursor):
            raise HTTPException(409, "Проверка устарела. Начните заново.")
        async with session_scope() as session:
            if not body.cursor:
                count, last = (await session.execute(select(func.count(Track.id), func.max(Track.id)))).one()
                task = _Scan(count, last or 0)
            assert task is not None
            query = (select(Track).where(Track.id > task.after, Track.id <= task.last)
                     .options(load_only(Track.id, Track.artist, Track.title, Track.duration_s, Track.path))
                     .order_by(Track.id).limit(_BATCH + 1))
            tracks = (await session.scalars(query)).all()
        # Do not retain a DB connection while decoding. Remove an in-flight index so an interrupted page cannot
        # accidentally compare a track to itself when retried. Retain at most two admins' paused scans.
        scans.pop(user.id, None)
        if len(scans) >= 2:
            scans.pop(next(iter(scans)))
        deadline = time.monotonic() + 7
        findings = []
        for track in tracks[:_BATCH]:
            row = await care.inspect(track, task.index)
            if row["issues"]:
                findings.append(row)
            task.processed += 1
            task.after = track.id
            if time.monotonic() >= deadline:
                break
        if tracks and task.after < tracks[-1].id:
            task.cursor = secrets.token_urlsafe(16)
            scans[user.id] = task
        else:
            task.cursor = ""
        return {"processed": task.processed, "total": task.total, "cursor": task.cursor,
                "comparison_window": care.INDEX_SIZE, "findings": findings}
    except OSError as exc:
        raise HTTPException(503, "Не удалось запустить ffmpeg или ffprobe на Хабе") from exc
    finally:
        state.scanning_library = False
