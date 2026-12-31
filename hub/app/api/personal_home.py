"""Read-only home shelves. Keep local history independent of slower catalog discovery."""
from __future__ import annotations

from collections import Counter
from datetime import UTC, datetime, timedelta
from zoneinfo import ZoneInfo

from fastapi import APIRouter, Depends, Response
from pydantic import BaseModel
from sqlalchemy import func, or_, select
from sqlalchemy.ext.asyncio import AsyncSession

from app.api.schemas import SimilarTrackOut
from app.api.wave import from_likes
from app.auth import current_user
from app.config import get_settings
from app.db import get_session
from app.favorites import snapshot, subject_data
from app.insights.launches import Aliases, attempts_of, test_traffic
from app.matching.normalize import artist_credits
from app.mixes.taste import artist_key
from app.mixes.taste_snapshot import PLAYBACK_KINDS
from app.models import Dislike, MixSettings, PlayEvent, Track, User, utcnow
from app.plays import Ids
from app.recommendation_policy import identity_aliases, read_policy


def _private(response: Response) -> None:
    response.headers["Cache-Control"] = "private, no-store"


router = APIRouter(prefix="/api/personal-home", tags=["personal home"], dependencies=[Depends(_private)])
LIMIT = 12
WINDOW = timedelta(weeks=4)


class Song(BaseModel):
    ref: str
    nd_song_id: str | None
    title: str
    artist: str
    album_title: str | None
    duration_s: int | None
    listens: int


class Shelves(BaseModel):
    repeat: list[Song]
    forgotten: list[Song]


def _credits(data: dict) -> list[str]:
    names = [a.get("name") if isinstance(a, dict) else a for a in data.get("artists") or []]
    return [name for name in names if isinstance(name, str) and name]


def _plays(user_id: int, now: datetime):
    return (PlayEvent.user_id == user_id, PlayEvent.ts <= now, PlayEvent.target_type == "track",
            PlayEvent.kind.in_(PLAYBACK_KINDS), PlayEvent.superseded_scrobble.is_(False))


@router.get("", response_model=Shelves)
async def shelves(user: User = Depends(current_user), s: AsyncSession = Depends(get_session, scope="function")):
    now = utcnow()
    cutoff = now - WINDOW
    # One attempt, not one vote per progress event. Include the lead-in of attempts
    # crossing the cutoff so a late checkpoint doesn't count yesterday's listen twice.
    plays = [e for e in await s.scalars(select(PlayEvent).where(
        *_plays(user.id, now), PlayEvent.ts >= cutoff - timedelta(days=1)).order_by(PlayEvent.ts, PlayEvent.id))
             if not test_traffic(e.client)]
    aliases = Aliases(plays)
    # Legacy clients can submit disjoint halves of a library/catalog pair. Join
    # only verified identities, never infer them from similar display names.
    partial = {e.ref for e in plays if e.ref and not e.nd_song_id and e.ref not in aliases.songs}
    if partial:
        ids = Ids(s)
        await ids.prime((ref, None) for ref in partial)
        for ref in partial:
            _, sid = await ids.complete(ref, None)
            if sid:
                aliases.songs[ref].add(sid)
                aliases.refs[sid].add(ref)
    counts: Counter[str] = Counter()
    recent = {}
    heard = set()
    for a in attempts_of(plays, aliases):
        if not a.key or not a.heard_at or a.heard_at < cutoff:
            continue
        counts[a.key] += 1
        heard.update(a.aliases)
        recent[a.key] = a
    old = [st for st in (await snapshot(s, user.id, now)).values()
           if st.target_type == "track" and st.liked and st.since and st.since < cutoff
           and not any(alias.removeprefix("ref:") in heard for alias in st.aliases)]
    # Resolve names only from this user's events, their likes or the shared library;
    # never fall back to another account's event payload for the same reference.
    candidates = []
    for key in sorted((k for k in counts if counts[k] >= 2), key=lambda k: (counts[k], recent[k].heard_at), reverse=True):
        a = recent[key]
        data = next((e.track_metadata for e in reversed(a.events) if e.track_metadata), {})
        candidates.append((a.ref, key[3:] if key.startswith("nd:") else None, data, counts[key]))
    candidates.extend((st.ref, st.nd_id, subject_data(st.data), 0) for st in sorted(old, key=lambda x: (x.since, x.key)))
    result = Shelves(repeat=[], forgotten=[])
    if not candidates:
        return result
    policy = await read_policy(s, user.id)
    blocked = set(policy.blocked_aliases)
    artists = set()
    for row in await s.scalars(select(Dislike).where(Dislike.user_id == user.id, Dislike.created_at <= now)):
        blocked.update(identity_aliases(row.ref, row.nd_song_id))
        if row.artist_ref and row.artist:
            artists.add(artist_key(row.artist))
    tracks = {}
    for start in range(0, len(candidates), 400):
        batch = candidates[start:start + 400]
        nd = {sid for _, sid, *_ in batch if sid}
        dz = {ref[3:] for ref, sid, *_ in batch if not sid and ref and ref.startswith("dz:")}
        for tr in await s.execute(select(Track.nd_song_id, Track.deezer_track_id, Track.title, Track.artist,
                                         Track.album, Track.duration_s).where(or_(
                Track.nd_song_id.in_(nd), Track.deezer_track_id.in_(dz))).order_by(Track.id)):
            if tr.nd_song_id:
                tracks[f"nd:{tr.nd_song_id}"] = tr
            if tr.deezer_track_id:
                tracks[f"dz:{tr.deezer_track_id}"] = tr
    emitted = set()
    for ref, sid, data, count in candidates:
        shelf = result.repeat if count else result.forgotten
        if len(shelf) >= LIMIT:
            continue
        tr = tracks.get(f"nd:{sid}" if sid else ref)
        if tr:
            sid = sid or tr.nd_song_id
            ref = ref or (f"dz:{tr.deezer_track_id}" if tr.deezer_track_id else None)
        ids = identity_aliases(ref, sid)
        if not ids or not blocked.isdisjoint(ids) or not emitted.isdisjoint(ids):
            continue
        if not count and any(k.removeprefix("ref:") in heard for k in ids):
            continue
        credits = _credits(data)
        title = tr.title if tr else data.get("title")
        artist = tr.artist if tr else data.get("artist_credit") or data.get("artist") or ", ".join(credits)
        if not title or not artist or policy.permanent(ref, sid, artist, title, credits):
            continue
        if artists and any(artist_key(name) in artists for name in artist_credits(artist, title, credits)):
            continue
        duration = tr.duration_s if tr else data.get("duration_s")
        shelf.append(Song(ref=ref or f"nd:{sid}", nd_song_id=sid, title=title, artist=artist,
                          album_title=tr.album if tr else data.get("album") or data.get("album_title"),
                          duration_s=int(duration) if isinstance(duration, (int, float)) and 0 < duration <= 86400 else None,
                          listens=count))
        emitted.update(ids)
    return result


