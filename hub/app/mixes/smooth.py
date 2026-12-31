"""Order playback occurrences, never the underlying playlist or the published daily mix."""
from __future__ import annotations

import asyncio
import itertools
import math
import stat
import time
from dataclasses import dataclass, field
from pathlib import Path
from secrets import token_urlsafe

from sqlalchemy import select

from app import listen, recording_feedback
from app.config import get_settings
from app.db import session_scope
from app.mixes import embedder, rhythm
from app.models import Track

SLICE_S = 1.5


@dataclass(frozen=True, slots=True)
class Features:
    bpm: float
    camelot: str
    energy: float


def distance(a: Features, b: Features) -> float:
    # Equal or half/double time, adjacent wheel numbers and relative major/minor are close transitions.
    octaves = abs(math.log2(a.bpm / b.bpm))
    tempo = min(octaves, abs(octaves - 1) + 0.04)
    steps = abs(int(a.camelot[:-1]) - int(b.camelot[:-1]))
    wheel = min(steps, 12 - steps)
    cross = a.camelot[-1] != b.camelot[-1]
    harmonic = (0.10 if cross else 0.0) if not wheel else (0.12 if wheel == 1 and not cross else 0.45 + wheel / 10)
    return 3 * tempo + harmonic + abs(a.energy - b.energy)


def _arc(indices: list[int], songs: dict[int, Features], anchor: int | None) -> list[int]:
    """Each pair of energy neighbours contributes one song to each side of the peak."""
    ranked = sorted(indices, key=lambda i: songs[i].energy)
    left: list[int] = []
    right: list[int] = []
    for k in range(0, len(ranked) - 1, 2):
        a, b = ranked[k], ranked[k + 1]
        prev = left[-1] if left else anchor
        following = right[-1] if right else None

        def cost(x: int, y: int, prev=prev, following=following) -> float:
            return ((distance(songs[prev], songs[x]) if prev is not None else 0)
                    + (distance(songs[y], songs[following]) if following is not None else 0))

        if cost(b, a) < cost(a, b):
            a, b = b, a
        left.append(a)
        right.append(b)
    if len(ranked) % 2:
        left.append(ranked[-1])
    return left + right[::-1]


def order(count: int, songs: dict[int, Features], *, daily: bool, keep_first: bool,
          mode: str = "smooth", mood: dict[int, float] | None = None) -> list[int]:
    result = list(range(count))
    slots = [i for i in range(int(keep_first), count) if i in songs]
    if len(slots) < 2:
        return result
    anchor = 0 if keep_first and 0 in songs else None
    if mode == "rising":
        chosen = sorted(slots, key=lambda i: (songs[i].energy, songs[i].bpm))
    elif daily and mode == "smooth":
        chosen = _arc(slots, songs, anchor)
    else:
        # Bound the search window on large playlists. Stable ties preserve the listener's order.
        pending = iter(slots)
        chosen = [] if anchor is not None else [next(pending)]
        prev = anchor if anchor is not None else chosen[0]
        window = list(itertools.islice(pending, 96))
        while window:
            current = songs[prev]

            def transition(i: int, current=current, prev=prev) -> float:
                candidate = songs[i]
                cost = distance(current, candidate)
                if mode == "musical":
                    # The text/audio model estimates valence; without a matched pair,
                    # use continuity of major/minor colour and dynamics, never title tags.
                    if mood and prev in mood and i in mood:
                        cost += min(0.8, 3 * abs(mood[prev] - mood[i]))
                    elif current.camelot[-1] != candidate.camelot[-1]:
                        cost += 0.18
                return cost

            prev = min(window, key=transition)
            window.remove(prev)
            chosen.append(prev)
            if (following := next(pending, None)) is not None:
                window.append(following)
    for position, i in zip(slots, chosen, strict=True):
        result[position] = i
    return result


@dataclass(frozen=True, slots=True)
class Source:
    path: Path
    stamp: tuple[int, ...]


