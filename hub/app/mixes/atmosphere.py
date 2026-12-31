"""A short-lived tie breaker for Wave. No writes, cross-device history or changes to taste."""
from __future__ import annotations

import asyncio
from dataclasses import dataclass
from datetime import datetime, timedelta
from statistics import median

from sqlalchemy import or_, select, tuple_
from sqlalchemy.ext.asyncio import AsyncSession

from app.db import session_scope
from app.mixes import build, embedder
from app.mixes.taste_snapshot import PLAYBACK_KINDS, TasteEvent, playback_attempts
from app.models import ListenerOption, PlayEvent, Track, WaveItem, utcnow

KEY = "atmosphere"
GAP = timedelta(minutes=20)
WINDOW = timedelta(minutes=90)
DAYS = ("понедельник", "вторник", "среда", "четверг", "пятница", "суббота", "воскресенье")
DEVICES = {"desktop": ("компьютер", 230), "mobile": ("телефон", 185), "web": ("браузер", 210)}
_audio_slots = asyncio.Semaphore(2)


async def enabled_since(s: AsyncSession, user_id: int) -> datetime | None:
    option = await s.get(ListenerOption, (user_id, KEY))
    return option.updated_at if option and option.value.get("enabled") is True else None


@dataclass(frozen=True)
class Session:
    minutes: int
    recent: list[TasteEvent]


