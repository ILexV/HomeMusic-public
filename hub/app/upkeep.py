"""Bounded HomeMusic accounting. Only abandoned, generated .part files are cleanup candidates."""
from __future__ import annotations

import asyncio
import json
import logging
import os
import re
import sqlite3
import stat
import tempfile
import threading
import time
from contextlib import closing, contextmanager
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from zoneinfo import ZoneInfo

from sqlalchemy import select

from app import health, light, listen, resources
from app.config import get_settings
from app.db import session_scope
from app.events import bus
from app.jobs.queue import background_slots
from app.library import storage
from app.mixes import moment_audio
from app.models import User

log = logging.getLogger(__name__)
HOUR = 3600
DAY = 24 * HOUR
_MAX_PARTS = 256
_PART = re.compile(r'audio_[0-9a-f]{32}\.(?:mp3|m4a|opus|ogg|webm|flac|wav|aac|mka)\.part')
_light_part = re.compile(r'([0-9a-f]{24})\.opus\.part')
_journal_lock = threading.Lock()
_scan_lock = threading.Lock()
_counter_lock = threading.Lock()
_pending: dict[tuple[Path, str], int] = {}


def reclaimed(category: str, size: int) -> None:
    """Called on the cache eviction path: no journal I/O or waiting on a scan."""
    if size > 0:
        key = get_settings().data_dir, category
        with _counter_lock:
            _pending[key] = _pending.get(key, 0) + size


def _timestamp(ts: int) -> str:
    return datetime.fromtimestamp(ts, ZoneInfo(get_settings().timezone)).strftime('%d.%m.%Y %H:%M')


def _journal(*, sample: dict | None = None, sources: dict | None = None) -> dict:
    # Only aggregate counters and source states. No file names, accounts, queries or URLs.
    root = get_settings().data_dir
    path = root / 'upkeep.json'
    with _journal_lock:
        if root.is_symlink() or path.is_symlink():
            raise ValueError('redirected journal')
        try:
            with path.open('rb') as f:
                state = json.loads(f.read(512 * 1024))
        except FileNotFoundError:
            state = {'samples': [], 'history': [], 'sources': {}}
        now = int(time.time())
        with _counter_lock:
            pending = {k: n for k, n in _pending.items() if k[0] == root}
        if not pending and sample is None and sources is None:
            return state
        if sample is not None:
            # Keep hourly anchors, not repeated manual refreshes. Compare like-sized volumes only.
            samples = [s for s in state['samples'] if now - 7 * DAY <= s['ts'] < now]
            if not samples or samples[-1]['ts'] // HOUR != now // HOUR:
                samples.append(sample)
            else:
                samples[-1] = sample
            state['samples'] = samples[-169:]
            state['refresh'] = False
        for (_, category), size in pending.items():
            if category == 'parts':
                state['refresh'] = True
            state['history'].append({'at': _timestamp(now), 'category': category, 'bytes': size})
        state['history'] = state['history'][-100:]
        if sources is not None:
            state['sources'] = {'at': _timestamp(now), 'status': sources}
        with tempfile.NamedTemporaryFile(dir=root, delete_on_close=False) as tmp:
            tmp.write(json.dumps(state, separators=(',', ':')).encode())
            tmp.close()
            os.replace(tmp.name, path)
        with _counter_lock:
            for key, n in pending.items():
                _pending[key] -= n
                if not _pending[key]:
                    del _pending[key]
        return state


async def report_sources(status: dict[str, str]) -> None:
    if not status:
        return
    state = await asyncio.to_thread(_journal, sources=status)
    if any(v != 'ok' for v in status.values()):
        async with session_scope() as session:
            admins = await session.scalars(select(User.id).where(User.is_admin))
            for uid in admins:
                bus.publish(uid, 'source_alert', state['sources'])


@contextmanager
def _database():
    # The Hub uses WAL; open a short independent reader, never create a missing database.
    path = get_settings().db_path
    if path.parent.is_symlink() or path.is_symlink() or not path.is_file():
        raise OSError('missing database')
    with closing(sqlite3.connect(path.absolute().as_uri() + '?mode=ro', uri=True, timeout=.2)) as db:
        deadline = time.monotonic() + .8
        db.set_progress_handler(lambda: int(time.monotonic() > deadline), 1000)
        yield db


