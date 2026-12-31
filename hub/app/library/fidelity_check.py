"""Signal checks and conservative, library-only comparisons. Similarity is not permission to overwrite."""
from __future__ import annotations

import asyncio
import hashlib
import json
import math
import os
import re
from dataclasses import dataclass, field
from pathlib import Path, PurePosixPath

from app.library import care, tagger
from app.library.probe import ProbeError, ProbeInfo, ffmpeg_bin, ffprobe_bin, fmt_ts, parse_ffprobe_json
from app.matching.normalize import version_kind
from app.models import Track

ISSUES = {
    "damaged": "Ошибка декодирования",
    "unavailable": "Файл недоступен",
    "skipped": "Пропуск: лимит анализа или файл изменён",
    "truncated": "Вероятно, обрезан",
    "clipping": "Вероятен клиппинг",
    "distortion": "Возможно искажение: смещение нуля",
    "silent": "Почти полная тишина",
    "transcode": "Вероятна перекодировка: резкий спад выше 16 кГц",
    "low": "Низкое разрешение или битрейт",
    "streams": "Несколько звуковых дорожек",
}
LOSSLESS = {"flac", "alac", "wavpack", "ape"}
_SAMPLE = 512


def edition(track: Track) -> str:
    text = f"{track.title} {track.album or ''}"
    kind = version_kind(text)
    names = []
    if kind:
        names.append({"live": "Концерт", "remix": "Ремикс", "demo": "Демо", "cover": "Кавер",
                      "acoustic": "Акустика", "instrumental": "Инструментал"}.get(kind, "Другая версия"))
    if re.search(r"\b(?:remaster|ремастер)", text, re.I):
        names.append("Ремастер")
    return " · ".join(names) or "Оригинал по названию"


def _bands(rate: int) -> list[list[tuple[float, ...]]]:
    # Windowed DFT at a few bins in each band. No inference from container or bitrate alone.
    window = [math.sin(math.pi * i / _SAMPLE) ** 2 for i in range(_SAMPLE)]
    return [[tuple(w * trig(math.tau * hz * i / rate) for i, w in enumerate(window))
             for hz in band for trig in (math.sin, math.cos)]
            for band in ((9200, 10100, 11700, 12900), (16800, 17500, 18400, 19300))]


def signal_issues(data: bytes, info: ProbeInfo) -> list[str]:
    """Equally spaced, native-rate windows, channels separate. Do not mistake one peak for clipping."""
    issues = []
    channels = min(2, info.channels or 1)
    rate = info.sample_rate or 0
    rich = (info.codec in LOSSLESS or (info.codec or "").startswith("pcm_") or (info.bitrate_kbps or 0) >= 224)
    bands = _bands(rate) if rate >= 44100 and rich else []
    powers = [0.0, 0.0]
    samples = memoryview(data).cast("h")
    peak = 0
    for channel in range(channels):
        audio = samples[channel::channels]
        if len(audio) < _SAMPLE:
            raise care.Skipped
        peak = max(peak, max(audio), -min(audio))
        if abs(sum(audio)) > len(audio) * 0.035 * 32768 and "distortion" not in issues:
            issues.append("distortion")
        count = 0
        frames = len(audio) // _SAMPLE
        for n in range(frames):
            frame = audio[n * _SAMPLE:(n + 1) * _SAMPLE]
            # Consecutive saturated samples, not isolated full-scale transients.
            previous = 0
            for sample in frame:
                if abs(sample) >= 32760 and abs(previous + sample) >= 65520:
                    count += 1
                previous = sample
            if n % 4 == 0:
                for i, band in enumerate(bands):
                    powers[i] += sum(math.sumprod(frame, basis) ** 2 for basis in band)
        if count >= max(8, len(audio) / 3000) and "clipping" not in issues:
            issues.append("clipping")
    if peak < 16:
        issues.append("silent")
    if bands and powers[0] > len(samples) * _SAMPLE * 200 and powers[1] < powers[0] * 0.0002:
        issues.append("transcode")
    return issues


def stamp(st: os.stat_result) -> tuple[int, ...]:
    return st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns


@dataclass
class Measurement:
    track: Track
    issues: list[str] = field(default_factory=list)
    info: ProbeInfo | None = None
    quality: str = ""
    seconds: float = 0
    signature: care.Print | None = None
    revision: tuple[int, ...] = ()
    checksum: str = ""
    pcm: bytes = b""

    @property
    def label(self) -> str:
        return f"{self.track.artist[:120]} — {self.track.title[:160]}"

    def row(self) -> dict:
        track = self.track
        detail = [ISSUES[key] for key in self.issues]
        if "truncated" in self.issues:
            detail.append(f"{fmt_ts(self.seconds)} из {fmt_ts(max(track.duration_s or 0, self.info.duration_s))}")
        return {"id": track.id, "nd": track.nd_song_id or "", "label": self.label, "album": (track.album or "")[:160],
                "artist": track.artist[:512], "title": track.title[:512],
                "edition": edition(track), "quality": self.quality, "seconds": round(self.seconds),
                "issues": self.issues, "detail": " · ".join(detail)}


def tagged_total(result: Measurement) -> int:
    # RIFF can carry ID3 TRCK with a total that ffprobe does not expose.
    try:
        with care._open(result.track.path)[0] as file:
            if stamp(os.fstat(file.fileno())) != result.revision:
                return 0
            fields = tagger.read_tag_fields(Path(f"/proc/self/fd/{file.fileno()}"))
            total = fields.get("track_total") or 0
            if fields.get("track_no") == result.track.track_no and 0 < total <= 999:
                return total
    except (OSError, ValueError):
        pass
    return 0


async def _decode(fd: int, result: Measurement, *, comparison: bool) -> None:
    args = ("-protocol_whitelist", "file", "-format_whitelist", care._FORMATS, "-i", f"/proc/self/fd/{fd}")
    data = json.loads(await care._run(fd, ffprobe_bin(), "-v", "error", "-of", "json", "-show_entries",
                                      "format=duration,bit_rate,format_name:stream=codec_type,codec_name,bit_rate,"
                                      "duration,sample_rate,channels:stream_tags=track,tracktotal,tracknumber,totaltracks:"
                                      "format_tags=track,tracktotal,tracknumber,totaltracks", *args, limit=128 * 1024))
    info = result.info = parse_ffprobe_json(data)
    if info.duration_s > care._MAX_SECONDS or not 0 < (info.channels or 0) <= 8 or not 0 < (info.sample_rate or 0) <= 192000:
        raise care.Skipped
    if sum(stream.get("codec_type") == "audio" for stream in data["streams"]) != 1:
        result.issues.append("streams")
    result.quality, low = care._quality(info)
    if low:
        result.issues.append("low")
    decoder = (ffmpeg_bin(), "-nostdin", "-v", "error", "-xerror", "-threads", "1", "-filter_threads", "1",
               *args, "-map", "0:a:0", "-t", str(care._MAX_SECONDS + 1))
    pcm = await care._run(fd, *decoder, "-ac", "1", "-ar", str(care._RATE), "-f", "s16le", "pipe:1", limit=care._MAX_PCM)
    result.seconds = len(pcm) / (2 * care._RATE)
    expected = max(result.track.duration_s or 0, info.duration_s)
    if expected - result.seconds > max(0.75, min(3, expected * 0.02)):
        result.issues.append("truncated")
    # Cap the second pass at 512 short windows spread over the actual recording, not just the intro.
    step = max(1, math.ceil(result.seconds * info.sample_rate / (_SAMPLE * 512)))
    windows = await care._run(fd, *decoder, "-af", f"asetnsamples=n={_SAMPLE}:p=0,aselect='not(mod(n,{step}))'",
                              "-ac", str(min(2, info.channels)), "-f", "s16le", "pipe:1", limit=_SAMPLE * 4 * 514)
    result.issues.extend(await asyncio.to_thread(signal_issues, windows, info))
    digest = await asyncio.to_thread(hashlib.sha256, pcm)
    result.signature = care.Print(result.track.id, result.label, result.quality, low, result.seconds,
                                  digest.digest(), await asyncio.to_thread(care._sketch, pcm))
    if comparison:
        result.pcm = pcm