def _sources(paths: dict[str, Path]) -> dict[str, Source]:
    settings = get_settings()
    root = settings.library_dir.resolve()
    copies = (settings.staging_dir / listen.LOCAL_DIR).resolve()
    found = {}
    for ref, path in paths.items():
        try:
            path = path.resolve(strict=True)
            if not (path.is_relative_to(root) or path.is_relative_to(copies)):
                continue
            st = path.stat()
            if not stat.S_ISREG(st.st_mode):
                continue
        except (ValueError, RuntimeError, OSError):
            continue
        found[ref] = Source(path, (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns))
    return found


async def sources(user_id: int, refs: list[str | None]) -> dict[str, Source]:
    unique = list(dict.fromkeys(r for r in refs if r))
    preferred = await recording_feedback.preferences(user_id, unique)
    ids = [r[3:] for r in unique if r.startswith('nd:') and r not in preferred]
    library = {}
    if ids:
        async with session_scope() as s:
            rows = await s.execute(select(Track.nd_song_id, Track.path).where(Track.nd_song_id.in_(ids)))
            library = {f'nd:{song}': path for song, path in rows}
    root = get_settings().library_dir
    paths = {}
    for ref in unique:
        if ref in library:
            paths[ref] = root / library[ref]
        elif (path := listen.analysis_source(user_id, ref, preferred.get(ref))) is not None:
            paths[ref] = path
    return await asyncio.to_thread(_sources, paths)


async def _moods(keys: list[str]) -> dict[str, float]:
    if len(keys) < 2 or not embedder.configured():
        return {}
    from app.mixes.wave import audio_contrasts

    # /text returns at most 500 results. Never compare contrasts from different models.
    model = None
    mood: dict[str, float] = {}
    try:
        async with asyncio.timeout(8):
            for start in range(0, len(keys), 500):
                current, axes = await audio_contrasts(keys[start:start + 500], ["mood"])
                if model and current != model:
                    return {}
                model = current
                mood.update(axes["mood"])
    except (TimeoutError, embedder.EmbedderDown):
        return {}
    return mood


@dataclass
class Plan:
    refs: list[str | None]
    daily: bool
    keep_first: bool
    files: dict[str, Source] = field(default_factory=dict)
    ticket: str = field(default_factory=lambda: token_urlsafe(18))
    until: float = 0
    processed: int = 0
    measured: dict[Source, Features | None] = field(default_factory=dict)
    busy: bool = False
    mode: str = "smooth"

    async def advance(self) -> None:
        # Polling drives the work. Closing the panel leaves at most this slice, not a library scan.
        deadline = time.monotonic() + SLICE_S
        while self.processed < len(self.refs):
            ref = self.refs[self.processed]
            source = self.files.get(ref) if ref else None
            if source is not None and source not in self.measured:
                data = await rhythm.analyze(source.path)
                self.measured[source] = Features(data.bpm, data.camelot, data.energy) if data else None
            self.processed += 1
            if time.monotonic() >= deadline:
                break

    async def finish(self, user_id: int) -> dict:
        mood = {}
        if self.mode == "musical":
            # Only known library versions have a verified correspondence to an nd: vector.
            root = get_settings().library_dir.resolve()
            keys = [ref for ref, source in self.files.items() if ref.startswith("nd:")
                    and source.path.is_relative_to(root) and self.measured.get(source)]
            mood = await _moods(keys)
        # The user may have changed versions or an importer may have replaced a file between slices.
        current = await sources(user_id, self.refs)
        songs = {}
        for i, ref in enumerate(self.refs):
            if ref and (source := current.get(ref)) and (data := self.measured.get(source)):
                songs[i] = data
        valence = {i: mood[ref] for i, ref in enumerate(self.refs) if ref and ref in mood and i in songs} if mood else {}
        permutation = await asyncio.to_thread(order, len(self.refs), songs, daily=self.daily, keep_first=self.keep_first,
                                              mode=self.mode, mood=valence)
        result = {'order': permutation, 'features': [songs.get(i) for i in range(len(self.refs))]}
        if self.mode != "smooth":
            result["mode"] = self.mode
        if self.mode == "musical":
            result["mood_count"] = len(valence)
        return result
