"""Maintenance safety boundaries, measured on disposable directories only."""
from __future__ import annotations

import os
import time
from datetime import timedelta
from types import SimpleNamespace

import httpx
import pytest
from fastapi import FastAPI

from app import health, light, listen, resources, upkeep
from app.api.upkeep import router
from app.catalog.cache import cache_set
from app.config import get_settings
from app.db import dispose, init_engine, session_scope
from app.events import bus
from app.jobs import queue
from app.models import Session, User, utcnow
from app.security import hash_token
from app.services import svc

API = '/api/admin/upkeep'


@pytest.fixture
async def client(hub_env, db_file, monkeypatch):
    cfg = get_settings()
    for d in (cfg.library_dir, cfg.staging_dir, cfg.trash_dir):
        d.mkdir(parents=True)
    monkeypatch.setattr(upkeep, '_pending', {})
    init_engine(db_file)
    try:
        async with session_scope() as s:
            for i, name in enumerate(('admin', 'second', 'listener'), start=1):
                s.add(User(id=i, nd_username=name, nd_password_enc='unused', is_admin=i != 3))
                await s.flush()
                s.add(Session(id=hash_token(name), user_id=i, expires_at=utcnow() + timedelta(days=1)))
        app = FastAPI()
        app.include_router(router)
        async with httpx.AsyncClient(transport=httpx.ASGITransport(app=app), base_url='http://test') as c:
            c.cookies.set('hm_session', 'admin')
            yield c
    finally:
        await dispose()


def _old(path, content=b'partial'):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(content)
    os.utime(path, (1, 1))
    return path


def _part(n):
    return f'audio_{n:032x}.mp3.part'


async def test_cleanup_never_uses_a_client_path_or_deletes_live_data(client, monkeypatch):
    cfg = get_settings()
    stage = cfg.staging_dir
    allowed = _old(stage / 'dl' / '1' / _part(1))
    changed = _old(stage / 'dl' / '2' / _part(2))
    becomes_active = _old(stage / 'dl' / '3' / _part(3))
    redirected = _old(stage / 'dl' / '4' / _part(4))
    active = _old(stage / 'dl' / '5' / _part(5))
    async with session_scope() as s:
        await queue.enqueue(s, 'download_item', {'item_id': 5})
    library = _old(cfg.library_dir / _part(4))
    upload = _old(stage / 'uploads' / '1' / _part(6))
    unexpected = _old(stage / 'dl' / '1' / 'recording.part')
    journal = _old(stage / 'dl' / '6' / _part(6))
    _old(journal.parent / '.import.json')
    (stage / 'dl' / '7').symlink_to(cfg.library_dir)
    (stage / 'dl' / '1' / _part(7)).symlink_to(library)
    recent = _old(stage / 'dl' / '1' / _part(9))
    recent.touch()
    writing = _old(light.root() / ('a' * 24 + '.opus.part'))
    monkeypatch.setattr(light, '_jobs', {'a' * 24: object()})
    stream = _old(stage / listen.LOCAL_DIR / ('b' * 16) / _part(9))
    opened = _old(stage / 'dl' / '8' / _part(8))
    with opened.open('rb'):
        preview = (await client.post(API + '/preview')).json()
    assert preview['count'] == 5 and preview['bytes'] == 35
    assert str(stage) not in str(preview) and allowed.exists()
    body = {'token': preview['token'], 'confirm': 'remove-abandoned-parts'}
    assert (await client.post(API + '/clean', json={'token': preview['token']})).status_code == 422
    assert (await client.post(API + '/clean', json={**body, 'path': str(library)})).status_code == 422
    for name, code in [('listener', 403), ('second', 409)]:
        client.cookies.set('hm_session', name)
        assert (await client.post(API + '/clean', json=body)).status_code == code
    client.cookies.set('hm_session', 'admin')
    changed.write_bytes(b'replaced')
    redirected.parent.rename(stage / 'saved')
    redirected.parent.symlink_to(cfg.library_dir)
    async with session_scope() as s:
        await queue.enqueue(s, 'download_item', {'item_id': 3})
    result = (await client.post(API + '/clean', json=body)).json()
    assert result == {'removed': 2, 'bytes': 14, 'skipped': 3}
    assert not allowed.exists() and not stream.exists()
    assert all(p.exists() for p in (library, changed, becomes_active, active, upload, unexpected, journal,
                                    recent, writing, opened))
    assert (await client.post(API + '/clean', json=body)).status_code == 409
    summary = (await client.get(API)).json()
    assert summary['history'][0]['bytes'] == 14
    assert summary['usage']['library']['bytes'] == library.stat().st_size


def test_audio_page_cache_does_not_permanently_stop_jobs_in_a_container(tmp_path):
    (tmp_path / 'memory.max').write_text(str(1024 * 2**20))
    (tmp_path / 'memory.current').write_text(str(1000 * 2**20))
    (tmp_path / 'memory.stat').write_text(f'inactive_file {500 * 2**20}\nactive_file {96 * 2**20}\n')
    assert resources._headroom(tmp_path) == 524 * 2**20
    (tmp_path / 'memory.max').write_text('max')
    assert resources._headroom(tmp_path) is None


