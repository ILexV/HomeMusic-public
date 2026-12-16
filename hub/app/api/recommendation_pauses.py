"""User-scoped recommendation restrictions; explicit playback is unaffected."""

from datetime import UTC
from typing import Literal

from fastapi import APIRouter, Depends, HTTPException, Query, Response
from pydantic import BaseModel, ConfigDict, Field
from sqlalchemy.ext.asyncio import AsyncSession

from app.auth import current_user
from app.db import get_session
from app.events import bus
from app.jobs.queue import notify
from app.mixes import core
from app.mixes.taste import artist_key
from app.models import User
from app.recommendation_models import RecommendationPause
from app.recommendation_policy import PolicyError, active_pauses, expires_at, read_policy, resolve_target

router = APIRouter(prefix="/api/recommendations/pauses", tags=["recommendations"])


class PauseIn(BaseModel):
    model_config = ConfigDict(extra="forbid")
    action: Literal["today", "week", "less_artist", "block_track", "block_artist"]
    ref: str | None = Field(None, min_length=1, max_length=512)
    nd_song_id: str | None = Field(None, min_length=1, max_length=64)
    artist: str | None = Field(None, min_length=1, max_length=512)


class QueuedTrack(BaseModel):
    ref: str | None = Field(None, max_length=512)
    nd_song_id: str | None = Field(None, max_length=64)
    artist: str | None = Field(None, max_length=4096)
    title: str | None = Field(None, max_length=1024)
    artists: list[str] | None = Field(None, max_length=100)


class QueueIn(BaseModel):
    items: list[QueuedTrack] = Field(max_length=1000)


def item(row: RecommendationPause) -> dict:
    return {"id": row.id, "action": row.action, "label": row.label,
            "expires_at": row.expires_at.replace(tzinfo=UTC).isoformat() if row.expires_at else None, "ref": row.ref,
            "nd_song_id": row.nd_song_id, "artist": row.artist}


@router.get("")
async def list_pauses(user: User = Depends(current_user),
                      s: AsyncSession = Depends(get_session, scope="function")):
    rows = await s.scalars(active_pauses(user.id).order_by(RecommendationPause.expires_at, RecommendationPause.id))
    return {"items": [item(row) for row in rows]}


@router.get("/artists")
async def participants(ref: str | None = Query(None, min_length=1, max_length=512),
                       nd_song_id: str | None = Query(None, min_length=1, max_length=64),
                       user: User = Depends(current_user), s: AsyncSession = Depends(get_session, scope="function")):
    try:
        target = await resolve_target(s, user, ref, nd_song_id, with_artists=True)
    except PolicyError as exc:
        raise HTTPException(exc.status, str(exc)) from exc
    return {"artists": target["artists"]}


@router.post("/blocked")
async def blocked(body: QueueIn, user: User = Depends(current_user),
                  s: AsyncSession = Depends(get_session, scope="function")):
    """Queue metadata is for filtering only; never persist client names or infer new aliases from it."""
    policy = await read_policy(s, user.id, permanent_only=True)
    return {"blocked": [i for i, t in enumerate(body.items)
                        if policy.permanent(t.ref, t.nd_song_id, t.artist or "", t.title or "", t.artists)]}


async def _blocks_changed(s: AsyncSession, user_id: int) -> None:
    mix = await core.current_mix(s, user_id)
    if mix:
        await core.enqueue_sync(s, mix.id, delay_s=0)
    await s.commit()
    if mix:
        notify()
    bus.publish(user_id, "recommendation_blocks", {})


@router.post("", status_code=201)
async def create_pause(body: PauseIn, user: User = Depends(current_user),
                       s: AsyncSession = Depends(get_session, scope="function")):
    if body.artist is not None and body.action != "block_artist":
        raise HTTPException(422, "Выбрать исполнителя можно только для блокировки исполнителя")
    try:
        target = await resolve_target(s, user, body.ref, body.nd_song_id, with_artists=body.action == "block_artist")
        expiry = expires_at(body.action)
    except PolicyError as exc:
        raise HTTPException(exc.status, str(exc)) from exc
    if body.action == "block_artist":
        artists = target.pop("artists")
        selected = body.artist or (artists[0] if len(artists) == 1 else None)
        if selected not in artists:
            raise HTTPException(422, "Выберите одного из исполнителей трека")
        target.update(artist=selected, artist_key=artist_key(selected))
    by_artist = body.action in ("less_artist", "block_artist")
    if by_artist:
        target["label"] = target["artist"]
    active = await s.scalars(active_pauses(user.id).where(RecommendationPause.action == body.action))
    for existing in active:
        same = (existing.artist_key == target["artist_key"] if by_artist else
                not set(existing.aliases or ()).isdisjoint(target["aliases"]))
        if same:
            return item(existing)
    row = RecommendationPause(user_id=user.id, action=body.action, expires_at=expiry, **target)
    s.add(row)
    await s.flush()
    if expiry is None:
        await _blocks_changed(s, user.id)
    return item(row)


@router.delete("/{pause_id}", status_code=204)
async def delete_pause(pause_id: int, user: User = Depends(current_user),
                       s: AsyncSession = Depends(get_session, scope="function")):
    row = await s.get(RecommendationPause, pause_id)
    if row is None or row.user_id != user.id:
        raise HTTPException(404, "Ограничение не найдено")
    await s.delete(row)
    if row.expires_at is None:
        await _blocks_changed(s, user.id)
    return Response(status_code=204)
