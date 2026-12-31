"""Read-only comparisons. Never create a listen, import, feedback event or saved pair."""
from __future__ import annotations

import asyncio
from dataclasses import dataclass
from secrets import token_urlsafe
from typing import Annotated, Literal

from fastapi import APIRouter, Depends, HTTPException, Request, Response
from pydantic import BaseModel, ConfigDict, StringConstraints
from sqlalchemy import select

from app import listen, recording_feedback
from app.auth import current_user
from app.config import get_settings
from app.db import session_scope
from app.mixes import compare, smooth
from app.mixes.resolve import catalog_track
from app.models import Track, User

router = APIRouter(prefix='/api/compare', tags=['compare'])
Ref = Annotated[str, StringConstraints(pattern=r'^(nd:[^/\\:\s\x00]{1,64}|dz:[0-9]{1,32})$')]
_HEADERS = {'Cache-Control': 'private, no-store', 'X-Content-Type-Options': 'nosniff'}
_TTL = 180
_active: set[int] = set()


class Pair(BaseModel):
    model_config = ConfigDict(strict=True, extra='forbid')
    first: Ref
    second: Ref
    private_mode: bool = False


@dataclass(frozen=True, slots=True)
class Recording:
    ref: str
    title: str
    source: smooth.Source | None
    key: str | None


@dataclass(frozen=True, slots=True)
class Ticket:
    owner: int
    records: tuple[Recording, Recording]
    clips: tuple[bytes, bytes]


_tickets: dict[str, Ticket] = {}


async def _record(user_id: int, ref: str, *, prepare: bool, private: bool = False) -> Recording:
    # Resolve both spellings before touching any paths, including a library hit for a catalog id.
    by_song = ref.startswith('nd:')
    column = Track.nd_song_id if by_song else Track.deezer_track_id
    async with session_scope() as session:
        row = await session.scalar(select(Track).where(column == ref[3:]).order_by(Track.id.desc()).limit(1))
    if (not row and by_song) or (row and row.source == 'upload' and row.added_by != user_id):
        raise HTTPException(404, 'Запись недоступна. Выберите другую пару.')
    rejected, preferred, _ = await recording_feedback.recording_rules(user_id, ref)
    if rejected and not preferred:
        if not row or await recording_feedback.library_candidate(row.path) in rejected:
            raise HTTPException(409, 'Запись отклонена. Выберите другую версию.')
    key = None
    if row:
        title = ' — '.join(filter(None, (row.artist, row.title)))
        duration = row.duration_s
        if row.nd_song_id:
            key = f'nd:{row.nd_song_id}'
    else:
        song = await catalog_track(ref) if prepare else None
        if prepare and (not song or song.ref != ref):
            raise HTTPException(404, 'Трек не найден в каталоге Хаба.')
        title = f'{song.artist} — {song.title}' if song else ref
        duration = song.duration_s if song else None
        key = ref
    settings = get_settings()
    library = settings.library_dir.resolve()
    if row and not preferred:
        path = library / row.path
        allowed = library
    else:
        # Provider files must be complete, verified and be the account's actual selected version.
        if private:
            return Recording(ref, title, None, None)
        if prepare:
            ready = await listen.prepare_wave(user_id, {ref: duration}, timeout_s=3, preview=True)
            if ready.get(ref) != 'ready':
                return Recording(ref, title, None, None if preferred else key)
        path = listen.analysis_source(user_id, ref, preferred)
        allowed = (settings.staging_dir / listen.LOCAL_DIR).resolve()
        if preferred:
            key = None
    source = (await asyncio.to_thread(smooth._sources, {ref: path})).get(ref) if path else None
    if source and not source.path.is_relative_to(allowed):
        source = None
    return Recording(ref, title, source, key)


async def _unchanged(user_id: int, item: Recording) -> bool:
    current = await _record(user_id, item.ref, prepare=False)
    return current.source == item.source and current.key == item.key


async def _compare(user_id: int, body: Pair) -> dict:
    # A preview has its own single pending queue per account: resolve sequentially.
    a = await _record(user_id, body.first, prepare=not body.private_mode, private=body.private_mode)
    b = await _record(user_id, body.second, prepare=not body.private_mode, private=body.private_mode)
    if (a.source and b.source and a.source.stamp == b.source.stamp) or (a.key and a.key == b.key):
        raise HTTPException(422, 'Это одна и та же запись. Выберите два разных трека.')
    result = {'refs': [a.ref, b.ref], 'titles': [a.title, b.title]}
    keys = [a.key, b.key] if a.key and b.key and not body.private_mode else []
    clips = None
    async with asyncio.TaskGroup() as tasks:
        model = tasks.create_task(compare.contrasts(keys))
        if not a.source or not b.source:
            result['notice'] = ('Для приватного сравнения нужны две доступные записи библиотеки.' if body.private_mode
                                else 'Не обе записи доступны целиком. Повторите позже или выберите другую пару.')
        else:
            try:
                async with asyncio.timeout(12):
                    data, clips = await compare.excerpts((a.source, b.source), private=body.private_mode)
                result.update(data)
            except (TimeoutError, OSError):
                result['notice'] = 'Не удалось вовремя получить два полных фрагмента и измерить громкость.'
    result.update(model.result())
    for item in (a, b):
        if item.source and not await _unchanged(user_id, item):
            raise HTTPException(409, 'Запись изменилась во время анализа. Повторите сравнение.')
    if clips:
        # A hard bound even when many windows close without cleanup. No raw file or audio URL in JSON.
        if len(_tickets) >= 8:
            _tickets.pop(next(iter(_tickets)))
        ticket = token_urlsafe(24)
        _tickets[ticket] = Ticket(user_id, (a, b), clips)
        asyncio.get_running_loop().call_later(_TTL, _tickets.pop, ticket, None)
        result.update(ticket=ticket, ttl_s=_TTL)
    return result


@router.post('')
async def compare_sound(body: Pair, response: Response, user: User = Depends(current_user)):
    response.headers.update(_HEADERS)
    if body.first == body.second:
        raise HTTPException(422, 'Выберите два разных трека.')
    if user.id in _active or len(_active) >= 2:
        raise HTTPException(429, 'Хаб уже сравнивает записи. Повторите чуть позже.')
    _active.add(user.id)
    try:
        async with asyncio.timeout(21):
            return await _compare(user.id, body)
    except TimeoutError as exc:
        raise HTTPException(503, 'Анализ занял слишком много времени. Повторите позже.') from exc
    finally:
        _active.discard(user.id)


@router.get('/{ticket}/{side}')
async def clip(ticket: str, side: Literal['a', 'b'], request: Request, user: User = Depends(current_user)):
    pair = _tickets.get(ticket)
    index = int(side == 'b')
    if not pair or pair.owner != user.id or not await _unchanged(user.id, pair.records[index]):
        raise HTTPException(404, 'Фрагмент недоступен. Повторите сравнение.')
    data = pair.clips[index]
    size = len(data)
    span = listen._byte_range(request.headers.get('range'), size)
    headers = {**_HEADERS, 'Accept-Ranges': 'bytes'}
    if span is False:
        return Response(status_code=416, headers={**headers, 'Content-Range': f'bytes */{size}'})
    if span:
        start, end = span
        headers['Content-Range'] = f'bytes {start}-{end}/{size}'
        data = memoryview(data)[start:end + 1]
    return Response(data, status_code=206 if span else 200, media_type='audio/wav', headers=headers)
