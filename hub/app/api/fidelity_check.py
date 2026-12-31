"""Administrator-only collection checks. No endpoint accepts a file path or a media URL."""
from __future__ import annotations

import asyncio
import re
import secrets
import time
from dataclasses import dataclass, field
from datetime import date
from typing import Literal

from fastapi import APIRouter, Depends, HTTPException, Request, Response
from pydantic import BaseModel, ConfigDict, Field
from sqlalchemy import delete, func, or_, select
from sqlalchemy.exc import SQLAlchemyError

from app.auth import admin_user
from app.db import session_scope
from app.events import bus
from app.jobs.downloads import enqueue_scan
from app.jobs.queue import notify
from app.library import care
from app.library.fidelity_check import Measurement, measure, refusal, tagged_total
from app.library.fidelity_swap import Refused, Swap, Version, attributes
from app.library.importer import library_lock
from app.models import Album, ListenerOption, Track, User


async def _exclusive(request: Request, response: Response):
    response.headers["Cache-Control"] = "no-store"
    state = request.app.state
    if getattr(state, "audit_busy", False):
        raise HTTPException(409, "Проверка уже идёт. Повторите через несколько секунд.")
    state.audit_busy = True
    try:
        yield
    except Refused as exc:
        raise HTTPException(409, str(exc)) from exc
    except OSError as exc:
        raise HTTPException(503, "Не удалось прочитать или записать аудио. Проверьте диск и декодеры Хаба.") from exc
    except SQLAlchemyError as exc:
        raise HTTPException(503, "Не удалось сохранить изменения библиотеки. Проверьте запись повторно.") from exc
    finally:
        state.audit_busy = False


router = APIRouter(prefix="/api/admin/fidelity-check", tags=["admin"],
                   dependencies=[Depends(admin_user), Depends(_exclusive, scope="function")])
_BATCH = 12
_ALTERNATIVES = 5


