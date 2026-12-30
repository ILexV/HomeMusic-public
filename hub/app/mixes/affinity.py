"""Account-local audio evidence. Never combine vectors from different geometry snapshots."""
from __future__ import annotations

import asyncio
import math
import random
from collections.abc import Iterable
from datetime import datetime
from typing import TYPE_CHECKING

from sqlalchemy import or_, select

from app.db import session_scope
from app.insights.launches import test_traffic
from app.matching.normalize import fingerprint
from app.mixes.taste import Profile, TasteTrack, artist_key
from app.mixes.taste_math import V2Profile
from app.mixes.taste_select import facet_names, geometry_scores
from app.models import ImportItem, PlayEvent, Track
from app.recommendations import directional_weights

if TYPE_CHECKING:
    from app.mixes.build import Cand

# A positive residual alone (e.g. .001) is not enough to claim a close match.
CLOSE = .25
MAX_ANCHORS = 32


def personal(p: Profile) -> list[TasteTrack]:
    return sorted((t for t in p.tracks.values() if t.liked and t.artist and t.title and t.score >= 0 and
                   not p.disliked(ref=t.ref, nd_song_id=t.nd_song_id, artist=t.artist,
                                  artist_ref=t.track.artist_ref if t.track else None)),
                  key=lambda t: (t.last_positive or datetime.min, t.score, t.key), reverse=True)[:MAX_ANCHORS]


def rotate(p: Profile, likes: list[TasteTrack], count: int) -> list[TasteTrack]:
    """Keep the newest deliberate like, rotate the rest daily, giving each artist a turn."""
    if not likes or not count:
        return []
    rng = random.Random(f"{p.user_id}:{p.now.date()}:likes")
    own = [t for t in likes if t.liked]
    other = [t for t in likes if not t.liked]
    first = own[:1]
    rest = own[1:]
    rng.shuffle(rest)
    rng.shuffle(other)
    choices = first + rest[:1] + other[:1] + rest[1:] + other[1:]
    unique, more = {}, []
    for t in choices:
        key = artist_key(t.artist)
        if key in unique:
            more.append(t)
        else:
            unique[key] = t
        if len(unique) == count:
            break
    return [*unique.values(), *more][:count]


async def measure(p: Profile, candidates: list[Cand], likes: list[TasteTrack], extra_keys=()):
    """On a v1 rollback still compare individual recordings, without injecting v2 taste signals."""
    profile = p if isinstance(p, V2Profile) else V2Profile(p.user_id, p.now)
    keys = [*(t.key for t in likes[:MAX_ANCHORS]), *extra_keys]
    try:
        async with asyncio.timeout(5):
            return await geometry_scores(profile, candidates, keys)
    except TimeoutError:
        return {}


async def exact_likes(p: Profile) -> list[TasteTrack]:
    """An imported favorite is a discovery seed, never an extra journalled like or a manual play."""
    from app.imports.apply import _user_likes

    likes = personal(p)
    decided = {a for st in p.favorite_states.values() if st.target_type == 'track' for a in st.aliases}
    async with session_scope() as s:
        rows = await s.execute(_user_likes(p.user_id).outerjoin(Track, Track.id == ImportItem.track_id)
                               .where(ImportItem.status.in_(("done", "waiting", "queued")))
                               .with_only_columns(ImportItem.ref, ImportItem.raw_json, Track.nd_song_id,
                                                  Track.artist, Track.title, Track.duration_s)
                               .order_by(ImportItem.import_id.desc(), ImportItem.position))
        for ref, data, nd, artist, title, duration in rows:
            if f"ref:{ref}" in decided or (nd and f"nd:{nd}" in decided):
                continue
            artist, title = artist or (data or {}).get('artist'), title or (data or {}).get('title')
            if not (isinstance(artist, str) and isinstance(title, str) and artist.strip() and title.strip()):
                continue
            if p.disliked(ref=ref, nd_song_id=nd, artist=artist, artist_ref=None):
                continue
            likes.append(TasteTrack(f"nd:{nd}" if nd else ref, ref, nd, artist, title, duration))
            decided.add(f"ref:{ref}")
            if nd:
                decided.add(f"nd:{nd}")
    return rotate(p, likes, len(likes))


async def known_recordings(p: Profile, refs: set[str], likes: Iterable[TasteTrack]) -> set[str]:
    """Strict novelty outlives the taste model's decay window, including catalog ↔ library aliases."""
    known = {k for t in likes for k in (t.key, t.ref, t.fp) if k}
    for ref in refs:
        t = p.find(ref=ref)
        if t and (t.familiar or t.last_played):
            known.add(ref)
    if not refs:
        return known
    async with session_scope() as s:
        events = select(PlayEvent.ref, PlayEvent.nd_song_id, PlayEvent.client).where(
            PlayEvent.user_id == p.user_id, PlayEvent.ts <= p.now, PlayEvent.received_at <= p.now,
            PlayEvent.target_type == 'track', PlayEvent.superseded_scrobble.is_(False),
            PlayEvent.kind.in_(("finish", "skip", "progress")),
            or_(PlayEvent.ref.in_(refs), PlayEvent.nd_song_id.in_([k[3:] for k in refs if k.startswith('nd:')])))
        for ref, nd, client in await s.execute(events.distinct()):
            if not test_traffic(client):
                if ref:
                    known.add(ref)
                if nd:
                    known.add(f"nd:{nd}")
    return known


async def unplayed(p: Profile, candidates: list[Cand], likes: list[TasteTrack]) -> set[str]:
    refs = {k for c in candidates for k in (c.key, c.track.ref)}
    known = await known_recordings(p, refs, likes)
    out = set()
    for c in candidates:
        fp = fingerprint(c.track.artist, c.track.title)
        if c.familiar or c.key in known or c.track.ref in known or fp in known:
            continue
        t = p.find(ref=c.track.ref, nd_song_id=c.nd_song_id, fp=fp)
        if not t or not (t.familiar or t.last_played):
            out.add(c.track.ref)
    return out


def closest(vector: list[float], anchors: Iterable[tuple[TasteTrack, list[float]]], *, exclude: str = ''):
    return max(((math.sumprod(vector, v), t) for t, v in anchors if t.key != exclude),
               key=lambda pair: pair[0], default=(None, None))


async def attach(p: Profile, candidates: list[Cand], vectors: dict[str, list[float]], likes: list[TasteTrack],
                 *, exact: bool = False) -> None:
    """Recompute transient evidence for every re-rank, including a restored pool or a model outage."""
    centers = []
    if isinstance(p, V2Profile) and p.geometry:
        for f, info in zip(p.geometry.facets, facet_names(p), strict=True):
            if info['artists']:
                centers.append((f.center, artist_key(info['artists'][0])))
    anchors = [(t, vectors[t.key]) for t in likes[:MAX_ANCHORS] if t.key in vectors]
    directions = set()
    for c in candidates:
        c.direction = c.inspiration = c.likeness = None
        c.direction_weights = None
        c.exact = exact
        if not (v := vectors.get(c.key)):
            continue
        if centers:
            fit, direction = max((math.sumprod(v, center), key) for center, key in centers)
            if fit > 0 and direction:
                c.direction = direction
                directions.add(direction)
        similarity, anchor = closest(v, anchors, exclude=c.key)
        if anchor and similarity >= CLOSE and anchor.fp != fingerprint(c.track.artist, c.track.title):
            c.inspiration = f"{anchor.artist} — {anchor.title}"
            c.likeness = min(1., similarity)
    if directions:
        local = await directional_weights(p.user_id, directions)
        for c in candidates:
            if c.direction:
                c.direction_weights = local.get(c.direction)
