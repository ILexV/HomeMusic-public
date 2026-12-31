"""Building a «Микс дня» (MIXES.md 6.1): generators → filters → score → 50 songs (+ reserve) → order → name.

- Generators give ranked lists of catalog tracks: «Любимое» (`favorites`), «Тайник» (`stash`), «Похожее»
  (`ytm_radio`, `lastfm_similar`, `deezer_radio`), «Незнакомое» (`yandex_similar`, `similar_artists`), «Новинки»
  (`new_releases`), «Моя волна» Яндекса (`yandex_wave`). A generator that fails is left out (its error goes to the
  mix's stats); the mix is made of the others.
- A familiar song has qualifying listening or explicit preference evidence. A new track of a familiar artist
  and a track by a new artist both occupy discovery slots. Recently played songs still rest.
- Score: Σ weight / log2(position + 2) over the generators that gave it, + 1.5·sim (the embedder: closeness to the
  taste by sound), + 0.2·popularity (Deezer rank, log); a picked artist's next song is worth less.
- Mode shares (familiar / new): normal 40/60, favorites 80/20, discover 10/90; ≤ 2 songs of an artist; order —
  a strong familiar song first, then the shares interleaved, the next song the closest by sound of a few best ones,
  never the same artist twice in a row.
"""

from __future__ import annotations

import asyncio
import hashlib
import logging
import math
import time
from collections.abc import Awaitable, Callable, Iterable
from dataclasses import dataclass, field, replace
from datetime import datetime, timedelta
from itertools import batched, islice
from typing import Any
from zoneinfo import ZoneInfo

from sqlalchemy import select

from app.catalog.models import CatalogTrack, split_ref
from app.config import get_settings
from app.db import session_scope
from app.matching.normalize import fingerprint, normalize_artist, split_version, version_kind
from app.mixes import affinity, embedder, recent_offers, sources
from app.mixes.resolve import resolve_hits
from app.mixes.taste import Profile, TasteTrack, artist_key
from app.mixes.taste_math import V2Profile
from app.mixes.taste_select import artist_seeds, cold_artists
from app.mixes.taste_select import seeds as select_seeds
from app.models import Import, Track, utcnow
from app.services import svc

log = logging.getLogger(__name__)

MODES = {"normal": 0.4, "favorites": 0.8, "discover": 0.1, "exact": 0.0}
MODE_TITLES = {"normal": "Обычный", "favorites": "Любимое", "discover": "Незнакомое", "exact": "Точно в мой вкус"}
GENERATOR_TITLES = {
    "audio_neighbors": "По звучанию любимых песен",
    "favorites": "Любимое", "stash": "Тайник", "ytm_radio": "Похожее: радио YouTube Music",
    "lastfm_similar": "Похожее: Last.fm", "deezer_radio": "Похожее: радио Deezer",
    "yandex_similar": "Незнакомое: похожие Яндекса", "similar_artists": "Незнакомое: похожие исполнители",
    "new_releases": "Новинки", "yandex_wave": "Моя волна Яндекса",
}
BANNED_VERSIONS = {"karaoke", "instrumental", "cover", "slowed", "sped up", "8d", "bass boosted", "remix", "live"}
REJECT_REASONS = ("disliked", "version", "duration", "recent", "negative_score")  # `keep_reason`
UNFAMILIAR_MAX_LISTENS = 5
FAMILIAR_TRACK = "familiar_track"
NEW_TRACK_KNOWN_ARTIST = "new_track_known_artist"
NEW_ARTIST = "new_artist"
DISCOVERIES = {NEW_TRACK_KNOWN_ARTIST, NEW_ARTIST}
RECENT_DAYS = 3
FAVORITE_REST_DAYS = 7
STASH_REST_DAYS = 60
SIM_WEIGHT, POP_WEIGHT, ARTIST_PENALTY = 1.5, 0.2, 0.3
ORDER_LOOKAHEAD = 4
EMBED_CANDIDATES = 300  # candidates sent to the embedder (best by score without sound)
WEEKDAYS = ["понедельник", "вторник", "среда", "четверг", "пятница", "суббота", "воскресенье"]
WEEKDAYS_ACC = ["понедельник", "вторник", "среду", "четверг", "пятницу", "субботу", "воскресенье"]


@dataclass
class Cand:
    track: CatalogTrack
    gens: dict[str, int] = field(default_factory=dict)  # generator -> best position in its list
    familiar: bool = False
    nd_song_id: str | None = None
    library_track_id: int | None = None
    sim: float | None = None
    score: float = 0.0
    # analytics of a mix's song (INSIGHTS.md 6.6), set by `build`: the parts of its score, what the profile knew of it
    parts: dict[str, Any] | None = None
    known: dict[str, Any] | None = None
    explanation: list[str] = field(default_factory=list)
    recent_offer_penalty: float = 0.0
    novelty: str | None = None  # absent from historical decisions; never infer those from `familiar`
    wave_genres: frozenset[str] = frozenset()  # first/second source membership in a two-genre wave
    direction: str | None = None
    direction_weights: dict[str, float] | None = None
    inspiration: str | None = None
    likeness: float | None = None
    exact: bool = False
    dna_fit: float = 0.
    moment_fit: float = 0.

    @property
    def key(self) -> str:
        """The audio vector key: the library song, else the catalog track."""
        return embedder.song_key(self.nd_song_id) if self.nd_song_id else self.track.ref

    @property
    def artist(self) -> str:
        return artist_key(self.track.artist)

    @property
    def generator(self) -> str:
        contributions = (self.parts or {}).get("generator_contributions")
        if contributions:
            return max(contributions, key=contributions.get)
        w = get_settings().cfg.mixes.weights
        return max(self.gens, key=lambda g: w.get(g, 0.5) / math.log2(self.gens[g] + 2)) if self.gens else "seed"

    def features(self) -> dict[str, Any]:
        return {"track": self.track.model_dump(mode="json"), "generators": self.gens, "sim": self.sim,
                "rank": self.track.rank, "familiar": self.familiar, "score_parts": self.parts, "profile": self.known,
                "novelty": self.novelty, "explanation": list(self.explanation)}


