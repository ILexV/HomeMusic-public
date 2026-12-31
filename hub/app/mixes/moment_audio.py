"""Short-time sound descriptors for local recordings. No model, network, or per-user cache."""
from __future__ import annotations

import asyncio
import logging
import math
import os
import struct
import tempfile
from contextlib import suppress
from hashlib import sha256
from pathlib import Path

from app.config import get_settings
from app.library.probe import ffmpeg_bin
from app.mixes import rhythm
from app.mixes.smooth import Source

log = logging.getLogger(__name__)
MAX_SECONDS = 480
_RATE = 8192
_MAX_FILES = 512
_LAGS = (1, 2, 4, 8, 12, 16, 24, 32, 48, 64)
_FRAME = struct.Struct(f"<{3 + len(_LAGS)}f")
_slot = asyncio.Lock()
type Frames = list[tuple[float, ...]]


def _features(pcm: bytes) -> Frames:
    """One-second bins of loudness, attack, dynamics and normalized short-lag autocorrelation.

    Autocorrelation samples the shape of the power spectrum (including bass vs. high
    frequencies) without depending on phase or gain. Take short frames across each
    second, varying their offsets to avoid locking to the pulse of the recording.
    """
    samples = memoryview(pcm).cast("h")
    result = []
    for base in range(0, len(samples) - _RATE + 1, _RATE):
        power = [0.] * len(_LAGS)
        levels = []
        for i in range(16):
            start = base + i * (_RATE // 16) + (i * 73) % 256
            block = list(map(float, samples[start:start + 192]))
            frame = block[:128]
            levels.append(math.sqrt(math.sumprod(frame, frame) / len(frame)))
            for j, lag in enumerate(_LAGS):
                power[j] += math.sumprod(frame, block[lag:lag + 128])
        mean = sum(levels) / len(levels)
        rms = math.sqrt(math.sumprod(levels, levels) / len(levels))
        energy = min(1., max(0., (20 * math.log10((1 + rms) / 32768) + 60) / 56))
        attack = sum(max(0., levels[i] - levels[i - 1]) for i in range(1, 16)) / (1 + 16 * mean)
        contrast = math.sqrt(max(0., rms * rms - mean * mean)) / (1 + rms)
        scale = 1 + rms * rms * 128 * len(levels)
        result.append((energy, attack, contrast, *(min(1., max(-1., v / scale)) for v in power)))
    return result


def _key(source: Source) -> Path:
    digest = sha256(os.fsencode(source.path) + repr(source.stamp).encode()).hexdigest()
    return get_settings().data_dir / "moments" / f"v1-{digest}.bin"


def _cached(source: Source) -> Frames | None:
    if rhythm._version(source.path) != source.stamp:
        return None
    try:
        with rhythm._open(_key(source)) as handle:
            raw = handle.read(MAX_SECONDS * _FRAME.size + 1)
    except OSError:
        return None
    if not raw or len(raw) % _FRAME.size:
        return None
    rows = list(_FRAME.iter_unpack(raw))
    return rows if all(-1 <= v <= 1 for row in rows for v in row) else None


def _store(source: Source, frames: Frames) -> None:
    # Only whole, query-independent indexes; never persist the selected time interval or PCM.
    dest = _key(source)
    try:
        dest.parent.mkdir(parents=True, exist_ok=True)
        entries = sorted(dest.parent.glob("*.bin"), key=lambda p: p.lstat().st_mtime_ns)
        for old in entries[:max(0, len(entries) + 1 - _MAX_FILES)]:
            old.unlink(missing_ok=True)
        with tempfile.NamedTemporaryFile(dir=dest.parent, delete_on_close=False) as tmp:
            tmp.writelines(_FRAME.pack(*row) for row in frames)
            tmp.close()
            os.replace(tmp.name, dest)
    except OSError:
        log.warning("Не удалось сохранить индекс звучания фрагментов")


async def _decode(source: Source, start: int, seconds: int) -> Frames:
    # Keep the verified inode pinned; never supply a path from a request as an ffmpeg URL.
    with await asyncio.to_thread(rhythm._open, source.path) as stream:
        fd = stream.fileno()
        if rhythm._identity(os.fstat(fd)) != source.stamp:
            return []
        proc = await asyncio.create_subprocess_exec(
            ffmpeg_bin(), "-nostdin", "-v", "error", "-xerror", "-threads", "1", "-filter_threads", "1",
            "-protocol_whitelist", "file", "-format_whitelist", "mp3,mov,matroska,webm,ogg,flac,wav,aac,asf,ape,wv,aiff,mpegts",
            "-ss", str(start), "-i", f"/proc/self/fd/{fd}", "-map", "0:a:0", "-t", str(seconds), "-ac", "1",
            "-ar", str(_RATE), "-fs", str(seconds * _RATE * 2), "-f", "s16le", "pipe:1", pass_fds=(fd,),
            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL)
        try:
            async with asyncio.timeout(4):
                pcm, _ = await proc.communicate()
        finally:
            if proc.returncode is None:
                with suppress(ProcessLookupError):
                    proc.kill()
                await proc.communicate()
        if proc.returncode or rhythm._identity(os.fstat(fd)) != source.stamp:
            return []
    return await asyncio.to_thread(_features, pcm)


async def cached(source: Source) -> Frames | None:
    return await asyncio.to_thread(_cached, source)


async def analyze(source: Source, span: tuple[int, int] | None = None) -> Frames:
    """Read cached seconds, otherwise decode one bounded excerpt or one bounded candidate."""
    async with _slot:
        rows = await cached(source)
        if rows is not None and (not span or span[1] <= len(rows)):
            return rows[slice(*span)] if span else rows
        start, end = span or (0, MAX_SECONDS)
        try:
            rows = await _decode(source, start, end - start)
        except (OSError, TimeoutError):
            return []
        if not span and rows:
            await asyncio.to_thread(_store, source, rows)
        return rows


async def envelope(source: Source) -> list[tuple[float, float]]:
    """Per-second level and attack for discovery. Never queue speculative work."""
    rows = await cached(source) if _slot.locked() else await analyze(source)
    return [(row[0], row[1]) for row in rows or ()]


def closest(query: Frames, candidate: Frames) -> tuple[int, float] | None:
    """Compare ordered seconds in every full-length window, not the recording mean."""
    n = len(query)
    if len(candidate) < n or not any(row[0] for row in query):
        return None
    best = math.inf
    at = 0
    for start in range(len(candidate) - n + 1):
        distance = 0.
        audible = False
        for j, target in enumerate(query):
            sample = candidate[start + j]
            audible |= sample[0] > 0
            # Relative dynamics and changes of attack matter in addition to tone colour.
            distance += math.dist(target, sample) + abs(sample[1] - target[1]) + abs(sample[2] - target[2])
            if distance >= best:
                break
        if audible and distance < best:
            best, at = distance, start
    return (at, math.exp(-best / n)) if math.isfinite(best) else None
