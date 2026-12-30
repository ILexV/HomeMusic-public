"""Discovery must use this account's evidence and never widen a strict request."""
from datetime import timedelta
from unittest.mock import AsyncMock

import pytest
from sqlalchemy import func, select

from app import listen
from app.api.schemas import TrackOut
from app.config import get_settings
from app.db import session_scope
from app.mixes import affinity, build, discovery, embedder, neighbors, rhythm, sources, wave
from app.mixes.taste import TasteTrack, artist_key, build_profile
from app.mixes.taste_math import V2Profile
from app.models import DownloadItem, PlayEvent, User, WaveItem, WaveSession, utcnow
from app.recommendation_policy import Policy
from tests.support import app_client
from tests.test_mixes import add_event, add_track, env, new_track  # noqa: F401


async def _mark(user, n, kind='like'):
    now = utcnow()
    async with session_scope() as s:
        s.add(PlayEvent(user_id=user, event_id=f'{kind}:{n}', ts=now, received_at=now, kind=kind, client='desktop',
                        target_type='track', ref=f'dz:{n}', target_data={'artist': f'Свой {n}', 'title': f'Песня {n}'}))


@pytest.fixture
async def music(env, monkeypatch):  # noqa: F811
    monkeypatch.setattr(get_settings().cfg.mixes, 'taste_model', 'v2')
    for n in range(1, 7):
        await add_track(n, music=env['music'])
    await _mark(env['admin'], 1)
    await add_event(env['admin'], 'finish', nd='nd3', at=utcnow() - timedelta(days=1600))

    def hit(n):
        return sources.Hit(f'Свой {n}', f'Песня {n}', 200)

    async def radio(artist, title):
        return [hit(1), hit(4), hit(2), hit(3), hit(5)] if title == 'Песня 1' else [hit(6)]

    monkeypatch.setattr(sources, 'ytm_radio', radio)
    monkeypatch.setattr(sources, 'yandex_similar', AsyncMock(return_value=[hit(4)]))
    monkeypatch.setattr(sources, 'lastfm_configured', lambda: False)
    vectors = {'nd:nd1': [1., 0.], 'nd:nd2': [.8, .6], 'nd:nd3': [1., 0.], 'nd:nd4': [0., 1.]}

    async def measured(p, candidates, likes, extra_keys=()):
        return vectors

    monkeypatch.setattr(affinity, 'measure', measured)
    return env['client'], vectors


async def test_provider_agreement_cannot_override_sound_and_likes_refresh_is_isolated(music, env, monkeypatch):  # noqa: F811
    client, vectors = music
    for name in ('prepare_full', 'warm_light', 'prefetch', 'choose'):
        monkeypatch.setattr(listen, name, lambda *a, **kw: pytest.fail('browsing requested audio'))
    monkeypatch.setattr(rhythm, 'analyze', lambda *a: pytest.fail('browsing started audio analysis'))
    similar = (await client.get('/api/wave/similar?ref=nd:nd1')).json()
    assert similar[0]['ref'] == 'dz:3'
    assert similar[0]['similarity']['sound'] == pytest.approx(1.)
    assert similar[0]['inspiration'] == 'Свой 1 — Песня 1'
    assert similar[0]['similarity']['sources'] == ['YouTube Music']
    assert {t['ref'] for t in similar} == {'dz:2', 'dz:3', 'dz:4', 'dz:5'}
    url = '/api/wave/liked?mode=exact'
    exact = (await client.get(url)).json()
    assert [t['ref'] for t in exact] == ['dz:2']  # exclude a play older than the profile, no missing or orthogonal audio
    assert exact[0]['similarity']['sound'] == pytest.approx(.8)
    async with app_client(env['app'], login=('another', 'otherpw')) as other:
        assert (await other.get(url)).json() == []
    await _mark(env['admin'], 2)
    vectors['nd:nd6'] = [.8, .6]
    fresh = (await client.get(url)).json()
    assert [t['ref'] for t in fresh] == ['dz:6', 'dz:4']
    assert fresh[0]['inspiration'] == 'Свой 2 — Песня 2'
    await _mark(env['admin'], 2, 'unlike')
    vectors.clear()
    assert (await client.get(url)).json() == []
    normal = (await client.get('/api/wave/liked')).json()
    assert normal and all(t['similarity']['sound'] is None and t['explanation'] for t in normal)
    assert not any('звучан' in ' '.join(t['explanation']) for t in normal)
    assert (await client.get('/api/wave/liked?mode=discover')).status_code == 422
    async with session_scope() as s:
        for model in (DownloadItem, WaveSession, WaveItem):
            assert not await s.scalar(select(func.count()).select_from(model))
    assert not env['nd'].writes


