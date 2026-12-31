"""Distinct, supported sounds in a listener's library. Never change the global taste profile."""
from __future__ import annotations

import asyncio
import hashlib
import heapq
import math
import re
from collections import defaultdict
from dataclasses import dataclass

from pydantic import BaseModel
from sqlalchemy import delete, select, update
from sqlalchemy.dialects.sqlite import insert

from app.config import get_settings
from app.db import session_scope
from app.matching.normalize import artist_credits
from app.mixes import dna, embedder
from app.mixes.journey import Song
from app.mixes.resolve import library_track
from app.mixes.taste import artist_key
from app.mixes.taste_math import V2Profile, calculate_profile
from app.mixes.taste_snapshot import load_snapshot
from app.models import ListenerOption, Track, utcnow
from app.recommendation_policy import Policy, read_policy
from app.recording_models import RecordingPreference

# /v2/profile starts testing a second spherical cluster at 15 distinct vectors.
MIN_SAMPLE = 15
SAMPLE = 160
POOL = 2000
MIN_COS = .18
MIN_MARGIN = .05
STALE = "Направления изменились. Обновите их и выберите нужное заново."


class Unavailable(Exception):
    def __init__(self, status: int, message: str):
        super().__init__(message)
        self.status = status


class TrackView(BaseModel):
    nd_song_id: str
    title: str
    artist: str
    album_title: str | None
    duration_s: int
    cosine: float
    liked: bool


class World(BaseModel):
    id: str
    name: str
    sources: list[TrackView]
    recommendations: list[TrackView]
    measured: dict[dna.Axis, dna.Estimate]
    settings: dna.Settings
    note: str


class Report(BaseModel):
    sampled: int
    embedded: int
    worlds: list[World]
    note: str


class _Saved(BaseModel):
    anchors: set[str]
    settings: dna.Settings


@dataclass(slots=True)
class _Group:
    id: str
    index: int
    keys: list[str]
    anchors: set[str]


def _eligible(rows, profile: V2Profile, seeds: dict[str, float], policy: Policy, preferred: set[str]):
    # Discard aliases of rejected recordings before deduplicating. Never substitute
    # a different library cut for a selected recording, even for a source song.
    negatives = profile.negative_keys()
    rejected = {t.fp for t in profile.tracks.values() if t.key in negatives and t.fp}
    songs = []
    for row in rows:
        if not re.fullmatch(r"[^/\\:\s\x00]{1,64}", row.nd_song_id):
            continue
        track = library_track(row)
        key = embedder.song_key(row.nd_song_id)
        ids = {key, track.ref}
        if row.fingerprint and row.fingerprint != "|":
            ids.add(row.fingerprint)
        if row.isrc:
            ids.add(f"isrc:{row.isrc.upper()}")
        known = profile.find(ref=track.ref, nd_song_id=row.nd_song_id, fp=row.fingerprint)
        song = Song(track, row.nd_song_id, row.duration_s, ids, bool(known and known.familiar))
        if (policy.blocked(song) or not ids.isdisjoint(preferred) or not ids.isdisjoint(profile.disliked_ids)
                or (known and known.key in negatives)
                or profile.disliked(ref=track.ref, nd_song_id=row.nd_song_id, artist=track.artist,
                                    artist_ref=track.artist_ref)
                or (profile.disliked_artists and any(artist_key(name) in profile.disliked_artists
                                                      for name in artist_credits(track.artist, track.title)))):
            rejected.update(ids)
            continue
        # Other history is neither a seed nor a source of recommendations.
        if key not in seeds and known:
            continue
        song.quiet = policy.multiplier(song) < 1
        songs.append(song)
    by_key = {}
    for song in songs:
        if rejected.isdisjoint(song.identities):
            by_key[song.key] = song
            rejected.update(song.identities)
    return by_key