@dataclass
class GenResult:
    name: str
    tracks: list[CatalogTrack] = field(default_factory=list)
    error: str | None = None
    off: bool = False  # not configured / not available (no key, no token)
    seconds: float = 0.0


@dataclass(frozen=True)
class ReplayCandidate:
    candidate: Cand
    restriction: str | None
    multiplier: float


@dataclass(frozen=True)
class ReplayInputs:
    candidates: tuple[ReplayCandidate, ...]  # original merge order, before filtering
    total: int
    weights: dict[str, float]
    vectors: dict[str, list[float]]  # actual coordinates used by order(), including its missing-vector fallback
    known_artist_share: float | None = None  # frozen at build time; None means score-led selection


@dataclass
class Built:
    active: list[Cand]
    reserve: list[Cand]
    title: str
    description: str
    stats: dict[str, Any]
    replay: ReplayInputs | None = None


Gen = Callable[[], Awaitable[list[CatalogTrack]]]


class Off(Exception):
    """The generator is not available (no Last.fm key, no Yandex token)."""


# --- generators -----------------------------------------------------------------------------------------------


def taste_track(t: TasteTrack) -> CatalogTrack | None:
    if t.track is not None:
        return t.track
    if t.ref and t.ref.startswith("dz:") and t.artist:
        return CatalogTrack(ref=t.ref, source="dz", id=split_ref(t.ref)[1], title=t.title, artist=t.artist,
                            artists=[t.artist], duration_s=t.duration_s)
    if t.nd_song_id and t.artist:
        return CatalogTrack(ref=f"nd:{t.nd_song_id}", source="nd", id=t.nd_song_id, title=t.title, artist=t.artist,
                            artists=[t.artist], duration_s=t.duration_s)
    return None


def _stable(key: str, salt: str) -> str:
    return hashlib.sha1(f"{salt}|{key}".encode()).hexdigest()


def favorites(p: Profile) -> list[CatalogTrack]:
    """The best of the profile, not heard for a week."""
    rest = p.now - timedelta(days=FAVORITE_REST_DAYS)
    best = sorted((t for t in p.tracks.values() if t.score > 0 and
                   (not isinstance(p, V2Profile) or t.familiar) and
                   ((t.last_heard if isinstance(p, V2Profile) else t.last_played) is None or
                    (t.last_heard if isinstance(p, V2Profile) else t.last_played) < rest)),
                  key=lambda t: -t.score)
    return [x for t in best if (x := taste_track(t)) is not None]


def stash(p: Profile) -> list[CatalogTrack]:
    """Own ♥ and downloads not heard for 60 days or never, in an order of the day."""
    rest = p.now - timedelta(days=STASH_REST_DAYS)
    if isinstance(p, V2Profile):
        from datetime import UTC
        day = p.now.replace(tzinfo=UTC).astimezone(ZoneInfo(p.timezone)).date().isoformat()
    else:
        day = p.now.date().isoformat()
    pool = [t for t in p.tracks.values()
            if (t.liked or t.downloaded or (isinstance(p, V2Profile) and t.album_liked)) and
            (isinstance(p, V2Profile) or t.score >= 0) and
            ((t.last_heard if isinstance(p, V2Profile) else t.last_played) is None or
             (t.last_heard if isinstance(p, V2Profile) else t.last_played) < rest)]
    pool.sort(key=lambda t: _stable(t.key, day))
    return [x for t in pool if (x := taste_track(t)) is not None]


async def _by_seeds(seeds: list[TasteTrack], fetch: Callable[[TasteTrack], Awaitable[list[sources.Hit]]],
                    source: str, limit: int | None = None) -> list[CatalogTrack]:
    """A source asked by every seed; the lists interleaved (each seed's first, then its second...)."""
    lists = await asyncio.gather(*(fetch(t) for t in seeds), return_exceptions=True)
    errors = [x for x in lists if isinstance(x, BaseException)]
    ok = [x for x in lists if not isinstance(x, BaseException)]
    if errors and not ok:
        raise errors[0]
    hits = _interleave(ok)
    resolved = await resolve_hits(source, hits if limit is None else hits[:limit])
    return [t for t in resolved if t is not None]


def _interleave(lists: list[list[Any]]) -> list[Any]:
    out: list[Any] = []
    for i in range(max((len(x) for x in lists), default=0)):
        out += [x[i] for x in lists if i < len(x)]
    return out


async def artist_ref(p: Profile, key: str) -> str | None:
    """The Deezer artist of an artist the profile knows by name."""
    if isinstance(p, V2Profile):
        for state in p.favorite_states.values():
            data = state.data or {}
            if state.liked and state.target_type == "artist" and artist_key(data.get("name")) == key and state.ref:
                return state.ref
            if state.liked and state.target_type == "album" and artist_key(data.get("artist")) == key and data.get("artist_ref"):
                return data["artist_ref"]
    for t in p.tracks.values():
        if t.track is not None and t.track.artist_ref and artist_key(t.track.artist) == key:
            return t.track.artist_ref
    for a in p.picked_artists:
        if artist_key(a.get("name")) == key and a.get("ref"):
            return a["ref"]
    return await artist_by_name(p.artist_names.get(key) or key)


