"""V2 consumer helpers: bounded geometry operations and deterministic facet-aware seed selection."""
from __future__ import annotations

import hashlib
import math
import random
from collections import Counter
from datetime import UTC, timedelta
from zoneinfo import ZoneInfo

from app.mixes import embedder
from app.mixes.taste import SEED_DAYS, Profile, TasteTrack, artist_key
from app.mixes.taste_math import V2Profile


def source_weights(p: V2Profile):
    # The geometry service has a 5000-item limit. Bound source inputs deterministically.
    positive = dict(sorted(p.positive_weights().items(), key=lambda x: (-x[1], x[0]))[:5000])
    return positive, sorted(p.negative_keys())[:5000]


async def prepare(p: V2Profile) -> None:
    p.geometry = None
    if not embedder.configured():
        return
    try:
        async with embedder.EmbedderClient() as client:
            p.geometry = await client.profile_v2(*source_weights(p))
    except embedder.EmbedderDown:
        pass


async def geometry_scores(p: V2Profile, candidates, extra_keys=()):
    """One operation, one mean. Any stale batch discards every old coordinate, then retries once."""
    for c in candidates:
        c.sim = None
    p.geometry = None
    if not embedder.configured():
        return {}
    positive, negative = source_weights(p)
    keys = list(dict.fromkeys([*(c.key for c in candidates), *extra_keys]))
    for attempt in range(2):
        try:
            async with embedder.EmbedderClient() as client:
                geometry = await client.profile_v2(positive, negative)
                similarity = await client.similarity_v2([c.key for c in candidates], geometry)
                vectors = await client.vectors_v2(keys, geometry)
            # Publish only after every batch succeeds, never partial results from a stale space.
            p.geometry = geometry
            for c in candidates:
                c.sim = similarity.scores.get(c.key)
            return vectors.vectors
        except embedder.EmbedderSpaceExpired:
            if attempt:
                break
        except embedder.EmbedderDown:
            break
    return {}


def facet_names(p: V2Profile) -> list[dict]:
    if p.geometry is None:
        return [{"id": "fallback", "weight": 1.0, "artists": [], "members": sorted(p.positive_weights())}]
    result = []
    for facet in p.geometry.facets:
        counts = Counter()
        for key in facet.members:
            if (t := p.tracks.get(key)) and t.artist:
                counts[artist_key(t.artist)] += p.audio_weight(t)
        names = [p.artist_names.get(key, key) for key, _ in sorted(counts.items(), key=lambda x: (-x[1], x[0]))[:2]]
        result.append({"id": facet.id, "weight": facet.weight, "artists": names, "members": facet.members})
    return result


def _day(p: Profile):
    if isinstance(p, V2Profile):
        return p.now.replace(tzinfo=UTC).astimezone(ZoneInfo(p.timezone)).date()
    from app.mixes.build import local_now
    return local_now(p.now).date()


def cold_artists(p: Profile, n: int) -> list[dict]:
    artists = {a["ref"]: a for a in p.picked_artists if a.get("ref")}
    if isinstance(p, V2Profile):
        for state in p.favorite_states.values():
            if state.target_type == "artist" and state.liked and state.ref:
                artists.setdefault(state.ref, {"ref": state.ref, "name": (state.data or {}).get("name", "")})
    salt = f"{p.user_id}|{_day(p)}|artist|"
    return sorted((a for ref, a in artists.items() if ref.startswith("dz:") and ref not in p.disliked_artist_refs
                   and artist_key(a.get("name")) not in p.disliked_artists),
                  key=lambda a: hashlib.sha256((salt + a["ref"]).encode()).digest())[:n]


def artist_seeds(p: Profile, tracks: list[TasteTrack], n: int) -> list[tuple[str, str | None]]:
    """The same representative track artists, plus direct artist likes that need no representative song."""
    pool = {artist_key(t.artist): (t.artist, t.track.artist_ref if t.track else None) for t in tracks if t.artist}
    if isinstance(p, V2Profile):
        for state in p.favorite_states.values():
            if state.target_type == "artist" and state.liked and (name := (state.data or {}).get("name")):
                pool[artist_key(name)] = (name, state.ref)
    if not pool:
        return [(a.get("name", ""), a["ref"]) for a in cold_artists(p, n)]
    salt = f"{p.user_id}|{_day(p)}|source|"
    keys = sorted((k for k, (_, ref) in pool.items() if k not in p.disliked_artists and
                   ref not in p.disliked_artist_refs), key=lambda k: hashlib.sha256((salt + k).encode()).digest())
    return [pool[k] for k in keys[:n]]