class Scan(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    cursor: str = Field(default="", max_length=64)


class Compare(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    id: int = Field(gt=0, lt=2**63)
    duplicate: int | None = Field(default=None, gt=0, lt=2**63)


class Apply(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    token: str = Field(pattern=r"^[a-f0-9]{48}$")
    confirm: Literal["replace", "restore"]


@dataclass
class Progress:
    total: int
    last: int
    cursor: str = ""
    processed: int = 0
    after: int = 0
    index: care.Index = field(default_factory=care.Index)


def _key(track_id: int) -> str:
    return f"fidelity:{track_id}"


async def _gaps(result: Measurement) -> str:
    t = result.track
    if not t.album_id or not t.track_no or not 1 <= t.track_no <= 999:
        return ""
    tags = result.info.tags if result.info else {}
    total = (tags.get("tracktotal") or tags.get("totaltracks")
             or (tags.get("track") or tags.get("tracknumber", "")).partition("/")[2])
    end = int(total) if re.fullmatch(r"[1-9]\d{0,2}", total) else 0
    disc = t.disc_no or 1
    async with session_scope() as s:
        numbers = (await s.scalars(select(Track.track_no).where(
            Track.album_id == t.album_id, func.coalesce(Track.disc_no, 1) == disc,
            Track.track_no.between(1, 999)).distinct().order_by(Track.track_no))).all()
    if not numbers or t.track_no != numbers[-1]:
        return ""
    if not end and result.signature:
        end = await asyncio.to_thread(tagged_total, result)
    missing = sorted(set(range(1, max(end, numbers[-1]) + 1)).difference(numbers))
    if not missing:
        return ""
    return f"Диск {disc} · нет номеров: " + ", ".join(map(str, missing))


@router.post("/scan")
async def scan(request: Request, body: Scan, user: User = Depends(admin_user)):
    state = request.app.state
    scans = state.audit_scans = getattr(state, "audit_scans", {})
    task = scans.get(user.id)
    if body.cursor and (not task or task.cursor != body.cursor):
        raise Refused("Проверка устарела. Начните заново.")
    async with session_scope() as s:
        if not body.cursor:
            total, last = (await s.execute(select(func.count(Track.id), func.max(Track.id)))).one()
            task = Progress(total, last or 0)
        tracks = (await s.scalars(select(Track).where(Track.id > task.after, Track.id <= task.last)
                                  .order_by(Track.id).limit(_BATCH + 1))).all()
        backups = set(await s.scalars(select(ListenerOption.key).where(ListenerOption.user_id == user.id,
                                      ListenerOption.key.in_([_key(t.id) for t in tracks]))))
    scans.pop(user.id, None)
    deadline = time.monotonic() + 6
    rows = []
    for t in tracks[:_BATCH]:
        result = await measure(t)
        row = result.row()
        row["backup"] = _key(t.id) in backups
        row["missing"] = await _gaps(result)
        if result.signature and (pair := await asyncio.to_thread(task.index.add, result.signature)):
            row["duplicate"] = pair.track_id
            row["match"] = ("Звук совпадает" if pair.digest == result.signature.digest else "Похожий звук") + f": {pair.label}"
        rows.append(row)
        task.processed += 1
        task.after = t.id
        if time.monotonic() >= deadline:
            break
    task.cursor = ""
    if tracks and task.after < tracks[-1].id:
        if len(scans) >= 2:
            scans.pop(next(iter(scans)))
        task.cursor = secrets.token_hex(16)
        scans[user.id] = task
    return {"rows": rows, "processed": task.processed, "total": task.total, "cursor": task.cursor,
            "comparison_window": care.INDEX_SIZE}


@dataclass
class Ticket:
    query: Compare
    target: Version
    versions: dict[int, Version]
    source_id: int | None
    source: Version | None
    values: dict
    undo: dict | None
    token: str = field(default_factory=lambda: secrets.token_hex(24))
    expires: float = field(default_factory=lambda: time.monotonic() + 300)


async def _selection(s, body: Compare):
    t = await s.get(Track, body.id)
    if not t:
        raise HTTPException(404, "Запись больше не в библиотеке")
    filters = [Track.fingerprint == t.fingerprint]
    if t.isrc:
        filters.append(Track.isrc == t.isrc)
    if t.deezer_track_id:
        filters.append(Track.deezer_track_id == t.deezer_track_id)
    if body.duplicate:
        filters.append(Track.id == body.duplicate)
    choices = (await s.scalars(select(Track).where(Track.id != t.id, or_(*filters))
                               .order_by(Track.id).limit(_ALTERNATIVES + 1))).all()
    return t, choices


@router.post("/compare")
async def compare(request: Request, body: Compare, user: User = Depends(admin_user)):
    state = request.app.state
    tickets = state.audit_tickets = getattr(state, "audit_tickets", {})
    tickets.pop(user.id, None)
    async with session_scope() as s:
        target, choices = await _selection(s, body)
        backup = await s.get(ListenerOption, (user.id, _key(target.id)))
    deadline = time.monotonic() + 14
    a = await measure(target, comparison=True)
    rows = []
    original = Version.of(target, a.revision, a.checksum)
    versions = {}
    ticket = None
    warning = ""
    if backup:
        undo = backup.value
        if (not target.locked and target.uid == undo["uid"] and target.nd_song_id == undo["nd"]
                and a.checksum == undo["after"]):
            ticket = Ticket(body, original, {}, None, None, undo["values"], undo)
            warning = "Есть резервная копия: " + undo["label"]
        else:
            warning = "После замены запись изменилась или защищена. Откат недоступен."
    eligible = []
    for t in choices[:_ALTERNATIVES]:
        if time.monotonic() >= deadline:
            break
        b = await measure(t, comparison=True)
        if b.revision:
            versions[t.id] = Version.of(t, b.revision, b.checksum)
        reason = await asyncio.to_thread(refusal, a, b)
        row = b.row()
        row["reason"] = reason or "Совпадает фонограмма · качество выше"
        rows.append(row)
        if not reason:
            values = attributes(t)
            values.update(duration_s=round(b.seconds), codec=b.info.codec, bitrate_kbps=b.info.bitrate_kbps)
            eligible.append(Ticket(body, original, versions, t.id, versions[t.id], values, None))
    if not backup:
        if len(rows) != len(choices):
            warning = "Слишком много версий или превышен лимит времени. Замена запрещена."
        elif len(versions) != len(choices):
            warning = "Не все файлы доступны для проверки. Замена запрещена."
        elif len(eligible) > 1:
            warning = "Подходят несколько копий. Неоднозначная замена запрещена."
        elif len(eligible) == 1:
            ticket = eligible[0]
        else:
            warning = "В библиотеке нет однозначно лучшей копии этой версии."
    if ticket:
        if len(tickets) >= 16:
            tickets.pop(next(iter(tickets)))
        tickets[user.id] = ticket
    return {"target": a.row(), "rows": rows, "warning": warning, "token": ticket.token if ticket else "",
            "replace_with": ticket.source_id if ticket else None, "restore": bool(ticket and ticket.undo)}


async def _commit(user_id: int, ticket: Ticket) -> dict:
    async with library_lock:
        async with session_scope() as s:
            t, choices = await _selection(s, ticket.query)
            if not ticket.undo:
                if [x.id for x in choices] != list(ticket.versions):
                    raise Refused("Список версий изменился. Сравните заново.")
                for choice in choices:
                    await asyncio.to_thread(ticket.versions[choice.id].recheck, choice)
            other = next((x for x in choices if x.id == ticket.source_id), None)
            album = await s.get(Album, t.album_id) if t.album_id else None
            if not album or t.locked or not t.nd_song_id or (not ticket.undo and not other):
                raise Refused("Невозможно подтвердить принадлежность записи")
            for track in (t, other):
                if track and await s.scalar(select(func.count()).where(Track.nd_song_id == track.nd_song_id)) != 1:
                    raise Refused("Неоднозначная связь с библиотекой")
        swap = Swap(t, album, ticket.target)
        key = _key(t.id)
        try:
            checksum = await asyncio.to_thread(swap.prepare, other, ticket.source, ticket.undo)
            if not ticket.undo:
                # Commit recovery data BEFORE touching the live file. After a power loss restore still works
                # even if only the rename survived. Never trust a backup without matching both checksums.
                record = {"backup": swap.backup, "uid": t.uid, "nd": t.nd_song_id, "before": ticket.target.checksum,
                          "after": checksum, "values": attributes(t), "label": f"{t.codec or 'аудио'} · {t.duration_s or 0} с"}
                async with session_scope() as s:
                    s.add(ListenerOption(user_id=user_id, key=key, value=record))
            try:
                async with session_scope() as s:
                    current = await s.get(Track, t.id)
                    option = await s.get(ListenerOption, (user_id, key))
                    admin = await s.get(User, user_id)
                    if (not admin or not admin.is_admin or not current or not option
                            or (ticket.undo and option.value != ticket.undo)
                            or ticket.target != Version.of(current, ticket.target.revision, ticket.target.checksum)):
                        raise Refused("Права или запись изменились. Сравните заново.")
                    for field_name, value in ticket.values.items():
                        if field_name == "source_upload_date" and value:
                            value = date.fromisoformat(value)
                        setattr(current, field_name, value)
                    if ticket.undo:
                        await s.delete(option)
                    await enqueue_scan(s)
                    await s.flush()
                    await asyncio.to_thread(swap.install)
            except BaseException:
                await asyncio.to_thread(swap.compensate)
                if not ticket.undo:
                    async with session_scope() as s:
                        await s.execute(delete(ListenerOption).where(ListenerOption.user_id == user_id, ListenerOption.key == key))
                raise
        finally:
            await asyncio.to_thread(swap.close)
    notify()
    bus.publish(user_id, "library", {"kind": "changed", "album_id": t.album_id})
    return {"id": t.id, "restored": bool(ticket.undo), "nd": t.nd_song_id}


@router.post("/apply")
async def apply(request: Request, body: Apply, user: User = Depends(admin_user)):
    tickets = getattr(request.app.state, "audit_tickets", {})
    ticket = tickets.get(user.id)
    if (not ticket or not secrets.compare_digest(body.token, ticket.token) or ticket.expires < time.monotonic()
            or (body.confirm == "restore") != bool(ticket.undo)):
        raise Refused("Подтверждение устарело. Сравните версии заново.")
    tickets.pop(user.id)
    # A client disconnect must not release the file lock while the disk worker is still installing bytes.
    task = asyncio.create_task(_commit(user.id, ticket))
    try:
        return await asyncio.shield(task)
    except asyncio.CancelledError:
        await task
        raise
