"""Find two audible windows, measure them and level *those* windows, never the songs' tags."""
from __future__ import annotations

import asyncio
import math
import os
import re
import struct
from contextlib import suppress
from dataclasses import dataclass
from threading import Event

from app.library.probe import ffmpeg_bin
from app.mixes import embedder, moment_audio, rhythm, smooth, wave

_RATE = 48000
_MAX_SECONDS = 12
_MIN_SECONDS = 4


def _longest(frames: moment_audio.Frames) -> int:
    run = longest = 0
    for row in frames:
        run = run + 1 if row[0] > 0.1 else 0  # above about -54 dBFS throughout, not a shared silent intro
        longest = max(longest, run)
    return longest


def closest(a: moment_audio.Frames, b: moment_audio.Frames) -> tuple[int, int, int] | None:
    """Slide along diagonals of the pairwise distance matrix, O(n*m) time and O(window) memory.

    Match ordered tone colour, attacks and dynamics. Compare level *changes*, not mastering gain.
    Each second must be audible on both sides. Neither track is the fixed query.
    """
    n = min(_MAX_SECONDS, _longest(a), _longest(b))
    if n < _MIN_SECONDS:
        return None
    best = math.inf
    result = None
    for shift in range(n - len(b), len(a) - n + 1):
        start = max(0, shift)
        distance = delta = 0.
        costs = [0.] * n
        changes = [0.] * n
        for i in range(start, min(len(a), len(b) + shift)):
            j = i - shift
            x, y = a[i], b[j]
            if min(x[0], y[0]) <= 0.1:
                start = i + 1
                distance = delta = 0.
                continue
            k = (i - start) % n
            if i - start >= n:
                distance -= costs[k]
                delta -= changes[(k + 1) % n]
            costs[k] = math.dist(x[1:], y[1:]) + abs(x[1] - y[1]) + abs(x[2] - y[2])
            changes[k] = abs((x[0] - a[i - 1][0]) - (y[0] - b[j - 1][0])) if i > start else 0.
            distance += costs[k]
            delta += changes[k]
            if i - start + 1 >= n and distance + delta < best:
                result = i - n + 1, j - n + 1, n
                best = distance + delta
    return result


@dataclass(frozen=True, slots=True)
class Meter:
    lufs: float
    peak: float
    bass_db: float | None
    bpm: float | None


def _measure(log: bytes, pcm: bytes) -> Meter | None:
    def number(pattern: bytes) -> float | None:
        matches = re.findall(pattern, log)
        if not matches:
            return None
        value = float(matches[-1])
        return value if math.isfinite(value) else None

    loudness = number(rb'"input_i"\s*:\s*"(-?\d+(?:\.\d+)?)"')
    peak = number(rb'"input_tp"\s*:\s*"(-?\d+(?:\.\d+)?)"')
    if loudness is None or peak is None or loudness < -55:
        return None
    full = number(rb'astats@full[^\n]*RMS level dB:\s*(-?\d+(?:\.\d+)?)')
    low = number(rb'astats@low[^\n]*RMS level dB:\s*(-?\d+(?:\.\d+)?)')
    bass = low - full if low is not None and full is not None else None
    stop = Event()
    envelope, rms = rhythm._onsets(memoryview(pcm).cast('h'), stop)
    beats = rhythm._beats(envelope, stop) if rms >= 0.001 else ()
    bpm = 60 * (len(beats) - 1) / (beats[-1] - beats[0]) if beats else None
    return Meter(loudness, peak, bass, bpm)