async def artist_by_name(name: str) -> str | None:
    if svc.deezer is None or not name:
        return None
    from app.catalog.cache import cached

    async def produce() -> str:
        found = await svc.deezer.search(name, kinds=("artist",), limit=5)
        want = normalize_artist(name)
        for a in found.artists:
            got = normalize_artist(a.name)
            if (got.text and got.text == want.text) or (got.latin and got.latin == want.latin):
                return a.ref
        return ""

    return await cached(f"mix:dz_artist:{artist_key(name)}", sources.TTL_S, produce) or None


async def _artist_refs(p: Profile, artists: list[tuple[str, str | None]]) -> list[str]:
    async def resolve(name, ref):
        return ref if ref and ref.startswith("dz:") else await artist_ref(p, artist_key(name))

    refs = await asyncio.gather(*(resolve(name, ref) for name, ref in artists))
    return list(dict.fromkeys(r for r in refs if r and r.startswith("dz:") and r not in p.disliked_artist_refs))


async def deezer_radio(p: Profile, artists: list[tuple[str, str | None]]) -> list[CatalogTrack]:
    if svc.deezer is None:
        raise Off("Deezer")
    refs = await _artist_refs(p, artists)
    lists = await asyncio.gather(*(svc.deezer.get_artist_radio(split_ref(r)[1]) for r in refs))
    return _interleave(list(lists))


async def similar_artists(p: Profile, artists: list[tuple[str, str | None]]) -> list[CatalogTrack]:
    """Top tracks of artists similar to the favourite ones that the user has not listened to."""
    if svc.deezer is None:
        raise Off("Deezer")
    refs = await _artist_refs(p, artists)
    related = await asyncio.gather(*(svc.deezer.get_artist_related(split_ref(r)[1]) for r in refs))
    names = [a.name for a in _interleave(list(related))]
    if sources.lastfm_configured():
        top = [name for name, _ in artists if name]
        try:
            more = await asyncio.gather(*(sources.lastfm_similar_artists(a) for a in top))
            names = _interleave([names, _interleave(list(more))])
        except sources.SourceDown as e:
            log.info("mix: last.fm similar artists: %s", e)
    picked: list[str] = []
    seen: set[str] = set()
    for name in names:
        k = artist_key(name)
        if k in seen or k in p.artists or p.artist_listens.get(k):
            continue
        seen.add(k)
        picked.append(name)
        if len(picked) >= 15:
            break
    found = await asyncio.gather(*(artist_by_name(n) for n in picked))
    tops = await asyncio.gather(*(svc.deezer.get_artist_top(split_ref(r)[1], limit=3) for r in found if r))
    return _interleave(list(tops))


async def new_releases(p: Profile, artists: list[tuple[str, str | None]]) -> list[CatalogTrack]:
    """Releases of the favourite artists of the last 30 days."""
    if svc.deezer is None:
        raise Off("Deezer")
    since = (p.now - timedelta(days=30)).date()
    refs = await _artist_refs(p, artists)
    pages = await asyncio.gather(*(svc.deezer.get_artist_albums(split_ref(r)[1]) for r in refs))
    fresh = _interleave([[a for a in albums if a.release_date and a.release_date >= since] for albums in pages])[:10]
    albums = await asyncio.gather(*(svc.deezer.get_album(a.id) for a in fresh))
    return _interleave([list(a.tracks or [])[:3] for a in albums])


async def yandex_token(user_id: int) -> str | None:
    """The token of the user's Yandex import kept for «Обновить» (M7)."""
    from app.security import decrypt

    async with session_scope() as s:
        enc = (await s.execute(select(Import.token_enc).where(
            Import.user_id == user_id, Import.source == "yandex", Import.token_enc.is_not(None))
            .order_by(Import.id.desc()).limit(1))).scalar_one_or_none()
    try:
        return decrypt(enc) if enc else None
    except RuntimeError:
        return None


async def yandex_wave(p: Profile) -> list[CatalogTrack]:
    token = await yandex_token(p.user_id)
    if not token:
        raise Off("нет токена Яндекса")
    hits = await sources.yandex_wave(token)
    return [t for t in await resolve_hits("yandex", hits) if t is not None]


def track_generators(seeds: list[TasteTrack], *, limit: int | None = None) -> dict[str, Gen]:
    """Metadata sources anchored to the supplied songs, independent of any account profile."""
    async def lastfm() -> list[CatalogTrack]:
        if not sources.lastfm_configured():
            raise Off("нет LASTFM_API_KEY")
        return await _by_seeds(seeds, lambda t: sources.lastfm_similar_tracks(t.artist, t.title, limit=30), "lastfm", limit)

    return {
        "ytm_radio": lambda: _by_seeds(seeds, lambda t: sources.ytm_radio(t.artist, t.title), "ytm", limit),
        "lastfm_similar": lastfm,
        "yandex_similar": lambda: _by_seeds(seeds, lambda t: sources.yandex_similar(t.artist, t.title, t.duration_s),
                                            "yandex", limit),
    }


def generators(p: Profile, seeds: list[TasteTrack]) -> dict[str, Gen]:
    async def const(x: list[CatalogTrack]) -> list[CatalogTrack]:
        return x

    artists = artist_seeds(p, seeds, 10)

    return {
        "favorites": lambda: const(favorites(p)),
        "stash": lambda: const(stash(p)),
        **track_generators(seeds),
        "deezer_radio": lambda: deezer_radio(p, artists[:3]),
        "similar_artists": lambda: similar_artists(p, (artists[3:] + artists[:3])[:3]),
        "new_releases": lambda: new_releases(p, artists),
        "yandex_wave": lambda: yandex_wave(p),
    }


