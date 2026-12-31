"""«Умное перемешивание» (MIXES.md 8): see app/mixes/smart.py."""

from __future__ import annotations

from datetime import datetime

from fastapi import APIRouter, Depends, HTTPException
from pydantic import BaseModel, Field
from sqlalchemy import and_, func, or_, select
from sqlalchemy.ext.asyncio import AsyncSession

from app.api.medialib import nd_call
from app.api.mixes import RecordingRef
from app.api.schemas import (
    DownloadIn,
    PlayEventsOut,
    SmartAddOut,
    SmartNextIn,
    SmartOut,
    SmartRecOut,
    SmartStartIn,
    SmartTrackIn,
)
from app.api.wave import track_outs
from app.auth import current_user, user_navidrome
from app.db import get_session
from app.mixes import smart
from app.models import PlayEvent, User, utcnow
from app.plays import Ids, playlist_additions

router = APIRouter(prefix="/api/smart-shuffle", tags=["smart-shuffle"])


class ForgottenIn(BaseModel):
    refs: list[RecordingRef | None] = Field(min_length=2, max_length=5000)
    keep_first: bool = False


@router.post("/forgotten")
async def forgotten(body: ForgottenIn, user: User = Depends(current_user),
                    s: AsyncSession = Depends(get_session, scope="function")):
    """Order the supplied occurrences only. No recommendation session, writes or inferred likes."""
    from app.favorites import snapshot
    from app.imports.apply import pending_like_refs
    from app.smart_playlists import timestamp

    stars = await nd_call(user, lambda nd: nd.get_starred2())
    wanted = {ref for ref in body.refs if ref}
    ids = Ids(s)
    pairs = [(None, ref[3:]) if ref.startswith("nd:") else (ref, None) for ref in wanted]
    await ids.prime(pairs)
    # A play may predate the library copy. Join only explicit catalog/library identities.
    canonical = {}
    for pair in pairs:
        ref, nd = await ids.complete(*pair)
        key = f"nd:{nd}" if nd else ref
        if nd:
            canonical[f"nd:{nd}"] = key
        if ref:
            canonical[ref] = key

    library = {f"nd:{song['id']}": song for song in stars.get("song", []) if song.get("id")}
    liked = {canonical[ref] for ref in await pending_like_refs(s, user.id) if ref in canonical}
    liked.update(library.keys() & canonical.keys())
    for subject in (await snapshot(s, user.id)).values():
        if subject.target_type != "track":
            continue
        aliases = {a.removeprefix("ref:") for a in subject.aliases}
        if subject.nd_id:
            aliases.add(f"nd:{subject.nd_id}")
        if subject.ref:
            aliases.add(subject.ref)
        matched = {canonical[key] for key in aliases if key in canonical}
        if subject.liked:
            liked.update(matched)
        else:
            # A pending unlike takes precedence over the stale Navidrome mirror.
            liked.difference_update(matched)

    now = utcnow()
    counts: dict[str, int] = {}
    last: dict[str, datetime] = {}
    if liked:
        songs = [key[3:] for key, target in canonical.items() if target in liked and key.startswith("nd:")]
        refs = [key for key, target in canonical.items() if target in liked]
        # One attempt can produce many progress reports. Imported finishes and old
        # clients without a playback ID still count once per genuine event.
        attempt = func.coalesce(PlayEvent.playback_id, PlayEvent.event_id)
        attempts = select(PlayEvent.nd_song_id, PlayEvent.ref, func.max(PlayEvent.ts).label("at")).where(
            PlayEvent.user_id == user.id, PlayEvent.target_type == "track", PlayEvent.ts <= now,
            PlayEvent.superseded_scrobble.is_(False),
            or_(PlayEvent.nd_song_id.in_(songs), PlayEvent.ref.in_(refs)),
            or_(and_(PlayEvent.kind.in_(("progress", "skip", "finish", "interrupted")), PlayEvent.listened_ms > 0),
                and_(PlayEvent.kind == "finish", PlayEvent.listened_ms.is_(None))),
        ).group_by(PlayEvent.nd_song_id, PlayEvent.ref, PlayEvent.device_id, attempt).subquery()
        rows = await s.execute(select(attempts.c.nd_song_id, attempts.c.ref, func.count(), func.max(attempts.c.at))
                               .group_by(attempts.c.nd_song_id, attempts.c.ref))
        for nd, ref, count, at in rows:
            key = canonical.get(f"nd:{nd}") or canonical.get(ref)
            if key in liked:
                counts[key] = counts.get(key, 0) + count
                last[key] = max(last.get(key, datetime.min), at)
        # The same listens may have been scrobbled to Navidrome. Use the newer
        # date and higher count rather than crediting those plays twice.
        for key in liked & library.keys():
            song = library[key]
            plays = song.get("playCount")
            if type(plays) is int and plays > counts.get(key, 0):
                counts[key] = plays
            for field in ("played", "lastPlayed"):
                at = timestamp(song.get(field))
                if at and last.get(key, datetime.min) < at <= now:
                    last[key] = at

    def rank(i: int):
        key = canonical.get(body.refs[i])
        if key not in liked:
            return (1,)  # stable: unknown and non-favorite rows retain their relative order
        when = last.get(key, datetime.min)
        # With only an old server's playCount, neither "unheard" nor "long ago" is proven.
        months = 0 if key in counts and key not in last else (now - when).days // 30
        return 0, -months, counts.get(key, 0), when

    first = int(body.keep_first)
    ahead = range(first, len(body.refs))
    return {"mode": "forgotten", "order": [*range(first), *sorted(ahead, key=rank)],
            "liked": sum(canonical.get(body.refs[i]) in liked for i in ahead)}