def _session(events: list[TasteEvent], now: datetime) -> Session:
    """Input is newest first. One attempt counts once, even with checkpoints and late errors."""
    end = now
    active = []
    for event in events:
        if end - event.ts > GAP:
            break
        active.append(event)
        end = event.ts
    seconds = 0.
    recent = []
    for attempt in playback_attempts(active, lambda e: e.nd_song_id or e.ref):
        if attempt.terminal and not attempt.outcome:
            continue
        heard = max((e.seconds or 0 for e in attempt.events), default=0)
        event = attempt.outcome or attempt.events[-1]
        seconds += min(heard, event.duration_s or 900)
        if attempt.outcome or heard >= 30:
            recent.append(event)
    return Session(min(90, int(seconds // 60)), recent[-5:])


async def _audio_keys(s: AsyncSession, user_id: int, recent: list[TasteEvent],
                      candidates: list[build.Cand]) -> tuple[list[str], list[str | None]]:
    """Never send arbitrary journal references to the audio model. Library songs must still be
    accessible; a streamed song must actually have been handed out in this listener's wave."""
    songs = {e.nd_song_id for e in recent if e.nd_song_id}
    best = sorted(candidates, key=lambda c: -c.score)[:80]
    songs.update(c.key[3:] for c in best if c.key.startswith("nd:"))
    library = set(await s.scalars(select(Track.nd_song_id).where(
        Track.nd_song_id.in_(songs), or_(Track.source.is_(None), Track.source != "upload", Track.added_by == user_id)
    ))) if songs else set()
    refs = {((e.context or "").removeprefix("wave:"), e.ref) for e in recent
            if not e.nd_song_id and (e.context or "").startswith("wave:") and e.ref}
    streams = set((await s.execute(select(WaveItem.session_id, WaveItem.ref).where(
        WaveItem.user_id == user_id, WaveItem.nd_song_id.is_(None),
        tuple_(WaveItem.session_id, WaveItem.ref).in_(refs)))).all()) if refs else set()
    anchors = [embedder.song_key(e.nd_song_id) if e.nd_song_id in library else
               e.ref if not e.nd_song_id and ((e.context or "").removeprefix("wave:"), e.ref) in streams
               else None for e in recent]
    keys = dict.fromkeys(c.key for c in best if not c.key.startswith("nd:") or c.key[3:] in library)
    if keys:
        keys.update(dict.fromkeys(k for k in anchors if k))
    return list(keys), anchors


async def _measure(keys: list[str], mood: bool) -> dict[str, dict[str, float]]:
    from app.mixes.wave import audio_contrasts

    if _audio_slots.locked():
        return {}
    async with _audio_slots:
        try:
            # Optional: don't hold up a normal wave for a cold model. No decoding or new embeddings.
            async with asyncio.timeout(1.5):
                _, scores = await audio_contrasts(keys, ["energy", "mood"] if mood else ["energy"])
                return scores
        except (TimeoutError, embedder.EmbedderDown, TypeError, ValueError, KeyError):
            return {}


@dataclass(frozen=True)
class Adjustment:
    bonus: dict[str, float]
    reasons: dict[str, str]
    summary: str


def _target(values: list[float]) -> float | None:
    """Smooth the latest observations and continue a change by at most half a step."""
    if not values:
        return None
    center = sum((i + 1) * v for i, v in enumerate(values)) / (len(values) * (len(values) + 1) / 2)
    return center + (values[-1] - values[0]) * .5


def _rank(candidates: list[build.Cand], local: datetime, device: str, session: Session,
          anchors: list[str | None], scores: dict[str, dict[str, float]]) -> Adjustment:
    label, length = DEVICES[device.partition("-")[0]]
    weekend = local.weekday() >= 5
    # Small priors, not claims about the listener. Recent sustained listens outweigh the clock.
    if 6 <= local.hour < 11:
        period, energy, delta = "утро", .035, -15
    elif 11 <= local.hour < 18:
        period, energy, delta = "день", .015, 0
    elif 18 <= local.hour < 23:
        period, energy, delta = "вечер", -.035, 15
    else:
        period, energy, delta = "ночь", -.055, 25
    recent = session.recent
    skips = sum(e.early_skip for e in recent)
    switch = skips / max(1, len(recent))
    sustained = [e.duration_s for e in recent if not e.early_skip and e.duration_s and (e.seconds or 0) >= 30]
    length += delta + (20 if weekend else 0) + min(30, session.minutes)
    if sustained:
        length = .45 * length + .55 * min(480, median(sustained))
    length = max(100, round(length - 75 * switch))
    energy -= .015 * min(1., session.minutes / 35)
    levels, moods = scores.get("energy", {}), scores.get("mood", {})
    heard = [key for key, e in zip(anchors, recent, strict=True) if key and not e.early_skip and (e.seconds or 0) >= 30]
    past = _target([levels[key] for key in heard if key in levels])
    if past is not None:
        energy = .25 * energy + .75 * past
    mood_path = [moods[key] for key in heard if key in moods]
    mood = _target(mood_path)
    rejected = [levels[k] for k, e in zip(anchors, recent, strict=True) if k in levels and e.early_skip]
    if rejected:
        energy -= switch * max(-.04, min(.04, median(rejected)))

    details = [f"{DAYS[local.weekday()]}, {period} · {label} · прослушано {session.minutes} мин",
               f"быстрых пропусков: {skips} из {len(recent)}" if recent else "начало сеанса",
               f"ориентир по длине {length // 60}:{length % 60:02}"]
    measured = any(c.key in levels for c in candidates)
    if measured:
        details.append("спокойнее" if energy < -.01 else "энергичнее" if energy > .01 else "умеренная энергия")
    else:
        details.append("нет оценки энергии")
    mood_note = ""
    if mood is not None and any(c.key in moods for c in candidates):
        shift = mood_path[-1] - mood_path[0]
        mood_note = ("звучание стало светлее" if shift > .01 else "звучание стало мрачнее" if shift < -.01
                     else "сохраняем настроение последних песен" if len(mood_path) > 1
                     else "близко к настроению недавней песни")
        details.append(mood_note)
    bonus, reasons = {}, {}
    for candidate in candidates:
        ref, key, duration = candidate.track.ref, candidate.key, candidate.track.duration_s
        # Smaller than the queue stability bonus, even if *all* signals agree. No data = no boost.
        fit = .10 * max(0., 1 - abs(duration - length) / 100) if duration else 0.
        why = [f"длительность близка к {length // 60}:{length % 60:02}"] if fit > .05 else []
        if key in levels:
            match = max(0., 1 - abs(levels[key] - energy) / .08)
            fit += .10 * match
            if match > .6:
                why.append("близкая энергия последних песен" if past is not None else f"подходит по энергии ({period})")
        if key in moods and mood is not None:
            match = max(0., 1 - abs(moods[key] - mood) / .07)
            fit += .08 * match
            if match > .6:
                why.append(mood_note)
        if fit:
            bonus[ref] = fit
        if why:
            reasons[ref] = "Контекст волны: " + "; ".join(why)
    return Adjustment(bonus, reasons, "Контекст: " + "; ".join(details) + ".")


async def adjust(user_id: int, device: str, candidates: list[build.Cand]) -> Adjustment | None:
    if not candidates:
        return None
    now = utcnow()
    async with session_scope() as s:
        since = await enabled_since(s, user_id)
        if not since:
            return None
        rows = await s.execute(select(*(getattr(PlayEvent, k) for k in TasteEvent.__dataclass_fields__)).where(
            PlayEvent.user_id == user_id, PlayEvent.device_id == device, PlayEvent.target_type == "track",
            PlayEvent.ts.between(max(since, now - WINDOW), now), PlayEvent.received_at <= now,
            PlayEvent.kind.in_(PLAYBACK_KINDS), PlayEvent.client.not_in(("import", "qa")),
            ~PlayEvent.client.endswith("-debug")).order_by(PlayEvent.ts.desc(), PlayEvent.id.desc()).limit(400))
        session = _session([TasteEvent.from_row(row) for row in rows
                            if (row.target_data or {}).get("provenance") != "import"], now)
        if embedder.configured() and not _audio_slots.locked():
            keys, anchors = await _audio_keys(s, user_id, session.recent, candidates)
        else:
            keys, anchors = [], [None] * len(session.recent)
    scores = {}
    if keys:
        mood = any(key and not e.early_skip and (e.seconds or 0) >= 30
                   for key, e in zip(anchors, session.recent, strict=True))
        scores = await _measure(keys, mood)
        async with session_scope() as s:
            if await enabled_since(s, user_id) != since:
                return None
    return _rank(candidates, build.local_now(now), device, session, anchors, scores)