async def run_generators(gens: dict[str, Gen]) -> list[GenResult]:
    async def one(name: str, fn: Gen) -> GenResult:
        t0 = time.monotonic()
        try:
            out = GenResult(name, tracks=await fn())
        except Off as e:
            out = GenResult(name, error=str(e), off=True)
        except Exception as e:
            log.warning("mix generator %s failed: %r", name, e)
            out = GenResult(name, error=repr(e)[:300])
        out.seconds = round(time.monotonic() - t0, 2)
        return out

    return list(await asyncio.gather(*(one(n, f) for n, f in gens.items())))


async def cold_seeds(p: Profile, n: int, *, exclude=frozenset()) -> list[TasteTrack]:
    """Top tracks of a daily sample of picked or explicitly saved artists."""
    if svc.deezer is None:
        return []
    artists = cold_artists(p, max(n, min(8, n + len(exclude))))
    tops = await asyncio.gather(*(svc.deezer.get_artist_top(split_ref(a["ref"])[1], limit=2) for a in artists),
                                return_exceptions=True)
    tracks = _interleave([x for x in tops if not isinstance(x, BaseException)])
    out = []
    for t in tracks:
        known = p.find(ref=t.ref, fp=fingerprint(t.artist, t.title))
        key = known.key if known else t.ref
        nd = known.nd_song_id if known else None
        if (key in exclude or (known and known.score < 0) or
                p.disliked(ref=t.ref, nd_song_id=nd, artist=t.artist, artist_ref=t.artist_ref)):
            continue
        out.append(TasteTrack(key=key, ref=t.ref, nd_song_id=nd, artist=t.artist, title=t.title,
                              duration_s=t.duration_s, track=t))
        if len(out) == n:
            break
    return out


# --- candidates ---------------------------------------------------------------------------------------------------


def merge(results: list[GenResult]) -> dict[str, Cand]:
    """One candidate per song (the same song from several generators adds up)."""
    out: dict[str, Cand] = {}
    by_fp: dict[str, str] = {}
    for r in results:
        for pos, t in enumerate(r.tracks):
            fp = fingerprint(t.artist, t.title)
            key = by_fp.get(fp) or t.ref
            c = out.get(key)
            if c is None:
                c = out[key] = Cand(track=t)
                by_fp[fp] = key
            elif c.track.source == "nd" and t.source == "dz":
                c.track = t  # the catalog record is the better one
            c.gens[r.name] = min(c.gens.get(r.name, pos), pos)
    return out


async def link_library(cands: dict[str, Cand]) -> None:
    """Which candidates the library has (its Navidrome song): those need no download."""
    from app.library.owned import annotate_tracks

    dz = [c for c in cands.values() if c.track.source == "dz"]
    async with session_scope() as s:
        for c, o in zip(dz, await annotate_tracks(s, [c.track for c in dz]), strict=True):
            if o.owned and o.nd_song_id:
                c.nd_song_id, c.library_track_id = o.nd_song_id, o.library_track_id
        nd = {c.track.id: c for c in cands.values() if c.track.source == "nd"}
        if nd:
            for tid, song in (await s.execute(select(Track.id, Track.nd_song_id)
                                              .where(Track.nd_song_id.in_(list(nd))))).all():
                nd[song].nd_song_id, nd[song].library_track_id = song, tid


def _classify(c: Cand, p: Profile) -> TasteTrack | None:
    """Classify against this account's evidence, not generator membership, ownership or artist score."""
    t = c.track
    nd = c.nd_song_id or (t.id if t.source == "nd" else None)
    known = p.find(ref=t.ref, nd_song_id=nd, fp=fingerprint(t.artist, t.title) if t.artist and t.title else None)
    c.familiar = bool(known and known.familiar)
    if c.familiar:
        c.novelty = FAMILIAR_TRACK
    else:
        names, refs = p.preferred_artists
        artist = c.artist
        familiar_artist = (t.artist_ref in refs or artist in names or
                           (artist and p.artist_listens.get(artist, 0) > UNFAMILIAR_MAX_LISTENS))
        c.novelty = NEW_TRACK_KNOWN_ARTIST if familiar_artist else NEW_ARTIST
    return known


def disliked_candidate(c: Cand, p: Profile) -> bool:
    t = c.track
    nd = c.nd_song_id or (t.id if t.source == "nd" else None)
    return p.disliked(ref=t.ref, nd_song_id=nd, artist=t.artist, artist_ref=t.artist_ref)


def keep_reason(c: Cand, p: Profile, cfg) -> str | None:
    """Return the first rejection reason, or None when kept; sets `familiar`."""
    t = c.track
    if disliked_candidate(c, p):
        return "disliked"
    if version_kind(split_version(t.title)[1]) in BANNED_VERSIONS:
        return "version"
    if t.duration_s and not cfg.min_duration_s <= t.duration_s <= cfg.max_duration_s:
        return "duration"
    known = _classify(c, p)
    if isinstance(p, V2Profile):
        if known and known.familiar and known.last_heard and known.last_heard >= p.now - timedelta(days=RECENT_DAYS):
            return "recent"
        return None
    if known is not None:
        if known.score < 0:
            return "negative_score"
        if known.last_played and known.last_played >= p.now - timedelta(days=RECENT_DAYS):
            return "recent"
    return None


def keep(c: Cand, p: Profile, cfg) -> bool:
    """Filters (MIXES.md 6.1.2); sets `familiar`."""
    return keep_reason(c, p, cfg) is None


def popularity(rank: int | None) -> float:
    return min(1.0, math.log10(rank + 1) / 6) if rank else 0.0


async def personalize(user_id: int, candidates: list[Cand]) -> str | None:
    """Recompute soft adjustments by recording, never by artist or a queue position."""
    from app.mixes import dna, moments

    if not candidates:
        return None
    keys = list(dict.fromkeys(c.key for c in candidates))
    notice = None
    try:
        taste = await dna.boosts(user_id, keys)
    except dna.Unavailable as exc:
        taste = {}
        notice = str(exc)
    fragments = await moments.boosts(user_id, keys)
    for c in candidates:
        c.dna_fit = taste.get(c.key, 0.)
        c.moment_fit = fragments.get(c.key, 0.)
    return notice


