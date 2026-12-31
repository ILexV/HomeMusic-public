"""«Моя волна» (MIXES.md 7): an endless stream for the user's taste, handed out 5 tracks at a time and picked again
after every action.

- A session (`WaveSession`) keeps a pool of candidates made by the generators of «Микс дня» (`app.mixes.build`:
  the same sources, filters and score), the tracks handed out and not started yet, the last 50 played, and the
  session's own skips and likes. Started from a track or an artist («Волна по треку») the pool comes from that
  seed's radios and the seed plays first; without one — from the taste profile, as a mix. A wave by a Navidrome
  artist (the app's «Радиостанции») adds the artist's library songs to its Deezer radios; its artist plays once in 3.
  A genre seed needs no listening history; only pages of that genre enter its pool, including after feedback.
- Every `next` brings the events since the previous one and picks again: an early skip (< 30 s) or «Не нравится»
  lowers the artist and what sounds like the track (the embedder's vectors); a ♥ or a track played to its end adds
  its YouTube Music radio to the pool (`session_radio`) and raises what sounds like it. An artist plays at most once
  in 8 tracks; the mode keeps the familiar share of a mix.
- The tracks the client still has ahead (`queued`) are picked again with the rest: the answer replaces them.
- Sources answer at their own pace: a request waits for them `wave_wait_s`, what comes later joins the pool in the
  background (one lock per session). A pool running low is refilled from the radios of the next seeds.
- Tracks play as a stream from the Hub (their files are prefetched); one played to its end is downloaded quietly,
  as an economy import downloads a track once listened to (a ♥ downloads it anyway: the clients' ♥).
- For the admin's analytics (INSIGHTS.md 6.2–6.4) a session keeps where and by what client it was started, and every
  track handed out goes to `wave_items`; a session not asked for `KEEP` has its heavy state cleared to a summary,
  the row stays. The wave itself never reads any of it.
"""

from __future__ import annotations

import asyncio
import logging
import math
import random
import time
import uuid
from collections import Counter
from collections.abc import Awaitable, Callable
from dataclasses import dataclass, field
from datetime import datetime, timedelta
from itertools import islice
from typing import Any

from sqlalchemy import func, or_, select, update
from sqlalchemy.dialects.sqlite import insert as sqlite_insert
from sqlalchemy.ext.asyncio import AsyncSession

from app.api.schemas import WavePreferences, WavePreviewIn, WaveSteerIn
from app.catalog.models import CatalogTrack, split_ref
from app.config import get_settings
from app.db import session_scope
from app.jobs.queue import PRIORITY_IMPORT, enqueue, notify
from app.library.owned import ACTIVE_STATUSES
from app.matching.normalize import artist_credits, fingerprint
from app.mixes import affinity, atmosphere, build, embedder, recent_offers, sources
from app.mixes.genre_wave import GENRE_TITLES, genre_tracks
from app.mixes.resolve import catalog_track, library_track
from app.mixes.taste import Profile, TasteTrack, artist_key, build_profile, skip_weight
from app.mixes.taste_math import V2_LIKE, V2Profile, playback_multiplier, saturation
from app.mixes.taste_select import seeds as select_seeds
from app.mixes.taste_snapshot import Subject, TasteEvent, playback_attempts
from app.models import DownloadBatch, DownloadItem, PlayEvent, Track, User, WaveItem, WaveReoffer, WaveSession, utcnow
from app.services import svc

log = logging.getLogger(__name__)

BATCH = 5
HISTORY_MAX = 50
ARTIST_GAP = 8  # an artist at most once in this many tracks
SEED_ARTIST_GAP = 3  # ... the artist a wave started from: at most once in this many
POOL_LOW = 25  # fewer candidates left: the pool is refilled in the background
SIGNALS_MAX = 10  # the session's latest likes / skips its sound centers are made of
SKIP_ARTIST_PENALTY = 0.6  # per early skip of the artist in this session
SOUND_WEIGHT = 1.0  # × (closeness to the session's likes − to its skips)
QUEUED_BONUS = 0.3  # a track the client has queued already is not swapped for a hair better one
SESSION_RADIO = "session_radio"
STEER_RADIO = "steer_radio"
TRANSITION = 4  # musical steps, not HTTP requests
SNOOZE = timedelta(hours=1)
ARTIST_SONGS = "artist_songs"
GENRE = "genre"
SECOND_GENRE = "second_genre"
ARTIST_SONGS_MAX = 60  # the seed artist's library songs put in the pool
ARTIST_ALBUMS_MAX = 30  # ... read from this many of their albums
SESSION_WEIGHTS = {"seed": 10.0, SESSION_RADIO: 1.2, STEER_RADIO: 0.7, ARTIST_SONGS: 1.2, GENRE: 1.0}
TITLES = {"seed": "С чего началась волна", SESSION_RADIO: "Похоже на понравившееся",
          STEER_RADIO: "Радио выбранного трека",
          ARTIST_SONGS: "Песни исполнителя", GENRE: "Из выбранного жанра"}
IDLE = timedelta(hours=24)  # a session not asked for this long is over
KEEP = timedelta(days=7)  # ... and this long: its state is cleared to a summary (`CLEARED_KEYS`), the row stays
CLEARED_KEYS = ("version", "taste_model", "gens", "started", "started_familiar", "skips", "seeds_used", "downloads")
EMBED_NEW = 60  # new candidates without a vector whose previews go to the embedder per refill
VECTORS_TOP = 80  # best candidates whose vectors are asked for the session's sound centers
ASK_AGAIN_S = 60  # a vector the embedder did not have is asked again after this
REFILL_SEEDS = 3
PREPARE_POOL = 2 * BATCH  # bounded reserve: failed audio never turns into a taste signal
PREFERENCE_WEIGHT = 2.0
PREFERENCE_PROMPTS = {
    "energy": ("calm, gentle, relaxing music with low energy", "energetic, intense, driving music"),
    "vocals": ("instrumental music without singing or vocals", "music with a singer and prominent vocals"),
}
AUDIO_PROMPTS = {**PREFERENCE_PROMPTS, "mood": ("sad melancholic music", "happy uplifting music")}


class WaveError(Exception):
    def __init__(self, status: int, message: str):
        super().__init__(message)
        self.status = status


# --- state --------------------------------------------------------------------------------------------------------


def cand_json(c: build.Cand) -> dict[str, Any]:
    return {"track": c.track.model_dump(mode="json"), "gens": c.gens, "familiar": c.familiar, "novelty": c.novelty,
            "nd_song_id": c.nd_song_id, "library_track_id": c.library_track_id, "sim": c.sim,
            "score": c.score, "parts": c.parts, "known": c.known, "explanation": c.explanation,
            **({"wave_genres": sorted(c.wave_genres)} if c.wave_genres else {})}


def cand_of(d: dict[str, Any]) -> build.Cand:
    return build.Cand(track=CatalogTrack.model_validate(d["track"]), gens=dict(d.get("gens") or {}),
                      familiar=bool(d.get("familiar")), novelty=d.get("novelty"), nd_song_id=d.get("nd_song_id"),
                      library_track_id=d.get("library_track_id"), sim=d.get("sim"), score=float(d.get("score") or 0),
                      parts=d.get("parts"), known=d.get("known"), explanation=list(d.get("explanation") or []),
                      wave_genres=frozenset(d.get("wave_genres") or ()))


def fp_of(c: build.Cand) -> str:
    return fingerprint(c.track.artist, c.track.title)


@dataclass
class Played:
    """A track of the session that started playing (the latest `HISTORY_MAX`)."""

    ref: str
    nd_song_id: str | None
    key: str  # the vector key
    artist: str  # artist key
    familiar: bool
    kind: str = "start"  # start/skip/finish (how it ended), like on top
    position_s: float | None = None
    track: dict[str, Any] | None = None  # the catalog track (the radio of a liked one, the download)
    direction: str | None = None


@dataclass
class _Steering:
    """A reversible set of constraints and two independent transitions. Never part of the taste journal."""

    only_new: bool = False
    muted: list[str] = field(default_factory=list)  # normalized primary artists
    snoozed: dict[str, str] = field(default_factory=dict)  # recording identities -> UTC deadline
    energy_key: str = ""
    energy_at: int = 0
    focus: str = ""
    focus_at: int = 0
    anchor: str = ""
    artist: str = ""
    direction: str | None = None
    radio: list[str] = field(default_factory=list)
    destination: str = ""
    destination_direction: str | None = None
    destination_source: str = ""

    def allows(self, c: build.Cand) -> bool:
        t = c.track
        if self.snoozed and any(k in self.snoozed for k in (c.key, t.ref, fp_of(c))):
            return False
        return not self.muted or not any(artist_key(name) in self.muted
                                         for name in artist_credits(t.artist, t.title, t.artists))


@dataclass
class State:
    version: int = 2
    taste_model: str = "v1"  # Old JSON without a version always stays v1, regardless of current config.
    seen: set[str] = field(default_factory=set)
    signals: dict[str, dict[str, Any]] = field(default_factory=dict)
    positive_weights: dict[str, float] = field(default_factory=dict)
    space: dict[str, Any] | None = None
    pool: dict[str, build.Cand] = field(default_factory=dict)  # by ref: not handed out
    out: dict[str, build.Cand] = field(default_factory=dict)  # handed out, not started (the client's queue)
    played: list[Played] = field(default_factory=list)
    heard: set[str] = field(default_factory=set)  # fingerprints of every track started: never again
    skips: dict[str, int] = field(default_factory=dict)  # artist key -> early skips in the session
    pos: list[str] = field(default_factory=list)  # vector keys of the session's likes and finished tracks
    neg: list[str] = field(default_factory=list)  # ... of its early skips and dislikes
    radios: list[str] = field(default_factory=list)  # refs whose session radio was asked
    seeds_used: list[str] = field(default_factory=list)  # taste keys the refill took radios of
    started: int = 0
    started_familiar: int = 0
    downloads: list[str] = field(default_factory=list)  # refs downloaded for the session
    gens: dict[str, Any] = field(default_factory=dict)  # generator -> {tracks, seconds, error?, off?}
    seed_artist: str | None = None  # artist key of a wave by an artist: it plays more often (`SEED_ARTIST_GAP`)
    preferences: dict[str, str] = field(default_factory=lambda: WavePreferences().model_dump())
    preferences_status: str | None = None
    steering: _Steering = field(default_factory=_Steering)
    preparation: dict[str, int] = field(default_factory=lambda: {"ready": 0, "pending": 0, "unavailable": 0})
    awaiting_seed: str | None = None
    unavailable: set[str] = field(default_factory=set)
    refills_since_play: int = 0
    more_to_prepare: bool = False
    genre_pages: dict[str, int] = field(default_factory=dict)  # source -> next page; absent once exhausted

    def dump(self) -> dict[str, Any]:
        return {"version": self.version, "taste_model": self.taste_model, "seen": sorted(self.seen),
                "signals": self.signals, "positive_weights": self.positive_weights, "space": self.space,
                "pool": [cand_json(c) for c in self.pool.values()], "out": [cand_json(c) for c in self.out.values()],
                "played": [p.__dict__ for p in self.played], "heard": sorted(self.heard), "skips": self.skips,
                "pos": self.pos, "neg": self.neg, "radios": self.radios, "seeds_used": self.seeds_used,
                "started": self.started, "started_familiar": self.started_familiar, "downloads": self.downloads,
                "gens": self.gens, "seed_artist": self.seed_artist, "preferences": self.preferences,
                "preferences_status": self.preferences_status, "preparation": self.preparation,
                "awaiting_seed": self.awaiting_seed, "unavailable": sorted(self.unavailable),
                "refills_since_play": self.refills_since_play, "more_to_prepare": self.more_to_prepare,
                "genre_pages": self.genre_pages, "steering": vars(self.steering)}

    @classmethod
    def load(cls, d: dict[str, Any]) -> State:
        st = cls(version=int(d.get("version") or 1), taste_model="v2" if d.get("version") and
                 d.get("taste_model") == "v2" else "v1", seen=set(d.get("seen") or []),
                 signals=dict(d.get("signals") or {}), positive_weights=dict(d.get("positive_weights") or {}),
                 space=d.get("space"), skips=dict(d.get("skips") or {}),
                 pos=list(d.get("pos") or []), neg=list(d.get("neg") or []),
                 radios=list(d.get("radios") or []), seeds_used=list(d.get("seeds_used") or []),
                 started=int(d.get("started") or 0), started_familiar=int(d.get("started_familiar") or 0),
                 downloads=list(d.get("downloads") or []), gens=dict(d.get("gens") or {}),
                 heard=set(d.get("heard") or []), seed_artist=d.get("seed_artist"),
                 preferences=WavePreferences.model_validate(d.get("preferences") or {}).model_dump(),
                 preferences_status=d.get("preferences_status"),
                 steering=_Steering(**(d.get("steering") or {})),
                 preparation=d.get("preparation") or {"ready": 0, "pending": 0, "unavailable": 0},
                 awaiting_seed=d.get("awaiting_seed"), unavailable=set(d.get("unavailable") or []),
                 refills_since_play=int(d.get("refills_since_play") or 0),
                 more_to_prepare=bool(d.get("more_to_prepare")), genre_pages=dict(d.get("genre_pages") or {}))
        if d.get("genre_page") is not None:  # sessions saved before two-genre waves
            st.genre_pages[GENRE] = d["genre_page"]
        st.pool = {c.track.ref: c for c in map(cand_of, d.get("pool") or [])}
        st.out = {c.track.ref: c for c in map(cand_of, d.get("out") or [])}
        st.played = [Played(**p) for p in d.get("played") or []]
        return st

    def known_fps(self) -> set[str]:
        return self.heard | {fp_of(c) for c in [*self.pool.values(), *self.out.values()]}


