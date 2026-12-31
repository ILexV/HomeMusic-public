"""Comparison audio must belong to this account and match the measured, non-silent windows."""
import io
import math
import shutil
import wave
from array import array

import pytest
import respx
from sqlalchemy import select

from app.api import compare as api
from app.library.probe import ffmpeg_bin
from app.mixes import compare, moment_audio
from app.models import Track, User
from tests.support import app_client

URL = '/api/compare'
PAIR = {'first': 'nd:first', 'second': 'dz:2'}
needs_decoder = pytest.mark.skipif(shutil.which(ffmpeg_bin()) is None, reason='ffmpeg is needed')


def _tone(hz, volume):
    return array('h', (round(volume * math.sin(math.tau * i * hz / 8192)) for i in range(8192))).tobytes()


def _write(path, sections, volume):
    with wave.open(str(path), 'wb') as f:
        f.setparams((1, 2, 8192, 0, 'NONE', ''))
        for hz, seconds in sections:
            f.writeframes(_tone(hz, volume) * seconds)


@pytest.fixture
async def env(hub_env, monkeypatch):
    from app.db import session_scope
    from app.main import create_app

    monkeypatch.setattr(api, '_tickets', {})
    app = create_app()
    async with app.router.lifespan_context(app):
        with respx.mock(assert_all_called=False) as mock:
            mock.route(host='navidrome.test').respond(200, json={'subsonic-response': {
                'status': 'ok', 'version': '1.16.1', 'user': {'adminRole': False}}})
            async with app_client(app) as client:
                async with session_scope() as s:
                    me = await s.scalar(select(User))
                    other = User(nd_username='second-user', nd_password_enc='unused')
                    s.add(other)
                    await s.flush()
                    for n, name in enumerate(('first', 'second', 'private'), 1):
                        s.add(Track(uid=name, nd_song_id=name, path=f'{name}.wav', title=name, artist='Band',
                                    fingerprint=f'band|{name}', duration_s=16, deezer_track_id=str(n),
                                    source='upload', added_by=other.id if n == 3 else me.id))
                root = hub_env / 'library'
                root.mkdir(exist_ok=True)
                yield client, root, app, other


def test_search_matches_ordered_sections_on_both_sides_and_rejects_silence():
    silence = bytes(8192 * 2)
    first = moment_audio._features(silence * 4 + _tone(600, 3000) * 4 + _tone(100, 3000) * 4)
    second = moment_audio._features(_tone(100, 12000) * 4 + silence * 4 + _tone(600, 12000) * 4)
    i, j, n = compare.closest(first, second)
    assert (i, j, n) in {(4, 8, 4), (8, 0, 4)}
    assert compare.closest(first, moment_audio._features(silence * 90)) is None
    assert compare.closest(first, second[:3]) is None


@needs_decoder
async def test_delivered_wavs_are_levelled_and_seekable_and_invalidated_on_replacement(env):
    client, root, app, other = env
    _write(root / 'first.wav', [(0, 4), (100, 12)], 3000)
    _write(root / 'second.wav', [(100, 12), (0, 4)], 12000)
    response = await client.post(URL, json={**PAIR, 'private_mode': True})
    assert response.status_code == 200, response.text
    body = response.json()
    assert body.get('starts') == [4, 0], body
    assert body['seconds'] == 12
    assert not (root.parent.parent / 'data' / 'moments').exists()
    assert body['lufs'][0] == pytest.approx(body['lufs'][1] - 12.04, abs=0.12)
    assert body['target_lufs'] == min(body['lufs'])
    assert abs(body['bass_db'][0] - body['bass_db'][1]) < 0.2
    assert not {'mood', 'vocals', 'bpm'}.intersection(body)
    base = f"{URL}/{body['ticket']}"
    levels = []
    for side in ('a', 'b'):
        url = f'{base}/{side}'
        full = await client.get(url)
        assert 'no-store' in full.headers['cache-control']
        with wave.open(io.BytesIO(full.content)) as clip:
            assert clip.getnframes() == 12 * clip.getframerate()
            samples = memoryview(clip.readframes(4096)).cast('h')
            levels.append(math.sqrt(math.sumprod(samples, samples) / len(samples)))
        part = await client.get(url, headers={'range': 'bytes=600-899'})
        assert part.status_code == 206 and part.content == full.content[600:900]
        assert (await client.get(url, headers={'range': 'bytes=6600000-'})).status_code == 416
    assert levels[0] > 1000 and levels[1] == pytest.approx(levels[0], rel=0.02)
    app.dependency_overrides[api.current_user] = lambda: other
    try:
        assert (await client.get(f'{base}/a')).status_code == 404
    finally:
        del app.dependency_overrides[api.current_user]
    (root / 'first.wav').unlink()
    assert (await client.get(f'{base}/a')).status_code == 404


async def test_hidden_upload_aliases_invalid_references_and_outside_paths_are_not_sources(env):
    client, root, app, _ = env
    async with app_client(app, None) as anonymous:
        assert (await anonymous.post(URL, json=PAIR)).status_code == 401
    for ref in ('nd:private', 'dz:3', 'nd:missing'):
        assert (await client.post(URL, json={**PAIR, 'first': ref})).status_code == 404
    for ref in ('nd:../private', 'file:1', 'dz:no', 'nd:second', 'dz:2'):
        assert (await client.post(URL, json={**PAIR, 'first': ref})).status_code == 422
    outside = root.parent / 'secret.wav'
    outside.write_bytes(b'not public')
    (root / 'first.wav').symlink_to(outside)
    result = (await client.post(URL, json=PAIR)).json()
    assert result['notice'] and 'ticket' not in result and str(outside) not in str(result)


async def test_model_requires_both_scores_and_private_mode_never_queries_it(env, monkeypatch):
    client, _, _, _ = env
    calls = []

    async def axes(keys, names):
        calls.append(keys)
        return 'real', {'vocals': {keys[0]: 0.0, keys[1]: -0.11}, 'mood': {keys[1]: 0.4}}

    monkeypatch.setattr(compare.embedder, 'configured', lambda: True)
    monkeypatch.setattr(compare.wave, 'audio_contrasts', axes)
    response = (await client.post(URL, json=PAIR)).json()
    assert response['vocals'] == [0., -0.11] and 'mood' not in response and 'ticket' not in response
    private = (await client.post(URL, json={**PAIR, 'private_mode': True})).json()
    assert 'vocals' not in private and calls == [['nd:first', 'nd:second']]