def select_profile_seeds(p: Profile, n: int, max_per_artist: int = 2, *, exclude=frozenset()) -> list[TasteTrack]:
    """Draw from current likes and recent listening. Each artist gets a first turn before a second track."""
    if n <= 0:
        return []

    def usable(t):
        return (isinstance(p, V2Profile) or (t.artist and t.title)) and not p.disliked(
            ref=t.ref, nd_song_id=t.nd_song_id, artist=t.artist, artist_ref=t.track.artist_ref if t.track else None)

    if isinstance(p, V2Profile):
        pool = p.active_seed_pool()
    else:
        since = p.now - timedelta(days=SEED_DAYS)
        pool = [t for t in p.tracks.values() if ((t.liked and t.score >= 0) or
                (t.score > 0 and t.last_event and t.last_event >= since)) and usable(t)]
    if not pool and not (isinstance(p, V2Profile) and p.has_recent_positive):
        pool = [t for t in p.tracks.values() if t.downloaded and t.score >= 0 and usable(t)]
    if exclude:
        pool = [t for t in pool if t.key not in exclude]
    if not pool:
        return []

    # An album with many tracks should not buy its artist many more lottery tickets.
    # Its total sampling weight is the strongest eligible track, distributed over its songs.
    rng = random.Random(f"{p.user_id}|{_day(p)}|seeds")
    artists = {t.key: artist_key(t.artist) or f"unknown:{t.key}" for t in pool}
    total, strongest = Counter(), Counter()
    pool.sort(key=lambda t: t.key)
    for t in pool:
        a, w = artists[t.key], max(1.0, t.score)
        total[a] += w
        strongest[a] = max(strongest[a], w)

    def priority(t):
        a = artists[t.key]
        return -math.log(max(rng.random(), 1e-15)) * total[a] / (strongest[a] * max(1.0, t.score))

    pool.sort(key=priority)
    available = set(artists)
    groups = []
    if isinstance(p, V2Profile) and p.geometry is not None:
        for facet in sorted(p.geometry.facets, key=lambda f: (-f.weight, f.id)):
            members = available.intersection(facet.members)
            if members:
                groups.append((facet.weight, members))
                available -= members
    if available:
        # Tracks without vectors (including old likes) share slots with the measured facets.
        missing_share = len({artists[k] for k in available}) / len(total)
        groups.append((missing_share, available))
    out, selected, counts = [], set(), Counter()
    allocations = [0] * len(groups)
    liked = [t for t in pool if t.liked or t.album_liked]
    for cap in range(1, max_per_artist + 1):
        # A large history of automatic plays is not a substitute for current explicit preferences.
        # Empty liked/facet slots return to the rest of the pool, never to a repeated artist first.
        for candidates, target in ((liked, n // 2), (pool, n)):
            while candidates and len(out) < target:
                order = sorted(range(len(groups)), key=lambda i: (
                    not (groups[i][0] >= .15 and not allocations[i]), -groups[i][0] / (allocations[i] + 1)))
                for i in order:
                    t = next((t for t in candidates if t.key in groups[i][1] and t.key not in selected and
                              counts[artists[t.key]] < cap), None)
                    if t is not None:
                        allocations[i] += 1
                        counts[artists[t.key]] += 1
                        selected.add(t.key)
                        out.append(t)
                        break
                else:
                    break
    return out


async def enrich_selected(p: V2Profile, selected: list[TasteTrack]) -> list[TasteTrack]:
    from app.mixes.taste import _catalog_info

    need = [t.ref for t in selected if t.ref and (not t.artist or not t.title)]
    info = await _catalog_info(need) if need else {}
    out, counts = [], Counter()
    for t in selected:
        if t.ref and (ct := info.get(t.ref)):
            t.track, t.artist, t.title, t.duration_s = ct, ct.artist, ct.title, ct.duration_s
            p.artist_names[artist_key(t.artist)] = t.artist
        if t.artist and t.title and counts[artist_key(t.artist)] < 2 and not p.disliked(
                ref=t.ref, nd_song_id=t.nd_song_id, artist=t.artist,
                artist_ref=t.track.artist_ref if t.track else None):
            counts[artist_key(t.artist)] += 1
            out.append(t)
    return out


def onboarding_reserve(p: V2Profile, n: int, selected: list[TasteTrack]) -> int:
    reserve = round((1 - p.maturity) * n)
    return min(reserve, n // 2) if selected else reserve


async def seeds(p: Profile, n: int, *, exclude=frozenset()) -> list[TasteTrack]:
    from app.mixes.build import cold_seeds

    v2 = isinstance(p, V2Profile)
    n = min(8, max(0, n)) if v2 else max(0, n)
    reserve = 0
    selected = select_profile_seeds(p, n, exclude=exclude)
    if v2:
        selected = await enrich_selected(p, selected)
        reserve = onboarding_reserve(p, n, selected)
    if not reserve and len(selected) == n:
        return selected
    cold = await cold_seeds(p, n, exclude=exclude)
    out, seen, counts = [], set(), Counter()

    def append(t):
        a = artist_key(t.artist)
        if t.key not in seen and counts[a] < 2:
            seen.add(t.key)
            counts[a] += 1
            out.append(t)

    for group, target in ((selected, n - reserve), (cold, n), (selected, n)):
        for t in group:
            if len(out) >= target:
                break
            append(t)
    return out