@dataclass
class Runtime:
    """What a session keeps in memory besides its row: the profile, the vectors asked, the lock, its tasks."""

    user_id: int
    mode: str
    state: State
    profile: Profile | None = None
    vectors: dict[str, list[float]] = field(default_factory=dict)
    asked: dict[str, float] = field(default_factory=dict)  # key -> when it was asked (monotonic)
    lock: asyncio.Lock = field(default_factory=asyncio.Lock)
    tasks: set[asyncio.Task] = field(default_factory=set)
    refilling: bool = False
    # a session of another kind (the smart shuffle, app.mixes.smart) keeps its state in its own row, and a track
    # played to its end is not downloaded for it
    save: Callable[[str, Runtime], Awaitable[None]] | None = None
    download_finished: bool = True
    blocked: Callable[[build.Cand], bool] | None = None  # candidates the session never takes (its own songs...)
    genre_seed: dict[str, Any] | None = None  # immutable, restored from WaveSession.seed_json
    genre_pending: set[str] = field(default_factory=set)  # pages still being fetched, independently per genre
    preview_reserve: list[build.Cand] = field(default_factory=list)


_rt: dict[str, Runtime] = {}


async def _save(sid: str, rt: Runtime) -> None:
    if sid in _previews:  # a late generator or genre page joined an unaccepted draft
        return
    async with session_scope() as s:
        row = await s.get(WaveSession, sid)
        if row is not None:
            row.state_json, row.updated_at = rt.state.dump(), utcnow()


async def _runtime(sid: str, user: User) -> Runtime:
    rt = _rt.get(sid)
    if rt is None:
        async with session_scope() as s:
            row = await s.get(WaveSession, sid)
            if row is None or row.user_id != user.id or row.updated_at < utcnow() - IDLE:
                raise WaveError(404, "Волна закончилась: запустите новую")
            rt = Runtime(user_id=user.id, mode=row.mode, state=State.load(row.state_json or {}),
                         genre_seed=row.seed_json if (row.seed_json or {}).get(GENRE) else None)
            if "seen" not in (row.state_json or {}):
                # Legacy state has no event ledger. Preserve its already-saved learning
                # rather than applying the old journal again when an offline client retries.
                rt.state.seen.update((await s.execute(select(PlayEvent.event_id).where(
                    PlayEvent.user_id == user.id, PlayEvent.context == f"wave:{sid}",
                    PlayEvent.received_at <= row.updated_at))).scalars())
        rt = _rt.setdefault(sid, rt)
    elif rt.user_id != user.id:
        raise WaveError(404, "Волна закончилась: запустите новую")
    return rt


async def _profile(rt: Runtime, user: User) -> Profile:
    async with session_scope() as s:
        rt.profile = await build_profile(s, user, model=rt.state.taste_model)
    if isinstance(rt.profile, V2Profile):
        from app.mixes.taste_select import prepare
        await prepare(rt.profile)
    return rt.profile


# --- generators ---------------------------------------------------------------------------------------------------


def taste_of(t: CatalogTrack) -> TasteTrack:
    return TasteTrack(key=t.ref, ref=t.ref, artist=t.artist, title=t.title, duration_s=t.duration_s, track=t)


async def artist_radio(artist_ref: str) -> list[CatalogTrack]:
    if svc.deezer is None:
        raise build.Off("Deezer")
    return await svc.deezer.get_artist_radio(split_ref(artist_ref)[1])


async def radio_of(t: CatalogTrack) -> list[CatalogTrack]:
    """YouTube Music's radio of a track the user liked or played to its end in this session."""
    return await build._by_seeds([taste_of(t)], lambda x: sources.ytm_radio(x.artist, x.title), "ytm")


def generators(p: Profile, seed: CatalogTrack | None, seed_artist: dict[str, Any] | None,
               seeds: list[TasteTrack]) -> dict[str, build.Gen]:
    """The sources of a new session's pool: the seed's radios, or the mix's generators for the profile."""
    if seed is not None:
        out = build.track_generators([taste_of(seed)])
        if seed.artist_ref and seed.artist_ref.startswith("dz:"):
            out["deezer_radio"] = lambda: artist_radio(seed.artist_ref or "")
        return out
    if seed_artist is not None:
        ref = seed_artist.get("ref")
        songs: list[CatalogTrack] = list(seed_artist.get("songs") or [])

        async def top() -> list[CatalogTrack]:
            if svc.deezer is None:
                raise build.Off("Deezer")
            return await svc.deezer.get_artist_top(split_ref(ref)[1], limit=10)

        async def own() -> list[CatalogTrack]:
            return random.sample(songs, len(songs))

        async def radios() -> list[CatalogTrack]:
            tracks = (await top())[:2] if ref else random.sample(songs, min(2, len(songs)))
            return await build._by_seeds([taste_of(t) for t in tracks],
                                         lambda x: sources.ytm_radio(x.artist, x.title), "ytm")

        out = {"deezer_radio": lambda: artist_radio(ref), "favorites": top} if ref else {}
        if songs:
            out[ARTIST_SONGS] = own
        return {**out, "ytm_radio": radios}
    return build.generators(p, seeds)


def _genre_generators(rt: Runtime, needed: set[str]) -> dict[str, build.Gen]:
    assert rt.genre_seed is not None
    gens = {}
    for source, page in rt.state.genre_pages.items():
        if source in needed and source not in rt.genre_pending:
            gens[source] = lambda genre=rt.genre_seed[source], page=page: genre_tracks(genre, page)
    rt.genre_pending.update(gens)
    return gens


async def refill_generators(p: Profile, st: State) -> dict[str, build.Gen]:
    """Use the full eligible profile before cycling; an already used seed never consumes a selection slot."""
    seeds = await select_seeds(p, REFILL_SEEDS, exclude=set(st.seeds_used))
    if not seeds and st.seeds_used:
        st.seeds_used.clear()
        seeds = await select_seeds(p, REFILL_SEEDS)
    st.seeds_used.extend(t.key for t in seeds)
    if not seeds:
        return {}
    gens = build.track_generators(seeds)
    return {k: gens[k] for k in ("ytm_radio", "lastfm_similar")}


# --- the pool -----------------------------------------------------------------------------------------------------


def weights() -> dict[str, float]:
    return {**get_settings().cfg.mixes.weights, **SESSION_WEIGHTS}


async def absorb(rt: Runtime, results: list[build.GenResult]) -> int:
    """New candidates into the pool: one per song (a song already there adds the generator), library songs marked,
    the mix's filters, its score with the closeness to the taste by sound. Returns how many were added."""
    p = rt.profile
    assert p is not None
    st = rt.state
    for r in results:
        if rt.genre_seed and r.name in (GENRE, SECOND_GENRE):
            rt.genre_pending.discard(r.name)
            # A failed request is not EOF: retry this page within the no-play refill budget.
            if r.error is None:
                if r.tracks:
                    st.genre_pages[r.name] += 1
                else:
                    st.genre_pages.pop(r.name)
        g = st.gens.setdefault(GENRE if r.name == SECOND_GENRE else r.name, {"tracks": 0, "seconds": 0.0})
        g["tracks"] += len(r.tracks)
        g["seconds"] = round(g["seconds"] + r.seconds, 2)
        if r.error:
            g["error"], g["off"] = r.error, r.off
    merged = build.merge(results)
    by_fp = {fp_of(c): c for c in st.pool.values()}
    mixed = rt.genre_seed is not None and SECOND_GENRE in rt.genre_seed
    if mixed:
        by_fp.update((fp_of(c), c) for c in st.out.values())
    known = st.known_fps()
    fresh: dict[str, build.Cand] = {}
    for c in merged.values():
        if mixed:
            # A track may belong to both stations. Keep that evidence through deduplication,
            # but still score and report a single public "genre" generator.
            c.wave_genres = frozenset(c.gens)
            c.gens = {GENRE: min(c.gens.values())}
        fp = fp_of(c)
        if (have := by_fp.get(fp)) is not None:
            if mixed:
                have.wave_genres |= c.wave_genres
            for g, pos in c.gens.items():
                have.gens[g] = min(have.gens.get(g, pos), pos)
            have.score = build.score(have, weights(), p)
        elif fp not in known and c.track.ref not in st.unavailable:
            fresh[c.track.ref] = c
    if not fresh:
        return 0
    await build.link_library(fresh)
    cfg = get_settings().cfg.mixes
    kept = [c for c in fresh.values() if not (rt.blocked and rt.blocked(c)) and build.keep(c, p, cfg)]
    if not isinstance(p, V2Profile):
        await _sound(p, kept)
    for c in kept:
        c.score = build.score(c, weights(), p)
        st.pool[c.track.ref] = c
    return len(kept)


async def _sound(p: Profile, cands: list[build.Cand]) -> None:
    """`sim` of new candidates (the embedder); the previews of the best ones without a vector are embedded for the
    picks to come (nothing waits for them). The service down — no audio term."""
    if not cands or not embedder.configured():
        return
    try:
        async with embedder.EmbedderClient() as e:
            sim = await e.similarity([c.key for c in cands], p.vector_profile())
            for c in cands:
                c.sim = sim.scores.get(c.key)
            todo = sorted((c for c in cands if c.key in sim.missing and c.track.source == "dz"),
                          key=lambda c: -build.score(c, weights(), p))[:EMBED_NEW]
            urls = await asyncio.gather(*(build._preview(c.track) for c in todo))
            items = [{"key": c.key, "url": u} for c, u in zip(todo, urls, strict=True) if u]
            if items:
                await e.embed(items)
    except embedder.EmbedderDown as e:
        log.info("wave: embedder unavailable: %s", e)


async def _gather(sid: str, rt: Runtime, gens: list[tuple[str, build.Gen]], enough: Callable[[], bool]) -> None:
    """Runs the generators (a name may repeat: the session's radios); waits for them `wave_wait_s` (or until
    `enough`), absorbing each as it answers. Those still running then join the pool in the background. The caller
    holds the session's lock."""
    if not gens:
        return
    tasks = {asyncio.create_task(build.run_generators({n: f})) for n, f in gens}
    deadline = time.monotonic() + get_settings().wave_wait_s
    pending = tasks
    while pending:
        done, pending = await asyncio.wait(pending, timeout=max(0.0, deadline - time.monotonic()),
                                           return_when=asyncio.FIRST_COMPLETED)
        if not done:
            break
        await absorb(rt, [r for t in done for r in t.result()])
        if enough():
            break
    for t in pending:
        _keep_late(sid, rt, t)


def _refill_genres(sid: str, rt: Runtime, eligible: set[str], handed: bool) -> None:
    st = rt.state
    if not st.genre_pages or st.refills_since_play >= REFILL_SEEDS:
        return
    if not handed:
        needed = set(st.genre_pages)
    elif SECOND_GENRE in (rt.genre_seed or {}):
        # Abundant tracks from one station must not hold up refilling the other.
        supply = Counter(g for ref, c in st.pool.items() if ref in eligible for g in c.wave_genres)
        needed = {g for g in st.genre_pages if supply[g] < POOL_LOW}
    else:
        needed = {GENRE} if len(st.pool) < POOL_LOW else set()
    gens = _genre_generators(rt, needed)
    if gens:
        st.refills_since_play += 1
        for g, fetch in gens.items():
            _keep_late(sid, rt, asyncio.create_task(build.run_generators({g: fetch})))