def _measure() -> dict:
    cfg = get_settings()
    start = time.monotonic()
    usage = {}
    folders = {'stream': cfg.staging_dir / listen.LOCAL_DIR, 'light': light.root(),
               'moments': cfg.data_dir / 'moments', 'rhythm': cfg.data_dir / 'rhythm',
               'library': cfg.library_dir, 'downloads': cfg.staging_dir / 'dl',
               'uploads': cfg.staging_dir / 'uploads', 'backups': cfg.backups_dir, 'trash': cfg.trash_dir}
    # Never inventory an arbitrary downloader path from the environment.
    yt = cfg.data_dir / 'yt-dlp-cache'
    if os.getenv('YTDLP_CACHE_DIR') == str(yt) or yt.exists():
        folders['ytdlp'] = yt
    for name, folder in folders.items():
        if time.monotonic() - start > 6:
            usage[name] = {'bytes': 0, 'partial': True}
        else:
            usage[name] = storage._size(folder)
    try:
        files = (cfg.db_path, Path(str(cfg.db_path) + '-wal'), Path(str(cfg.db_path) + '-shm'))
        size = sum(f.stat().st_size for f in files if not f.is_symlink() and f.is_file())
        usage['database'] = {'bytes': size, 'partial': not size}
        with _database() as db:
            size, count, ttl = db.execute('SELECT sum(length(CAST(payload_json AS BLOB))), count(*), '
                                          'max(ttl_s) FROM catalog_cache').fetchone()
            usage['catalog'] = {'bytes': size or 0, 'partial': False, 'entries': count, 'max_ttl_s': ttl}
    except (OSError, sqlite3.Error):
        usage.setdefault('database', {'bytes': 0, 'partial': True})
        usage['catalog'] = {'bytes': 0, 'partial': True}
    return {'ts': int(time.time()), 'usage': usage, 'disk': health.disk_status()}