@router.get("/discoveries", response_model=list[SimilarTrackOut])
async def discoveries(user: User = Depends(current_user), s: AsyncSession = Depends(get_session, scope="function")):
    # Exact requires measured acoustic closeness and novel recordings. A novel
    # recording by a familiar artist still isn't an artist discovery.
    rows = await from_likes(mode="exact", user=user)
    if not rows:
        return []
    now = utcnow()
    known = set()
    settings = await s.get(MixSettings, user.id)
    if settings:
        known.update(artist_key(x.get("name")) for x in settings.artists_json or [] if isinstance(x, dict))
    liked_ids = set()
    for state in (await snapshot(s, user.id, now)).values():
        if state.liked:
            data = subject_data(state.data)
            known.add(artist_key(data.get("name") if state.target_type == "artist" else data.get("artist")))
            if state.target_type == "track" and state.nd_id:
                liked_ids.add(state.nd_id)
    # Distinct credits, not a full playback journal (one song may have hundreds of checkpoints).
    meta = PlayEvent.track_metadata
    for name, credits in await s.execute(select(meta["artist_credit"].as_string(), meta["artists"]).where(
            *_plays(user.id, now), meta.is_not(None)).distinct()):
        if name:
            known.update(artist_key(x) for x in artist_credits(name, ""))
        known.update(artist_key(x) for x in _credits({"artists": credits}))
    for name in await s.scalars(select(Track.artist).where(or_(
            Track.nd_song_id.in_(select(PlayEvent.nd_song_id).where(*_plays(user.id, now))),
            Track.nd_song_id.in_(liked_ids),
            Track.deezer_track_id.in_(select(func.substr(PlayEvent.ref, 4)).where(
                *_plays(user.id, now), PlayEvent.ref.like("dz:%"))))).distinct()):
        known.update(artist_key(x) for x in artist_credits(name, ""))
    unique = []
    for row in rows:
        key = artist_key(row.artist)
        if key and key not in known:
            known.add(key)
            unique.append(row)
    if len(unique) <= 1:
        return unique
    day = now.replace(tzinfo=UTC).astimezone(ZoneInfo(get_settings().timezone)).date()
    offset = ((day.toordinal() - 1) // 7) % len(unique)
    return (unique[offset:] + unique[:offset])[:LIMIT]
