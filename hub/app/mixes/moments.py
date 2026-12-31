"""Account-scoped, time-local recommendations from existing library recordings only."""
from __future__ import annotations

import asyncio
import time
from dataclasses import dataclass

from sqlalchemy import or_, select

from app import recording_feedback
from app.config import get_settings
from app.db import session_scope
from app.matching.normalize import artist_credits, fingerprint
from app.mixes import moment_audio as audio
from app.mixes import smooth
from app.mixes.resolve import library_track
from app.mixes.taste import artist_key
from app.models import Dislike, ListenerOption, PlayEvent, Track
from app.plays import behavior_enabled
from app.recommendation_policy import read_policy

_KEY = "moments"
_PAGE = 128
_NEW_FILES = 8
_MAX_SAVED = 32
_search = asyncio.Lock()
_edit = asyncio.Lock()


class MomentError(Exception):
    def __init__(self, status: int, message: str):
        self.status = status
        super().__init__(message)


@dataclass(frozen=True)
class Span:
    nd_song_id: str
    start_s: int
    end_s: int

    def matches(self, row: dict) -> bool:
        return (self.nd_song_id, self.start_s, self.end_s) == (row["nd_song_id"], row["start_s"], row["end_s"])


async def _read(s, user_id: int) -> list[dict]:
    option = await s.get(ListenerOption, (user_id, _KEY))
    return option.value["items"] if option else []


def _public(rows: list[dict]) -> list[dict]:
    return [{k: v for k, v in row.items() if k != "weights"} for row in rows]


async def saved(user_id: int) -> list[dict]:
    async with session_scope() as s:
        return _public(await _read(s, user_id))


async def update(user_id: int, span: Span, entry: dict | None = None) -> list[dict]:
    async with _edit, session_scope() as s:
        option = await s.get(ListenerOption, (user_id, _KEY))
        items = [r for r in option.value["items"] if not span.matches(r)] if option else []
        if entry:
            if len(items) >= _MAX_SAVED:
                raise MomentError(409, "Уже сохранено 32 фрагмента. Удалите один из них и повторите.")
            items.insert(0, entry)
        if not items:
            if option:
                await s.delete(option)
        elif option:
            option.value = {"items": items}
        else:
            s.add(ListenerOption(user_id=user_id, key=_KEY, value={"items": items}))
        return _public(items)


async def boosts(user_id: int, refs: list[str]) -> dict[str, float]:
    """One small account read; callers retain their ordinary dislike and policy filters."""
    if not refs:
        return {}
    async with session_scope() as s:
        rows = await _read(s, user_id)
    if not rows:
        return {}
    wanted = set(refs)
    result = {}
    for row in rows:
        for key, value in row["weights"].items():
            if key in wanted:
                result[key] = max(result.get(key, 0.), value)
    return result


def _aliases(t: Track) -> set[str]:
    keys = {f"nd:{t.nd_song_id}", f"fp:{t.fingerprint}"}
    if t.deezer_track_id:
        keys.add(f"dz:{t.deezer_track_id}")
    if t.isrc:
        keys.add(f"isrc:{t.isrc.upper()}")
    return keys


def _sources(tracks: list[Track]) -> dict[str, smooth.Source]:
    root = get_settings().library_dir.resolve()
    paths = {t.nd_song_id: root / t.path for t in tracks}
    # smooth also supports the temporary listening cache; this API never does.
    return {k: v for k, v in smooth._sources(paths).items() if v.path.is_relative_to(root)}


def _library(user_id: int):
    return select(Track).where(Track.nd_song_id != "", Track.title != "",
                               or_(Track.source.is_(None), Track.source != "upload", Track.added_by == user_id))