async def measure(track: Track, *, comparison: bool = False) -> Measurement:
    result = Measurement(track)
    try:
        source, _, _ = await asyncio.to_thread(care._open, track.path)
    except OSError:
        result.issues.append("unavailable")
        return result
    try:
        with source:
            fd = source.fileno()
            before = os.fstat(fd)
            if before.st_size > care._MAX_FILE:
                raise care.Skipped
            async with asyncio.timeout(7):
                try:
                    await _decode(fd, result, comparison=comparison)
                except (ProbeError, ValueError, OverflowError):
                    result.issues.append("damaged")
                if comparison:
                    result.checksum = (await asyncio.to_thread(hashlib.file_digest, source, "sha256")).hexdigest()
                if stamp(before) != stamp(os.fstat(fd)):
                    raise care.Skipped
                result.revision = stamp(before)
    except (TimeoutError, care.Skipped):
        return Measurement(track, ["skipped"])
    return result


def same_audio(a: Measurement, b: Measurement) -> bool:
    """Require correlated waveforms throughout the common section, not just matching loudness or titles."""
    if not a.pcm or not b.pcm or min(a.seconds, b.seconds) < 8:
        return False
    if "truncated" not in a.issues and abs(a.seconds - b.seconds) > 0.25:
        return False
    if "truncated" in a.issues and abs((a.track.duration_s or 0) - b.seconds) > 1:
        return False
    x, y = memoryview(a.pcm).cast("h"), memoryview(b.pcm).cast("h")
    length = min(len(x), len(y))
    if length < 0.5 * len(y):
        return False
    matches = 0
    for i in range(24):
        start = (2 * i + 1) * length // 48
        first, second = x[start:start + 1024], y[start:start + 1024]
        power = math.sumprod(first, first) * math.sumprod(second, second)
        if power and math.sumprod(first, second) >= 0.96 * math.sqrt(power):
            matches += 1
    return matches >= 22


def refusal(a: Measurement, b: Measurement) -> str:
    old, new = a.track, b.track
    if old.locked:
        return "Исходная запись защищена от замены"
    if not old.nd_song_id or not new.nd_song_id or old.nd_song_id == new.nd_song_id or not old.album_id:
        return "Нет однозначной привязки к альбому и библиотеке"
    if (edition(old) != edition(new) or old.explicit != new.explicit or old.title.casefold() != new.title.casefold()
            or old.artist.casefold() != new.artist.casefold() or (old.album or "").casefold() != (new.album or "").casefold()
            or (old.year and new.year and old.year != new.year)):
        return "Отличается версия, издание или исполнитель"
    if any(x and y and x != y for x, y in ((old.isrc, new.isrc), (old.deezer_track_id, new.deezer_track_id))):
        return "Различаются коды записей"
    if b.issues or not b.checksum or not b.info or not a.checksum or not a.info or not a.signature:
        return "Недостаточно данных о звуке или есть замечания к копии"
    suffix = PurePosixPath(old.path).suffix.lower()
    if (suffix != PurePosixPath(new.path).suffix.lower() or suffix not in {".mp3", ".wav", ".flac", ".m4a", ".ogg", ".opus"}
            or a.info.format_name != b.info.format_name or a.info.codec != b.info.codec):
        return "Разные форматы: безопасная замена без смены пути невозможна"
    if (a.info.channels != b.info.channels or b.info.sample_rate < a.info.sample_rate
            or "streams" in a.issues or "silent" in a.issues):
        return "Несовместимые параметры звука"
    lossy = b.info.codec not in LOSSLESS and not (b.info.codec or "").startswith("pcm_")
    if lossy and (not a.info.bitrate_kbps or not b.info.bitrate_kbps or b.info.bitrate_kbps < a.info.bitrate_kbps):
        return "Нет подтверждения качества кодирования"
    if not a.issues and not (lossy and b.info.bitrate_kbps >= a.info.bitrate_kbps + 32):
        return "Нет заметного выигрыша в качестве"
    if not same_audio(a, b):
        return "Совпадение фонограммы не подтверждено"
    return ""
