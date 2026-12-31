"""«Моя волна» (MIXES.md 7): see app/mixes/wave.py."""

from __future__ import annotations

from typing import Annotated, Literal

from fastapi import APIRouter, Depends, HTTPException, Query
from pydantic import StrictBool, StringConstraints
from sqlalchemy.ext.asyncio import AsyncSession

from app.api.medialib import liked
from app.api.schemas import (
    PlayEventsOut,
    SimilarTrackOut,
    WaveNextIn,
    WaveOut,
    WavePreviewIn,
    WaveStartIn,
    WaveTrackOut,
)
from app.auth import current_user
from app.db import get_session, session_scope
from app.library.owned import annotate_tracks
from app.mixes import discovery, wave
from app.models import User

router = APIRouter(prefix="/api/wave", tags=["wave"])

# The ordinary wave opts in on every request. Older clients, previews and private
# playback cannot implicitly inherit a device from a previous request.
Device = Annotated[str, StringConstraints(max_length=64, pattern=r"^(desktop|mobile|web)-[A-Za-z0-9_-]+$")]


class WaveLaunch(WaveStartIn):
    atmosphere: Device | None = None
    private_mode: StrictBool = False


class WaveMore(WaveNextIn):
    atmosphere: Device | None = None
    private_mode: StrictBool = False


async def track_outs(s: AsyncSession, cands: list, user_id: int) -> list[WaveTrackOut]:
    """The candidates as the API's tracks: the catalog record with the library state, the generator, the sound."""
    annotated = await annotate_tracks(s, [c.track for c in cands if c.track.source not in ("nd", "file")], user_id)
    by_ref = {t.ref: t for t in annotated}
    tracks: list[WaveTrackOut] = []
    for c in cands:
        base = by_ref.get(c.track.ref)
        d = base.model_dump() if base is not None else c.track.model_dump()
        if c.nd_song_id:
            d.update(owned=True, nd_song_id=c.nd_song_id, library_track_id=c.library_track_id or d.get("library_track_id"))
        g = wave.top_generator(c)
        tracks.append(WaveTrackOut(**d, generator=g, generator_title=wave.generator_title(g), familiar=c.familiar,
                                   sim=c.sim, explanation=c.explanation))
    return tracks


async def wave_out(s: AsyncSession, b: wave.Batch, user_id: int) -> WaveOut:
    tracks = await track_outs(s, b.tracks, user_id)
    recorded = None
    if b.recorded is not None:
        r = b.recorded
        recorded = PlayEventsOut(accepted=r.accepted, duplicates=r.duplicates, rejected=r.rejected)
    return WaveOut(session_id=b.session_id, title=b.title, mode=b.mode,  # type: ignore[arg-type]
                   seed=b.seed, tracks=tracks, pending=b.pending, recorded=recorded,
                   preferences=b.preferences, preferences_status=b.preferences_status, preparation=b.preparation,
                   only_new=b.only_new)


@router.get("/similar", response_model=list[SimilarTrackOut])
async def similar(ref: str = Query(min_length=4, max_length=64, pattern=r"^(nd|dz|hm|file):.+$"),
                  user: User = Depends(current_user)):
    """Metadata for songs similar to this one; never starts playback or a wave."""
    try:
        return await discovery.discover(user, ref=ref)
    except wave.WaveError as e:
        raise HTTPException(e.status, str(e)) from e


@router.get("/liked", response_model=list[SimilarTrackOut])
async def from_likes(mode: Literal["normal", "exact"] = "normal", user: User = Depends(current_user)):
    # The visible collection includes imported and pending likes. A delayed mirror must
    # not resurrect a decision that the listener just reversed.
    async with session_scope() as s:
        songs = (await liked(user, s)).songs
    try:
        return await discovery.discover(user, songs=songs, exact=mode == "exact")
    except wave.WaveError as e:
        raise HTTPException(e.status, str(e)) from e


@router.post("/start", response_model=WaveOut)
async def start(body: WaveLaunch | None = None, user: User = Depends(current_user),
                s: AsyncSession = Depends(get_session, scope="function")):
    """Start a personal, genre, track or artist wave. Only ready full recordings are handed out."""
    return await _new_wave(body or WaveLaunch(), user, s)


@router.post("/preview", response_model=WaveOut)
async def preview(body: WavePreviewIn, user: User = Depends(current_user),
                  s: AsyncSession = Depends(get_session, scope="function")):
    """Inspect a different wave. Its temporary ID cannot be used for playback until explicitly accepted."""
    return await _new_wave(body, user, s)


async def _new_wave(body: WaveLaunch | WavePreviewIn, user: User, s: AsyncSession) -> WaveOut:
    try:
        b = await wave.start(user, body.seed.model_dump(exclude_none=True) if body.seed else None, body.mode,
                             origin=body.origin, client=body.client, restart_of=body.restart_of,
                             request=body.model_dump(mode="json", exclude_none=True,
                                                     exclude={"avoid", "private_mode", "atmosphere"}),
                             device=body.atmosphere if isinstance(body, WaveLaunch) and not body.private_mode else None,
                             preferences=body.preferences.model_dump() if body.preferences is not None else None,
                             preview=body if isinstance(body, WavePreviewIn) else None)
    except wave.WaveError as e:
        raise HTTPException(e.status, str(e)) from e
    return await wave_out(s, b, user.id)


@router.post("/{preview_id}/preview", response_model=WaveOut)
async def poll_preview(preview_id: str, user: User = Depends(current_user),
                       s: AsyncSession = Depends(get_session, scope="function")):
    """Continue preparing this preview without advancing a session."""
    try:
        b = await wave.poll_preview(user, preview_id)
    except wave.WaveError as e:
        raise HTTPException(e.status, str(e)) from e
    return await wave_out(s, b, user.id)


@router.post("/{preview_id}/accept", response_model=WaveOut)
async def accept(preview_id: str, user: User = Depends(current_user),
                 s: AsyncSession = Depends(get_session, scope="function")):
    """Start exactly the displayed list, or reject it if it can no longer play."""
    try:
        b = await wave.accept_preview(user, preview_id)
    except wave.WaveError as e:
        raise HTTPException(e.status, str(e)) from e
    return await wave_out(s, b, user.id)


@router.post("/{session_id}/next", response_model=WaveOut)
async def next_(session_id: str, body: WaveMore, user: User = Depends(current_user),
                s: AsyncSession = Depends(get_session, scope="function")):
    """The events since the last call; the next 5 tracks, picked again with them (they replace `queued`)."""
    try:
        b = await wave.next_batch(user, session_id, [] if body.private_mode else body.played, body.queued,
                                 steer=body.steer, device=None if body.private_mode else body.atmosphere,
                                 preferences=body.preferences.model_dump() if body.preferences is not None else None)
    except wave.WaveError as e:
        raise HTTPException(e.status, str(e)) from e
    return await wave_out(s, b, user.id)
