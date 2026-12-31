"""Read-only routes through one centered audio snapshot. No streaming, downloads or new analysis."""
from __future__ import annotations

import asyncio
import math
from dataclasses import dataclass
from heapq import heappush, heapreplace
from typing import Annotated

from pydantic import BaseModel, ConfigDict, Field, StringConstraints
from sqlalchemy import select

from app.catalog.models import CatalogTrack
from app.config import get_settings
from app.db import session_scope
from app.matching.normalize import artist_credits
from app.mixes import embedder
from app.mixes.resolve import library_track
from app.mixes.taste import Profile, artist_key
from app.mixes.taste_math import calculate_profile
from app.mixes.taste_snapshot import load_snapshot
from app.models import Track, utcnow
from app.recommendation_policy import Policy, read_policy
from app.recording_models import RecordingPreference

POOL = 2000
VECTORS = 160
MAX_STOPS = 48
BEAM = 10
SongId = Annotated[str, StringConstraints(strip_whitespace=True, min_length=1, max_length=64)]


class Request(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    start: SongId
    end: SongId
    minutes: int = Field(ge=5, le=120)
    smoothness: int = Field(ge=0, le=100)
    unfamiliar: int = Field(ge=0, le=100)


class Step(BaseModel):
    nd_song_id: str
    artist: str
    title: str
    album_title: str | None
    duration_s: int
    familiar: bool
    cosine: float | None  # from the preceding song; never impute a missing measurement


class Preview(BaseModel):
    target_s: int
    duration_s: int
    unfamiliar_count: int  # excludes the two explicit choices
    tracks: list[Step]
    notes: list[str]


class Impossible(Exception):
    pass


@dataclass(slots=True)
class Song:
    track: CatalogTrack
    nd_song_id: str
    seconds: int
    identities: set[str]
    familiar: bool
    quiet: bool = False

    @property
    def key(self) -> str:
        return embedder.song_key(self.nd_song_id)


async def library_pool(user_id: int, ends: tuple[str, ...], notes: list[str], *,
                       negative: frozenset[str] = frozenset(), own_uploads: bool = False) -> list[Song]:
    """Return the requested anchors in order, then eligible alternatives from the same snapshot."""
    now = utcnow()
    # A stable spread across imports, rather than just the last few albums. Keep the
    # exact endpoints regardless of sample size; never send file paths to a client.
    query = select(Track.nd_song_id, Track.deezer_track_id, Track.artist, Track.title, Track.album,
                   Track.duration_s, Track.fingerprint, Track.isrc, Track.explicit).where(
        Track.nd_song_id != "", Track.title != "", Track.duration_s > 0).order_by(
        Track.nd_song_id.in_(ends).desc(), (Track.id * 2654435761) % 4294967296, Track.id).limit(POOL + 1)
    async with session_scope() as s:
        if own_uploads:
            query = query.where((Track.source != "upload") | Track.source.is_(None) | (Track.added_by == user_id))
        rows = (await s.execute(query)).all()
        if set(ends) != {r.nd_song_id for r in rows[:len(ends)]}:
            raise Impossible("Для каждой точки нужен трек из библиотеки с известной длительностью. Обновите выбор.")
        if len(rows) > POOL:
            rows.pop()
            notes.append(f"Большая библиотека: проверена выборка из {POOL} треков.")
        snapshot = await load_snapshot(s, user_id, now=now)
        policy = await read_policy(s, user_id)
        preferred = set(await s.scalars(select(RecordingPreference.ref).where(RecordingPreference.user_id == user_id)))
    profile = await asyncio.to_thread(calculate_profile, snapshot, now=now, timezone=get_settings().timezone)
    return await asyncio.to_thread(_eligible, rows, ends, profile, policy, preferred, notes, negative)


def _eligible(rows, ends: tuple[str, ...], profile: Profile, policy: Policy, preferred: set[str],
              notes: list[str], negative: frozenset[str]) -> list[Song]:
    songs = {}
    rejected = {t.fp for t in profile.tracks.values() if t.key in profile.disliked_ids and t.fp}
    alternate = 0
    for row in rows:
        track = library_track(row)
        key = embedder.song_key(row.nd_song_id)
        ids = {key, track.ref}
        if row.fingerprint and row.fingerprint != "|":
            ids.add(row.fingerprint)
        if row.isrc:
            ids.add(f"isrc:{row.isrc.upper()}")
        if not ids.isdisjoint(preferred):
            if row.nd_song_id in ends:
                raise Impossible("Для выбранной песни задана другая запись. Нужна версия из библиотеки с аудиоанализом.")
            alternate += 1
            continue
        known = profile.find(ref=track.ref, nd_song_id=row.nd_song_id, fp=row.fingerprint)
        song = Song(track, row.nd_song_id, row.duration_s, ids, bool(known and known.familiar))
        if (policy.blocked(song) or not ids.isdisjoint(profile.disliked_ids)
                or (known and known.key in profile.disliked_ids)
                or (profile.disliked_artists and any(artist_key(name) in profile.disliked_artists
                                                      for name in artist_credits(track.artist, track.title)))):
            rejected.update(ids)
            if row.nd_song_id not in negative:
                continue
        song.quiet = policy.multiplier(song) < 1
        songs.setdefault(row.nd_song_id, song)
    if alternate:
        notes.append(f"Пропущены треки с другой выбранной записью: {alternate}.")
    anchors, seen = [], set()
    for key in ends:
        anchor = songs.pop(key, None)
        if not anchor or (key not in negative and not rejected.isdisjoint(anchor.identities)):
            raise Impossible("Одна из точек исключена вашими отметками или ограничениями рекомендаций. Выберите другую.")
        if not seen.isdisjoint(anchor.identities):
            raise Impossible("Это две версии одной песни. Выберите разные песни.")
        seen.update(anchor.identities)
        anchors.append(anchor)
    rejected.update(seen)
    return [*anchors, *(song for song in songs.values() if rejected.isdisjoint(song.identities))]


async def _audio(songs: list[Song], notes: list[str]) -> dict[str, list[float]]:
    anchors = [songs[0].key, songs[1].key]
    keys = [song.key for song in songs[2:]]
    async with asyncio.timeout(12), embedder.EmbedderClient() as client:
        space = await client.profile_v2(dict.fromkeys(anchors, 1.0), [])
        if space.missing or not space.facets:
            raise Impossible("Не хватает аудиоанализа начала или конца. Дождитесь анализа или выберите другие песни.")
        missing = 0
        if len(keys) > VECTORS:
            # The two equally weighted anchors form one center. Screen cheaply in the
            # embedder, keeping room for both familiar and unfamiliar alternatives.
            ranking = await client.similarity_v2(keys, space)
            missing = len(ranking.missing)
            scores = ranking.scores
            ranked = sorted((song for song in songs[2:] if song.key in scores), key=lambda s: -scores[s.key])
            if len(ranked) > VECTORS:
                notes.append(f"По близости к двум точкам отобрано {VECTORS} вариантов для сравнения переходов.")
                # Fill the last third by relevance, including unused slots from either group.
                reserved = set()
                available = {False: VECTORS // 3, True: VECTORS // 3}
                for song in ranked:
                    if available[song.familiar]:
                        reserved.add(song.key)
                        available[song.familiar] -= 1
                ranked.sort(key=lambda s: s.key not in reserved)
            keys = [s.key for s in ranked[:VECTORS]]
        result = await client.vectors_v2([*anchors, *keys], space)
    missing += len(result.missing)
    if missing:
        notes.append(f"Без аудиоанализа пропущено: {missing}.")
    return result.vectors


@dataclass(slots=True)
class Path:
    indices: tuple[int, ...] = (0,)
    elapsed: int = 0
    new: int = 0
    fit: float = 0
    jumps: float = 0
    worst: float = 0


def _bridge(songs: list[Song], vectors: dict[str, list[float]], request: Request, notes: list[str]) -> Preview:
    # Deduplicate after checking coverage: a missing vector on one copy must not
    # hide an analyzed copy. The first two positions are reserved, never replaced.
    selected = []
    audio = []
    seen = set()
    invalid = 0
    for i, song in enumerate(songs):
        if not seen.isdisjoint(song.identities):
            continue
        vec = vectors.get(song.key)
        norm = math.hypot(*vec) if vec else 0
        if norm < 1e-12 or not math.isfinite(norm):
            if i < 2:
                raise Impossible("Нет пригодных аудиоданных для одной из точек. Выберите другую песню.")
            invalid += vec is not None
            continue
        seen.update(song.identities)
        selected.append(song)
        if not math.isclose(norm, 1.0):
            for j, component in enumerate(vec):
                vec[j] = component / norm
        audio.append(vec)
    if invalid:
        notes.append(f"Некорректные аудиоданные: {invalid}. Эти треки пропущены.")
    if len(selected) < 3:
        raise Impossible("Нет других подходящих песен с аудиоанализом и известной длительностью в выборке библиотеки.")
    first, last = selected[:2]
    target = request.minutes * 60
    budget = target - first.seconds - last.seconds
    if not any(s.familiar for s in selected[2:]):
        notes.append("В выборке между точками нет признаков знакомства. Хаб не знает, слышали ли вы эти песни в других местах.")
    # Sparse pair cache: compare only the preceding songs retained by the beam.
    cache = {}

    def cosine(i: int, j: int) -> float:
        if i > j:
            i, j = j, i
        pair = (i, j)
        if pair not in cache:
            cache[pair] = max(-1., min(1., math.sumprod(audio[i], audio[j])))
        return cache[pair]

    both = cosine(0, 1)
    stops = [(i, selected[i], cosine(0, i), cosine(1, i)) for i in range(2, len(selected))]
    strength = .08 + 1.32 * request.smoothness / 100
    ratio = request.unfamiliar / 100
    tolerance = max(45., min(150., .06 * budget))
    beam = [Path()]
    best_score = math.inf
    best = ()
    # Follow the normalized chord at each song's time midpoint. Smoothness also
    # prices actual consecutive jumps, including the very last hop to the goal.
    span = budget + (first.seconds + last.seconds) / 2
    for count in range(1, min(MAX_STOPS, len(stops)) + 1):
        choices = []
        for rank, path in enumerate(beam):
            prev = path.indices[-1]
            previous_end = cosine(prev, 1)
            for i, song, start, end in stops:
                elapsed = path.elapsed + song.seconds
                if i in path.indices or elapsed > budget + 120:
                    continue
                t = min(1., (first.seconds / 2 + path.elapsed + song.seconds / 2) / span)
                scale = math.sqrt(max(0., 1 - 2 * t * (1 - t) * (1 - both)))
                guide = ((1 - t) * start + t * end) / scale if scale > 1e-8 else 0.
                backtrack = max(0., previous_end - end)
                repeat = song.track.artist == selected[prev].track.artist
                fit = path.fit + 1 - guide + backtrack + .15 * repeat + .5 * song.quiet
                jump = (1 - cosine(prev, i)) ** 2
                jumps = path.jumps + jump
                worst = max(path.worst, jump)
                new = path.new + (not song.familiar)
                deviation = abs(new / count - ratio)
                cost = fit / count + 2.4 * deviation
                final = (1 - end) ** 2
                score = cost + abs(elapsed - budget) / tolerance + strength * (
                    (jumps + final) / (count + 1) + max(worst, final))
                if score < best_score:
                    best_score = score
                    best = (*path.indices, i, 1)
                if elapsed < budget and count < MAX_STOPS:
                    partial = cost + strength * (jumps / count + worst)
                    # Keep only the best continuations. Rank and index give stable
                    # tie breaks, including identical embeddings and durations.
                    if len(choices) < BEAM or partial < -choices[0][0]:
                        entry = (-partial, -rank, -i, Path((*path.indices, i), elapsed, new, fit, jumps, worst))
                        if len(choices) < BEAM:
                            heappush(choices, entry)
                        else:
                            heapreplace(choices, entry)
        if not choices:
            break
        beam = [entry[-1] for entry in sorted(choices, reverse=True)]
    tracks = []
    for pos, idx in enumerate(best):
        song = selected[idx]
        tracks.append(Step(nd_song_id=song.nd_song_id, title=song.track.title, artist=song.track.artist,
                           album_title=song.track.album_title, duration_s=song.seconds, familiar=song.familiar,
                           cosine=cosine(best[pos - 1], idx) if pos else None))
    total = sum(s.duration_s for s in tracks)
    new = sum(not s.familiar for s in tracks[1:-1])
    count = len(tracks) - 2
    if total != target:
        notes.append(f"Целые треки: на {abs(total - target)} с {'дольше' if total > target else 'короче'} цели."
                     + (f" Лимит промежуточных песен: {MAX_STOPS}." if count == MAX_STOPS else ""))
    if round(100 * new / count) != request.unfamiliar:
        notes.append(f"Среди промежуточных песен без признаков знакомства: {new} из {count} вместо {request.unfamiliar}%. "
                     "Учитываются доступные записи и плавность переходов.")
    if any(step.cosine < 0 for step in tracks[1:]):
        notes.append("Есть контрастные переходы: сходство соседних песен ниже нуля.")
    return Preview(target_s=target, duration_s=total, unfamiliar_count=new, tracks=tracks, notes=notes)


async def compose(user_id: int, request: Request) -> Preview:
    if request.start == request.end:
        raise Impossible("Выберите разные песни для начала и конца.")
    if not embedder.configured():
        raise Impossible("Аудиоанализ не настроен на Хабе. Без него нельзя сравнить переходы.")
    notes = []
    songs = await library_pool(user_id, (request.start, request.end), notes)
    budget = request.minutes * 60 - songs[0].seconds - songs[1].seconds
    if budget <= 0:
        raise Impossible("Две выбранные песни уже занимают всё время. Увеличьте длительность маршрута.")
    if len(songs) < 3:
        raise Impossible("В выборке библиотеки нет других подходящих песен с известной длительностью.")
    # Unusable long recordings must not crowd shorter options out of the audio shortlist.
    songs = [song for i, song in enumerate(songs) if i < 2 or song.seconds <= budget + 120]
    if len(songs) < 3:
        raise Impossible("Для промежуточной песни не хватает времени. Увеличьте длительность маршрута.")
    vectors = await _audio(songs, notes)
    return await asyncio.to_thread(_bridge, songs, vectors, request, notes)