async def _extract(source: smooth.Source, start: int, seconds: int, gain_db: float | None) -> tuple[bytes, bytes]:
    # Identical downmix and resampling in both passes; loudnorm is a meter only. One constant
    # gain per excerpt retains transient contrast, unlike independent dynamic normalisers.
    stereo = f'aresample={_RATE},aformat=sample_fmts=flt:channel_layouts=stereo'
    if gain_db is None:
        stats = 'measure_perchannel=none:measure_overall=RMS_level'
        graph = (f'[0:a:0]{stereo},asplit=3[meter][tone][pulse];'
                 '[meter]loudnorm=print_format=json,anullsink;'
                 f'[tone]astats@full={stats},highpass=f=30,lowpass=f=160,astats@low={stats},anullsink;'
                 f'[pulse]aresample={rhythm._RATE},aformat=channel_layouts=mono[out]')
        size = seconds * rhythm._RATE * 2
    else:
        graph = f'[0:a:0]{stereo},volume={gain_db:.6f}dB[out]'
        size = seconds * _RATE * 4
    with await asyncio.to_thread(rhythm._open, source.path) as handle:
        fd = handle.fileno()
        if rhythm._identity(os.fstat(fd)) != source.stamp:
            raise OSError('changed recording')
        proc = await asyncio.create_subprocess_exec(
            ffmpeg_bin(), '-nostdin', '-nostats', '-hide_banner', '-xerror', '-threads', '1',
            '-filter_complex_threads', '1', '-protocol_whitelist', 'file',
            '-format_whitelist', 'mp3,mov,matroska,webm,ogg,flac,wav,aac,asf,ape,wv,aiff,mpegts',
            '-ss', str(start), '-t', str(seconds), '-i', f'/proc/self/fd/{fd}', '-filter_complex', graph,
            '-map', '[out]', '-map_metadata', '-1', '-fs', str(size), '-f', 's16le', 'pipe:1', pass_fds=(fd,),
            stdin=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE)
        try:
            async with asyncio.timeout(3):
                pcm, log = await proc.communicate()
        finally:
            if proc.returncode is None:
                with suppress(ProcessLookupError):
                    proc.kill()
                await proc.communicate()
        if proc.returncode or len(pcm) < size or rhythm._identity(os.fstat(fd)) != source.stamp:
            raise OSError('incomplete excerpt')
    return pcm[:size], log


async def _meter(source: smooth.Source, start: int, seconds: int) -> Meter | None:
    pcm, log = await _extract(source, start, seconds, None)
    return await asyncio.to_thread(_measure, log, pcm)


async def _wav(source: smooth.Source, start: int, seconds: int, gain: float) -> bytes:
    pcm, _ = await _extract(source, start, seconds, gain)
    header = struct.pack('<4sI4s4sIHHIIHH4sI', b'RIFF', len(pcm) + 36, b'WAVE', b'fmt ', 16, 1, 2, _RATE,
                         _RATE * 4, 4, 16, b'data', len(pcm))
    return header + pcm


async def excerpts(sources: tuple[smooth.Source, smooth.Source], *, private: bool) -> tuple[dict, tuple[bytes, bytes] | None]:
    a, b = sources
    # A bounded span reads but never populates the persistent, shared per-file index.
    span_limit = (0, moment_audio.MAX_SECONDS) if private else None
    frames_a = await moment_audio.analyze(a, span_limit)
    frames_b = await moment_audio.analyze(b, span_limit)
    if not frames_a or not frames_b:
        return {'notice': 'Не удалось разобрать обе записи. Проверьте файлы и ffmpeg на Хабе.'}, None
    span = await asyncio.to_thread(closest, frames_a, frames_b)
    if span is None:
        return {'notice': 'Не нашлось двух звучащих участков длиной от 4 секунд.'}, None
    i, j, seconds = span
    first, second = await asyncio.gather(_meter(a, i, seconds), _meter(b, j, seconds))
    if not first or not second:
        return {'notice': 'Громкость не измерена. Сравнение без выравнивания отключено.'}, None
    # Never amplify, reserve 1 dB of true-peak headroom even on intersample peaks.
    target = min(m.lufs - max(0., m.peak + 1.) for m in (first, second))
    left, right = await asyncio.gather(_wav(a, i, seconds, target - first.lufs),
                                       _wav(b, j, seconds, target - second.lufs))
    data = {'starts': [i, j], 'seconds': seconds, 'lufs': [first.lufs, second.lufs], 'target_lufs': target}
    if first.bass_db is not None and second.bass_db is not None:
        data['bass_db'] = [first.bass_db, second.bass_db]
    if first.bpm is not None and second.bpm is not None:
        data['bpm'] = [first.bpm, second.bpm]
    return data, (left, right)


async def contrasts(keys: list[str]) -> dict:
    if len(set(keys)) != 2 or not embedder.configured():
        return {}
    try:
        async with asyncio.timeout(9):
            _, axes = await wave.audio_contrasts(keys, ['vocals', 'mood'])
    except (TimeoutError, embedder.EmbedderDown):
        return {}
    return {axis: [scores[k] for k in keys] for axis, scores in axes.items() if all(k in scores for k in keys)}
