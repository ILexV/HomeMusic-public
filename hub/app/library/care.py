"""Read-only checks on tracks managed by the Hub. Never open client-supplied filenames or contact providers."""
from __future__ import annotations

import asyncio
import hashlib
import json
import math
import os
import stat
from collections import defaultdict, deque
from contextlib import suppress
from dataclasses import dataclass, field
from pathlib import PurePosixPath
from typing import BinaryIO

from app.config import get_settings
from app.library.probe import ProbeError, ProbeInfo, ffmpeg_bin, ffprobe_bin, fmt_ts, parse_ffprobe_json
from app.models import Track

_RATE = 4096
_MAX_SECONDS = 900
_MAX_PCM = _MAX_SECONDS * _RATE * 2
_MAX_FILE = 500 * 2**20
_FORMATS = "mp3,mov,matroska,webm,ogg,flac,wav,aac,asf,ape,wv,aiff,mpegts"
_FRAMES = 64
INDEX_SIZE = 25_000


class Skipped(Exception):
    """An analysis limit, not evidence of file damage."""


def _open(relative: str) -> tuple[BinaryIO, bool, bool]:
    # Pin every directory with openat: a concurrent move, symlink or FIFO cannot redirect or block the decoder.
    rel = PurePosixPath(relative)
    if not rel.name or rel.is_absolute() or ".." in rel.parts or "\0" in relative:
        raise OSError("invalid library path")
    flags = os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK
    folder = os.open(get_settings().library_dir, flags | os.O_DIRECTORY)
    try:
        for part in rel.parts[:-1]:
            child = os.open(part, flags | os.O_DIRECTORY, dir_fd=folder)
            os.close(folder)
            folder = child

        def present(name: str) -> bool:
            try:
                st = os.stat(name, dir_fd=folder, follow_symlinks=False)
            except OSError:
                return False
            return stat.S_ISREG(st.st_mode) and st.st_size > 0

        cover = any(present(name) for name in ("cover.jpg", "cover.png", "folder.jpg", "folder.png"))
        lyrics = any(present(rel.stem + ext) for ext in (".lrc", ".txt"))
        fd = os.open(rel.name, flags, dir_fd=folder)
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            os.close(fd)
            raise OSError("not a regular file")
        return os.fdopen(fd, "rb"), cover, lyrics
    finally:
        os.close(folder)


async def _run(fd: int, *args: str, limit: int) -> bytes:
    proc = await asyncio.create_subprocess_exec(*args, pass_fds=(fd,), stdin=asyncio.subprocess.DEVNULL,
                                                stderr=asyncio.subprocess.DEVNULL, stdout=asyncio.subprocess.PIPE)
    try:
        assert proc.stdout is not None
        try:
            await proc.stdout.readexactly(limit + 1)
        except asyncio.IncompleteReadError as end:
            if await proc.wait() or not end.partial:
                raise ProbeError("decoder failed") from None
            return end.partial
        raise Skipped
    finally:
        if proc.returncode is None:
            with suppress(ProcessLookupError):
                proc.kill()
            # The pipe may be paused after exceeding the limit or timing out.
            await proc.communicate()


@dataclass(slots=True)
class Print:
    track_id: int
    label: str
    quality: str
    low: bool
    seconds: float
    digest: bytes
    sketch: bytes

    def matches(self, other: Print) -> bool:
        if self.digest == other.digest:
            return True
        if not self.sketch or not other.sketch or abs(self.seconds - other.seconds) > 0.25:
            return False
        # Conservative similarity for re-encodes. Do not declare two quiet/constant signals a match by duration.
        return sum(abs(a - b) for a, b in zip(self.sketch, other.sketch, strict=True)) < 5 * len(self.sketch)


def _sketch(pcm: bytes) -> bytes:
    """Short-time loudness and spectral balance over the entire recording, invariant to a constant gain."""
    samples = memoryview(pcm).cast("h")
    if len(samples) < 8 * _RATE:
        return b""
    levels = []
    colour = []
    for i in range(_FRAMES):
        mid = (2 * i + 1) * len(samples) // (2 * _FRAMES)
        frame = samples[mid - 256:mid + 256]
        energy = math.sumprod(frame, frame)
        levels.append(math.log2(max(1, energy)))
        # Lag-one autocorrelation: ratio of low to high frequency energy.
        colour.append(round(127 * (1 + math.sumprod(frame[1:], frame[:-1]) / max(1, energy))))
    if max(levels) - min(levels) < 2 or max(colour) - min(colour) < 16:
        return b""
    centre = sum(levels) / _FRAMES
    return bytes(max(0, min(255, round(128 + 9 * (x - centre)))) for x in levels) + bytes(colour)


