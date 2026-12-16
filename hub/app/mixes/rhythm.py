"""Local analysis of one verified recording. No network, metadata or song-id lookup."""

from __future__ import annotations

import asyncio
import logging
import math
import os
import stat
import tempfile
from contextlib import suppress
from dataclasses import dataclass
from functools import cache
from hashlib import sha256
from itertools import islice
from pathlib import Path
from threading import Event
from typing import BinaryIO

from pydantic import BaseModel, ValidationError

from app.config import get_settings
from app.library.probe import ffmpeg_bin

log = logging.getLogger(__name__)
_RATE = 4096  # mono samples/s; retains bass through B5 and its first harmonic
_FPS = 64  # onset frames/s
_MAX_SECONDS = 1800  # reject longer recordings rather than analysing a prefix
_MAX_BYTES = _MAX_SECONDS * _RATE * 2


@dataclass(frozen=True, slots=True)
class Rhythm:
    bpm: float
    camelot: str
    beats: tuple[float, ...]
    energy: float


# Krumhansl-Kessler major and minor key profiles, starting at the tonic.
_PROFILES = (
    ("B", 8, (6.35, 2.23, 3.48, 2.33, 4.38, 4.09, 2.52, 5.19, 2.39, 3.66, 2.29, 2.88)),
    ("A", 5, (6.33, 2.68, 3.52, 5.38, 2.60, 3.53, 2.54, 4.75, 3.98, 2.69, 3.34, 3.17)),
)


