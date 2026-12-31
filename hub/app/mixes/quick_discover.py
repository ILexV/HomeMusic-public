"""Shortlist unheard, available songs without starting a wave or creating a listening decision."""
from __future__ import annotations

import asyncio
import random
from collections import Counter

from pydantic import BaseModel
from sqlalchemy import func, select

from app import listen
from app.catalog.models import CatalogTrack
from app.config import get_settings
from app.db import session_scope
from app.matching.normalize import artist_credits, fingerprint
from app.mixes import affinity, build, smooth, taste_select
from app.mixes.moment_audio import MAX_SECONDS
from app.mixes.resolve import library_track
from app.mixes.taste import Profile, artist_key
from app.mixes.taste_math import V2Profile, calculate_baseline, calculate_profile
from app.mixes.taste_snapshot import load_snapshot
from app.models import Track, utcnow
from app.recommendation_policy import Policy, read_policy
from app.recording_models import RecordingFeedback

DECK_SIZE = 24
CATALOG_LIMIT = 5


class Card(BaseModel):
    ref: str
    title: str
    artist: str
    album_title: str | None
    duration_s: int
    reason: str


def card(t: CatalogTrack, reason: str, nd: str | None = None) -> Card:
    return Card(ref=f"nd:{nd}" if nd else t.ref, title=t.title, artist=t.artist, album_title=t.album_title,
                duration_s=t.duration_s, reason=reason)


def excerpt_start(bins: list[tuple[float, float]], seconds: int) -> int | None:
    """A sustained, dynamic passage, not the loudest single transient. Bins are one second each."""
    if len(bins) < seconds:
        return None
    peak = max(level for level, _ in bins)
    if peak <= 0:
        return None
    # Reward presence, motion and rhythmic accents. Penalize gaps, and prefer an
    # interior window on ties (a flat recording gives no evidence for an intro).
    prefix = [0.0]
    previous = bins[0][0]
    for level, attack in bins:
        change = min(abs(level - previous) / peak, .5)
        value = .6 * level / peak + .25 * attack + .15 * change
        prefix.append(prefix[-1] + (value if level >= .1 * peak else -.5))
        previous = level
    last = len(bins) - seconds

    def score(i: int) -> float:
        content = (prefix[i + seconds] - prefix[i]) / seconds
        edges = min(bins[i][0], bins[i + seconds - 1][0]) / peak
        return content + .04 * edges - .015 * abs(i - .42 * last) / max(1, last)

    return max(range(last + 1), key=score)


