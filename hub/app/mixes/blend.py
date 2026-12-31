"""A listener-defined sound: compare each candidate with each anchor in one audio space."""
from __future__ import annotations

import math
from itertools import batched
from typing import Self

from pydantic import BaseModel, ConfigDict, Field, model_validator

from app.mixes import dna, embedder, journey


class Example(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    nd_song_id: journey.SongId
    weight: int = Field(ge=-100, le=100)


class Request(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    examples: list[Example] = Field(min_length=1, max_length=12)
    exclude: list[journey.SongId] = Field(default_factory=list, max_length=journey.POOL)
    tuning: dna.Settings | None = None
    less_voice: bool = False

    @model_validator(mode="after")
    def validate_examples(self) -> Self:
        if not all(x.weight for x in self.examples) or not any(x.weight > 0 for x in self.examples):
            raise ValueError("At least one positive example and nonzero weights required")
        if len({x.nd_song_id for x in self.examples}) != len(self.examples):
            raise ValueError("Each song may occur only once")
        return self


def affinity(cosines: list[float], examples: list[Example]) -> float:
    # Penalize one-sided matches: a track close to just one seed is not their common sound.
    positive = [(value, e.weight) for value, e in zip(cosines, examples, strict=True) if e.weight > 0]
    total = sum(weight for _, weight in positive)
    mean = sum(v * w for v, w in positive) / total
    spread = math.sqrt(sum(w * (v - mean) ** 2 for v, w in positive) / total)
    # A weak negative stays weak even when it is the only negative. Dissimilarity is not a bonus.
    penalty = max((max(0, v) * -e.weight / 100 for v, e in zip(cosines, examples, strict=True) if e.weight < 0), default=0)
    return mean - .35 * spread - .65 * penalty


async def _measure(anchors: list[journey.Song], pool: list[journey.Song]) -> dict[str, list[float]]:
    keys = [s.key for s in pool]
    seeds = [s.key for s in anchors]
    async with embedder.EmbedderClient() as client:
        space = await client.profile_v2({seeds[0]: 1.}, [])
        vectors = (await client.vectors_v2(seeds, space)).vectors
        if any(k not in vectors or math.hypot(*vectors[k]) < 1e-12 for k in seeds):
            raise journey.Impossible("Не все примеры проанализированы. Дождитесь анализа или уберите эти записи.")
        # /v2/project returns exact full-dimensional cosines alongside its plotting coordinates.
        # The API accepts five centers at a time. Never mix two revisions or omit a negative.
        scores = {}
        for group in batched(seeds, 5):
            space.facets = [embedder.TasteFacet(id=k, members=[k], weight=1, center=vectors[k]) for k in group]
            result = await client.project_v2(keys, space)
            for key, values in result.facet_cos.items():
                if any(abs(v) > 1.000001 for v in values):
                    raise embedder.EmbedderDown("invalid cosine")
                scores.setdefault(key, []).extend(max(-1., min(1., v)) for v in values)
        return {key: row for key, row in scores.items() if len(row) == len(seeds)}


async def build(user_id: int, body: Request) -> dict:
    if not embedder.configured():
        raise journey.Impossible("На Хабе не настроен аудиоанализ. Для подбора нужны измерения звучания.")
    ids = tuple(x.nd_song_id for x in body.examples)
    notes = []
    songs = await journey.library_pool(user_id, ids, notes, own_uploads=True,
                                       negative=frozenset(x.nd_song_id for x in body.examples if x.weight < 0))
    omitted = set(body.exclude)
    seen = set().union(*(s.identities for s in songs if s.nd_song_id in omitted))
    pool = [s for s in songs[len(ids):] if s.identities.isdisjoint(seen)]
    scores = await _measure(songs[:len(ids)], pool) if pool else {}
    if missing := len(pool) - len(scores):
        notes.append(f"Без полного аудиоанализа: {missing}.")
    rank = {key: affinity(values, body.examples) for key, values in scores.items()}
    eligible = [s for s in pool if s.key in rank and rank[s.key] > 0]
    for song in eligible:
        if song.quiet:
            rank[song.key] *= .25
    eligible.sort(key=lambda song: -rank[song.key])
    candidates = eligible[:500]
    keys = [song.key for song in candidates]
    if keys and body.tuning and body.tuning.axes:
        for key, boost in (await dna.tuned_boosts(user_id, keys, body.tuning)).items():
            rank[key] += boost
    if keys and body.less_voice:
        audio, problem = await dna._audio(keys, ["voice"], timeout_s=6)
        if problem:
            raise dna.Unavailable(problem)
        voice = audio["voice"]
        candidates = [s for s in candidates if s.key in voice]
        for song in candidates:
            rank[song.key] -= .3 * math.tanh(10 * voice[song.key])
        notes.append("Меньше вокала — оценка модели, не гарантия инструментальной версии.")
    candidates.sort(key=lambda song: -rank[song.key])
    tracks = []
    for song in candidates:
        if not seen.isdisjoint(song.identities):
            continue
        seen.update(song.identities)
        tracks.append({"nd_song_id": song.nd_song_id, "artist": song.track.artist, "title": song.track.title,
                       "album_title": song.track.album_title, "duration_s": song.seconds,
                       "similarities": scores[song.key], "familiar": song.familiar})
        if len(tracks) == 25:
            break
    if not tracks:
        notes.append("Подходящих записей больше нет. Попробуйте изменить примеры или их вес.")
    return {"tracks": tracks[:24], "more": len(tracks) > 24 or len(eligible) > len(keys), "notes": notes,
            "examples": [{"nd_song_id": s.nd_song_id, "artist": s.track.artist, "title": s.track.title}
                         for s in songs[:len(ids)]]}