@dataclass
class Index:
    # Keep a rolling window, not PCM or file paths. Only compare the neighbouring duration buckets.
    by_duration: dict[int, deque[Print]] = field(default_factory=lambda: defaultdict(deque))
    order: deque[int] = field(default_factory=deque)

    def add(self, current: Print) -> Print | None:
        second = int(current.seconds)
        other = None
        for bucket in range(second - 1, second + 2):
            for item in reversed(self.by_duration.get(bucket, ())):
                if current.matches(item):
                    other = item
                    if not item.low:
                        break
            if other and not other.low:
                break
        self.by_duration[second].append(current)
        self.order.append(second)
        if len(self.order) > INDEX_SIZE:
            oldest = self.order.popleft()
            self.by_duration[oldest].popleft()
            if not self.by_duration[oldest]:
                del self.by_duration[oldest]
        return other


def _quality(info: ProbeInfo) -> tuple[str, bool]:
    codec = info.codec or ""
    rate = info.sample_rate or 0
    kbps = info.bitrate_kbps or 0
    threshold = {"opus": 80, "aac": 96, "vorbis": 96, "mp3": 128, "mp2": 160}.get(codec)
    low = bool(0 < rate < 32000 or (threshold and 0 < kbps < threshold))
    parts = [codec.upper()]
    if kbps:
        parts.append(f"{kbps} кбит/с")
    if rate:
        parts.append(f"{rate / 1000:g} кГц")
    return " · ".join(filter(None, parts)), low


async def _inspect(track: Track, result: dict) -> Print | None:
    try:
        source, cover, lyrics = await asyncio.to_thread(_open, track.path)
    except OSError:
        result["issues"].append("unavailable")
        return None
    with source:
        fd = source.fileno()
        original = os.fstat(fd)
        if original.st_size > _MAX_FILE:
            raise Skipped
        # File descriptor only; playlist demuxers and network protocols are excluded, including for ffprobe.
        inputs = ("-protocol_whitelist", "file", "-format_whitelist", _FORMATS, "-i", f"/proc/self/fd/{fd}")
        meta = await _run(fd, ffprobe_bin(), "-v", "error", "-of", "json", "-show_entries",
                          "format=duration,bit_rate:format_tags:stream=codec_type,codec_name,bit_rate,duration,"
                          "sample_rate,channels:stream_tags:stream_disposition=attached_pic", *inputs, limit=512 * 1024)
        data = json.loads(meta)
        info = parse_ffprobe_json(data)
        if info.duration_s > _MAX_SECONDS:
            raise Skipped
        if not cover and not any(s.get("disposition", {}).get("attached_pic") for s in data["streams"]):
            result["issues"].append("cover")
        if not lyrics and not any((key.startswith("lyrics") or key in {"syncedlyrics", "unsyncedlyrics", "uslt"})
                                  and value.strip() for key, value in info.tags.items()):
            result["issues"].append("lyrics")
        quality, low = _quality(info)
        result["quality"] = quality
        if low:
            result["issues"].append("low")
        pcm = await _run(fd, ffmpeg_bin(), "-nostdin", "-v", "error", "-xerror", "-threads", "1",
                         "-filter_threads", "1", *inputs, "-map", "0:a:0", "-ac", "1", "-ar", str(_RATE),
                         "-t", str(_MAX_SECONDS + 1), "-f", "s16le", "pipe:1", limit=_MAX_PCM)
        after = os.fstat(fd)
        if (after.st_mtime_ns, after.st_size) != (original.st_mtime_ns, original.st_size):
            raise Skipped
    seconds = len(pcm) / (_RATE * 2)
    expected = max(track.duration_s or 0, info.duration_s)
    if expected - seconds > max(0.75, min(3, expected * 0.02)):
        result["issues"].append("truncated")
        result["duration"] = f"{fmt_ts(seconds)} из {fmt_ts(expected)}"
        return None
    return Print(track.id, result["label"], quality, low, seconds, hashlib.sha256(pcm).digest(),
                 await asyncio.to_thread(_sketch, pcm))


async def inspect(track: Track, index: Index) -> dict:
    result = {"id": track.id, "label": f"{track.artist[:100]} — {track.title[:120]}", "issues": []}
    try:
        async with asyncio.timeout(8):
            current = await _inspect(track, result)
    except (TimeoutError, Skipped):
        result["issues"] = ["skipped"]
    except (ProbeError, ValueError, OverflowError):
        result["issues"].append("damaged")
    else:
        if current and (other := await asyncio.to_thread(index.add, current)):
            result["issues"].append("duplicate")
            result["duplicate"] = {"id": other.track_id, "label": other.label, "quality": other.quality,
                                   "exact": current.digest == other.digest}
            if current.low != other.low:
                result["suggestion"] = other.track_id if current.low else current.track_id
    return result