def score_parts(c: Cand, weights: dict[str, float], profile: Profile | None = None) -> dict[str, Any]:
    """Generator ranks, audio similarity, popularity and bounded negative evidence. Active track dislikes
    demote other songs by the artist even with no audio or a positive playback history; they never ban the artist."""
    effective = {g: weights.get(g, .5) * (c.direction_weights.get(g, 1.) if c.direction_weights else 1.)
                 for g in c.gens}
    contributions = {g: effective[g] / math.log2(pos + 2) for g, pos in c.gens.items()}
    gens = sum(contributions.values())
    pop = POP_WEIGHT * popularity(c.track.rank)
    artist = c.artist if profile is not None else ""
    negative_artist = profile.artist_track_dislikes[artist] if profile is not None else 0
    fatigue = 0.
    if isinstance(profile, V2Profile):
        t = profile.find(ref=c.track.ref, nd_song_id=c.nd_song_id, fp=fingerprint(c.track.artist, c.track.title))
        fatigue = t.fatigue if t else 0.
        track_penalty = .5 * max(t.score, -4) if t and t.score < 0 else 0
        negative_artist = max(negative_artist, -profile.artists.get(artist, 0))
        sound = SIM_WEIGHT * profile.maturity * (c.sim or 0)
        maturity: float | None = profile.maturity
    else:
        track_penalty = 0
        sound = SIM_WEIGHT * (c.sim or 0.0)
        maturity = None
    artist_penalty = -.3 * min(negative_artist, 3)
    like_sound = (4. if c.exact else .5) * (c.likeness or 0.)
    total = gens + sound + like_sound + pop + track_penalty + artist_penalty - fatigue + c.dna_fit + c.moment_fit
    return {"generators": gens, "sound": sound, "popularity": pop, "track_penalty": track_penalty,
            "dna_fit": c.dna_fit, "moment_fit": c.moment_fit,
            "like_sound": like_sound, "inspiration": c.inspiration, "direction": c.direction, "fatigue": fatigue,
            "artist_penalty": artist_penalty, "maturity": maturity, "total": total,
            "generator_weights": effective,
            "generator_contributions": contributions}


def score(c: Cand, weights: dict[str, float], profile: Profile | None = None) -> float:
    return score_parts(c, weights, profile)["total"]


def apply_score(c: Cand, weights: dict[str, float], profile: Profile | None, multiplier: float = 1.0) -> None:
    """Store the exact ranked inputs; reducing priority must also demote negative scores."""
    c.parts = score_parts(c, weights, profile)
    raw = c.parts["total"]
    c.score = (raw * multiplier if raw >= 0 else raw / multiplier) - c.recent_offer_penalty
    c.parts.update(temporary_multiplier=multiplier, recent_offer_penalty=c.recent_offer_penalty, total=c.score)


def snapshot_profile(c: Cand, p: Profile) -> None:
    """Refresh novelty at decision time, including restored pools and an explicitly requested Wave seed."""
    known = _classify(c, p)
    v2 = isinstance(p, V2Profile)
    c.known = None if known is None else {
        "key": known.key, "s": known.score, "positive": known.positive_raw if v2 else None,
        "negative": known.negative if v2 else None, "artist_score": p.artists.get(c.artist),
        "familiar": known.familiar}


# --- the audio term ----------------------------------------------------------------------------------------------


async def library_items() -> list[dict[str, str]]:
    async with session_scope() as s:
        rows = (await s.execute(select(Track.nd_song_id, Track.path).where(Track.nd_song_id.is_not(None)))).all()
    return [{"key": embedder.song_key(song), "path": path} for song, path in rows]


async def _preview(c: CatalogTrack) -> str | None:
    return await _deezer_preview(c.id) if c.source == "dz" else None


async def _deezer_preview(track_id: str) -> str | None:
    if svc.deezer is None:
        return None
    try:
        return await svc.deezer.preview_url(track_id)
    except Exception:
        return None


def missing_feedback(p: V2Profile, missing: Iterable[str]) -> dict[str, str | None]:
    """Catalog likes and dislikes needing audio; non-Deezer refs can only use the heard copy."""
    feedback = {}
    for key in missing:
        if key.startswith("nd:") or not (key in p.explicit_negative_keys or
                                         ((track := p.tracks.get(key)) and track.liked)):
            continue
        source, _, track_id = key.partition(":")
        feedback[key] = track_id if source == "dz" and track_id.isascii() and track_id.isdecimal() else None
    return feedback


async def preview_items(previews: dict[str, str]) -> list[dict[str, str]]:
    items = []
    for batch in batched(previews.items(), 32):
        urls = await asyncio.gather(*(_deezer_preview(track_id) for _, track_id in batch))
        items.extend({"key": key, "url": url} for (key, _), url in zip(batch, urls, strict=True) if url)
    return items