async def test_memory_and_disk_defer_without_attempts_while_priority_work_continues(client, monkeypatch):
    mib = 2**20
    monkeypatch.setattr(resources, '_memory', lambda: 400 * mib)
    monkeypatch.setattr(health, 'disk_status', lambda: {'music': {'status': 'low'}, 'data': {'status': 'ok'}})
    await resources.refresh_pressure()
    assert queue.background_slots() == 1
    async with session_scope() as s:
        held = await queue.enqueue(s, 'download_item', {'item_id': 2}, priority=-10)
        await queue.enqueue(s, 'import_resolve', priority=-10)
        urgent = await queue.enqueue(s, 'download_item', {'item_id': 3})
    assert (await queue._claim('a')).id == urgent.id
    assert (await queue._claim('b')).kind == 'import_resolve'
    assert await queue._claim('c') is None and await queue._next_wakeup_in() == 30
    assert light.ensure(get_settings().library_dir / 'track', 'track', kbps=320) is None
    monkeypatch.setattr(resources, '_memory', lambda: 200 * mib)
    monkeypatch.setattr(health, 'disk_status', lambda: {'music': {'status': 'ok'}})
    await resources.refresh_pressure()
    assert not resources.downloads_paused() and queue.background_slots() == 0
    assert await queue._claim('c') is None
    monkeypatch.setattr(resources, '_memory', lambda: 1000 * mib)
    await resources.refresh_pressure()
    job = await queue._claim('c')
    assert job.id == held.id and job.attempts == 1


async def test_low_disk_still_serves_requested_range_without_writing_a_copy(client, monkeypatch):
    from app.providers.base import Candidate, StreamSource

    monkeypatch.setattr(resources, '_low_disk', True)
    song = Candidate(provider='hitmoz', provider_id='9', artist='Исполнитель', title='Запись', page_url='https://test/')
    choice = listen.Choice('dz:9', 'full', song.artist, song.title, candidate=song)

    async def choose(*args, **kwargs):
        return choice

    async def stream(c, requested):
        assert requested == 'bytes=2-4'
        response = httpx.Response(206, request=httpx.Request('GET', 'https://test/'),
                                  headers={'content-range': 'bytes 2-4/8', 'content-length': '3'},
                                  stream=httpx.ByteStream(b'abc'))
        return response, StreamSource('https://test/', client)

    monkeypatch.setattr(listen, 'choose', choose)
    monkeypatch.setattr(listen, 'open_stream', stream)
    media = await listen.open_media(choice.ref, 'bytes=2-4', audition=True)
    assert media.status == 206 and b''.join([chunk async for chunk in media.body]) == b'abc'
    assert not (get_settings().staging_dir / listen.LOCAL_DIR).exists()


async def test_no_source_errors_or_metrics_leak_to_listeners(client, monkeypatch):
    async def broken(q, limit):
        raise OSError('secret provider token')

    async def empty(q, limit):
        return []

    monkeypatch.setattr(svc, 'providers', {'hitmoz': SimpleNamespace(search=broken), 'soundcloud': SimpleNamespace(search=empty)})
    listener, admin = bus.subscribe(3), bus.subscribe(1)
    try:
        client.cookies.set('hm_session', 'listener')
        check = {'confirm': 'check-sources'}
        assert (await client.get(API)).status_code == 403
        assert (await client.post(API + '/preview')).status_code == 403
        assert (await client.post(API + '/sources', json=check)).status_code == 403
        client.cookies.set('hm_session', 'admin')
        assert (await client.post(API + '/sources', json={})).status_code == 422
        assert (await client.post(API + '/sources', json=check)).status_code == 200
        assert (await client.post(API + '/sources', json=check)).status_code == 429
        assert listener.empty() and 'source_alert' in admin.get_nowait()
        response = await client.get(API)
        assert response.headers['cache-control'] == 'no-store' and 'secret' not in response.text
        assert response.json()['sources']['status'] == {'hitmoz': 'error', 'soundcloud': 'empty'}
    finally:
        bus.unsubscribe(1, admin)
        bus.unsubscribe(3, listener)


async def test_cache_usage_and_lru_history_are_separate_from_the_database_and_library(client):
    cfg = get_settings()
    for name in ('rhythm', 'moments', 'yt-dlp-cache'):
        _old(cfg.data_dir / name / 'entry')
    await cache_set('private', {'user': 'secret'}, 60)
    _old(light.copy_path(light.key_of('old')))
    _old(light.copy_path(light.key_of('live')))
    stream = _old(cfg.staging_dir / listen.LOCAL_DIR / ('b' * 16) / 'stream-88')
    os.utime(stream.parent, (1, 1))
    with light.copy_path(light.key_of('live')).open('rb'), stream.open('rb'):
        light.prune(light.root(), 0)
        listen.prune_local(stream.parent.parent, set())
        assert stream.exists()
    res = await client.get(API)
    data = res.json()
    assert 'secret' not in res.text and data['usage']['catalog']['entries'] == 1
    assert data['usage']['catalog']['max_ttl_s'] == 60
    assert all(data['usage'][k]['bytes'] == 7 for k in ('rhythm', 'moments', 'ytdlp', 'light'))
    assert data['history'][0]['bytes'] == 7 and data['limits']['light'] == light.MAX_BYTES
    assert (await client.get(API)).json()['history'] == data['history']


def test_forecast_excludes_partial_sizes_short_spans_and_resized_volumes():
    def sample(ts, used, free, partial=False, total=100):
        return {'ts': ts, 'usage': {'library': {'bytes': used, 'partial': partial}},
                'disk': {'music': {'total_bytes': total, 'free_bytes': free}}}

    now = int(time.time())
    current = sample(now, 25, 60)
    assert not upkeep._rates(current, [sample(now - 10, 10, 90)])
    assert not upkeep._rates(current, [sample(now - upkeep.DAY, 1, 200, True, 400)])
    rates = upkeep._rates(current, [sample(now - upkeep.DAY, 15, 80)])
    assert rates['music']['days_left'] == 3 and rates['library']['daily_bytes'] == 10
    assert 'days_left' not in upkeep._rates(current, [sample(now - upkeep.DAY, 30, 40)])['music']