async def _library(user_id: int):
    now = utcnow()
    async with session_scope() as s:
        snapshot = await load_snapshot(s, user_id, now=now)
        policy = await read_policy(s, user_id)
        preferred = set(await s.scalars(select(RecordingPreference.ref).where(RecordingPreference.user_id == user_id)))
        stored = await s.get(ListenerOption, (user_id, "worlds"))

    def strongest():
        profile = calculate_profile(snapshot, now=now, timezone=get_settings().timezone)
        weights = profile.positive_weights()
        keys = heapq.nsmallest(SAMPLE, (k for k in weights if k.startswith("nd:") and
                                        (profile.tracks[k].liked or profile.tracks[k].heard30)),
                               key=lambda k: (-weights[k], k))
        return profile, {key: weights[key] for key in keys}

    profile, seeds = await asyncio.to_thread(strongest)
    if len(seeds) < MIN_SAMPLE:
        raise Unavailable(422, "Нужно хотя бы 15 разных песен из библиотеки с лайками или устойчивым интересом.")
    # Prefer exact source recordings, then a stable cross-section of the library.
    query = select(Track.nd_song_id, Track.deezer_track_id, Track.artist, Track.title, Track.album,
                   Track.duration_s, Track.fingerprint, Track.isrc, Track.explicit).where(
        Track.nd_song_id != "", Track.title != "", Track.duration_s > 0).order_by(
            Track.nd_song_id.in_([k[3:] for k in seeds]).desc(), (Track.id * 2654435761) % 4294967296, Track.id)
    async with session_scope() as s:
        rows = (await s.execute(query.limit(POOL))).all()
    songs = await asyncio.to_thread(_eligible, rows, profile, seeds, policy, preferred)
    weights = {k: w for k, w in seeds.items() if k in songs}
    if len(weights) < MIN_SAMPLE:
        raise Unavailable(422, "После исключения повторов и недоступных записей осталось меньше 15 песен.")
    return songs, weights, {k for k in weights if profile.tracks[k].liked}, stored


def _validate(space: embedder.GeometryProfile, weights: dict[str, float]) -> int:
    members = [key for facet in space.facets for key in facet.members]
    keys = members + space.missing
    if (space.model.strip().lower() in {"", "fake"} or space.negatives or len(keys) != len(weights)
            or set(keys) != weights.keys() or len(space.facets) > 5
            or len({f.id for f in space.facets}) != len(space.facets)
            or any(not f.members or not math.isclose(math.hypot(*f.center), 1, abs_tol=1e-5) for f in space.facets)):
        raise embedder.EmbedderDown("Invalid audio profile")
    if len(members) < MIN_SAMPLE:
        raise Unavailable(422, f"Аудиоанализ есть только для {len(members)} из {len(weights)} песен. Нужно хотя бы 15.")
    if len(space.facets) < 2:
        raise Unavailable(422, "Пока слышно только одно направление. Отмечайте и слушайте разную музыку.")
    return len(members)


def _distinct(scores: list[float], index: int) -> bool:
    return scores[index] >= MIN_COS and scores[index] - max(v for i, v in enumerate(scores) if i != index) >= MIN_MARGIN


def _groups(user_id: int, space: embedder.GeometryProfile, weights: dict[str, float], cosines: dict[str, list[float]]):
    if (any(k not in cosines for f in space.facets for k in f.members)
            or any(abs(c) > 1.000001 for scores in cosines.values() for c in scores)):
        raise embedder.EmbedderDown("Invalid audio comparison")
    groups = []
    for i, facet in enumerate(space.facets):
        # The norm of the weighted sum equals its projection on the unit center.
        # Remove each song's own vote: otherwise even unrelated vectors look
        # close to the center of a small group that includes them.
        norm = sum(weights[k] * cosines[k][i] for k in facet.members)
        core = []
        for key in facet.members:
            scores = cosines[key]
            if not _distinct(scores, i):
                continue
            w = weights[key]
            other_norm = math.sqrt(max(0, norm * norm + w * w - 2 * norm * w * scores[i]))
            if other_norm > 1e-8 and (norm * scores[i] - w) / other_norm >= .10:
                core.append(key)
        if len(core) < 3 or len(core) * 2 < len(facet.members):
            continue
        core.sort(key=lambda k: (-cosines[k][i], -weights[k], k))
        # Snapshot id guards edits. Only opaque membership fingerprints, not a
        # second listening journal, are retained when the listener saves a bias.
        anchors = {hashlib.sha256(f"{user_id}:{key}".encode()).hexdigest()[:20] for key in core}
        identity = hashlib.sha256("".join(sorted(anchors)).encode()).hexdigest()[:20]
        groups.append(_Group(identity, i, core, anchors))
    if len(groups) < 2:
        raise Unavailable(422, "Недостаточно чётких различий. Нужно хотя бы два направления с тремя близкими песнями.")
    return groups


def _matches(saved: _Saved, group: _Group) -> bool:
    # A strict majority in both directions cannot be shared by two current
    # groups. A split, merge or small accidental overlap must not transfer edits.
    return len(saved.anchors & group.anchors) * 2 > max(len(saved.anchors), len(group.anchors))