async def sound(p: Profile, cands: list[Cand], stats: dict[str, Any]) -> dict[str, list[float]]:
    """`sim` of the candidates (the embedder: closeness to the taste by sound). New candidates and catalog songs of
    the profile are embedded from their Deezer previews first; the build waits for them `mix_embed_wait_s`.
    Returns the vectors of the candidates (for the order). The service down — no audio term."""
    if isinstance(p, V2Profile):
        return await _sound_v2(p, cands, stats)
    if not embedder.configured():
        stats["embedder"] = "off"
        return {}
    st = get_settings()
    t0 = time.monotonic()
    profile = p.vector_profile()
    try:
        async with embedder.EmbedderClient() as e:
            await e.embed(await library_items())
            keys = [c.key for c in cands]
            sim = await e.similarity(keys, profile)
            previews = {k: k[3:] for k in sim.missing if k in profile and k.startswith("dz:")
                        and k[3:].isascii() and k[3:].isdecimal()}
            previews.update((c.key, c.track.id) for c in cands if c.key in sim.missing and c.track.source == "dz")
            items = await preview_items(previews)
            if items:
                await e.embed(items)
                waiting = {x["key"] for x in items}
                deadline = time.monotonic() + st.mix_embed_wait_s
                while waiting & sim.missing and time.monotonic() < deadline:
                    await asyncio.sleep(st.mix_poll_s)
                    sim = await e.similarity(keys, profile)
            for c in cands:
                c.sim = sim.scores.get(c.key)
            vectors = await e.vectors(keys)
    except embedder.EmbedderDown as e:
        log.warning("mix: embedder unavailable, no audio term: %s", e)
        stats["embedder"] = f"down: {e}"[:300]
        return {}
    stats["embedder"] = {"scored": sum(c.sim is not None for c in cands), "embedded": len(items),
                         "seconds": round(time.monotonic() - t0, 1)}
    return vectors


async def _sound_v2(p: V2Profile, cands: list[Cand], stats: dict[str, Any]) -> dict[str, list[float]]:
    from app.mixes.taste_select import facet_names, geometry_scores

    if embedder.configured():
        try:
            async with embedder.EmbedderClient() as client:
                await client.embed(await library_items())
        except embedder.EmbedderDown:
            pass
    likes = [t.key for t in affinity.personal(p)]
    vectors = await geometry_scores(p, cands, likes)
    previews = {}
    if p.geometry:
        previews.update((key, dz) for key, dz in missing_feedback(p, p.geometry.missing).items() if dz)
        previews.update((c.key, c.track.id) for c in cands if c.sim is None and c.track.source == "dz")
    items = await preview_items(previews)
    if items:
        try:
            async with embedder.EmbedderClient() as client:
                await client.embed(items)
            pending = {item["key"] for item in items}
            settings = get_settings()
            deadline = time.monotonic() + settings.mix_embed_wait_s
            while time.monotonic() < deadline:
                await asyncio.sleep(settings.mix_poll_s)
                vectors = await geometry_scores(p, cands, likes)
                if p.geometry is None or (pending.isdisjoint(p.geometry.missing)
                                          and all(c.sim is not None for c in cands if c.key in pending)):
                    break
        except embedder.EmbedderDown:
            pass
    stats["embedder"] = {"space_id": p.geometry.space_id, "model": p.geometry.model} if p.geometry else "down/off"
    stats["facets"], stats["maturity"] = facet_names(p), p.maturity
    return vectors


# --- assembling -----------------------------------------------------------------------------------------------


def _take(pool: list[Cand], n: int, per_artist: dict[str, int], cap: int) -> list[Cand]:
    """Best first; an artist's next song is worth less, never more than `cap` of an artist. `pool` is sorted by
    score, best first."""
    out: list[Cand] = []
    while len(out) < n:
        best, best_v = None, -math.inf
        for c in pool:
            if c.score <= best_v:
                break  # the penalty only lowers: nothing further on can win
            k = per_artist.get(c.artist, 0)
            if k >= cap:
                continue
            v = c.score - ARTIST_PENALTY * k
            if v > best_v:
                best, best_v = c, v
        if best is None:
            break
        pool.remove(best)
        per_artist[best.artist] = per_artist.get(best.artist, 0) + 1
        out.append(best)
    return out


def _take_new(pool: list[Cand], n: int, per: dict[str, int], cap: int, mode: str) -> list[Cand]:
    if mode != "discover" or n < 2:
        return _take(pool, n, per, cap)
    out = _take(pool, 1, per, cap)
    if out and out[0].novelty in DISCOVERIES:
        other = [c for c in pool if c.novelty in DISCOVERIES and c.novelty != out[0].novelty]
        for c in _take(other, 1, per, cap):
            pool.remove(c)
            out.append(c)
    return out + _take(pool, n - len(out), per, cap)


def discovery_budget(group: Iterable[Cand], share: float, offset: int = 0) -> tuple[str, int]:
    """A soft target, not a quota. Relative to score-led picks, only nudge towards the better-adopted
    subtype by |share - .5| of discovery slots, keeping both represented. Offset accumulates fractional
    slots across short Wave batches (rounding a tiny delta afresh on every /next would never apply it).
    """
    preferred = NEW_TRACK_KNOWN_ARTIST if share > .5 else NEW_ARTIST
    n = k = 0
    for c in group:
        if c.novelty in DISCOVERIES:
            n += 1
            k += c.novelty == preferred
    strength = abs(share - .5)
    # Round half-slots symmetrically despite binary rounding around e.g. .6 - .5.
    def slots(x: float) -> int:
        return math.floor(round(x, 10) + .5)
    budget = slots((offset + n) * strength) - slots(offset * strength)
    distance = min(n - 1, slots(n * (.5 + strength))) - k
    return preferred, max(0, min(budget, distance))


def _tilt_discover(group: list[Cand], preferred_pool: list[Cand], per: dict[str, int], cap: int, share: float) -> None:
    preferred, budget = discovery_budget(group, share)
    if not budget:
        return
    # Keep all neutral familiar/unknown picks, and never borrow another group's reserved representative.
    for i in sorted(range(len(group)), key=lambda i: (group[i].score, -i)):
        old = group[i]
        if old.novelty not in DISCOVERIES or old.novelty == preferred:
            continue
        per[old.artist] -= 1
        replacement = _take(preferred_pool, 1, per, cap)
        if replacement:
            group[i] = replacement[0]
            budget -= 1
            if not budget:
                break
        else:
            per[old.artist] += 1