def _rates(sample: dict, history: list[dict]) -> dict:
    """Net change from the oldest comparable complete measurement, after at least six hours."""
    result = {}
    for key in ('usage', 'disk'):
        for name, row in sample[key].items():
            if row.get('partial') or row.get('status') == 'unavailable':
                continue
            for earlier in history:
                span = sample['ts'] - earlier['ts']
                old = earlier[key].get(name)
                if not old or old.get('partial') or not 6 * HOUR <= span <= 7 * DAY:
                    continue
                if key == 'disk':
                    if old.get('total_bytes') != row['total_bytes']:
                        continue
                    delta = old['free_bytes'] - row['free_bytes']
                else:
                    delta = row['bytes'] - old['bytes']
                rate = round(delta * DAY / span)
                result[name] = {'daily_bytes': rate, 'span_hours': span // HOUR}
                if key == 'disk' and rate > 0:
                    result[name]['days_left'] = row['free_bytes'] / rate
                break
    return result


def _scan() -> dict:
    with _scan_lock:
        if get_settings().music_root.is_symlink() or get_settings().data_dir.is_symlink():
            raise ValueError('redirected storage')
        sample = _measure()
        state = _journal(sample=sample)
    return _summary(sample, state)


def _summary(sample: dict, state: dict) -> dict:
    limits = storage.effective_limits()
    return {**sample, 'measured': _timestamp(sample['ts']), 'rates': _rates(sample, state['samples']),
            'limits': {'stream': limits.stream_mib * storage.MIB, 'light': limits.light_mib * storage.MIB,
                       'stream_ttl_s': listen.LOCAL_KEEP_S, 'moments_files': moment_audio._MAX_FILES,
                       'trash_days': limits.trash_days},
            'history': state['history'][::-1], 'sources': state['sources']}


def _overview() -> dict:
    state = _journal()
    if state.get('refresh') or not state['samples'] or not 0 <= time.time() - state['samples'][-1]['ts'] < 60:
        return _scan()
    return _summary(state['samples'][-1], state)


async def overview() -> dict:
    data = await asyncio.to_thread(_overview)
    data['pressure'] = {**resources.pressure(), 'background_slots': background_slots(),
                        'workers': get_settings().cfg.jobs.workers}
    return data


async def monitor() -> None:
    """Persist LRU totals each minute; inventory hourly, independent of client activity."""
    due = 0.
    try:
        while True:
            try:
                if time.monotonic() >= due:
                    await asyncio.to_thread(_scan)
                    due = time.monotonic() + HOUR
                else:
                    with _counter_lock:
                        dirty = bool(_pending)
                    if dirty:
                        await asyncio.to_thread(_journal)
            except (OSError, ValueError, KeyError, TypeError):
                log.exception('upkeep measurement skipped')
            await asyncio.sleep(60)
    finally:
        if _pending:
            try:
                await asyncio.to_thread(_journal)
            except (OSError, ValueError, KeyError, TypeError):
                log.warning('could not persist cache totals at shutdown')


@dataclass(frozen=True)
class Part:
    directory: tuple[str, ...]
    name: str
    stamp: tuple[int, int, int, int, int]

    @property
    def size(self) -> int:
        return self.stamp[2]


def busy() -> tuple[set[str], set[str]]:
    # Read the task registries only from the asyncio loop.
    return set(light._jobs), listen._busy_dirs()


@contextmanager
def _directory(parts: tuple[str, ...]):
    """Pin every component below HomeMusic; never unlink through a redirected ancestor."""
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = os.open(get_settings().music_root, flags)
    try:
        for component in ('staging', *parts):
            child = os.open(component, flags, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd
    finally:
        os.close(fd)


def _inactive(db: sqlite3.Connection, number: str) -> bool:
    # A recoverable import is never an orphan, even if its job is not running now.
    return not db.execute("SELECT 1 FROM download_items WHERE id=? AND status NOT IN ('done','failed','cancelled') "
                          "UNION ALL SELECT 1 FROM jobs WHERE kind='download_item' AND status IN ('queued','running') "
                          "AND json_extract(payload_json,'$.item_id')=? LIMIT 1", (int(number), int(number))).fetchone()


def _candidate(fd: int, directory: tuple[str, ...], name: str, active, opened) -> Part | None:
    if directory[0] == light.LIGHT_DIR:
        match = _light_part.fullmatch(name)
        if not match or match[1] in active[0]:
            return None
    elif not _PART.fullmatch(name) or (directory[0] == listen.LOCAL_DIR and directory[1] in active[1]):
        return None
    st = os.stat(name, dir_fd=fd, follow_symlinks=False)
    if (not stat.S_ISREG(st.st_mode) or st.st_nlink != 1 or time.time() - st.st_mtime < DAY
            or (st.st_dev, st.st_ino) in opened):
        return None
    return Part(directory, name, (st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns))


def _eligible(db, directory, fd) -> bool:
    if directory[0] != 'dl':
        return True
    try:
        os.stat('.import.json', dir_fd=fd, follow_symlinks=False)
    except FileNotFoundError:
        return _inactive(db, directory[1])
    return False


def preview(active) -> tuple[list[Part], bool]:
    """Bounded allow-list only. No caller supplies a directory or file name."""
    result = []
    partial = False
    deadline = time.monotonic() + 2
    opened = resources.open_files()
    with _database() as db:
        def visit(directory: tuple[str, ...]) -> None:
            nonlocal partial
            kind = directory[0]
            try:
                with _directory(directory) as fd, os.scandir(fd) as entries:
                    for entry in entries:
                        if time.monotonic() > deadline or len(result) == _MAX_PARTS:
                            partial = True
                            return
                        if len(directory) == 1 and kind != light.LIGHT_DIR:
                            if re.fullmatch(r'[0-9a-f]{16}' if kind == listen.LOCAL_DIR else r'[1-9][0-9]{0,17}', entry.name):
                                visit((*directory, entry.name))
                        elif item := _candidate(fd, directory, entry.name, active, opened):
                            if _eligible(db, directory, fd):
                                result.append(item)
            except FileNotFoundError:
                pass
            except OSError:
                partial = True

        for kind in (light.LIGHT_DIR, listen.LOCAL_DIR, 'dl'):
            visit((kind,))
    return result, partial


def clean(items: list[Part], active) -> dict:
    _journal()  # Fail before removing anything if accounting is unavailable.
    opened = resources.open_files()
    count = size = 0
    deadline = time.monotonic() + 2
    with _database() as db:
        for item in items:
            if time.monotonic() > deadline:
                break
            try:
                with _directory(item.directory) as fd:
                    if (_eligible(db, item.directory, fd)
                            and _candidate(fd, item.directory, item.name, active, opened) == item):
                        os.unlink(item.name, dir_fd=fd)
                        size += item.size
                        count += 1
            except (OSError, sqlite3.Error):
                continue
    reclaimed('parts', size)
    _journal()
    return {'bytes': size, 'removed': count, 'skipped': len(items) - count}
