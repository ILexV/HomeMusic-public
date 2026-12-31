"""Private view of the shared library. Only the embedder places points; the Hub labels them."""
from __future__ import annotations

import asyncio
import math
import re
from datetime import datetime
from heapq import nlargest

from pydantic import BaseModel
from sqlalchemy import or_, select

from app.config import get_settings
from app.db import session_scope
from app.matching.normalize import artist_credits
from app.mixes import affinity, build, embedder
from app.mixes.resolve import library_track
from app.mixes.taste import Profile, artist_key
from app.mixes.taste_math import calculate_profile
from app.mixes.taste_snapshot import load_snapshot
from app.models import Track, utcnow
from app.recommendation_policy import Policy, read_policy
from app.recording_models import RecordingFeedback, RecordingPreference

LIMIT = 960
ANCHORS = 5  # /v2/project compares up to five individual unit vectors in the same snapshot
PER_ANCHOR = 6


class Star(BaseModel):
    nd_song_id: str
    artist: str
    title: str
    album_title: str | None
    duration_s: int
    x: float
    y: float
    liked: bool
    near: str | None = None  # exact favorite song id; set only on unheard recommendations
    cosine: float | None = None


class Galaxy(BaseModel):
    stars: list[Star]
    sampled: bool
    missing: int
    explained: float


class Unavailable(Exception):
    pass


def _eligible(rows, profile: Profile, policy: Policy, avoid: set[str]) -> tuple[list[build.Cand], set[str]]:
    # Don't transfer a like by a fuzzy title match. The catalog ↔ library pair must be verified.
    liked = set()
    songs = {}
    rejected = {t.fp for t in profile.tracks.values() if t.key in profile.disliked_ids and t.fp}
    for row in rows:
        if row.nd_song_id in songs or not re.fullmatch(r"[a-zA-Z0-9_-]{1,64}", row.nd_song_id):
            continue
        candidate = build.Cand(library_track(row), nd_song_id=row.nd_song_id)
        ref = candidate.track.ref
        if (candidate.key in avoid or ref in avoid or policy.blocked(candidate)
                or build.disliked_candidate(candidate, profile)
                or (profile.disliked_artists and any(artist_key(a) in profile.disliked_artists
                                                     for a in artist_credits(row.artist, row.title)))):
            if row.fingerprint and row.fingerprint != "|":
                rejected.add(row.fingerprint)
            continue
        known = profile.find(ref=ref, nd_song_id=row.nd_song_id)
        if known and known.liked:
            liked.add(candidate.key)
        songs[row.nd_song_id] = candidate, row.fingerprint
    return [c for c, fp in songs.values() if fp not in rejected], liked


async def _library(user_id: int):
    now = utcnow()
    async with session_scope() as s:
        snapshot = await load_snapshot(s, user_id, now=now)
        policy = await read_policy(s, user_id)
        avoid = set(await s.scalars(select(RecordingPreference.ref).where(RecordingPreference.user_id == user_id)))
        avoid.update(await s.scalars(select(RecordingFeedback.ref).where(
            RecordingFeedback.user_id == user_id, RecordingFeedback.revoked_at.is_(None))))
    profile = await asyncio.to_thread(calculate_profile, snapshot, now=now, timezone=get_settings().timezone)
    # Reserve space for favorites even in a large collection, without letting them crowd out discoveries.
    favorites = nlargest(LIMIT // 4, (t for t in profile.tracks.values() if t.liked),
                         key=lambda t: (t.last_positive or datetime.min, t.score, t.key))
    priority = or_(Track.nd_song_id.in_([t.nd_song_id for t in favorites if t.nd_song_id]),
                   Track.deezer_track_id.in_([t.ref[3:] for t in favorites if t.ref and t.ref.startswith("dz:")]))
    query = select(Track.nd_song_id, Track.deezer_track_id, Track.title, Track.artist, Track.album, Track.fingerprint,
                   Track.duration_s, Track.isrc, Track.explicit).where(
        Track.nd_song_id != "", Track.title != "", Track.duration_s > 0).order_by(
        priority.is_(True).desc(), (Track.id * 2654435761) % 4294967296, Track.id).limit(LIMIT + 1)
    async with session_scope() as s:
        rows = (await s.execute(query)).all()
    sampled = len(rows) > LIMIT
    if sampled:
        rows.pop()
    songs, liked = await asyncio.to_thread(_eligible, rows, profile, policy, avoid)
    if not songs:
        raise Unavailable("Нет подходящих песен с известной длительностью. Проверьте библиотеку и ограничения рекомендаций.")
    # Keep a deterministic order, including for coincident points and ties in similarity.
    order = {t.key: i for i, t in enumerate(favorites)}
    songs.sort(key=lambda c: (c.key not in liked, order.get(c.key, LIMIT), c.key))
    return songs, liked, profile, policy, sampled