def select_songs(cands: list[Cand], mode: str, size: int, reserve: int, cap: int,
                 known_artist_share: float | None = None) -> tuple[list[Cand], list[Cand]]:
    """The mix's songs by the mode's shares (a pool that runs short is made up by the other) and the reserve."""
    if mode == "exact":
        cands = [c for c in cands if not c.familiar and c.likeness is not None]
    fam = sorted((c for c in cands if c.familiar), key=lambda c: -c.score)
    new = sorted((c for c in cands if not c.familiar), key=lambda c: -c.score)
    n_fam = round(size * MODES.get(mode, MODES["normal"]))
    per: dict[str, int] = {}
    a_fam = _take(fam, n_fam, per, cap)
    reserve_familiar = round(reserve * MODES.get(mode, MODES["normal"]))
    a_new = _take_new(new, size - len(a_fam), per, cap, mode)
    a_fam += _take(fam, size - len(a_fam) - len(a_new), per, cap)
    r_fam = _take(fam, reserve_familiar, per, cap)
    r_new = _take_new(new, reserve - len(r_fam), per, cap, mode)
    r_fam += _take(fam, reserve - len(r_fam) - len(r_new), per, cap)
    if mode == "discover" and known_artist_share is not None:
        preferred = NEW_TRACK_KNOWN_ARTIST if known_artist_share > .5 else NEW_ARTIST
        leftovers = [c for c in new if c.novelty == preferred]
        if leftovers:
            for group in (a_new, r_new):
                _tilt_discover(group, leftovers, per, cap, known_artist_share)
    return a_fam + a_new, sorted(r_fam + r_new, key=lambda c: -c.score)


def _cos(a: list[float] | None, b: list[float] | None) -> float:
    if not a or not b:
        return 0.0
    return sum(x * y for x, y in zip(a, b, strict=False))


def order(songs: list[Cand], vectors: dict[str, list[float]]) -> list[Cand]:
    """A strong familiar song first; the shares interleaved evenly; of the next few best of a pool the one closest
    by sound to the previous song; the same artist never twice in a row (when there is a choice)."""
    fam = sorted((c for c in songs if c.familiar), key=lambda c: -c.score)
    new = sorted((c for c in songs if not c.familiar), key=lambda c: -c.score)
    out: list[Cand] = []
    share = len(fam) / len(songs) if songs else 0
    placed = 0  # familiar songs placed so far
    while fam or new:
        # familiar when it keeps the familiar share so far at or under the mix's (the first song is familiar)
        want_fam = not out or placed + 1 <= share * (len(out) + 1) + 0.5
        pool = fam if (want_fam and fam) or not new else new
        prev = out[-1] if out else None
        window = pool[:ORDER_LOOKAHEAD]
        fresh = [c for c in window if prev is None or c.artist != prev.artist] or window
        if prev is not None and vectors.get(prev.key):
            pick = max(fresh, key=lambda c: _cos(vectors.get(c.key), vectors.get(prev.key)) + 0.01 * -fresh.index(c))
        else:
            pick = fresh[0]
        pool.remove(pick)
        out.append(pick)
        placed += pick.familiar
    return out


# --- name --------------------------------------------------------------------------------------------------------

NAME_TOOL = {
    "type": "object",
    "properties": {
        "title": {"type": "string", "description": "Название микса по-русски, 2–6 слов, без кавычек и эмодзи"},
        "description": {"type": "string", "description": "Одно предложение по-русски: что в миксе, до 150 символов"},
    },
    "required": ["title", "description"],
}


def time_of_day(h: int) -> str:
    return "утро" if 5 <= h < 12 else "день" if 12 <= h < 17 else "вечер" if 17 <= h < 23 else "ночь"


def fallback_name(local: datetime, songs: list[Cand]) -> tuple[str, str]:
    artists = list(dict.fromkeys(c.track.artist for c in songs if c.track.artist))[:3]
    fam = sum(c.familiar for c in songs)
    desc = f"{', '.join(artists)} и другие: {fam} знакомых и {len(songs) - fam} новых песен" if artists else ""
    return f"Микс дня · {WEEKDAYS[local.weekday()]}", desc


async def name_mix(user_id: int, songs: list[Cand], local: datetime, stats: dict[str, Any]) -> tuple[str, str]:
    """A daylist-like name by an LLM from the songs' tags (Last.fm), the weekday and the time; no AI — a template."""
    from app.ai import llm

    title, desc = fallback_name(local, songs)
    if not llm.configured():
        return title, desc
    counts: dict[str, int] = {}
    for c in songs:
        counts[c.track.artist] = counts.get(c.track.artist, 0) + 1
    top = [a for a, _ in sorted(counts.items(), key=lambda x: -x[1])][:6]
    tags: list[str] = []
    if sources.lastfm_configured():
        try:
            for row in await asyncio.gather(*(sources.lastfm_artist_tags(a) for a in top[:5])):
                tags += row
        except sources.SourceDown as e:
            log.info("mix name: tags: %s", e)
    tags = [t for t, _ in sorted({t.lower(): tags.count(t) for t in tags}.items(), key=lambda x: -x[1])][:10]
    fam = sum(c.familiar for c in songs)
    prompt = (f"День: {WEEKDAYS[local.weekday()]}, время: {time_of_day(local.hour)}.\n"
              f"Исполнители: {', '.join(top)}.\nТеги Last.fm: {', '.join(tags) or 'нет'}.\n"
              f"Знакомых песен {fam}, новых {len(songs) - fam}.")
    try:
        async with llm.LLMClient() as client:
            out, usage = await client.call_tool(
                system=("Ты придумываешь название ежедневному музыкальному миксу в духе Spotify daylist: жанр или "
                        "настроение + день недели или время суток, например «Ночной русский пост-панк на "
                        f"{WEEKDAYS_ACC[4]}». По-русски, живо, без кавычек и эмодзи."),
                user_content=prompt, tool_name="mix_name", tool_description="Название и описание микса дня",
                parameters=NAME_TOOL, max_tokens=300)
    except Exception as e:
        log.info("mix name: llm failed: %r", e)
        return title, desc
    from app.models import AiUsage

    async with session_scope() as s:
        s.add(AiUsage(user_id=user_id, kind="mix", tokens_in=usage.tokens_in, tokens_out=usage.tokens_out,
                      cost_usd=usage.cost_usd))
    stats["name_cost_usd"] = usage.cost_usd
    t, d = str(out.get("title") or "").strip()[:120], str(out.get("description") or "").strip()[:300]
    return (t or title), (d or desc)