async def marks(user_id: int, song: str) -> dict:
    """No decode and no new history: read only the listener's measured returns and saved ranges."""
    async with session_scope() as s:
        seed = await s.scalar(_library(user_id).where(Track.nd_song_id == song).order_by(Track.id.desc()).limit(1))
        if not seed or not seed.duration_s or not 0 < seed.duration_s <= 86400:
            raise MomentError(404, "Запись не найдена в библиотеке Хаба.")
        duration = seed.duration_s
        saved = [r["start_s"] for r in await _read(s, user_id)
                 if r["nd_song_id"] == song and 0 <= r["start_s"] < r["end_s"] <= duration
                 and abs(r.get("duration_s", duration) - duration) <= 3]
        returns = []
        if await behavior_enabled(s, user_id):
            recent = select(PlayEvent.target_data).where(
                PlayEvent.user_id == user_id, PlayEvent.nd_song_id == song,
                PlayEvent.kind.in_(("skip", "finish")), PlayEvent.listened_ms >= 5000,
                PlayEvent.duration_s.between(duration - 3, duration + 3),
            ).order_by(PlayEvent.ts.desc(), PlayEvent.id.desc()).limit(128)
            for data in await s.scalars(recent):
                if not data or data.get("no_behavior"):
                    continue
                point = data.get("behavior", {}).get("rewind_s")
                if type(point) is int and 0 <= point < duration and point not in returns:
                    returns.append(point)
                    if len(returns) == 32:
                        break
    if saved or returns:
        ref = f"nd:{song}"
        if ref in await recording_feedback.preferences(user_id, [ref]):
            raise MomentError(409, "Для трека выбрана другая запись. Верните версию из библиотеки.")
    return {"duration_s": duration, "saved": saved, "returns": returns}


async def _pool(user_id: int, span: Span, exclude: list[str], before_id: int | None):
    from app.mixes.build import Cand

    library = _library(user_id)
    async with session_scope() as s:
        seed = await s.scalar(library.where(Track.nd_song_id == span.nd_song_id).order_by(Track.id.desc()).limit(1))
        if not seed:
            raise MomentError(404, "Нужна запись из библиотеки Хаба. Файл не найден.")
        if not seed.duration_s or span.end_s > seed.duration_s:
            raise MomentError(422, "Выделение выходит за границы записи Хаба. Сдвиньте конец фрагмента.")
        blocked = _aliases(seed)
        if exclude:
            blocked.update(f"nd:{key}" for key in exclude)
            for row in await s.scalars(library.where(Track.nd_song_id.in_(exclude))):
                blocked.update(_aliases(row))
        artists = set()
        disliked = set()
        for mark in await s.scalars(select(Dislike).where(Dislike.user_id == user_id)):
            if mark.artist_ref:
                if mark.artist:
                    artists.add(artist_key(mark.artist))
            else:
                if mark.ref:
                    disliked.add(mark.ref)
                if mark.nd_song_id:
                    disliked.add(f"nd:{mark.nd_song_id}")
                if mark.artist and mark.title:
                    blocked.add(f"fp:{fingerprint(mark.artist, mark.title)}")
        # Old marks may have only a catalog or only a library ID. Resolve the other
        # spelling and the normalized title before considering alternative editions.
        blocked.update(disliked)
        if disliked:
            ids = [key[3:] for key in disliked if key.startswith("nd:")]
            dz = [key[3:] for key in disliked if key.startswith("dz:")]
            for row in await s.scalars(library.where(or_(Track.nd_song_id.in_(ids), Track.deezer_track_id.in_(dz)))):
                blocked.update(_aliases(row))
        policy = await read_policy(s, user_id)
        query = library.where(Track.duration_s >= span.end_s - span.start_s)
        if before_id:
            query = query.where(Track.id < before_id)
        rows = list(await s.scalars(query.order_by(Track.id.desc()).limit(_PAGE + 1)))
    preferred = await recording_feedback.preferences(user_id, [f"nd:{t.nd_song_id}" for t in [seed, *rows]])
    if f"nd:{seed.nd_song_id}" in preferred:
        raise MomentError(409, "Для трека выбрана другая запись. Переключитесь на версию из библиотеки.")
    candidates = []
    for row in rows[:_PAGE]:
        keys = _aliases(row)
        if not blocked.isdisjoint(keys) or not keys.isdisjoint(preferred):
            continue
        if artists and any(artist_key(a) in artists for a in artist_credits(row.artist, row.title)):
            continue
        if policy.blocked(Cand(library_track(row), nd_song_id=row.nd_song_id)):
            continue
        candidates.append(row)
    return seed, candidates, rows[_PAGE - 1].id if len(rows) > _PAGE else None