async def _save(user_id: int, stored: ListenerOption | None, saved: list[_Saved]):
    value = {"profiles": [item.model_dump(mode="json") for item in saved[:10]]}
    async with session_scope() as s:
        if stored is None:
            if not saved:
                return
            statement = insert(ListenerOption).values(user_id=user_id, key="worlds", value=value).on_conflict_do_nothing()
        else:
            statement = (update(ListenerOption).values(value=value, updated_at=utcnow()) if saved
                         else delete(ListenerOption)).where(ListenerOption.user_id == user_id,
                                                            ListenerOption.key == "worlds",
                                                            ListenerOption.updated_at == stored.updated_at)
        if not (await s.execute(statement)).rowcount:
            raise Unavailable(409, "Настройки уже изменены на другом устройстве. Обновите направления.")


async def report(user_id: int, change: tuple[str, dna.Settings] | None = None) -> Report:
    songs, weights, liked, stored = await _library(user_id)
    if not embedder.configured():
        raise Unavailable(503, "Для направлений нужен настроенный сервис аудиоанализа.")
    async with asyncio.timeout(12), embedder.EmbedderClient() as client:
        space = await client.profile_v2(weights, [])
        embedded = _validate(space, weights)
        # One center at a time: unscaled cosine, no popularity weighting or
        # expensive PCA just to obtain the high-dimensional similarities.
        keys = list(songs)
        cosines = defaultdict(list)
        for facet in space.facets:
            scores = await client.similarity_v2(keys, space.model_copy(update={"facets": [facet]}))
            for result in scores.results:
                cosines[result.key].append(result.pos)
        if any(len(row) != len(space.facets) for row in cosines.values()) or not cosines.keys().isdisjoint(space.missing):
            raise embedder.EmbedderDown("Inconsistent audio coverage")
    groups = _groups(user_id, space, weights, cosines)
    saved = [_Saved.model_validate(item) for item in stored.value["profiles"]] if stored else []
    if change:
        target = next((g for g in groups if g.id == change[0]), None)
        if not target:
            raise Unavailable(409, STALE)
        saved = [p for p in saved if not _matches(p, target)]
        if any(a.strength for a in change[1].axes.values()):
            saved.insert(0, _Saved(anchors=target.anchors, settings=change[1]))
            # Keep current directions before older settings if the history has
            # changed enough to exhaust the bounded number of saved profiles.
            saved.sort(key=lambda p: not any(_matches(p, group) for group in groups))

    sources = [k for g in groups for k in g.keys]
    axes = list(dna.AXES)
    (audio, problem), (bpm, limited) = await asyncio.gather(
        dna._audio(sources, axes, timeout_s=6), dna._tempos(user_id, sources, measure=False))
    signals = dna._signals(axes, audio, bpm)

    async def describe(group: _Group) -> World:
        def view(key: str) -> TrackView:
            song = songs[key]
            return TrackView(nd_song_id=song.nd_song_id, title=song.track.title, artist=song.track.artist,
                             album_title=song.track.album_title, duration_s=song.seconds, liked=key in liked,
                             cosine=min(1, cosines[key][group.index]))

        settings = next((p.settings for p in saved if _matches(p, group)), dna.Settings(axes={}))
        measured = {axis: dna._estimate({k: values[k] for k in group.keys if k in values}, weights)
                    for axis, values in signals.items()}
        # Assign by sound before applying any adjustment. Neither the listener's
        # other history nor a strong slider can pull a song across this boundary.
        candidates = heapq.nsmallest(64, (k for k, scores in cosines.items()
                                          if k not in weights and _distinct(scores, group.index)),
                                     key=lambda k: (-cosines[k][group.index], k))
        note = ""
        boosts = {}
        if candidates and settings.axes:
            try:
                boosts = await dna.tuned_boosts(user_id, candidates, settings)
            except dna.Unavailable as exc:
                note = str(exc)
                candidates = []
        candidates.sort(key=lambda k: (-(cosines[k][group.index] + boosts.get(k, 0)) *
                                        (.25 if songs[k].quiet else 1), k))
        source_tracks = [view(k) for k in group.keys]
        closest = source_tracks[0]
        name = f"{closest.artist} — {closest.title}" if closest.artist else closest.title
        return World(id=group.id, name=name, sources=source_tracks, recommendations=[view(k) for k in candidates[:12]],
                     measured=measured, settings=settings, note=note)

    worlds = await asyncio.gather(*(describe(g) for g in groups))
    result = Report(sampled=len(weights), embedded=embedded, worlds=worlds, note=problem or limited)
    if change:
        await _save(user_id, stored, saved)
    return result