async def _project(songs: list[build.Cand], liked: set[str]):
    async with embedder.EmbedderClient() as client:
        space = await client.profile_v2({}, [])
        if space.model.strip().lower() in {"", "fake"}:
            raise Unavailable("Для галактики нужна рабочая модель аудиоанализа, а не тестовая.")
        if space.facets:
            raise embedder.EmbedderDown("unexpected centers for an empty profile")
        anchors = [c for c in songs if c.key in liked][:affinity.MAX_ANCHORS]
        if anchors:
            audio = (await client.vectors_v2([c.key for c in anchors], space)).vectors
            available = [c for c in anchors if c.key in audio]
            distinct = {}
            for c in available:
                distinct.setdefault(c.artist, c.key)
            available.sort(key=lambda c: distinct[c.artist] != c.key)
            # One center per actual recording, never a mean inferred from an artist or an album.
            space.facets = [embedder.TasteFacet(id=c.key, members=[c.key], weight=1, center=audio[c.key])
                            for c in available[:ANCHORS]]
        projection = await client.project_v2([c.key for c in songs], space)
    if not projection.points:
        raise Unavailable("В выборке ещё нет песен с аудиоанализом. Дождитесь анализа библиотеки и обновите карту.")
    if (projection.basis != "global" or any(not 0 <= n <= 1.000001 for n in projection.explained)
            or sum(projection.explained) > 1.000001 or any(f.id not in projection.points for f in space.facets)
            or any(abs(n) > 2.000001 for xy in projection.points.values() for n in xy)
            or any(abs(n) > 1.000001 for scores in projection.facet_cos.values() for n in scores)):
        raise embedder.EmbedderDown("inconsistent projection")
    return projection, [f.id for f in space.facets]


async def galaxy(user_id: int) -> Galaxy:
    if not embedder.configured():
        raise Unavailable("На Хабе не настроен аудиоанализ. Без него нельзя построить карту звучания.")
    songs, liked, profile, policy, sampled = await _library(user_id)
    projection, anchors = await _project(songs, liked)
    stars = {}
    candidates = []
    cfg = get_settings().cfg.mixes
    for c in songs:
        if c.key not in projection.points:
            continue
        x, y = projection.points[c.key]
        t = c.track
        stars[c.key] = Star(nd_song_id=c.nd_song_id, artist=t.artist, title=t.title, album_title=t.album_title,
                            duration_s=t.duration_s, x=x, y=y, liked=c.key in liked)
        if (anchors and c.key not in liked and max(projection.facet_cos[c.key]) >= affinity.CLOSE
                and policy.multiplier(c) == 1 and build.keep(c, profile, cfg)):
            candidates.append(c)
    if candidates:
        # Honor even old listens outside the scoring window, and account-local imports and downloads.
        unheard = await affinity.unplayed(profile, candidates, await affinity.exact_likes(profile))
        groups = {key: [] for key in anchors}
        for c in candidates:
            if c.track.ref not in unheard:
                continue
            scores = projection.facet_cos[c.key]
            score = max(scores)
            anchor = anchors[scores.index(score)]
            star, favorite = stars[c.key], stars[anchor]
            # Prefer close neighbors on the map among good *full-vector* matches. Do not move either point.
            distance = math.hypot(star.x - favorite.x, star.y - favorite.y)
            groups[anchor].append((score / (1 + distance), c.key, score))
        for key, matches in groups.items():
            for _, song, score in nlargest(PER_ANCHOR, matches):
                stars[song].near = stars[key].nd_song_id
                stars[song].cosine = min(1., score)
    return Galaxy(stars=list(stars.values()), sampled=sampled, missing=len(projection.missing),
                  explained=min(1., sum(projection.explained)))
