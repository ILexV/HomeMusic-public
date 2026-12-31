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


def active() -> bool:
    return time.monotonic() < _play_until


def playback() -> None:
    """Coalesce streams, events and anonymous pings across clients; never block playback on analysis."""
    global _play_until
    if not active() and _wake is not None:
        _wake.set()
    _play_until = time.monotonic() + TTL


def _local() -> dict:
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
    return {'ts': int(time.time()), 'cpu_percent': percent, 'rss_bytes': rss, 'disk': health.disk_status(),
            'playback_active': active()}


async def _sample(client: embedder.EmbedderClient) -> None:
    sample = _local()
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
    global _play_until, _wake, _last_cpu
    _play_until = 0.
    _wake = _last_cpu = None
    _history.clear()
