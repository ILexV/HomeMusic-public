"""Listener-controlled sound preferences. Measuring a profile never changes ranking by itself."""
from __future__ import annotations

import asyncio
import heapq
import math
from itertools import batched, islice
from typing import Annotated, Literal, get_args

from pydantic import BaseModel, Field, StrictBool

from app.config import get_settings
from app.db import session_scope
from app.mixes import embedder, rhythm, smooth
from app.mixes.taste_math import calculate_profile
from app.mixes.taste_snapshot import load_snapshot
from app.models import ListenerOption, utcnow

Axis = Literal["bass", "vocals", "melody", "rhythm", "timbre", "mood", "tempo", "density"]
AXES = get_args(Axis)
_GATES = {"bass": "low_end", "vocals": "voice"}
_SAMPLE = 160
_MAX_BATCH = 500
_MAX_BOOST = 0.30
_MIN_SAMPLE = 3


class Unavailable(Exception):
    """A selected adjustment has no usable evidence. Surface this to the listener."""


class Adjustment(BaseModel, extra="forbid"):
    high: StrictBool
    strength: int = Field(strict=True, ge=0, le=100)


class Settings(BaseModel, extra="forbid"):
    axes: dict[Axis, Adjustment]


class Estimate(BaseModel):
    count: int
    value: float | None


class Report(BaseModel):
    total: int
    sampled: int
    embedded: int
    axes: dict[Axis, Estimate]
    bpm_count: int
    bpm_range: tuple[int, int] | None
    notes: list[str]


class _Contrasts(BaseModel):
    model: str = Field(min_length=1)
    contrasts: dict[str, dict[str, Annotated[float, Field(strict=True, ge=-2.001, le=2.001)]]]


async def settings(user_id: int) -> Settings:
    async with session_scope() as s:
        row = await s.get(ListenerOption, (user_id, "dna"))
        return Settings.model_validate(row.value) if row else Settings(axes={})


async def _audio(keys: list[str], axes: list[str], *, timeout_s: float) -> tuple[dict[str, dict[str, float]], str]:
    """One space, one batch. Never enqueue a download, send weights or look up song names."""
    if not axes or not keys:
        return {}, ""
    if not embedder.configured():
        return {}, "Аудиомодель не настроена. Доступен только измеренный темп."
    requested = [*axes, *(_GATES[a] for a in axes if a in _GATES)]
    wanted = [k for k in keys if 0 < len(k) <= 300]
    if not wanted:
        return {}, "Нет записей с подходящими аудиовекторами."
    try:
        async with asyncio.timeout(timeout_s), embedder.EmbedderClient() as client:
            reply = _Contrasts.model_validate(await client._post("/contrasts", {"axes": requested, "keys": wanted}))
        values = reply.contrasts
        candidates = set(wanted)
        if (reply.model.strip().lower() in {"", "fake"} or values.keys() != set(requested)
                or any(not scores.keys() <= candidates for scores in values.values())):
            raise embedder.EmbedderDown("unexpected musical contrast response")
    except (embedder.EmbedderDown, TimeoutError, ValueError):
        return {}, "Не удалось сравнить звучание. Проверьте доступность и версию сервиса аудиоанализа."
    if not any(values.values()):
        return {}, "Для выбранных записей ещё нет аудиовекторов."
    return values, ""


async def _tempos(user_id: int, keys: list[str], *, measure: bool) -> tuple[dict[str, float], str]:
    """Only an explicit profile request may start analysis, never a wave/mix request."""
    bpm = {}
    try:
        async with asyncio.timeout(7 if measure else 1.5):
            files = await smooth.sources(user_id, keys)
            for group in batched(files, 16):
                results = await asyncio.gather(*(rhythm.cached(files[k].path) for k in group))
                for k, result in zip(group, results, strict=True):
                    if result and 0 < result.bpm < math.inf:
                        bpm[k] = result.bpm
            if measure:
                # Best-supported local recordings first. Both silence and failed pulse detection are cached.
                for k in islice(files, 8):
                    if k not in bpm:
                        result = await rhythm.analyze(files[k].path)
                        if result and 0 < result.bpm < math.inf:
                            bpm[k] = result.bpm
    except TimeoutError:
        return bpm, "Замер темпа ограничен по времени. Повторите его, чтобы продолжить."
    return bpm, ""


