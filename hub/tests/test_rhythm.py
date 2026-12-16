"""The mix must describe this recording, including its timing, not a stale song id."""

import asyncio
import math
import os
import shutil
import wave
from array import array
from pathlib import Path

import pytest

from app.library.probe import ffmpeg_bin
from app.mixes import rhythm

pytestmark = pytest.mark.skipif(shutil.which(ffmpeg_bin()) is None, reason="ffmpeg is needed")

_C_MAJOR = (261.63, 329.63, 392.00)
_A_MINOR = (220.00, 261.63, 329.63)


def _record(path: Path, chord: tuple[float, ...], bpm: float, amplitude: int = 6000, intro: float = 0.25) -> None:
    rate = 8192
    period = round(rate * 60 / bpm)
    # A short attack and a sustained triad, repeated after an off-grid intro.
    pulse = array("h", (round(amplitude * min(1., i / 48, (period * 0.8 - i) / 400)
                              * sum(math.sin(math.tau * f * i / rate) for f in chord))
                        for i in range(int(period * 0.8))))
    pulse.extend([0] * (period - len(pulse)))
    prefix = bytes(round(rate * intro) * 2)
    with wave.open(str(path), "wb") as out:
        out.setparams((1, 2, rate, 0, "NONE", ""))
        out.writeframes(prefix + (pulse.tobytes() * 40)[:16 * rate * 2 - len(prefix)])


async def test_rhythm_uses_real_onsets_and_rejects_replaced_recording(hub_env, tmp_path, monkeypatch):
    path = tmp_path / "recording.wav"
    _record(path, _C_MAJOR, 120, intro=3.25)
    before = path.stat()
    assert await rhythm.cached(path) is None
    original = await rhythm.analyze(path)
    assert original is not None
    assert original.bpm == pytest.approx(120, abs=0.5)
    assert original.camelot == "8B"
    assert original.beats == pytest.approx(tuple(3.25 + i * 0.5 for i in range(26)), abs=0.035)
    assert await rhythm.cached(path) == original
    with monkeypatch.context() as patch:
        patch.setenv("FFMPEG_BIN", str(tmp_path / "no-decoder"))
        assert await rhythm.analyze(path) == original

    # Same path, length and mtime, but a quieter track in A minor and a new pulse.
    replacement = tmp_path / "alternative.wav"
    _record(replacement, _A_MINOR, 96, amplitude=1700)
    os.utime(replacement, ns=(before.st_atime_ns, before.st_mtime_ns))
    replacement.replace(path)
    assert await rhythm.cached(path) is None
    current = await rhythm.analyze(path)
    assert current is not None
    assert current.bpm == pytest.approx(96, abs=0.5)
    assert current.camelot == "8A"
    assert current.beats == pytest.approx(tuple(0.25 + i * 0.625 for i in range(26)), abs=0.035)
    assert 0 < current.energy < original.energy <= 1
    path.unlink()
    assert await rhythm.cached(path) is None


async def test_rhythm_drops_analysis_when_file_changes_mid_decode(hub_env, tmp_path, monkeypatch):
    path = tmp_path / "source.wav"
    _record(path, _C_MAJOR, 120)
    decode = rhythm._decode
    decoded = asyncio.Event()
    resume = asyncio.Event()

    async def pause(*args):
        pcm = await decode(*args)
        decoded.set()
        await resume.wait()
        return pcm

    monkeypatch.setattr(rhythm, "_decode", pause)
    async with asyncio.timeout(10), asyncio.TaskGroup() as group:
        request = group.create_task(rhythm.analyze(path))
        await decoded.wait()
        _record(path, _A_MINOR, 96)
        assert await rhythm.cached(path) is None
        resume.set()
    assert request.result() is None
    assert await rhythm.cached(path) is None
    current = await rhythm.analyze(path)
    assert current is not None and current.camelot == "8A"


async def test_unusable_or_ambiguous_audio_has_no_rhythm(hub_env, tmp_path):
    path = tmp_path / "recording.wav"
    path.write_bytes(b"not a recording")
    assert await rhythm.analyze(path) is None
    _record(path, (), 120)
    assert await rhythm.analyze(path) is None
    # A metronome on a single pitch has a clear beat but no clear key.
    _record(path, (440.,), 120)
    assert await rhythm.analyze(path) is None