async def _library(s, rng: random.Random) -> list[build.Cand]:
    # Bounded primary-key walks: a fresh shelf and a rotating slice from deeper
    # in the library. Never ORDER BY random() or stat every file on the server.
    last = await s.scalar(select(func.max(Track.id))) or 0
    query = select(Track).where(Track.nd_song_id.is_not(None), Track.duration_s.between(30, MAX_SECONDS))
    latest = list(await s.scalars(query.order_by(Track.id.desc()).limit(160)))
    if last > 160:
        # Several short walks avoid a whole deck being dominated by one large import.
        stride = max(1, (last - 160) // 4)
        for group in range(4):
            pivot = group * stride + rng.randint(1, stride)
            latest.extend(await s.scalars(query.where(Track.id >= pivot).order_by(Track.id).limit(40)))
    pool = {t.nd_song_id: build.Cand(library_track(t), nd_song_id=t.nd_song_id) for t in latest if t.nd_song_id}
    return list(pool.values())


async def _radio(p: Profile, rng: random.Random) -> tuple[list[build.Cand], str]:
    artists = taste_select.artist_seeds(p, p.seeds(6), 6)
    if not artists:
        return [], "Для радио из каталога выберите любимых исполнителей или поставьте лайки."
    seed = rng.choice(artists)
    group, = await build.run_generators({
        "deezer_radio": lambda: asyncio.wait_for(build.deezer_radio(p, [seed]), timeout=3),
    })
    if group.error or not group.tracks:
        return [], "Радио из каталога сейчас недоступно."
    pool = build.merge([group])
    await build.link_library(pool)
    # A linked library version can differ in duration and credits from a
    # catalog listing. Show and analyze the same recording.
    ids = [c.nd_song_id for c in pool.values() if c.nd_song_id]
    local = {}
    if ids:
        async with session_scope() as s:
            rows = await s.scalars(select(Track).where(Track.nd_song_id.in_(ids)))
            local = {t.nd_song_id: library_track(t) for t in rows}
    tracks = []
    for c in pool.values():
        if c.nd_song_id:
            if c.nd_song_id not in local:
                continue
            c.track = local[c.nd_song_id]
        c.explanation = [f"Радио по исполнителю «{seed[0]}»" if seed[0] else "Радио по выбранному исполнителю"]
        tracks.append(c)
    return tracks, ""


def _eligible(c: build.Cand, p: Profile, policy: Policy, avoid: set[str]) -> bool:
    t = c.track
    if not t.title or not t.artist or not t.duration_s or not 30 <= t.duration_s <= MAX_SECONDS:
        return False
    if c.key in avoid or t.ref in avoid or not (c.nd_song_id or (t.source == "dz" and t.id.isdecimal())):
        return False
    if policy.blocked(c) or not build.keep(c, p, get_settings().cfg.mixes):
        return False
    return not any(artist_key(x) in p.disliked_artists for x in artist_credits(t.artist, t.title, t.artists))


async def _rank(pool: list[build.Cand], p: Profile, policy: Policy, rng: random.Random) -> list[build.Cand]:
    if not pool:
        return []
    likes = await affinity.exact_likes(p)
    unheard = await affinity.unplayed(p, pool, likes)
    pool = [c for c in pool if c.track.ref in unheard]
    # Optional geometry uses existing vectors only. No decode, preview fetch or
    # assertion of sonic similarity when there is no measured pair.
    space = p if isinstance(p, V2Profile) else V2Profile(p.user_id, p.now)
    vectors = await affinity.measure(space, pool, likes) if pool and likes else {}
    if space.geometry and space.geometry.model == "fake":
        vectors = {}
    anchors = [(t, vectors[t.key]) for t in likes[:affinity.MAX_ANCHORS] if t.key in vectors]
    for c in pool:
        score = .5 + rng.random() * .25
        if c.explanation:
            score += .4
        if c.novelty == build.NEW_TRACK_KNOWN_ARTIST:
            c.explanation.append("Новая песня знакомого исполнителя")
            score += .2
        elif not c.explanation:
            c.explanation.append("В вашей истории нет этой записи • знакомство с музыкой из библиотеки")
        if c.key in vectors:
            closeness, match = affinity.closest(vectors[c.key], anchors)
            if match and closeness >= affinity.CLOSE and match.artist and match.title:
                c.explanation = [f"По звучанию близко к вашему лайку «{match.artist} — {match.title}»"]
                score += closeness
        c.score = score * policy.multiplier(c)
    return sorted(pool, key=lambda c: -c.score)


def _diverse(pool: list[build.Cand], limit: int) -> list[build.Cand]:
    # Use the second song by an artist only after all first choices.
    counts = Counter()
    first, second = [], []
    seen = set()
    for c in pool:
        keys = {c.key, c.track.ref, fingerprint(c.track.artist, c.track.title)}
        if not seen.isdisjoint(keys) or counts[c.artist] >= 2:
            continue
        seen.update(keys)
        (second if counts[c.artist] else first).append(c)
        counts[c.artist] += 1
        if len(first) == limit:
            break
    return (first + second)[:limit]


async def shortlist(user_id: int, avoid: set[str], private: bool, turn: int) -> tuple[list[Card], str]:
    now = utcnow()
    rng = random.Random(f"discover:{user_id}:{now.date()}:{turn}")
    settings = get_settings()
    async with session_scope() as s:
        inputs = await load_snapshot(s, user_id, now=now)
        policy = await read_policy(s, user_id)
        local = await _library(s, rng)
        avoid.update(await s.scalars(select(RecordingFeedback.ref).where(
            RecordingFeedback.user_id == user_id, RecordingFeedback.revoked_at.is_(None))))
    # The local baseline has the configured v1 semantics without resolving all
    # historical catalog titles over the network.
    calculate = calculate_profile if settings.cfg.mixes.taste_model == "v2" else calculate_baseline
    p = await asyncio.to_thread(calculate, inputs, now=now, timezone=settings.timezone)
    if private:
        remote, notice = [], "Приватный режим • только библиотека, без запроса радио."
    else:
        remote, notice = await _radio(p, rng)
    eligible = [c for c in remote + local if _eligible(c, p, policy, avoid)]
    ranked = await _rank(eligible, p, policy, rng)
    library = _diverse([c for c in ranked if c.nd_song_id], DECK_SIZE * 3)
    catalog = _diverse([c for c in ranked if not c.nd_song_id], CATALOG_LIMIT)
    # Only existing library files and verified, complete catalog recordings.
    # Use the preview reserve: never replace a playing wave's prefetch queue.
    files = await smooth.sources(user_id, [c.key for c in library])
    ready = {key for key, source in files.items() if source.stamp[2] > 0}
    if catalog:
        states = await listen.prepare_wave(user_id, {c.key: c.track.duration_s for c in catalog},
                                           timeout_s=2, preview=True)
        ready.update(key for key, status in states.items() if status == "ready")
        if "pending" in states.values():
            notice = "Проверяем полные записи из каталога. Обновите подборку через несколько секунд."
        elif "ready" not in states.values():
            notice = "Для треков из каталога не нашлось полных записей."
    choices = _diverse([c for c in ranked if c.key in ready], DECK_SIZE)
    return [card(c.track, " • ".join(c.explanation), c.nd_song_id) for c in choices], notice