# --- all together -------------------------------------------------------------------------------------------------


def local_now(now: datetime | None = None) -> datetime:
    """Users' local time (`Settings.timezone`), naive."""
    from datetime import UTC

    utc = (now or utcnow()).replace(tzinfo=UTC)
    try:
        return utc.astimezone(ZoneInfo(get_settings().timezone)).replace(tzinfo=None)
    except Exception:  # no tz database (Windows without tzdata): the machine's own zone
        return utc.astimezone().replace(tzinfo=None)


async def build(p: Profile, mode: str, gens: dict[str, Gen] | None = None,
                *, capture_replay: bool = False) -> Built:
    cfg = get_settings().cfg.mixes
    from app.recommendation_policy import load_policy
    from app.recommendations import adapted_weights, discovery_share, explain_candidate

    weights = await adapted_weights(p.user_id, cfg.weights)
    policy = await load_policy(p.user_id)
    t0 = time.monotonic()
    stats: dict[str, Any] = {"mode": mode, "taste_model": "v2" if isinstance(p, V2Profile) else "v1"}
    stats["source_weights"] = weights
    if isinstance(p, V2Profile):
        from app.mixes.taste_select import prepare
        await prepare(p)
    exact = mode == "exact"
    likes = await affinity.exact_likes(p) if exact else affinity.personal(p)
    seeds = likes[:min(8, cfg.seeds)] if exact else await select_seeds(p, cfg.seeds)
    stats["seeds"] = [f"{t.artist} — {t.title}" for t in seeds]
    stats["seed_keys"] = [t.key for t in seeds]
    if gens is None:
        if exact:
            from app.mixes.neighbors import neighbors
            gens = {**track_generators(seeds),
                    "audio_neighbors": lambda: neighbors(seeds, unheard_for=p, likes=likes)} if seeds else {}
        else:
            gens = generators(p, seeds)
    results = await run_generators(gens)
    cands = merge(results)
    await link_library(cands)
    offered = await recent_offers.load(p.user_id, now=p.now)
    for c in cands.values():
        c.recent_offer_penalty = recent_offers.penalty(offered, c.track.ref, c.nd_song_id)
    rejected = dict.fromkeys(REJECT_REASONS, 0)
    kept = []
    unheard = await affinity.unplayed(p, list(cands.values()), likes) if exact else None
    for c in cands.values():
        reason = policy.rejection(c) or keep_reason(c, p, cfg)
        if unheard is not None and c.track.ref not in unheard:
            reason = reason or "known"
        if reason is None:
            kept.append(c)
        else:
            rejected[reason] = rejected.get(reason, 0) + 1
    stats["rejected"] = rejected
    for c in kept:
        apply_score(c, weights, p, policy.multiplier(c))
    kept.sort(key=lambda c: -c.score)
    if exact:
        # No speculative preview downloads in a mode that requires measured neighbors.
        vectors = await affinity.measure(p, kept[:EMBED_CANDIDATES], likes)
    else:
        vectors = await sound(p, kept[:EMBED_CANDIDATES], stats)
    if exact or isinstance(p, V2Profile):
        await affinity.attach(p, kept, vectors, likes, exact=exact)
    if notice := await personalize(p.user_id, kept):
        stats["personalization_notice"] = notice
    for c in kept:
        apply_score(c, weights, p, policy.multiplier(c))
    share = await discovery_share(p.user_id) if mode == "discover" else None
    stats["known_artist_share"] = share
    active, reserve = select_songs(kept, mode, cfg.size, cfg.reserve, cfg.max_per_artist, share)
    active = order(active, vectors)
    for c in active + reserve:
        snapshot_profile(c, p)
        c.explanation = explain_candidate(c)
    used: dict[str, int] = {}
    for c in active:
        used[c.generator] = used.get(c.generator, 0) + 1
    stats["generators"] = {r.name: {"tracks": len(r.tracks), "used": used.get(r.name, 0), "seconds": r.seconds,
                                    **({"error": r.error} if r.error else {}), **({"off": True} if r.off else {})}
                           for r in results}
    stats["candidates"], stats["kept"] = len(cands), len(kept)
    stats["familiar"] = sum(c.familiar for c in active)
    title, description = await name_mix(p.user_id, active, local_now(p.now), stats)
    stats["build_seconds"] = round(time.monotonic() - t0, 1)
    replay = None
    if capture_replay:
        captured = tuple(
            ReplayCandidate(replace(c, familiar=False, novelty=None, score=0, parts=None, known=None, explanation=[]),
                            "known" if unheard is not None and c.track.ref not in unheard else policy.rejection(c),
                            policy.multiplier(c))
            for c in islice(cands.values(), 500))
        replay = ReplayInputs(captured, len(cands), dict(weights), vectors, share)
    return Built(active=active, reserve=reserve, title=title, description=description, stats=stats, replay=replay)


__all__ = ["GENERATOR_TITLES", "MODES", "MODE_TITLES", "Built", "Cand", "GenResult", "build", "local_now"]
