"""Short-lived playback priority and process counters. No listener, track or filesystem identifiers."""
from __future__ import annotations

import asyncio
import logging
import os
import time
from collections import deque
from pathlib import Path

from app import health
from app.mixes import embedder

log = logging.getLogger(__name__)
INTERVAL = 15
TTL = 45
_history: deque[dict] = deque(maxlen=240)
_play_until = 0.
_wake: asyncio.Event | None = None
_last_cpu: tuple[float, float] | None = None
_available: int | None = None
_low_disk = False
# Leave memory for a requested stream, SQLite and the HTTP workers, then budget a
# subprocess plus the download pipeline per background job. This is admission
# control, never cancellation of work or a request that already started.
RESERVE_BYTES = 256 * 2**20
SLOT_BYTES = 128 * 2**20


def open_files() -> set[tuple[int, int]]:
    """Protect files currently served by this Hub, even after a download has settled."""
    result = set()
    with os.scandir('/proc/self/fd') as entries:
        for entry in entries:
            try:
                st = entry.stat()
            except FileNotFoundError:
                continue
            result.add((st.st_dev, st.st_ino))
    return result


def _headroom(root: Path) -> int | None:
    for limit, usage, stats, field in (
        ('memory.max', 'memory.current', 'memory.stat', 'inactive_file'),
        ('memory/memory.limit_in_bytes', 'memory/memory.usage_in_bytes', 'memory/memory.stat', 'total_inactive_file'),
    ):
        try:
            ceiling = int((root / limit).read_text())
            used = int((root / usage).read_text())
        except (OSError, ValueError):
            continue
        # The kernel charges reclaimable audio page cache to the cgroup. Treating
        # all of it as occupied can pause jobs forever after a library scan.
        try:
            for line in (root / stats).read_text().splitlines():
                if line.startswith(field + ' '):
                    used -= min(used, max(0, int(line.split()[1])))
                    break
        except (OSError, IndexError, ValueError):
            pass
        return max(0, ceiling - used)
    return None


def _memory() -> int | None:
    """Respect the smaller of host availability and the Hub container's own headroom."""
    choices = []
    try:
        for line in Path('/proc/meminfo').read_text().splitlines():
            if line.startswith('MemAvailable:'):
                choices.append(int(line.split()[1]) * 1024)
                break
    except (OSError, IndexError, ValueError):
        pass
    if (limit := _headroom(Path('/sys/fs/cgroup'))) is not None:
        choices.append(limit)
    return min(choices, default=None)


def memory_slots(limit: int) -> int:
    if _available is None:
        return limit
    return min(limit, max(0, (_available - RESERVE_BYTES) // SLOT_BYTES))


def downloads_paused() -> bool:
    return _low_disk


def pressure() -> dict:
    return {'available_bytes': _available, 'downloads_paused': _low_disk,
            'playback_active': active(), 'reserve_bytes': RESERVE_BYTES, 'slot_bytes': SLOT_BYTES}


async def refresh_pressure() -> dict:
    global _available, _low_disk
    disk = await asyncio.to_thread(health.disk_status)
    _available = await asyncio.to_thread(_memory)
    _low_disk = any(volume['status'] != 'ok' for volume in disk.values())
    return disk


def active() -> bool:
    return time.monotonic() < _play_until


def playback() -> None:
    """Coalesce streams, events and anonymous pings across clients; never block playback on analysis."""
    global _play_until
    if not active() and _wake is not None:
        _wake.set()
    _play_until = time.monotonic() + TTL


def _local(disk: dict | None = None) -> dict:
    global _last_cpu
    stamp, cpu = time.monotonic(), time.process_time()
    percent = None
    if _last_cpu and stamp > _last_cpu[0]:
        percent = round(100 * (cpu - _last_cpu[1]) / (stamp - _last_cpu[0]), 1)
    _last_cpu = stamp, cpu
    try:
        rss = int(Path('/proc/self/statm').read_text().split()[1]) * os.sysconf('SC_PAGE_SIZE')
    except (OSError, ValueError, IndexError, AttributeError):
        rss = None
    return {'ts': int(time.time()), 'cpu_percent': percent, 'rss_bytes': rss,
            'disk': disk if disk is not None else health.disk_status(), **pressure()}


async def _sample(client: embedder.EmbedderClient) -> None:
    sample = _local(await refresh_pressure())
    if embedder.configured():
        try:
            async with asyncio.timeout(3):
                info = await client.health()
            resources = info.get('resources') or {}
            sample['analysis'] = {k: resources.get(k) for k in (
                'rss_bytes', 'model_rss_bytes', 'model_process_alive', 'background_paused', 'busy', 'idle_remaining_s')}
            sample['analysis']['state'] = info.get('state')
        except (TimeoutError, embedder.EmbedderDown, AttributeError):
            sample['analysis'] = {'state': 'unavailable'}
    _history.append(sample)


def history() -> list[dict]:
    return list(_history) if _history else [_local()]


async def monitor() -> None:
    global _wake
    _wake = asyncio.Event()
    async with embedder.EmbedderClient() as client:
        next_sample = 0.
        while True:
            _wake.clear()
            now = time.monotonic()
            if embedder.configured() and now < _play_until:
                try:
                    async with asyncio.timeout(2):
                        await client.playback(max(1, round(_play_until - now)))
                except (TimeoutError, embedder.EmbedderDown):
                    log.debug('Analysis service did not accept playback priority')
            if now >= next_sample:
                next_sample = now + INTERVAL
                await _sample(client)
            try:
                await asyncio.wait_for(_wake.wait(), max(.05, next_sample - time.monotonic()))
            except TimeoutError:
                pass


def reset() -> None:
    global _play_until, _wake, _last_cpu, _available, _low_disk
    _available = None
    _low_disk = False
    _play_until = 0.
    _wake = _last_cpu = None
    _history.clear()