@cache
def _filters() -> list[list[tuple[list[float], list[float]]]]:
    """Windowed Fourier projections for the twelve notes of each octave C2..B5.

    Halving the window each octave keeps the resolution in semitones constant.
    Build the kernels once; the hot loop is float dot products in C.
    """
    filters = []
    for octave in range(4):
        size = (_RATE // 2) >> octave
        window = [(1 - math.cos(math.tau * i / size)) / size for i in range(size)]
        bank = []
        for note in range(12):
            # C2 is 33 semitones below A4 (440 Hz).
            step = math.tau * 440 * 2 ** (octave + (note - 33) / 12) / _RATE
            bank.append(([w * math.cos(i * step) for i, w in enumerate(window)],
                         [w * math.sin(i * step) for i, w in enumerate(window)]))
        filters.append(bank)
    return filters


def _key(samples: memoryview, stop: Event) -> str | None:
    chroma = [0.] * 12
    # Sample throughout the recording, out of step with common beat periods.
    for start in range(0, len(samples) - _RATE // 2 + 1, 2399):
        if stop.is_set():
            return None
        for bank in _filters():
            size = len(bank[0][0])
            frame = list(map(float, samples[start:start + size]))
            for note, (real, imag) in enumerate(bank):
                chroma[note] += math.hypot(math.sumprod(frame, real), math.sumprod(frame, imag))

    # One isolated pitch or an almost flat spectrum isn't evidence of a key.
    peak = max(chroma)
    mean = sum(chroma) / 12
    if peak <= 1.2 * mean or sorted(chroma)[-2] < 0.15 * peak:
        return None
    centered = [x - mean for x in chroma]
    norm = math.hypot(*centered)
    scores = []
    for mode, c_number, profile in _PROFILES:
        avg = sum(profile) / 12
        weights = [p - avg for p in profile]
        scale = norm * math.hypot(*weights)
        for tonic in range(12):
            score = math.sumprod(centered[tonic:] + centered[:tonic], weights) / scale
            number = (c_number - 1 + 7 * tonic) % 12 + 1
            scores.append((score, f"{number}{mode}"))
    scores.sort(reverse=True)
    best, key = scores[0]
    return key if best >= 0.55 and best - scores[1][0] >= 0.03 else None


def _onsets(samples: memoryview, stop: Event) -> tuple[list[float], float]:
    hop = _RATE // (2 * _FPS)
    power = [0] * 3
    for i in range(0, len(samples) - hop + 1, hop):
        if i % _RATE == 0 and stop.is_set():
            return [], 0.
        frame = samples[i:i + hop]
        power.append(math.sumprod(frame, frame))
    rms = math.sqrt(sum(power) / len(samples)) / 32768
    # Triangular smoothing before decimation keeps the waveform's oscillations
    # out of the onset envelope. Measure positive changes relative to local level.
    power.extend((0, 0, 0))
    floor = 0.1 * rms * 32768 * math.sqrt(hop * 16)
    envelope = []
    prev = 0.
    for i in range(3, len(power) - 3, 2):
        level = math.sqrt(power[i - 3] + 2 * power[i - 2] + 3 * power[i - 1] + 4 * power[i]
                          + 3 * power[i + 1] + 2 * power[i + 2] + power[i + 3])
        envelope.append(max(0., (level - prev) / (level + prev + floor + 1) - 0.025))
        prev = level
    return envelope, rms


def _beats(envelope: list[float], stop: Event) -> tuple[float, ...]:
    """Find a pulse by autocorrelation, then follow its phase through real attacks."""
    mean = sum(envelope) / len(envelope)
    centered = [x - mean for x in envelope]
    norm = math.sumprod(centered, centered)
    if not norm:
        return ()
    low, high = round(_FPS * 60 / 190), round(_FPS * 60 / 60)
    correlations = {}
    for lag in range(low - 1, high + 2):
        if stop.is_set():
            return ()
        correlations[lag] = math.sumprod(islice(centered, len(centered) - lag), islice(centered, lag, None)) / norm
    peaks = []
    for lag in range(low, high + 1):
        a, b, c = correlations[lag - 1], correlations[lag], correlations[lag + 1]
        if b >= a and b > c and b >= 0.15:
            # Parabolic interpolation between frames, important for slower multiples
            # landing nearer integer lags than the pulse itself.
            offset = 0.5 * (a - c) / (a - 2 * b + c)
            peaks.append((b + 0.25 * (c - a) * offset, lag + offset))
    if not peaks:
        return ()
    # Equally strong at a beat and at two beats? Prefer the shorter period.
    threshold = 0.85 * max(peaks)[0]
    period = next(lag for score, lag in peaks if score >= threshold)

    # Dynamic programming: reward onsets, penalize deviation from the pulse.
    # Missing attacks can be bridged, and small timing changes needn't accumulate
    # into seconds of drift as they would with a rigid grid from the first beat.
    strength = math.sqrt(norm / len(envelope))
    costs = [(lag, 3 * strength * ((lag - period) / (0.1 * period)) ** 2)
             for lag in range(round(0.84 * period), round(1.16 * period) + 1)]
    scores: list[float] = []
    previous: list[int] = []
    for i, onset in enumerate(envelope):
        if i % 1024 == 0 and stop.is_set():
            return ()
        best, parent = 0., -1
        for lag, cost in costs:
            if lag > i:
                break
            score = scores[i - lag] - cost
            if score > best:
                best, parent = score, i - lag
        previous.append(parent)
        scores.append(best + onset)
    i = max(range(len(scores)), key=scores.__getitem__)
    grid = []
    hits = 0
    while i >= 0:
        if envelope[i] >= strength:
            hits += 1
        if hits:
            grid.append(i / _FPS)
        i = previous[i]
    if hits < max(6, 0.3 * len(grid)):
        return ()
    grid.reverse()
    return tuple(grid)


def _measure(pcm: bytes, stop: Event) -> Rhythm | None:
    samples = memoryview(pcm).cast("h")
    envelope, rms = _onsets(samples, stop)
    if rms < 0.001 or not (beats := _beats(envelope, stop)):
        return None
    key = _key(samples, stop)
    if not key:
        return None
    bpm = 60 * (len(beats) - 1) / (beats[-1] - beats[0])
    # Map full-track RMS in dBFS to a bounded loudness proxy (-45 to -6 dB).
    energy = min(1., max(0., (20 * math.log10(rms) + 45) / 39))
    return Rhythm(round(bpm, 2), key, beats, round(energy, 4))


# One atomic entry per path. A replacement (even with restored mtime and size),
# in-place edit, or algorithm revision invalidates the stored result.
type _Version = tuple[int, int, int, int, int]


class _Entry(BaseModel):
    version: _Version
    result: Rhythm | None  # remember a decoded track with no reliable key/pulse too


def _identity(info: os.stat_result) -> _Version:
    return info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _version(path: Path) -> _Version | None:
    try:
        info = path.lstat()
    except OSError:
        return None
    return _identity(info) if stat.S_ISREG(info.st_mode) and info.st_size else None


def _file(path: Path) -> Path:
    key = sha256(os.fsencode(path.absolute())).hexdigest()
    return get_settings().data_dir / "rhythm" / f"v1-{key}.json"


def _lookup(path: Path) -> tuple[_Version | None, _Entry | None]:
    try:
        entry = _Entry.model_validate_json(_file(path).read_bytes())
    except (OSError, ValidationError):
        entry = None
    version = _version(path)
    return version, entry if entry and entry.version == version else None


def _store(path: Path, entry: _Entry) -> Rhythm | None:
    if _version(path) != entry.version:
        return None
    dest = _file(path)
    try:
        dest.parent.mkdir(parents=True, exist_ok=True)
        with tempfile.NamedTemporaryFile(dir=dest.parent, delete_on_close=False) as tmp:
            tmp.write(entry.model_dump_json().encode())
            tmp.close()
            os.replace(tmp.name, dest)
    except OSError as exc:
        log.warning("Cannot cache recording analysis: %s", exc)
    return entry.result


def _open(path: Path) -> BinaryIO:
    return os.fdopen(os.open(path, os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW), "rb")


async def _decode(path: Path, version: _Version) -> bytes | None:
    # Pin the checked file through decode, as for heard_audio. Permit neither
    # network protocols nor playlist demuxers, and never pass a user path as URL.
    with await asyncio.to_thread(_open, path) as source, tempfile.TemporaryFile() as out:
        fd = source.fileno()
        if _identity(os.fstat(fd)) != version:
            return None
        proc = await asyncio.create_subprocess_exec(
            ffmpeg_bin(), "-nostdin", "-v", "error", "-xerror", "-threads", "1", "-filter_threads", "1",
            "-protocol_whitelist", "file", "-format_whitelist", "mp3,mov,matroska,webm,ogg,flac,wav,aac,asf,ape,wv,aiff,mpegts",
            "-i", f"/proc/self/fd/{fd}", "-map", "0:a:0", "-ac", "1", "-ar", str(_RATE), "-fs", str(_MAX_BYTES + 1),
            "-f", "s16le", "pipe:1", pass_fds=(fd,), stdin=asyncio.subprocess.DEVNULL, stdout=out,
            stderr=asyncio.subprocess.DEVNULL)
        try:
            async with asyncio.timeout(120):
                if await proc.wait() or not 4 * _RATE * 2 <= out.tell() <= _MAX_BYTES:
                    return None
        finally:
            if proc.returncode is None:
                with suppress(ProcessLookupError):
                    proc.kill()
                await proc.wait()
        out.seek(0)
        return await asyncio.to_thread(out.read)


_slots = asyncio.Semaphore(1)


async def _compute(path: Path, version: _Version) -> Rhythm | None:
    async with _slots:
        try:
            pcm = await _decode(path, version)
        except OSError as exc:
            log.info("Cannot decode recording for rhythm: %s", exc)
            return None
        if not pcm:
            return None
        stop = Event()
        try:
            result = await asyncio.to_thread(_measure, pcm, stop)
        finally:
            stop.set()
        return await asyncio.to_thread(_store, path, _Entry(version=version, result=result))


@dataclass
class _Flight:
    task: asyncio.Task[Rhythm | None]
    listeners: int = 0


_jobs: dict[tuple[Path, _Version], _Flight] = {}


async def cached(path: Path) -> Rhythm | None:
    """Read only. Never start or wait for an analysis."""
    _, entry = await asyncio.to_thread(_lookup, path)
    return entry.result if entry else None


async def analyze(path: Path) -> Rhythm | None:
    """Share one analysis per file version; stop work when the last caller leaves."""
    version, entry = await asyncio.to_thread(_lookup, path)
    if entry or version is None:
        return entry.result if entry else None
    key = path, version
    flight = _jobs.get(key)
    if flight is None:
        flight = _jobs[key] = _Flight(asyncio.create_task(_compute(path, version)))
    flight.listeners += 1
    try:
        return await asyncio.shield(flight.task)
    finally:
        flight.listeners -= 1
        if not flight.listeners:
            _jobs.pop(key)
            if not flight.task.done():
                flight.task.cancel()
                with suppress(asyncio.CancelledError):
                    await flight.task