def _track(t: Track, start: int, length: int) -> dict:
    return {"nd_song_id": t.nd_song_id, "ref": library_track(t).ref, "artist": t.artist, "title": t.title,
            "album_title": t.album or "", "duration_s": t.duration_s, "start_s": start, "end_s": start + length}


async def compare(user_id: int, span: Span, *, exclude: list[str], before_id: int | None, remember: bool) -> dict:
    if _search.locked():
        raise MomentError(429, "Хаб уже сравнивает фрагменты. Повторите через несколько секунд.")
    async with _search:
        seed, pool, cursor = await _pool(user_id, span, exclude, before_id)
        sources = await asyncio.to_thread(_sources, [*pool, seed])
        source = sources.get(seed.nd_song_id)
        if source is None:
            raise MomentError(404, "Файл этой записи недоступен в библиотеке Хаба.")
        length = span.end_s - span.start_s
        try:
            async with asyncio.timeout(6):
                query = await audio.analyze(source, (span.start_s, span.end_s))
        except TimeoutError as exc:
            raise MomentError(503, "Не удалось вовремя прочитать фрагмент. Повторите позже.") from exc
        if len(query) != length:
            raise MomentError(422, "Не удалось прочитать весь фрагмент. Проверьте запись и ffmpeg на Хабе.")
        if not any(row[0] for row in query):
            raise MomentError(422, "В выделенном фрагменте тишина. Выберите другой участок.")

        matches = []
        decoded = compared = unavailable = 0
        until = time.monotonic() + 8
        for item in pool:
            if time.monotonic() >= until:
                cursor = item.id + 1
                break
            target = sources.get(item.nd_song_id)
            if not target or target.stamp == source.stamp:
                unavailable += 1
                continue
            rows = await audio.cached(target)
            if rows is None:
                if decoded >= _NEW_FILES:
                    cursor = item.id + 1
                    break
                decoded += 1
                try:
                    async with asyncio.timeout(5):
                        rows = await audio.analyze(target)
                except TimeoutError:
                    rows = []
            if len(rows) < length:
                unavailable += 1
                continue
            compared += 1
            if len(rows) > item.duration_s:
                del rows[item.duration_s:]
            hit = await asyncio.to_thread(audio.closest, query, rows)
            if hit:
                matches.append((hit[1], hit[0], item))

        # Several files of the same song may have been measured. Keep the strongest window only.
        songs = []
        seen = set()
        weights = {}
        more_hits = False
        for score, at, item in sorted(matches, key=lambda m: -m[0]):
            keys = _aliases(item)
            if not seen.isdisjoint(keys):
                continue
            if len(songs) == 12:
                more_hits = True
                break
            seen.update(keys)
            row = _track(item, at, length)
            songs.append({**row, "similarity": round(score, 5)})
            if remember:
                weights[row["ref"]] = weights[f"nd:{item.nd_song_id}"] = 0.12 * score * score
        if remember:
            if not songs:
                raise MomentError(409, "Нет сопоставимых фрагментов для обучения. Предпочтение не сохранено.")
            await update(user_id, span, {**_track(seed, span.start_s, length), "weights": weights})
        return {"tracks": songs, "compared": compared, "unavailable": unavailable, "before_id": cursor,
                "more_hits": more_hits, "remembered": remember}