def _signals(axes: list[str], audio: dict[str, dict[str, float]], bpm: dict[str, float]) -> dict[str, dict[str, float]]:
    # Smoothly compress cosine differences, not attributes or probabilities. Missing presence evidence is
    # not a vote for one pole. The BPM scale is centred at 120, with real pulse taking priority over text.
    signals = {}
    for axis in axes:
        gate = _GATES.get(axis)
        signals[axis] = {k: math.tanh(10 * score) for k, score in audio.get(axis, {}).items()
                         if not gate or audio[gate].get(k, 0) > 0}
    if "tempo" in signals:
        signals["tempo"].update((k, math.tanh((value - 120) / 40)) for k, value in bpm.items())
    return signals


def _estimate(values: dict[str, float], weights: dict[str, float]) -> Estimate:
    count = len(values)
    value = None
    if count >= _MIN_SAMPLE:
        value = sum(v * weights[k] for k, v in values.items()) / sum(weights[k] for k in values)
    return Estimate(count=count, value=value)


def _range(bpm: dict[str, float], weights: dict[str, float]) -> tuple[int, int] | None:
    """Weighted interquartile range of measured beats, never inferred from the tempo prompt."""
    if len(bpm) < _MIN_SAMPLE:
        return None
    total = sum(weights[k] for k in bpm)
    low = None
    running = 0.0
    for key in sorted(bpm, key=bpm.get):
        running += weights[key]
        if low is None and running >= total / 4:
            low = round(bpm[key])
        if running >= 3 * total / 4:
            return low, round(bpm[key])
    return None


async def _sample(user_id: int) -> tuple[int, dict[str, float]]:
    now = utcnow()
    async with session_scope() as s:
        snapshot = await load_snapshot(s, user_id, now=now)

    def strongest():
        weights = calculate_profile(snapshot, now=now, timezone=get_settings().timezone).positive_weights()
        keys = heapq.nsmallest(_SAMPLE, weights, key=lambda k: (-weights[k], k))
        return len(weights), {k: weights[k] for k in keys}

    # Release the full history before waiting for a model or decoder.
    return await asyncio.to_thread(strongest)


async def profile(user_id: int) -> Report:
    total, positive = await _sample(user_id)
    keys = list(positive)
    axes = list(AXES)
    notes = []
    if keys:
        (audio, problem), (bpm, limited) = await asyncio.gather(
            _audio(keys, axes, timeout_s=18), _tempos(user_id, keys, measure=True))
        notes.extend(n for n in (problem, limited) if n)
    else:
        audio, bpm = {}, {}
        notes.append("Пока нет треков с устойчивым интересом. Слушайте любимые песни и ставьте лайки.")
    signals = _signals(axes, audio, bpm)
    return Report(total=total, sampled=len(keys), embedded=len(set().union(*audio.values())),
                  axes={axis: _estimate(scores, positive) for axis, scores in signals.items()},
                  bpm_count=len(bpm), bpm_range=_range(bpm, positive), notes=notes)


async def boosts(user_id: int, refs: list[str]) -> dict[str, float]:
    """Signed ranking deltas for the strongest candidates first. Disabled by default, even after measurement."""
    if not refs:
        return {}
    return await tuned_boosts(user_id, refs, await settings(user_id))


async def tuned_boosts(user_id: int, refs: list[str], saved: Settings) -> dict[str, float]:
    """Apply only the supplied axes, without reading or writing the account's global DNA."""
    active = {axis: (choice.strength if choice.high else -choice.strength) / 100
              for axis, choice in saved.axes.items() if choice.strength}
    if not active:
        return {}
    unique = {}
    for ref in refs:
        unique[ref] = None
        if len(unique) == _MAX_BATCH:
            break
    keys = list(unique)
    bpm, limited = await _tempos(user_id, keys, measure=False) if "tempo" in active else ({}, "")
    requested = [a for a in active if a != "tempo" or len(bpm) < len(keys)]
    audio, problem = await _audio(keys, requested, timeout_s=5)
    if problem and (not bpm or requested != ["tempo"]):
        raise Unavailable(f"Музыкальная ДНК не учтена. {problem}")
    signals = _signals(list(active), audio, bpm)
    # Use the same denominator across the batch. A missing feature contributes zero, never extra weight
    # to the remaining axes. Weak adjustments must stay weak even when just one slider is enabled.
    scale = _MAX_BOOST / max(1.0, sum(map(abs, active.values())))
    scores = {}
    for axis, weight in active.items():
        for key, value in signals[axis].items():
            scores[key] = scores.get(key, 0.0) + scale * weight * value
    if not scores:
        raise Unavailable("Музыкальная ДНК не учтена. " + (limited or "Нет достаточных данных о выбранных признаках."))
    return scores