async def plan_out(s: AsyncSession, plan: smart.Plan, user_id: int) -> SmartOut:
    tracks = await track_outs(s, [c for _, _, c in plan.recs], user_id)
    recs = [SmartRecOut(**{**t.model_dump(), "explanation": list(c.explanation)}, after=after, slot=slot)
            for t, (slot, after, c) in zip(tracks, plan.recs, strict=True)]
    recorded = None
    if plan.recorded is not None:
        r = plan.recorded
        recorded = PlayEventsOut(accepted=r.accepted, duplicates=r.duplicates, rejected=r.rejected)
    return SmartOut(session_id=plan.session_id, context=plan.context, title=plan.title, own=plan.own, recs=recs,
                    pending=plan.pending, own_per_rec=plan.per_rec, recorded=recorded)


@router.post("/start", response_model=SmartOut)
async def start(body: SmartStartIn, user: User = Depends(current_user),
                s: AsyncSession = Depends(get_session, scope="function")):
    """A new run: the order of the context's own songs and the first recommendations between them."""
    try:
        plan = await smart.start(user, body.context, body.songs, body.current, title=body.title, origin=body.origin,
                                 client=body.client)
    except smart.SmartError as e:
        raise HTTPException(e.status, str(e)) from e
    return await plan_out(s, plan, user.id)


@router.post("/{session_id}/next", response_model=SmartOut)
async def next_(session_id: str, body: SmartNextIn, user: User = Depends(current_user),
                s: AsyncSession = Depends(get_session, scope="function")):
    """The events since the last call and where the player is; the recommendations for the places ahead that are
    not filled yet (`recs`, each with the own song it goes after)."""
    try:
        plan = await smart.next_batch(user, session_id, body.played, body.at)
    except smart.SmartError as e:
        raise HTTPException(e.status, str(e)) from e
    return await plan_out(s, plan, user.id)


@router.post("/{session_id}/hide")
async def hide(session_id: str, body: SmartTrackIn, user: User = Depends(current_user)):
    """«−»: do not recommend this track in this playlist («Понравившиеся») any more."""
    try:
        await smart.hide(user, session_id, body.ref, body.nd_song_id)
    except smart.SmartError as e:
        raise HTTPException(e.status, str(e)) from e
    return {"ok": True}


@router.post("/{session_id}/add", response_model=SmartAddOut)
async def add(session_id: str, body: SmartTrackIn, user: User = Depends(current_user),
              s: AsyncSession = Depends(get_session, scope="function")):
    """«+»: put the recommendation in the playlist (not in the library yet: download it, then put it in). In
    «Понравившиеся» the client likes the track itself (its own ♥ path); the Hub only notes it."""
    from app.api.downloads import create_batch
    from app.jobs.queue import notify

    try:
        item, playlist_id = await smart.accept(user, session_id, body.ref, body.nd_song_id)
    except smart.SmartError as e:
        raise HTTPException(e.status, str(e)) from e
    if playlist_id is None:
        return SmartAddOut(status="liked")
    nd_id = body.nd_song_id or item.nd_song_id
    if nd_id:
        nd = user_navidrome(user)
        try:
            await nd.update_playlist(playlist_id, add=[nd_id])
        finally:
            await nd.aclose()
        if not body.private:
            await playlist_additions(s, user.id, [nd_id])
        return SmartAddOut(status="added", playlist_id=playlist_id)
    await create_batch(s, user, DownloadIn(track_refs=[item.ref], playlist_id=playlist_id),
                       origin="smart-private" if body.private else "smart-shuffle")
    await s.commit()
    notify()
    return SmartAddOut(status="downloading", playlist_id=playlist_id)