async def test_exact_mix_and_wave_skip_heard_even_if_only_one_new_song_remains(music, env, monkeypatch):  # noqa: F811
    client, _ = music
    async with session_scope() as s:
        p = await build_profile(s, await s.get(User, env['admin']), model='v2')
    rows = [new_track(i).model_copy(update={'title': f'Песня {i}', 'artist': f'Свой {i}'}) for i in range(1, 6)]
    built = await build.build(p, 'exact', gens={'ytm_radio': AsyncMock(return_value=rows)})
    assert [c.track.ref for c in built.active] == ['dz:2'] and not built.reserve
    assert built.active[0].features()['score_parts']['inspiration'] == 'Свой 1 — Песня 1'
    assert 'Свой 1 — Песня 1' in ' '.join(built.active[0].explanation)
    assert (await client.put('/api/mixes/settings', json={'mode': 'exact'})).json()['mode'] == 'exact'

    async def ready(user_id, expected, **kwargs):
        assert set(expected) == {'nd:nd2'}
        return {key: 'ready' for key in expected}

    monkeypatch.setattr(listen, 'prepare_wave', ready)
    monkeypatch.setattr(listen, 'warm_light', lambda *_: None)
    response = await client.post('/api/wave/start', json={'preferences': {'discovery': 'familiar'}})
    assert response.status_code == 200, response.text
    assert [t['ref'] for t in response.json()['tracks']] == ['dz:2']
    assert response.json()['mode'] == 'exact'
    await wave.settle(response.json()['session_id'])


async def test_acoustic_recall_finds_an_analyzed_recording_without_provider_hits(music, monkeypatch):
    client, vectors = music
    monkeypatch.setattr(sources, 'ytm_radio', AsyncMock(return_value=[]))
    monkeypatch.setattr(sources, 'yandex_similar', AsyncMock(return_value=[]))
    monkeypatch.setattr(embedder, 'configured', lambda: True)
    space = dict(model='measured', space_id='one', dim=2, missing=[],
                 diagnostics={'available': 4, 'zero_residual': [], 'invalid': []})
    monkeypatch.setattr(embedder.EmbedderClient, 'profile_v2', AsyncMock(return_value=embedder.GeometryProfile(
        **space, facets=[], negatives=[])))
    monkeypatch.setattr(embedder.EmbedderClient, 'vectors_v2', AsyncMock(return_value=embedder.CenteredVectors(
        **space, vectors={'nd:nd1': vectors['nd:nd1']})))

    # A familiar recording outside the profile window would fill the only shortlist slot.
    monkeypatch.setattr(neighbors, '_SHORTLIST', 1)

    async def nearby(self, keys, profile):
        assert 'nd:nd2' in keys and 'nd:nd1' not in keys
        assert profile.facets[0].center == [1, 0]
        results = [dict(key=k, pos=value, neg=0, score=value)
                   for k, value in [('nd:nd3', 1.), ('nd:nd2', .8)] if k in keys]
        return embedder.GeometrySimilarity(**space, results=results)

    monkeypatch.setattr(embedder.EmbedderClient, 'similarity_v2', nearby)
    rows = (await client.get('/api/wave/liked?mode=exact')).json()
    assert [t['ref'] for t in rows] == ['dz:2']
    assert rows[0]['similarity']['sources'] == []
    normal = (await client.get('/api/wave/liked')).json()
    assert [t['ref'] for t in normal] == ['dz:3']


async def test_direction_and_measured_clues_require_recording_evidence(monkeypatch):
    t = TasteTrack('dz:1', 'dz:1', artist='Север', title='Река', liked=True, score=3)
    p = V2Profile(1, utcnow(), tracks={t.key: t})
    p.geometry = embedder.GeometryProfile(model='real', space_id='direction', dim=2, missing=[], negatives=[],
        diagnostics={'available': 2, 'zero_residual': [], 'invalid': []},
        facets=[dict(id='changes', members=[t.key], center=[1., 0.], weight=1.)])
    c = build.Cand(new_track(2), {'ytm_radio': 0, 'yandex_similar': 0})
    vectors = {c.key: [.8, .6], t.key: [1., 0.]}
    monkeypatch.setattr(affinity, 'directional_weights', AsyncMock(return_value={artist_key('Север'): {'ytm_radio': .9}}))
    await affinity.attach(p, [c], vectors, [t])
    build.apply_score(c, {'ytm_radio': 1., 'yandex_similar': 1.}, p)
    assert c.generator == 'yandex_similar' and c.parts['direction'] == artist_key('Север')
    m = discovery._rank(c, p, [t], {}, {}, vectors, Policy(), False, True)
    row = TrackOut(**c.track.model_dump())
    tempo = {t.key: rhythm.Rhythm(120., '3A', (), .4), c.key: rhythm.Rhythm(122., '3A', (), .41)}
    text = ' '.join(discovery._describe(m, row, tempo, {t.key: (.12, .1), c.key: (.13, .1)}).explanation)
    assert all(word in text for word in ('энергичное', 'вокал', 'тональность', '120 и 122 BPM'))
    assert not any('вокал' in x for x in discovery._describe(m, row, {}, {t.key: (.12, .1)}).explanation)
    p.geometry = None
    await affinity.attach(p, [c], {}, [t])
    assert not c.direction and not c.inspiration and not c.direction_weights