def _keep_late(sid: str, rt: Runtime, task: asyncio.Task) -> None:
    late = asyncio.create_task(_late(sid, rt, task))
    rt.tasks.add(late)
    late.add_done_callback(rt.tasks.discard)


async def _late(sid: str, rt: Runtime, task: asyncio.Task) -> None:
    try:
        results = await task
        async with rt.lock:
            added = await absorb(rt, results)
            await (rt.save or _save)(sid, rt)
        log.info("wave %s: %s joined later (+%s)", sid, [r.name for r in results], added)
    except asyncio.CancelledError:
        task.cancel()
        raise
    except Exception:
        log.exception("wave %s: a late source failed", sid)


def _refill(sid: str, rt: Runtime) -> None:
    """Fetch radios of the next profile seeds in the background."""
    if rt.refilling or rt.profile is None or (rt.profile.empty and rt.mode != "exact") or rt.state.refills_since_play >= REFILL_SEEDS:
        return
    profile = rt.profile
    rt.state.refills_since_play += 1
    rt.refilling = True

    async def run() -> None:
        try:
            if rt.mode == "exact":
                from app.mixes.neighbors import neighbors
                used = set(rt.state.seeds_used)
                likes = await affinity.exact_likes(profile)
                seeds = [t for t in likes if t.key not in used][:REFILL_SEEDS]
                if not seeds:
                    return
                rt.state.seeds_used.extend(t.key for t in seeds)
                gens = {**build.track_generators(seeds),
                        "audio_neighbors": lambda: neighbors(seeds, unheard_for=profile, likes=likes)}
            else:
                gens = await refill_generators(profile, rt.state)
            if not gens:
                return
            results = await build.run_generators(gens)
            async with rt.lock:
                await absorb(rt, results)
                await (rt.save or _save)(sid, rt)
        except Exception:
            log.exception("wave %s: refill failed", sid)
        finally:
            rt.refilling = False

    t = asyncio.create_task(run())
    rt.tasks.add(t)
    t.add_done_callback(rt.tasks.discard)


# --- picking --------------------------------------------------------------------------------------------------------


def _center(keys: list[str], vectors: dict[str, list[float]]) -> list[float] | None:
    vs = [vectors[k] for k in keys if vectors.get(k)]
    if not vs:
        return None
    c = [sum(x) / len(vs) for x in zip(*vs, strict=False)]
    n = math.sqrt(sum(x * x for x in c)) or 1.0
    return [x / n for x in c]


def _weighted_center(weights: dict[str, float], vectors: dict[str, list[float]]) -> list[float] | None:
    rows = [(vectors[k], weight) for k, weight in weights.items() if k in vectors and weight > 0]
    if not rows:
        return None
    center = [sum(v[i] * weight for v, weight in rows) for i in range(len(rows[0][0]))]
    norm = math.sqrt(sum(x * x for x in center))
    return [x / norm for x in center] if norm > 1e-12 else None


@dataclass
class _Signals:
    positive: dict[str, float] = field(default_factory=dict)
    negative: list[str] = field(default_factory=list)
    skips: Counter = field(default_factory=Counter)
    seeds: dict[str, str] = field(default_factory=dict)  # effective finish/like event ids, not raw terminals
    endings: dict[str, TasteEvent] = field(default_factory=dict)
    started: dict[str, bool] = field(default_factory=dict)  # handed key -> explicit start, or only inferred from an outcome


def _signals(st: State, profile: Profile | None) -> _Signals:
    from app.favorites import fold

    v2 = isinstance(profile, V2Profile)
    result = _Signals()
    events, by_id = [], {}
    for eid, data in sorted(st.signals.items(), key=lambda x: (x[1]["ts"], x[1].get("id") or 0, x[0])):
        values = {k: data[k] for k in TasteEvent.__dataclass_fields__ if k in data}
        values["ts"] = datetime.fromisoformat(values["ts"])
        values["received_at"] = datetime.fromisoformat(values["received_at"])
        e = TasteEvent(**values)
        t = profile.find(ref=e.ref, nd_song_id=e.nd_song_id) if v2 else None
        key = t.key if t else data["key"]
        events.append(e)
        by_id[eid] = key, data["artist"]
    for attempt in playback_attempts(events, lambda e: by_id[e.event_id][0]):
        if attempt.start or attempt.outcome:
            handed = st.signals[attempt.first.event_id]["key"]
            result.started[handed] = result.started.get(handed, False) or attempt.start is not None
        if end := attempt.terminal:
            result.endings[st.signals[end.event_id]["key"]] = end
        if not (e := attempt.outcome):
            continue
        key, artist = by_id[e.event_id]
        weight = playback_multiplier(e.play_trigger, e.event_id in profile.manual_return_events) if v2 else 1.
        if e.kind == "finish":
            result.positive[key] = result.positive.get(key, 0) + 2 * weight
            result.seeds[e.event_id] = e.kind
        elif e.early_skip:
            if not v2 or e.event_id not in profile.fatigue_skips:
                result.negative.append(key)
                result.skips[artist] += 1
        elif v2 and e.seconds is not None:
            duration = e.duration_s or st.signals[e.event_id].get("length")
            result.positive[key] = result.positive.get(key, 0) + weight * skip_weight(e.seconds, duration)
    subjects = [Subject(x.target_type, tuple(x.aliases), x.ref, x.nd_id, x.data or {})
                for x in profile.favorite_states.values()] if v2 else []
    for state in fold(events, subjects).values():
        if not state.liked:
            continue
        key, _ = by_id[state.event.event_id]
        current = profile.find(ref=state.ref, nd_song_id=state.nd_id) if v2 else None
        # A fresh global unlike removes only the session like, never finish/late-skip evidence.
        journalled = v2 and any(x.target_type == "track" and
                         ((state.ref and x.ref == state.ref) or (state.nd_id and x.nd_id == state.nd_id))
                         for x in profile.favorite_states.values())
        if not journalled or (current and current.liked):
            result.positive[key] = result.positive.get(key, 0) + (V2_LIKE if v2 else 1)
            result.seeds[state.event.event_id] = "like"
    explicit = {}
    for e in events:
        if e.kind in ("dislike", "undislike"):
            explicit[by_id[e.event_id][0]] = e
    for key, e in explicit.items():
        if e.kind == "dislike":
            result.negative.append(key)
            result.skips[by_id[e.event_id][1]] += 1
    return result


def _session_weights(st: State, profile: V2Profile, result: _Signals | None = None) -> None:
    result = result or _signals(st, profile)
    st.positive_weights = {key: saturation(value) for key, value in result.positive.items() if value > 0}
    st.pos = list(st.positive_weights)[-SIGNALS_MAX:]
    st.positive_weights = {key: st.positive_weights[key] for key in st.pos}
    st.neg = list(dict.fromkeys(reversed(result.negative)))[:SIGNALS_MAX]
    st.skips = dict(result.skips)


def value(c: build.Cand, st: State, vectors: dict[str, list[float]], pos: list[float] | None,
          neg: list[float] | None, queued: bool = False) -> float:
    """The mix's score, minus the session's early skips of the artist, plus closeness by sound to what the session
    liked minus to what it skipped."""
    v = c.score - SKIP_ARTIST_PENALTY * st.skips.get(c.artist, 0) + (QUEUED_BONUS if queued else 0.0)
    vec = vectors.get(c.key)
    if vec is not None:
        if st.taste_model == "v2":
            nearest = max((max(0.0, build._cos(vec, vectors.get(key))) for key in st.neg), default=0.0)
            v += SOUND_WEIGHT * (build._cos(vec, pos) - .5 * nearest)
        else:
            v += SOUND_WEIGHT * (build._cos(vec, pos) - build._cos(vec, neg))
    parts = c.parts or {}
    v += parts.get("session_preferences", {}).get("contribution", 0.0)
    multiplier = parts.get("pause_multiplier", 1.0)
    # A soft restriction must also lower a negative score, never make it more attractive.
    return (v * multiplier if v >= 0 else v / multiplier) - c.recent_offer_penalty


def _familiar_share(st: State, mode: str) -> float:
    if mode == "exact" or st.steering.only_new:
        return 0.
    preference = st.preferences.get("discovery")
    return {"familiar": build.MODES["favorites"], "new": build.MODES["discover"]}.get(
        preference, build.MODES.get(mode, build.MODES["normal"]))


def _genre_slots(first_percent: int, started: int) -> tuple[str, ...]:
    """The rounded cumulative first-genre quota grows by one exactly at its slots.

    Only playback advances the cursor: a queue refresh, retry or restart cannot consume a slot.
    A missing genre gives its slot to the other without accumulating a long catch-up streak.
    """
    return tuple(GENRE if (i * first_percent + 50) % 100 + first_percent >= 100 else SECOND_GENRE
                 for i in range(started, started + BATCH))


def _spread_pick(best: build.Cand, choices: list[build.Cand], out: list[build.Cand], st: State,
                 vectors: dict[str, list[float]], values: dict[int, float], discover: bool) -> build.Cand:
    """Re-rank close alternatives inside the chosen slot, never changing its quota or eligibility."""
    direction = 1 if st.preferences["diversity"] == "focused" else -1
    # Compare to the closest sound, not just the last song: A-B-A is not a varied batch.
    anchors = [vectors[c.key] for c in out if c.key in vectors]
    if st.played and st.played[-1].key in vectors:
        anchors.append(vectors[st.played[-1].key])
    artists = {x.artist for x in st.played[-2 * ARTIST_GAP:]}
    sources = Counter(c.generator for c in out)

    def score(c: build.Cand) -> float:
        # A missing vector is not proof of dissimilarity. Generator concentration and recent
        # artists remain useful even with no audio model, without relaxing the artist gap.
        proximity = 0.4 * (c.artist in artists)
        if out:
            proximity += 0.4 * sources[c.generator] / len(out)
        if anchors and (vec := vectors.get(c.key)):
            proximity += max(build._cos(vec, a) for a in anchors) - 0.5
        return values[id(c)] + direction * proximity

    # Limit pairwise vector work even for a very large radio pool. Ties keep the original rank.
    alternatives = (c for c in choices if c.familiar == best.familiar and (not discover or c.novelty == best.novelty))
    return max(islice(alternatives, PREPARE_POOL), key=score, default=best)


def _transition(st: State, candidates: list[build.Cand], vectors: dict[str, list[float]],
                queued: set[str]) -> dict[str, list[float]]:
    """Measure both ends once, then interpolate by actual starts + position in the proposed queue.
    Reserve and ready-only passes use the same destination, energy scale and musical clock.
    """
    s = st.steering
    if not candidates or not (s.focus or s.energy_key):
        return {}
    anchor = vectors.get(s.anchor)
    if s.focus == "change" and not s.destination:
        # Prefer another *personal* facet. With no facet model, choose a contrasting
        # sound among plausible recommendations; without audio, change source/artist.
        pool = sorted((c for c in candidates if c.key != s.anchor and c.artist != s.artist),
                      key=lambda c: -c.score)[:VECTORS_TOP]
        if pool:
            def contrast(c: build.Cand) -> tuple:
                vec = vectors.get(c.key)
                return (bool(c.direction and c.direction != s.direction),
                        bool(anchor and vec), -build._cos(anchor, vec), c.track.ref not in queued, c.score)

            target = max(pool, key=contrast)
            s.destination, s.destination_direction, s.destination_source = target.key, target.direction, target.generator
    end = vectors.get(s.destination)
    radio = set(s.radio)
    curves = {}
    for c in candidates:
        vec = vectors.get(c.key)
        start = build._cos(anchor, vec)
        if s.direction and s.direction == c.direction:
            start += .4
        if c.artist == s.artist:
            start += .35
        if s.focus == "more":
            finish = 1.8 * start + (1.4 if c.track.ref in radio else 0.)
            start = 0.
        elif s.destination:
            finish = build._cos(end, vec)
            if c.direction and c.direction == s.destination_direction:
                finish += .4
            if not end or not vec:
                if c.key == s.destination:
                    finish += 1.4
                elif c.generator == s.destination_source:
                    finish += .4
        else:
            start = finish = 0.
        energy = (c.parts or {}).get("session_preferences", {}).get("energy")
        if not (start or finish or (energy and "origin" in energy)):
            continue
        curve = []
        for slot in range(1, TRANSITION + 1):
            mix = min(1., max(0., (st.started - s.focus_at + slot) / TRANSITION))
            bonus = start + (finish - start) * mix
            if energy and "origin" in energy:
                progress = min(1., max(0., (st.started - s.energy_at + slot) / TRANSITION))
                aim = energy["origin"] + progress * (energy["goal"] - energy["origin"])
                bonus += PREFERENCE_WEIGHT * (.5 - abs(energy["contrast"] - aim) / energy["span"])
            curve.append(bonus * (c.parts or {}).get("pause_multiplier", 1.))
        curves[c.track.ref] = curve
    if not curves and s.focus:
        st.preferences_status = "Пока нет данных для смены направления. Сохранили обычный подбор."
    return curves


def pick(st: State, p: Profile, mode: str, vectors: dict[str, list[float]], n: int = BATCH,
         queued: set[str] = frozenset(), first: build.Cand | None = None,
         values: dict[str, float] | None = None, eligible: set[str] | None = None,
         known_artist_share: float | None = None, genre_slots: tuple[str, ...] = (),
         curves: dict[str, list[float]] | None = None,
         context: atmosphere.Adjustment | None = None) -> list[build.Cand]:
    """The next `n`: the best by `value` keeping the mode's familiar share, an artist at most once in `ARTIST_GAP`
    tracks (counting the played ones; the artist of a wave by an artist — once in `SEED_ARTIST_GAP`); with nothing else left, the gap gives way (never the same artist twice in a
    row). «Не нравится» set since the candidate came in drops it. `queued` — refs the client has ahead already.
    `values` gets the `value` of every candidate ranked, by ref (the analytics of `wave_items`)."""
    pos = _weighted_center(st.positive_weights, vectors) if st.taste_model == "v2" else _center(st.pos, vectors)
    neg = None if st.taste_model == "v2" else _center(st.neg, vectors)
    pool = [c for c in [*st.out.values(), *st.pool.values()] if c is not first and not build.disliked_candidate(c, p)
            and (mode != "exact" or (not c.familiar and c.likeness is not None))
            and (eligible is None or c.track.ref in eligible)]
    vals = {id(c): value(c, st, vectors, pos, neg, c.track.ref in queued) for c in pool}
    if context:
        for c in pool:
            vals[id(c)] += context.bonus.get(c.track.ref, 0.) * (c.parts or {}).get("pause_multiplier", 1.)
    if values is not None:
        values.update((c.track.ref, vals[id(c)]) for c in pool)
    base = vals
    if curves:
        vals = {}
    ranked = pool if curves else sorted(pool, key=lambda c: -vals[id(c)])
    share = _familiar_share(st, mode)
    adjust_spread = mode != "exact" and st.preferences.get("diversity", "balanced") != "balanced"
    out: list[build.Cand] = [first] if first is not None else []
    recent = [x.artist for x in st.played]
    while len(out) < n and ranked:
        if curves and len(out) < TRANSITION:
            vals.update((id(c), base[id(c)] + (curves[c.track.ref][len(out)] if c.track.ref in curves else 0.))
                        for c in ranked)
            ranked.sort(key=lambda c: -vals[id(c)])
        seq = recent + [c.artist for c in out]
        gap = set(seq[-(ARTIST_GAP - 1):])
        seed_gap = set(seq[-(SEED_ARTIST_GAP - 1):])
        total, fam = st.started + len(out), st.started_familiar + sum(c.familiar for c in out)
        want_fam = fam + 1 <= share * (total + 1) + 0.5
        ok = [c for c in ranked if c.artist not in (seed_gap if c.artist == st.seed_artist else gap)]
        if genre_slots:
            spaced = ok or [c for c in ranked if not seq or c.artist != seq[-1]]
            slot = genre_slots[len(out)]
            ok = [c for c in spaced if slot in c.wave_genres] or spaced
        best = (next((c for c in ok if c.familiar == want_fam), None) or (ok[0] if ok else None)
                or next((c for c in ranked if not seq or c.artist != seq[-1]), None))
        if best is None:
            break
        if share == build.MODES["discover"] and best.novelty in build.DISCOVERIES and best.track.ref not in queued:
            # Keep both kinds of discovery in each batch, including the reserve batch prepared for failed audio.
            # Explicit seeds, the familiar quota, queue stability and artist spacing still take precedence.
            batch = out[len(out) // BATCH * BATCH:]
            if {c.novelty for c in batch if c.novelty in build.DISCOVERIES} == {best.novelty}:
                spaced = ok or (c for c in ranked if not seq or c.artist != seq[-1])
                best = next((c for c in spaced if c.novelty in build.DISCOVERIES and c.novelty != best.novelty), best)
        if adjust_spread and ok and (out or st.played):
            best = _spread_pick(best, ok, out, st, vectors, vals, share == build.MODES["discover"])
        ranked.remove(best)
        out.append(best)
    if share == build.MODES["discover"] and known_artist_share is not None and ranked:
        _tilt_discover(st, out, ranked, recent, vals, queued, first, known_artist_share, genre_slots)
    if curves and values is not None:
        for i, c in enumerate(out):
            if c.track.ref in curves:
                values[c.track.ref] = base[id(c)] + curves[c.track.ref][min(i, TRANSITION - 1)]
    return out


def _tilt_discover(st: State, out: list[build.Cand], unused: list[build.Cand], recent: list[str],
                   values: dict[int, float], queued: set[str], first: build.Cand | None, share: float,
                   genre_slots: tuple[str, ...]) -> None:
    """Trade only neutral new picks for unused eligible candidates. Neither queue nor seed moves."""
    seq = recent + [c.artist for c in out]
    offset = st.started - st.started_familiar
    for start in range(0, len(out), BATCH):
        end = min(start + BATCH, len(out))
        discoveries = [c for c in out[start:end] if c is not first and c.novelty in build.DISCOVERIES]
        preferred, budget = build.discovery_budget(discoveries, share, offset)
        offset += len(discoveries)
        if not budget:
            continue
        replaceable = (j for j in range(start, end) if out[j] is not first and out[j].track.ref not in queued
                       and out[j].novelty in build.DISCOVERIES and out[j].novelty != preferred)
        for i in sorted(replaceable, key=lambda j: (values[id(out[j])], -j)):
            pos = len(recent) + i
            for c in unused:
                if c.novelty != preferred:
                    continue
                if genre_slots and genre_slots[i] in out[i].wave_genres and genre_slots[i] not in c.wave_genres:
                    continue
                artist = c.artist
                gap = SEED_ARTIST_GAP if artist == st.seed_artist else ARTIST_GAP
                # Check *both* sides: changing a picked slot cannot invalidate a later neutral pick's spacing.
                if artist in seq[max(0, pos - gap + 1):pos] or artist in seq[pos + 1:pos + gap]:
                    continue
                out[i], seq[pos] = c, artist
                unused.remove(c)
                budget -= 1
                break
            if not budget:
                break


async def _vectors(rt: Runtime, exact_likes: list[TasteTrack] | None = None) -> dict[str, list[float]]:
    """Vectors of the best candidates and of the session's likes and skips (asked once, missing ones again a minute
    later)."""
    st = rt.state
    spread = st.preferences.get("diversity", "balanced") != "balanced"
    steering = [key for key in (st.steering.anchor, st.steering.destination) if key]
    if exact_likes is not None:
        assert rt.profile is not None
        candidates = [*st.out.values(), *st.pool.values()]
        rt.vectors = await affinity.measure(rt.profile, candidates, exact_likes, [*st.pos, *st.neg, *steering])
        await affinity.attach(rt.profile, candidates, rt.vectors, exact_likes, exact=True)
        return rt.vectors
    if st.taste_model != "v2" and (not embedder.configured() or not (st.pos or st.neg or spread or steering)):
        return rt.vectors
    anchors = [*st.pos, *st.neg, *steering]
    if spread and st.played:
        anchors.append(st.played[-1].key)
    if st.taste_model == "v2":
        from app.mixes import heard_audio
        from app.mixes.taste_select import geometry_scores
        p = rt.profile
        assert isinstance(p, V2Profile)
        candidates = [*st.out.values(), *st.pool.values()]
        likes = affinity.personal(p)
        anchors.extend(t.key for t in likes)
        rt.vectors = await geometry_scores(p, candidates, anchors)
        await affinity.attach(p, candidates, rt.vectors, likes)
        st.space = {"model": p.geometry.model, "space_id": p.geometry.space_id,
                    "dim": p.geometry.dim} if p.geometry else None
        for c in candidates:
            c.score = build.score(c, weights(), p)
        if p.geometry:
            # A liked session track can lack a vector even below the global profile's weight cutoff.
            missing = build.missing_feedback(p, set(p.geometry.missing) | (set(st.pos) - rt.vectors.keys()))
            now = time.monotonic()
            due = (k for k in missing if k not in rt.asked or now - rt.asked[k] >= ASK_AGAIN_S)
            previews = {}
            requested = 0
            for key in sorted(due, key=lambda k: (rt.asked.get(k, -math.inf), k)):
                if not heard_audio.schedule(rt.user_id, key):
                    if not (track_id := missing[key]):
                        continue
                    previews[key] = track_id
                rt.asked[key] = now
                requested += 1
                if requested >= SIGNALS_MAX:
                    break
            todo = sorted((c for c in candidates if c.sim is None and c.track.source == "dz" and c.key not in missing),
                          key=lambda c: -c.score)[:EMBED_NEW - requested]
            previews.update((c.key, c.track.id) for c in todo)
            items = await build.preview_items(previews)
            if items:
                try:
                    async with embedder.EmbedderClient() as client:
                        await client.embed(items)
                except embedder.EmbedderDown:
                    pass
        return rt.vectors
    best = sorted([*st.out.values(), *st.pool.values()], key=lambda c: -c.score)[:VECTORS_TOP]
    now = time.monotonic()
    keys = [k for k in dict.fromkeys([*anchors, *(c.key for c in best)])
            if k not in rt.vectors and rt.asked.get(k, 0) < now - ASK_AGAIN_S]
    if keys:
        try:
            async with embedder.EmbedderClient() as e:
                rt.vectors.update(await e.vectors(keys))
        except embedder.EmbedderDown as e:
            log.info("wave: no vectors: %s", e)
        for k in keys:
            rt.asked[k] = now
    return rt.vectors


# --- the session's events ----------------------------------------------------------------------------------------


def _match(st: State, ref: str | None, nd: str | None) -> tuple[str, build.Cand | Played] | None:
    """The handed out track an event names (by its ref or Navidrome song; `nd:<song>` refs too)."""
    if ref and ref.startswith("nd:"):
        ref, nd = None, nd or ref[3:]
    for c in st.out.values():
        if (ref and c.track.ref == ref) or (nd and c.nd_song_id == nd):
            return "out", c
    for x in reversed(st.played):
        if (ref and x.ref == ref) or (nd and x.nd_song_id == nd):
            return "played", x
    return None


def _start(st: State, c: build.Cand) -> Played:
    st.out.pop(c.track.ref, None)
    st.pool.pop(c.track.ref, None)
    x = _as_played(c)
    st.played = [*st.played, x][-HISTORY_MAX:]
    st.heard.add(fp_of(c))
    st.started += 1
    st.refills_since_play = 0
    st.started_familiar += c.familiar
    return x


def _signal(keys: list[str], key: str) -> None:
    if key in keys:
        keys.remove(key)
    keys.append(key)
    del keys[:-SIGNALS_MAX]


def _as_played(c: build.Cand) -> Played:
    return Played(ref=c.track.ref, nd_song_id=c.nd_song_id, key=c.key, artist=c.artist, familiar=c.familiar,
                  track=c.track.model_dump(mode="json"), direction=c.direction or (c.parts or {}).get("direction"))


def _update_v1_signals(st: State, before: _Signals, after: _Signals) -> None:
    # Apply only journal changes: an older saved session or a Smart hide/accept can also own signals.
    for artist in before.skips.keys() | after.skips.keys():
        n = st.skips.get(artist, 0) + after.skips[artist] - before.skips[artist]
        if n > 0:
            st.skips[artist] = n
        else:
            st.skips.pop(artist, None)
    for current, old, new in ((st.pos, before.positive, after.positive), (st.neg, before.negative, after.negative)):
        removed = set(old).difference(new)
        current[:] = [k for k in current if k not in removed]
        for key in new:
            if key not in old:
                _signal(current, key)


async def learn(sid: str, rt: Runtime, events: list[PlayEvent]) -> None:
    """Resolve the session journal before learning or launching a radio/download, including late failure rows."""
    st, now = rt.state, utcnow()
    before = _signals(st, rt.profile)
    changed = False
    # Once per handed song, not a copy of the catalog snapshot for every progress checkpoint.
    tracks = {d["key"]: d for d in st.signals.values() if d.get("track")}
    by_ref = {d.get("handed_ref") or d["ref"]: d for d in tracks.values()}
    by_nd = {d.get("handed_nd") or d["nd_song_id"]: d for d in tracks.values() if d.get("handed_nd") or d.get("nd_song_id")}
    by_attempt = {(d.get("device_id"), d["playback_id"]): d["key"] for d in st.signals.values() if d.get("playback_id")}
    for e in events:
        if e.user_id != rt.user_id or not e.event_id or (e.target_type or "track") != "track" or \
                e.ts > now or (e.received_at and e.received_at > now) or \
                e.client in ("qa", "import") or (e.client or "").lower().endswith("-debug") or \
                (e.target_data or {}).get("provenance") == "import":
            continue
        seen = e.event_id in st.seen
        saved = st.signals.get(e.event_id)
        if saved is not None and "listened_ms" in saved and "play_trigger" in saved:
            continue
        # Enrich old v2 signals from the journal on first read; until then their seconds remain legacy.
        if saved is not None:
            saved.update(playback_id=e.playback_id, device_id=e.device_id, listened_ms=e.listened_ms,
                         play_trigger=e.play_trigger)
            changed = True
            continue
        match = _match(st, e.ref, e.nd_song_id)
        if match:
            x = match[1]
            if isinstance(x, build.Cand):
                x = _as_played(x)
        else:
            data = by_ref.get(e.ref) if e.ref else None
            data = data or (by_nd.get(e.nd_song_id) if e.nd_song_id else None)
            if data is None and e.playback_id:
                data = tracks.get(by_attempt.get((e.device_id, e.playback_id)))
            if data is None:
                continue
            x = Played(data.get("handed_ref") or data["ref"], data.get("handed_nd") or data.get("nd_song_id"),
                       data["key"], data["artist"],
                       bool(data.get("familiar")), track=data["track"])
        # V1 used to persist only totals. Adopt previously applied events without adding those totals again.
        if seen and st.taste_model == "v1" and not e.reverts_event_id:
            if e.kind == "dislike" or (e.kind == "skip" and (e.position_s or 0) < 30):
                before.negative.append(x.key)
                before.skips[x.artist] += 1
            if e.kind in ("like", "finish"):
                before.positive[x.key] = 1
                before.seeds[e.event_id] = e.kind
        st.seen.add(e.event_id)
        data = {k: getattr(e, k) for k in TasteEvent.__dataclass_fields__}
        data.update(ts=e.ts.isoformat(), received_at=(e.received_at or e.ts).isoformat(), key=x.key,
                    handed_ref=x.ref, handed_nd=x.nd_song_id, artist=x.artist, familiar=x.familiar,
                    length=(x.track or {}).get("duration_s"))
        if e.playback_id:
            by_attempt[e.device_id, e.playback_id] = x.key
        if x.key not in tracks and x.track:
            data["track"] = x.track
            tracks[x.key] = by_ref[x.ref] = data
            if x.nd_song_id:
                by_nd[x.nd_song_id] = data
        st.signals[e.event_id] = data
        changed = True
    after = _signals(st, rt.profile) if changed else before
    if isinstance(rt.profile, V2Profile):
        _session_weights(st, rt.profile, after)
    elif changed:
        _update_v1_signals(st, before, after)
    if not changed:
        return
    # A terminal without a start is common in older clients. Only count it after classifying the whole
    # attempt; keep the handed candidate so a later failure can undo an inferred (never an explicit) start.
    out = {c.key: c for c in st.out.values()}
    for key, explicit in after.started.items():
        if (c := out.get(key)) is not None:
            _start(st, c)
            if not explicit:
                tracks[key]["inferred_candidate"] = cand_json(c)
        if explicit and key in tracks:
            tracks[key].pop("inferred_candidate", None)
    for key in before.started.keys() - after.started.keys():
        if data := tracks.get(key, {}).pop("inferred_candidate", None):
            c = cand_of(data)
            st.out[c.track.ref] = c
            st.played = [x for x in st.played if x.key != key]
            st.heard.discard(fp_of(c))
            st.started -= 1
            st.started_familiar -= c.familiar
    for x in st.played:
        if end := after.endings.get(x.key):
            x.kind, x.position_s = end.kind, end.position_s
    radios = []
    for eid, kind in after.seeds.items():
        if eid in before.seeds:
            continue
        data = tracks.get(st.signals[eid]["key"])
        if not data:
            continue
        ref = data.get("handed_ref") or data["ref"]
        if kind == "finish":
            x = Played(ref, data.get("handed_nd") or data.get("nd_song_id"), data["key"], data["artist"],
                       bool(data.get("familiar")), track=data["track"])
            await _download(sid, rt, x)
        if rt.genre_seed is None and ref not in st.radios:
            st.radios.append(ref)
            t = CatalogTrack.model_validate(data["track"])
            radios.append((SESSION_RADIO, lambda t=t: radio_of(t)))
    await _gather(sid, rt, radios, lambda: False)


async def _download(sid: str, rt: Runtime, x: Played) -> None:
    """A track played to its end that the library lacks: a quiet download (`query_json.wave`), unless one is under
    way already (the ♥ one, another session's)."""
    from app.jobs.downloads import query_from_track

    st = rt.state
    if not rt.download_finished or x.nd_song_id or not x.track or x.ref in st.downloads or not x.ref.startswith("dz:"):
        return
    st.downloads.append(x.ref)
    t = CatalogTrack.model_validate(x.track)
    async with session_scope() as s:
        active = (await s.execute(select(DownloadItem.id).where(
            DownloadItem.status.in_(ACTIVE_STATUSES),
            func.json_extract(DownloadItem.query_json, "$.meta.track_ref") == x.ref).limit(1))).scalar_one_or_none()
        if active is not None:
            return
        from app.library.owned import find_existing

        if await find_existing(s, artist=t.artist, title=t.title, duration_s=t.duration_s, isrc=t.isrc,
                               deezer_track_id=t.id) is not None:
            return
        row = await s.get(WaveSession, sid)
        if row is None:
            return
        if row.batch_id is None:
            batch = DownloadBatch(user_id=rt.user_id, origin="wave", title="Моя волна")
            s.add(batch)
            await s.flush()
            row.batch_id = batch.id
        item = DownloadItem(batch_id=row.batch_id, user_id=rt.user_id, query_json={
            "query": query_from_track(t).model_dump(),
            "meta": {"track_ref": x.ref, "deezer_track_id": t.id, "artists": t.artists or [t.artist]},
            "wave": {"session": sid}})
        s.add(item)
        await s.flush()
        await enqueue(s, "download_item", {"item_id": item.id}, priority=PRIORITY_IMPORT)
    notify()
    log.info("wave %s: played to the end, downloading %s — %s", sid, t.artist, t.title)


async def record(s: AsyncSession, sid: str, user_id: int, raw: list[Any]):
    """The session's events into the listening history (`play_events`, context `wave:<id>`); one the client stored
    already through `/api/plays/events` (the same `event_id`) gets that context. Returns the stored events too."""
    from app.plays import record_events

    context = f"wave:{sid}"
    events = [{**x, "context": context} if isinstance(x, dict) else x for x in raw]
    out = await record_events(s, user_id, events)
    ids = [x["event_id"] for x in events if isinstance(x, dict) and isinstance(x.get("event_id"), str)]
    rows: list[PlayEvent] = []
    if ids:
        await s.execute(update(PlayEvent).where(PlayEvent.user_id == user_id, PlayEvent.event_id.in_(ids),
                        or_(PlayEvent.context.is_(None), ~PlayEvent.context.like("wave:%"), PlayEvent.context == context))
                        .values(context=context))
        rows = list((await s.execute(select(PlayEvent).where(PlayEvent.user_id == user_id,
                                                             PlayEvent.event_id.in_(ids), PlayEvent.context == context)
                                     .order_by(PlayEvent.ts, PlayEvent.id))).scalars())
        # Offline clients can attach wave context to a start that /plays already stored.
        if out.duplicates:
            from app.listen import confirm_wave_start

            for event in rows:
                if event.kind == "start" and event.target_type == "track" and event.ref:
                    confirm_wave_start(user_id, event.ref, event.ts)
    return out, rows


# --- the API --------------------------------------------------------------------------------------------------------


def title_of(seed: dict[str, Any] | None) -> str:
    if not seed:
        return "Моя волна"
    if genre := seed.get("genre"):
        if second := seed.get(SECOND_GENRE):
            pct = seed["first_percent"]
            return f"Моя волна: {GENRE_TITLES[genre]} {pct}% + {GENRE_TITLES[second]} {100 - pct}%"
        return f"Моя волна: {GENRE_TITLES[genre]}"
    return f"Волна по треку «{seed.get('title')}»" if seed.get("ref") else f"Волна: {seed.get('artist')}"


@dataclass
class Batch:
    session_id: str
    title: str
    mode: str
    seed: dict[str, Any] | None
    tracks: list[build.Cand]
    pending: bool  # sources still answering in the background
    recorded: Any = None
    preferences: dict[str, str] = field(default_factory=lambda: WavePreferences().model_dump())
    preferences_status: str | None = None
    preparation: dict[str, int] = field(default_factory=lambda: {"ready": 0, "pending": 0, "unavailable": 0})
    only_new: bool = False


async def _artist_songs(nd, artist_id: str, name: str) -> list[CatalogTrack]:
    """The Navidrome artist's songs, as catalog-like tracks (their Deezer record when the Hub has one)."""
    artist = await nd.get_artist(artist_id)
    albums = [a["id"] for a in artist.get("album") or [] if a.get("id")][:ARTIST_ALBUMS_MAX]
    found = await asyncio.gather(*(nd.get_album(a) for a in albums), return_exceptions=True)
    key = artist_key(name)
    songs: dict[str, dict[str, Any]] = {}
    for album in found:
        if isinstance(album, BaseException):
            continue
        for x in album.get("song") or []:
            ids = {x.get("artistId"), *(a.get("id") for a in x.get("artists") or [])}
            if x.get("id") and (artist_id in ids or artist_key(x.get("artist")) == key):
                songs.setdefault(x["id"], x)
    picked = random.sample(list(songs), min(ARTIST_SONGS_MAX, len(songs)))
    async with session_scope() as s:
        rows = {t.nd_song_id: t for t in (await s.execute(select(Track).where(Track.nd_song_id.in_(picked)))).scalars()}
    out = []
    for sid in picked:
        if (t := rows.get(sid)) is not None:
            out.append(library_track(t))
        else:
            x = songs[sid]
            out.append(CatalogTrack(ref=f"nd:{sid}", source="nd", id=sid, title=x.get("title") or "",
                                    artist=x.get("artist") or name, artists=[x.get("artist") or name],
                                    album_title=x.get("album"), duration_s=x.get("duration")))
    return out


async def _catalog_artist(name: str, songs: list[CatalogTrack]) -> str | None:
    """The Deezer artist of a library artist: from a song's catalog record, else the search by the exact name."""
    if svc.deezer is None:
        return None
    key = artist_key(name)
    for t in songs:
        if t.source == "dz" and (full := await catalog_track(t.ref)) is not None and full.artist_ref                 and artist_key(full.artist) == key:
            return full.artist_ref
    try:
        found = await svc.deezer.search(name, kinds=("artist",), limit=5)
    except Exception as e:  # The wave goes on with the library songs.
        log.warning("wave: Deezer artist search %r failed: %s", name, e)
        return None
    return next((a.ref for a in found.artists if artist_key(a.name) == key), None)


async def track_seed(ref: str, user: User | None, *, playback: bool = False) -> CatalogTrack:
    """Resolve a recording for both browsing and playback, without opening a session."""
    if ref.startswith("nd:"):
        sid = ref[3:]
        async with session_scope() as s:
            row = (await s.execute(select(Track).where(Track.nd_song_id == sid).limit(1))).scalar_one_or_none()
            track = library_track(row) if row is not None else None
        if track is not None:
            if track.source == "dz" and (full := await catalog_track(track.ref)) is not None:
                return full
            return track
        # A song scanned directly by Navidrome need not have a Hub import row.
        if user is not None:
            from app.auth import user_navidrome

            nd = user_navidrome(user)
            try:
                song = await nd.get_song(sid)
            except Exception as e:
                raise WaveError(404, "Песни нет в библиотеке") from e
            finally:
                await nd.aclose()
            if song.get("id") == sid and song.get("title") and song.get("artist"):
                if playback:
                    from app import listen
                    listen.remember_scanned_song(song)
                return CatalogTrack(ref=ref, source="nd", id=sid, title=song["title"], artist=song["artist"],
                                    artists=[song["artist"]], album_title=song.get("album"), duration_s=song.get("duration"))
        raise WaveError(404, "Песни нет в библиотеке")
    if ref.startswith("file:"):
        from app import listen

        c = await listen.file_candidate(ref)
        if c is None or not c.artist.strip() or not c.title.strip():
            raise WaveError(404, "Файл не найден: повторите поиск")
        return CatalogTrack(ref=ref, source="file", id=c.provider_id, title=c.title, artist=c.artist,
                            artists=[c.artist], album_title=c.album, duration_s=c.duration_s,
                            explicit=c.explicit, cover_url=c.cover_url, cover_small_url=c.cover_url)
    if ref.startswith("dz:") and ref[3:] and (track := await catalog_track(ref)) is not None:
        return track
    if ref.startswith("hm:") and svc.hitmoz_catalog is not None:
        try:
            track = await svc.hitmoz_catalog.get_track(ref[3:])
        except Exception as e:
            raise WaveError(502, "Каталог hitmoz недоступен") from e
        if track is not None:
            return track
    raise WaveError(404, "Трек не найден в каталоге")


async def _seed(seed: dict[str, Any], user: User | None = None) -> tuple[CatalogTrack | None, dict[str, Any] | None]:
    """The track or the artist a wave starts from."""
    if seed.get("by_artist"):
        nd_id = seed.get("nd_song_id")
        ref = seed.get("ref") or ""
        if ref.startswith("nd:"):
            nd_id = ref[3:]
        if nd_id and user is not None:
            from app.auth import user_navidrome

            nd = user_navidrome(user)
            try:
                artist_id = (await nd.get_song(nd_id)).get("artistId")
            except Exception as e:
                raise WaveError(404, "Исполнитель трека не найден") from e
            finally:
                await nd.aclose()
            if artist_id:
                return await _seed({"nd_artist_id": artist_id}, user)
        elif ref.startswith("dz:"):
            track = await catalog_track(ref)
            if track and track.artist_ref:
                return await _seed({"artist_ref": track.artist_ref}, user)
        raise WaveError(404, "Исполнитель трека не найден")
    if sid := seed.get("nd_song_id"):
        return await track_seed(f"nd:{sid}", user, playback=True), None
    if ref := seed.get("ref"):
        return await track_seed(ref, user, playback=True), None
    if (ref := seed.get("artist_ref")) and svc.deezer is not None:
        try:
            a = await svc.deezer.get_artist(split_ref(ref)[1])
        except Exception as e:
            raise WaveError(404, "Исполнитель не найден") from e
        return None, {"ref": a.ref, "name": a.name}
    if (nd_id := seed.get("nd_artist_id")) and user is not None:
        from app.auth import user_navidrome

        nd = user_navidrome(user)
        try:
            name = (await nd.get_artist(nd_id)).get("name")
            if not name:
                raise WaveError(404, "Исполнитель не найден")
            songs = await _artist_songs(nd, nd_id, name)
        except WaveError:
            raise
        except Exception as e:
            raise WaveError(404, "Исполнитель не найден") from e
        finally:
            await nd.aclose()
        return None, {"ref": await _catalog_artist(name, songs), "name": name, "nd_artist_id": nd_id, "songs": songs}
    raise WaveError(400, "Нужен ref, nd_song_id, artist_ref или nd_artist_id")


async def clear_old(s: AsyncSession, now: datetime | None = None) -> int:
    """Sessions not asked for `KEEP`: their state becomes a summary (`CLEARED_KEYS`; the pool, the queue and the
    played tracks are heavy and no longer needed), the row and its `wave_items` stay for the history. Over already
    (`IDLE`): such a session answers 404 as before. Returns how many were cleared."""
    now = now or utcnow()
    rows = list((await s.execute(select(WaveSession).where(WaveSession.updated_at < now - KEEP,
                                                           WaveSession.cleared_at.is_(None)))).scalars())
    for row in rows:
        old = row.state_json or {}
        row.state_json = {"cleared": True, **{k: old[k] for k in CLEARED_KEYS if k in old}}
        row.cleared_at = now
        if (rt := _rt.pop(row.id, None)) is not None:
            for t in rt.tasks:
                t.cancel()
    return len(rows)


@dataclass
class _Preview:
    runtime: Runtime
    seed: dict[str, Any] | None
    source_id: str | None
    source_started: int
    request: dict[str, Any]
    expiry: asyncio.TimerHandle

    def batch(self, sid: str) -> Batch:
        rt = self.runtime
        st = rt.state
        pending = bool(rt.tasks) or st.preparation["pending"] > 0 or st.more_to_prepare
        return Batch(sid, title_of(self.seed), rt.mode, self.seed, list(st.out.values()), pending,
                     preferences=st.preferences, preferences_status=st.preferences_status, preparation=st.preparation)


# Abandoned drafts are neither playback sessions nor offers. Bound their pools even if clients never return.
_previews: dict[str, _Preview] = {}
PREVIEW_TTL_S = 300
PREVIEW_LIMIT = 32


def _discard(sid: str) -> None:
    draft = _previews.pop(sid)
    draft.expiry.cancel()
    for task in draft.runtime.tasks:
        task.cancel()


def _preview(user: User, sid: str) -> _Preview:
    draft = _previews.get(sid)
    if draft is None or draft.runtime.user_id != user.id:
        raise WaveError(404, "Вариант устарел. Подберите другой.")
    return draft


async def _source(s: AsyncSession, user: User, sid: str) -> WaveSession:
    row = await s.get(WaveSession, sid)
    if row is None or row.user_id != user.id or row.updated_at < utcnow() - IDLE:
        raise WaveError(404, "Волна закончилась: запустите новую")
    return row


def _excluded(source: WaveSession | None, avoid: list[str]) -> Callable[[build.Cand], bool]:
    refs = set(avoid)
    state = source.state_json if source else {}
    heard = set(state.get("heard") or ())
    for item in state.get("out") or ():
        track = item["track"]
        refs.add(track["ref"])
        if item.get("nd_song_id"):
            refs.add(f"nd:{item['nd_song_id']}")
        heard.add(fingerprint(track["artist"], track["title"]))
    return lambda c: c.track.ref in refs or c.key in refs or fp_of(c) in heard


async def _recent_snoozes(s: AsyncSession, user_id: int) -> dict[str, str]:
    """The playing song is already heard in this wave. Its one-hour pause must survive a new wave too."""
    now = utcnow()
    pauses = await s.scalars(select(WaveSession.state_json[("steering", "snoozed")]).where(
        WaveSession.user_id == user_id, WaveSession.updated_at >= now - SNOOZE))
    active: dict[str, str] = {}
    cutoff = now.isoformat()
    for row in pauses:
        for key, until in (row or {}).items():
            if until > active.get(key, cutoff):
                active[key] = until
    return active


async def start(user: User, seed: dict[str, Any] | None, mode: str | None, *, origin: str | None = None,
                client: str | None = None, restart_of: str | None = None,
                request: dict[str, Any] | None = None, preferences: dict[str, str] | None = None,
                preview: WavePreviewIn | None = None, device: str | None = None) -> Batch:
    """Use the same generators and full-recording checks for play and preview, but only play creates a session."""
    from app.mixes.core import settings_of

    cfg = get_settings().cfg.mixes
    source = None
    model = cfg.taste_model
    async with session_scope() as s:
        if preview is None:
            await clear_old(s)
        elif preview.session_id:
            source = await _source(s, user, preview.session_id)
            mode, seed = source.mode, source.seed_json
            preferences = source.state_json.get("preferences")
            model = source.state_json.get("taste_model", "v1")
            if seed and seed.get("nd_artist_id"):
                # A resolved artist may also have a catalog ID. Keep the original library station.
                seed = {"nd_artist_id": seed["nd_artist_id"]}
        mode = mode or (await settings_of(s, user.id)).mode
        snoozed = await _recent_snoozes(s, user.id)
    genre = seed.get("genre") if seed else None
    seed_track, seed_artist = await _seed(seed, user) if seed and genre is None else (None, None)
    async with session_scope() as s:
        profile = await build_profile(s, user, model=model)
    if isinstance(profile, V2Profile):
        from app.mixes.taste_select import prepare
        await prepare(profile)
    seeds: list[TasteTrack] = []
    if genre is None and seed_track is None and seed_artist is None:
        if mode == "exact":
            likes = await affinity.exact_likes(profile)
            seeds = likes[:min(cfg.seeds, 8)]
            if not seeds:
                raise WaveError(409, "Для подбора по звучанию отметьте любимые песни")
        else:
            seeds = await select_seeds(profile, cfg.seeds)
        if not seeds or (mode != "exact" and profile.empty):
            raise WaveError(409, "Волне не от чего оттолкнуться: послушайте что-нибудь или выберите исполнителей")
    sid = uuid.uuid4().hex[:16]
    genre_seed = ({k: seed[k] for k in (GENRE, SECOND_GENRE, "first_percent") if k in seed}
                  if seed and genre is not None else None)
    rt = Runtime(user_id=user.id, mode=mode, genre_seed=genre_seed, profile=profile,
                 state=State(taste_model=model, steering=_Steering(snoozed=snoozed),
                             genre_pages={g: 0 for g in (GENRE, SECOND_GENRE) if genre_seed and g in genre_seed},
                             preferences=WavePreferences.model_validate(preferences or {}).model_dump()))
    rt.state.seeds_used = [t.key for t in seeds]
    rt.state.seed_artist = artist_key(seed_artist["name"]) if seed_artist else None
    if genre is not None:
        seed_json = genre_seed
    elif seed_track:
        seed_json = {"ref": seed_track.ref, "artist": seed_track.artist, "title": seed_track.title}
    elif seed_artist:
        seed_json = {k: v for k, v in (("artist_ref", seed_artist.get("ref")), ("artist", seed_artist["name"]),
                                       ("nd_artist_id", seed_artist.get("nd_artist_id"))) if v}
    else:
        seed_json = None
    if preview is not None:
        rt.blocked = _excluded(source, preview.avoid)
        if source:
            seed_json = source.seed_json
    else:
        async with session_scope() as s:
            s.add(WaveSession(id=sid, user_id=user.id, mode=mode, seed_json=seed_json, state_json=rt.state.dump(),
                              origin=origin, client=client, restart_of=restart_of, taste_model=model,
                              request_json=request))
        _rt[sid] = rt
    async with rt.lock:
        first = None
        # A track still seeds the radios, but replaying it would make the alternative start identically.
        if seed_track is not None and preview is None:
            first = build.Cand(track=seed_track, gens={"seed": 0},
                               nd_song_id=seed_track.id if seed_track.source == "nd" else None)
            await build.link_library({seed_track.ref: first})
            if build.disliked_candidate(first, profile):
                raise WaveError(409, "Начальный трек исключён из рекомендаций")
            first.score = build.score(first, weights(), profile)
        if seed_track is not None:
            rt.state.heard.add(fingerprint(seed_track.artist, seed_track.title))  # keep radio copies out
        if mode == "exact" and seeds:
            from app.mixes.neighbors import neighbors
            gens = {**build.track_generators(seeds),
                    "audio_neighbors": lambda: neighbors(seeds, unheard_for=profile, likes=likes)}
        else:
            gens = (_genre_generators(rt, set(rt.state.genre_pages)) if genre_seed else
                    generators(profile, seed_track, seed_artist, seeds))
        await _gather(sid, rt, list(gens.items()),
                      lambda: not rt.genre_pending and len(rt.state.pool) >= 4 * BATCH)
        if source and len(rt.state.pool) < PREPARE_POOL:
            # A slow/offline station may still have plenty of unseen songs in the active session.
            # Read its saved candidates, never the live objects modified by ranking and feedback.
            assert rt.blocked is not None
            known = rt.state.known_fps()
            for item in source.state_json.get("pool") or ():
                c = cand_of(item)
                fp = fp_of(c)
                if fp not in known and not rt.blocked(c) and build.keep(c, profile, cfg):
                    rt.state.pool[c.track.ref] = c
                    known.add(fp)
                    if len(rt.state.pool) >= PREPARE_POOL:
                        break
        tracks, status = await _hand_out(sid, rt, set(), first, preview=preview is not None, device=device)
        if preview is not None:
            if len(_previews) >= PREVIEW_LIMIT:
                _discard(next(iter(_previews)))
            expiry = asyncio.get_running_loop().call_later(PREVIEW_TTL_S, _discard, sid)
            draft = _Preview(rt, seed_json, preview.session_id, source.state_json.get("started", 0) if source else 0,
                             request or {}, expiry)
            _previews[sid] = draft
            return draft.batch(sid)
        pending = bool(rt.tasks) or rt.state.preparation["pending"] > 0 or rt.state.more_to_prepare
    return Batch(sid, title_of(seed_json), mode, seed_json, tracks, pending,
                 preferences=rt.state.preferences, preferences_status=status,
                 preparation=rt.state.preparation)


async def poll_preview(user: User, sid: str) -> Batch:
    from app.recommendation_policy import load_policy

    draft = _preview(user, sid)
    rt = draft.runtime
    async with rt.lock:
        _preview(user, sid)  # another request may have accepted it while we waited
        if not rt.state.out:
            await _hand_out(sid, rt, set(), preview=True)
        else:
            policy = await load_policy(user.id)
            if any(policy.blocked(c) for c in rt.state.out.values()):
                raise WaveError(409, "Вариант содержит исключённые треки. Подберите другой.")
        return _preview(user, sid).batch(sid)


async def accept_preview(user: User, sid: str) -> Batch:
    """Promote once, with no re-ranking: accepting a different song from the one shown is never OK."""
    from app import listen
    from app.recommendation_policy import read_policy

    draft = _preview(user, sid)
    rt = draft.runtime
    async with rt.lock:
        batch = _preview(user, sid).batch(sid)
        if not batch.tracks:
            raise WaveError(409, "Полные записи ещё не готовы. Обновите вариант.")
        expected = {f"nd:{c.nd_song_id}" if c.nd_song_id else c.track.ref: c.track.duration_s for c in batch.tracks}
        statuses = await listen.prepare_wave(user.id, expected, timeout_s=2.0, preview=True)
        if any(statuses.get(ref) != "ready" for ref in expected):
            raise WaveError(409, "Запись больше недоступна. Подберите другой вариант.")
        async with session_scope() as s:
            if draft.source_id:
                source = await _source(s, user, draft.source_id)
                prefs = WavePreferences.model_validate(source.state_json.get("preferences") or {}).model_dump()
                if (source.state_json.get("started", 0) != draft.source_started or prefs != batch.preferences
                        or any(map(_excluded(source, []), batch.tracks))):
                    raise WaveError(409, "Текущая волна изменилась. Подберите другой вариант.")
            profile = await build_profile(s, user, model=rt.state.taste_model)
            policy = await read_policy(s, user.id)
            if any(policy.blocked(c) or build.disliked_candidate(c, profile) for c in batch.tracks):
                raise WaveError(409, "Вариант содержит исключённые треки. Подберите другой.")
            if rt.mode == "exact":
                unheard = await affinity.unplayed(profile, batch.tracks, await affinity.exact_likes(profile))
                if any(c.track.ref not in unheard for c in batch.tracks):
                    raise WaveError(409, "Вариант уже содержит знакомые треки. Подберите другой.")
            _preview(user, sid)
            request = draft.request
            s.add(WaveSession(id=sid, user_id=user.id, mode=rt.mode, seed_json=draft.seed, state_json=rt.state.dump(),
                              origin=request.get("origin"), client=request.get("client"), request_json=request,
                              taste_model=rt.state.taste_model))
            await s.flush()
            await save_items(s, sid, user.id, batch.tracks,
                             {c.track.ref: c.parts["selection_value"] for c in batch.tracks if c.parts})
        _previews.pop(sid, None)
        draft.expiry.cancel()
        from app.mixes import reco_lab
        reco_lab.observe(user.id, rt.preview_reserve, batch.tracks, f"wave:{sid}")
        rt.preview_reserve = []
        rt.blocked = None
        _rt[sid] = rt
        listen.warm_light(list(expected))
        return batch


def _steering_target(st: State, command: WaveSteerIn) -> Played | None:
    if command.action == "new":
        return None
    match = _match(st, command.ref, None)
    if not match:
        raise WaveError(409, "Этой песни уже нет в волне. Выберите трек ещё раз.")
    item = match[1]
    target = _as_played(item) if isinstance(item, build.Cand) else item
    if not target.track:
        raise WaveError(409, "Для этой песни не сохранились данные. Выберите другой трек.")
    return target


async def _steer(rt: Runtime, command: WaveSteerIn, target: Played | None) -> None:
    st = rt.state
    controls = st.steering
    action = command.action
    if action == "new":
        controls.only_new = command.enabled
        return
    assert target and target.track
    t = CatalogTrack.model_validate(target.track)
    if action == "not_now":
        until = (utcnow() + SNOOZE).isoformat()
        for identity in (t.ref, target.key, fingerprint(t.artist, t.title)):
            controls.snoozed[identity] = until
    elif action == "no_artist":
        primary = artist_key(artist_credits(t.artist, t.title, t.artists)[0])
        if not primary:
            raise WaveError(409, "У песни не указан исполнитель.")
        if primary not in controls.muted:
            controls.muted.append(primary)
    elif action in ("energetic", "calm"):
        controls.energy_key, controls.energy_at = target.key, st.started
        st.preferences["energy"] = action
    else:
        controls.focus, controls.focus_at = action, st.started
        controls.anchor, controls.artist, controls.direction = target.key, target.artist, target.direction
        controls.destination = controls.destination_source = ""
        controls.destination_direction = None
        controls.radio.clear()
        if action == "more" and rt.genre_seed is None:
            # Unlike a genuine like, this never writes to the taste journal, launches a
            # download, or consumes the later like/finish radio. Don't mix stale radios.
            try:
                async with asyncio.timeout(get_settings().wave_wait_s):
                    results = await build.run_generators({STEER_RADIO: lambda: radio_of(t)})
            except TimeoutError:
                return
            controls.radio = [r.ref for r in results[0].tracks]
            await absorb(rt, results)


async def next_batch(user: User, sid: str, played: list[Any], queued: list[str],
                     preferences: dict[str, str] | None = None, *, steer: WaveSteerIn | None = None,
                     device: str | None = None) -> Batch:
    rt = await _runtime(sid, user)
    if not rt.state.pool and rt.tasks:  # nothing to pick from yet: the sources still answer (outside the lock)
        await asyncio.wait(set(rt.tasks), timeout=get_settings().wave_wait_s)
    async with rt.lock:
        st = rt.state
        target = _steering_target(st, steer) if steer else None
        async with session_scope() as s:
            recorded, events = await record(s, sid, user.id, played)
            # Playback may have arrived through /plays before a preferences-only refresh.
            events = list((await s.execute(select(PlayEvent).where(PlayEvent.user_id == user.id,
                PlayEvent.context == f"wave:{sid}", PlayEvent.ts <= utcnow())
                .order_by(PlayEvent.ts, PlayEvent.id))).scalars())
            row = await s.get(WaveSession, sid)
            seed_json = row.seed_json if row else None
            if row is not None:
                row.next_calls = (row.next_calls or 0) + 1
        await _profile(rt, user)  # Must follow the event transaction, including external state changes.
        await learn(sid, rt, events)
        if preferences is not None:
            updated = WavePreferences.model_validate(preferences).model_dump()
            if updated["energy"] != st.preferences["energy"]:
                st.steering.energy_key = ""
            st.preferences = updated
        if steer:
            await _steer(rt, steer, target)
        # No actual playback between calls: try only a bounded number of new source batches.
        # Repeated empty/all-unavailable results must not keep clients polling forever.
        if rt.genre_seed is None and len(st.pool) < POOL_LOW:
            _refill(sid, rt)
        tracks, status = await _hand_out(sid, rt, {q for q in queued if q in st.out}, device=device)
        pending = bool(rt.tasks) or st.preparation["pending"] > 0 or st.more_to_prepare
    return Batch(sid, title_of(seed_json), rt.mode, seed_json, tracks, pending, recorded,
                 st.preferences, status, st.preparation, st.steering.only_new)


async def audio_contrasts(keys: list[str], axes: list[str]) -> tuple[str, dict[str, dict[str, float]]]:
    """Signed high-minus-low prompt evidence; missing or conflicting models never imply a label."""
    async with embedder.EmbedderClient() as client:
        responses = await asyncio.gather(*(client._post("/text", {
            "text": text, "keys": keys, "limit": len(keys)}) for axis in axes for text in AUDIO_PROMPTS[axis]))
    if any(not isinstance(r, dict) or not isinstance(r.get("model"), str) or
           not isinstance(r.get("results"), list) for r in responses):
        raise embedder.EmbedderDown("invalid prompt scores")
    models = {r["model"] for r in responses}
    if len(models) != 1 or not next(iter(models)) or next(iter(models)) == "fake":
        raise embedder.EmbedderDown("no consistent real text/audio model")
    scores = []
    for response in responses:
        scores.append({r["key"]: float(r["sim"]) for r in response.get("results", [])
                       if isinstance(r, dict) and r.get("key") in keys and type(r.get("sim")) in (float, int)
                       and math.isfinite(r["sim"]) and -1.0001 <= r["sim"] <= 1.0001})
    contrasts = {}
    for i, axis in enumerate(axes):
        low, high = scores[2 * i:2 * i + 2]
        contrasts[axis] = {k: high[k] - low[k] for k in low.keys() & high.keys()}
    return next(iter(models)), contrasts


async def _preferences(rt: Runtime, candidates: list[build.Cand]) -> None:
    """Contrast text prompts against actual MuQ audio vectors, never inferred genre/tag labels."""
    st = rt.state
    st.preferences_status = None
    for c in candidates:
        if c.parts is None:
            c.parts = {}
        c.parts.pop("session_preferences", None)
    active = {axis: st.preferences[axis] for axis in PREFERENCE_PROMPTS if st.preferences[axis] != "any"}
    if not active:
        return
    if not embedder.configured():
        st.preferences_status = "Аудиомодель недоступна: энергия и вокал пока не учитываются."
        return
    best = sorted(candidates, key=lambda c: -c.score)[:VECTORS_TOP]
    keys = list(dict.fromkeys(c.key for c in best))
    if not keys:
        st.preferences_status = "Нет аудиовекторов для оценки энергии и вокала."
        return
    energy_key = st.steering.energy_key
    if energy_key and energy_key not in keys:
        keys.append(energy_key)
    try:
        # MuQ loads lazily (about 9 s on the CPU server); leave headroom within the desktop's 25 s read deadline.
        async with asyncio.timeout(20.0):
            model, contrasts = await audio_contrasts(keys, list(active))
        complete = {c.key for c in best}
        for axis, preference in active.items():
            available = contrasts[axis]
            complete.intersection_update(available)
            sign = 1 if preference in ("energetic", "vocal") else -1
            ramp = None
            if axis == "energy" and energy_key:
                measured = sorted(sign * available[c.key] for c in best if c.key in available)
                if measured:
                    origin = sign * available[energy_key] if energy_key in available else measured[len(measured) // 2]
                    ramp = {"origin": origin, "goal": measured[-1],
                            "span": max(.05, max(origin, measured[-1]) - min(origin, measured[0]))}
            for c in best:
                if c.key not in available:
                    continue
                evidence = c.parts.setdefault("session_preferences", {"model": model, "contribution": 0.0})
                contrast = sign * available[c.key]
                evidence[axis] = {"preference": preference, "contrast": contrast}
                if ramp:
                    evidence[axis].update(ramp)
                else:
                    evidence["contribution"] += PREFERENCE_WEIGHT * contrast
        if energy_key and energy_key not in contrasts.get("energy", {}):
            st.preferences_status = "Энергия выбранной песни неизвестна. Ориентируемся на следующие записи с аудиоданными."
        elif len(complete) < len({c.key for c in candidates}):
            st.preferences_status = "Энергия и вокал учитываются только для треков с доступными аудиовекторами."
    except (embedder.EmbedderDown, TimeoutError, TypeError, ValueError, KeyError) as exc:
        log.info("wave: session audio preferences unavailable: %r", exc)
        st.preferences_status = "Аудиомодель недоступна: энергия и вокал пока не учитываются."


async def _hand_out(sid: str, rt: Runtime, queued: set[str], first: build.Cand | None = None, *,
                    preview: bool = False, device: str | None = None) -> tuple[list[build.Cand], str | None]:
    """Rank once, check a bounded full-file reserve, then hand out only verified ready recordings."""
    from app import listen, recommendations
    from app.recommendation_policy import load_policy

    assert rt.profile is not None
    st = rt.state
    if first is not None:
        st.awaiting_seed = first.track.ref
        st.pool[first.track.ref] = first
    elif st.awaiting_seed:
        first = st.pool.get(st.awaiting_seed)
        if first is None:
            raise WaveError(409, "Полная запись начального трека недоступна")
    policy = await load_policy(rt.user_id)
    if first is not None and (policy.blocked(first) or build.disliked_candidate(first, rt.profile)):
        raise WaveError(409, "Начальный трек исключён из рекомендаций")
    if isinstance(rt.profile, V2Profile):
        cfg = get_settings().cfg.mixes
        for pool in (st.pool, st.out):
            for ref, c in list(pool.items()):
                if c is not first and not build.keep(c, rt.profile, cfg):
                    del pool[ref]
        _session_weights(st, rt.profile)
    likes = await affinity.exact_likes(rt.profile) if rt.mode == "exact" else None
    vectors = await _vectors(rt, likes) if likes is not None else await _vectors(rt)
    source_weights = await recommendations.adapted_weights(rt.user_id, weights())
    candidates = [*st.out.values(), *st.pool.values()]
    offered = await recent_offers.load(rt.user_id, now=utcnow(), exclude_wave=sid)
    notice = await build.personalize(rt.user_id, sorted(candidates, key=lambda c: -c.score))
    for c in candidates:
        c.parts = build.score_parts(c, source_weights, rt.profile)
        c.recent_offer_penalty = (0.0 if "seed" in c.gens or c.track.ref in queued else
                                  recent_offers.penalty(offered, c.track.ref, c.nd_song_id))
        c.parts["recent_offer_penalty"] = c.recent_offer_penalty
        c.score = c.parts["total"]
        build.snapshot_profile(c, rt.profile)
        c.parts["pause_multiplier"] = policy.multiplier(c)
        c.parts["preferences"] = dict(st.preferences)
    controls = st.steering
    if controls.snoozed:
        now = utcnow().isoformat()
        controls.snoozed = {k: until for k, until in controls.snoozed.items() if until > now}
    eligible = {c.track.ref for c in candidates if not policy.blocked(c) and not build.disliked_candidate(c, rt.profile)
                and not (rt.blocked and rt.blocked(c)) and controls.allows(c)}
    if controls.only_new and likes is None:
        eligible.intersection_update(await affinity.unplayed(rt.profile, candidates, await affinity.exact_likes(rt.profile)))
    if controls.only_new or controls.snoozed or controls.muted:
        # An explicit track seed is a deliberate request, not an automatic re-offer.
        if first:
            eligible.add(first.track.ref)
        if not rt.genre_seed and len(st.pool) >= POOL_LOW and len(eligible) < POOL_LOW:
            _refill(sid, rt)
    if likes is not None:
        unheard = await affinity.unplayed(rt.profile, candidates, likes)
        eligible.intersection_update(c.track.ref for c in candidates if c.likeness is not None and c.track.ref in unheard)
        if first is not None:
            eligible.add(first.track.ref)
        # Unmeasured or heard rows must not keep the pool artificially full and prevent a refill.
        for ref in list(st.pool):
            if ref not in eligible:
                del st.pool[ref]
    selectable = candidates if len(eligible) == len(candidates) else [c for c in candidates if c.track.ref in eligible]
    await _preferences(rt, selectable)
    if notice:
        st.preferences_status = " ".join(filter(None, (st.preferences_status, notice)))
    if likes is not None and not eligible:
        st.preferences_status = "Пока нет новых песен с подтверждённым сходством звучания"
    curves = _transition(st, selectable, vectors, queued)
    # Context is request-local. Never compete with an explicit sound, direction or
    # exact-match request. Discovery quotas, the seed and all exclusions still apply.
    context = None
    status = st.preferences_status
    if device and not preview and rt.mode != "exact" and not controls.focus and not controls.energy_key and \
            st.preferences["diversity"] == "balanced" and all(st.preferences[k] == "any" for k in PREFERENCE_PROMPTS):
        context = await atmosphere.adjust(rt.user_id, device, selectable)
        if context:
            status = " ".join(filter(None, (status, context.summary)))
    values: dict[str, float] = {}
    share = (await recommendations.discovery_share(rt.user_id)
             if _familiar_share(st, rt.mode) == build.MODES["discover"] else None)
    pct = (rt.genre_seed or {}).get("first_percent")
    slots = _genre_slots(pct, st.started) if pct is not None else ()
    # Mirror the upcoming slots for the reserve. Even at 99:1 we check enough full
    # recordings from the other genre to fill a batch if the preferred audio fails.
    reserve_slots = slots + tuple(SECOND_GENRE if slot == GENRE else GENRE for slot in slots)
    reserve = pick(st, rt.profile, rt.mode, vectors, n=PREPARE_POOL, queued=queued, first=first,
                   values=values, eligible=eligible, genre_slots=reserve_slots, curves=curves, context=context)
    st.more_to_prepare = len(reserve) == PREPARE_POOL and len(eligible) > len(reserve)
    refs = {c.track.ref: f"nd:{c.nd_song_id}" if c.nd_song_id else c.track.ref for c in reserve}
    expected = {refs[c.track.ref]: c.track.duration_s for c in reserve}
    statuses = await listen.prepare_wave(rt.user_id, expected, timeout_s=2.0, preview=preview)
    ready = {ref for ref, playback_ref in refs.items() if statuses.get(playback_ref) == "ready"}
    if preview and ready:
        # Full recordings and the text model can take seconds. Never display a newly blocked track.
        policy = await load_policy(rt.user_id)
        if any(c.track.ref in ready and policy.blocked(c) for c in reserve):
            raise WaveError(409, "Ограничения изменились. Обновите вариант.")
    unavailable = {ref for ref, playback_ref in refs.items() if statuses.get(playback_ref) == "unavailable"}
    pending = refs.keys() - ready - unavailable
    st.preparation = {"ready": len(ready), "pending": len(pending), "unavailable": len(unavailable)}
    for ref in unavailable:
        st.pool.pop(ref, None)
        st.out.pop(ref, None)
    st.unavailable.update(unavailable)
    if first is not None and first.track.ref in unavailable:
        await _save(sid, rt)
        raise WaveError(409, "Полная запись начального трека недоступна; другой трек не подставлен")
    tracks = ([] if first is not None and first.track.ref not in ready else
              pick(st, rt.profile, rt.mode, vectors, queued=queued, first=first, values=values, eligible=ready,
                   known_artist_share=share, genre_slots=slots, curves=curves, context=context))
    if tracks and first is not None:
        st.awaiting_seed = None
    for ref in list(st.out):
        st.pool[ref] = st.out.pop(ref)
    for index, c in enumerate(tracks):
        c.parts["selection_value"] = values.get(c.track.ref)
        if c.track.ref in curves:
            c.parts["steering"] = {"focus": controls.focus, "bonus": curves[c.track.ref][min(index, TRANSITION - 1)]}
        c.parts["known_artist_share"] = share
        c.explanation = recommendations.explain_candidate(c)
        if c.gens.get("seed") == 0:
            c.explanation.insert(0, "Выбран начальным треком волны")
        elif context and c.track.ref in context.reasons:
            c.explanation.append(context.reasons[c.track.ref])
        evidence = c.parts.get("session_preferences", {})
        for axis, names in (("energy", {"calm": "спокойному", "energetic": "энергичному"}),
                            ("vocals", {"instrumental": "инструментальному", "vocal": "вокальному"})):
            feature = evidence.get(axis)
            if feature and feature["contrast"] > 0:
                c.explanation.append(f"По аудиомодели ближе к выбранному {names[feature['preference']]} звучанию")
        if controls.focus == "more" and c.track.ref in controls.radio:
            c.explanation.append("Из радио выбранной песни по команде «Больше такого»")
        if controls.focus == "change" and controls.destination_direction and c.direction == controls.destination_direction:
            c.explanation.append("Переход к другому направлению вашего вкуса")
        discovery = st.preferences["discovery"]
        if controls.only_new:
            c.explanation.append("В этой волне включено «Только новое»")
        elif discovery == "familiar" and c.familiar:
            c.explanation.append("В этой волне увеличена доля знакомой музыки")
        elif discovery == "new" and not c.familiar:
            c.explanation.append("В этой волне увеличена доля незнакомой музыки")
        if c.parts["pause_multiplier"] < 1:
            c.explanation.append("Приоритет исполнителя временно снижен на 30 дней")
        st.pool.pop(c.track.ref, None)
        st.out[c.track.ref] = c
    # Use the result of the eligibility and full-recording checks: even a large page may have no playable tracks.
    if rt.genre_seed:
        _refill_genres(sid, rt, eligible - pending, bool(tracks))
    pool = [c for c in reserve if c.track.ref in ready and c.track.ref not in queued]
    if preview:
        rt.preview_reserve = pool
        return tracks, status
    await _save(sid, rt)
    try:
        # Reordering/confirming an upcoming track the client still holds is not a new exposure.
        new = [c for c in tracks if c.track.ref not in queued]
        async with session_scope() as s:
            await save_items(s, sid, rt.user_id, new, values)
        if new and rt.save is None:
            from app.mixes import reco_lab
            reco_lab.observe(rt.user_id, pool, new, f"wave:{sid}")
    except Exception:
        log.exception("wave %s: handed out tracks not recorded", sid)
    listen.warm_light([f"nd:{c.nd_song_id}" if c.nd_song_id else c.track.ref for c in tracks])
    return tracks, status


async def save_items(s: AsyncSession, sid: str, user_id: int, tracks: list[build.Cand],
                     values: dict[str, float], now: datetime | None = None) -> None:
    """Record a genuine handout without changing its first decision or losing known repeat timestamps."""
    if not tracks:
        return
    now = now or utcnow()
    refs = [c.track.ref for c in tracks]
    existing = (await s.execute(select(WaveItem.ref, WaveItem.id, WaveItem.first_handed_at, WaveItem.last_handed_at)
                                .where(WaveItem.session_id == sid, WaveItem.ref.in_(refs)))).all()
    have = {row.ref for row in existing}
    # Only the old middle timestamps are otherwise lost on upsert. Never synthesize one from handed_count.
    displaced = [dict(item_id=row.id, handed_at=row.last_handed_at) for row in existing
                 if row.first_handed_at < row.last_handed_at < now]
    if displaced:
        await s.execute(sqlite_insert(WaveReoffer).values(displaced).on_conflict_do_nothing())
    nxt = (await s.execute(select(func.coalesce(func.max(WaveItem.position) + 1, 0))
                           .where(WaveItem.session_id == sid))).scalar_one()
    rows = []
    for c in tracks:
        ref = c.track.ref
        rows.append(dict(session_id=sid, user_id=user_id, first_handed_at=now, last_handed_at=now, handed_count=1,
                         position=-1 if ref in have else nxt, ref=ref, nd_song_id=c.nd_song_id, key=c.key,
                         artist=(c.track.artist or "")[:256], title=(c.track.title or "")[:256],
                         generator=top_generator(c)[:32], gens=dict(c.gens), familiar=c.familiar,
                         score=c.score, sim=c.sim, value=values.get(ref),
                         decision_json={**c.features(),
                                        "source_weights": (c.parts or {}).get("generator_weights", {}),
                                        "preferences": (c.parts or {}).get("preferences", {})}))
        if ref not in have:
            have.add(ref)
            nxt += 1
    q = sqlite_insert(WaveItem).values(rows)
    await s.execute(q.on_conflict_do_update(index_elements=["session_id", "ref"], set_={
        "handed_count": WaveItem.handed_count + 1, "last_handed_at": q.excluded.last_handed_at},
        where=q.excluded.last_handed_at > WaveItem.last_handed_at))


async def settle(sid: str) -> None:
    """Waits for the session's background sources (tests)."""
    rt = _rt.get(sid)
    while rt is not None and rt.tasks:
        tasks = list(rt.tasks)
        await asyncio.gather(*tasks, return_exceptions=True)
        # gather() can finish synchronously for done tasks, before their discard callbacks run.
        # Remove this completed snapshot ourselves; tasks spawned while awaiting remain tracked.
        rt.tasks.difference_update(tasks)


async def reset() -> None:
    """Forget the sessions in memory and stop their tasks (shutdown, tests): they load from the database again."""
    for sid in list(_previews):
        _discard(sid)
    for rt in _rt.values():
        for t in rt.tasks:
            t.cancel()
    _rt.clear()


def generator_title(name: str) -> str:
    return TITLES.get(name) or build.GENERATOR_TITLES.get(name, name)


def top_generator(c: build.Cand) -> str:
    return c.generator if c.gens else "seed"


__all__ = ["BATCH", "Batch", "WaveError", "accept_preview", "generator_title", "next_batch", "poll_preview",
           "reset", "settle", "start"]
