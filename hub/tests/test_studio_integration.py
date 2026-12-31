"""Cross-feature behavior: global priority, account-bound recommendations and neutral fallback."""
import asyncio

import pytest

from app import recommendations, resources
from app.jobs import queue
from app.mixes import build, moments, wave
from tests.test_dna import audio, choice  # noqa: F401
from tests.test_insights import hub  # noqa: F401
from tests.test_wave import cand, profile, state


async def test_activity_is_not_a_play_and_resource_history_is_admin_only(hub, monkeypatch):  # noqa: F811
    resources.reset()
    client = hub['user']
    assert (await client.get('/api/resources')).status_code == 403
    sent = asyncio.Event()
    reports = []

    async def playback(self, ttl):
        reports.append(ttl)
        sent.set()

    async def health(self):
        return {'state': 'idle', 'resources': {'rss_bytes': 45678, 'path': '/private/music'}}

    monkeypatch.setattr(resources.embedder, 'configured', lambda: True)
    monkeypatch.setattr(resources.embedder.EmbedderClient, 'playback', playback)
    monkeypatch.setattr(resources.embedder.EmbedderClient, 'health', health)
    task = asyncio.create_task(resources.monitor())
    try:
        await asyncio.sleep(0)
        for _ in range(3):
            ping = await client.post('/api/resources/activity')
            assert ping.status_code == 200
        await asyncio.wait_for(sent.wait(), 2)
        assert len(reports) == 1 and 0 < reports[0] <= resources.TTL
        assert queue.background_slots() <= 1
        response = await hub['admin'].get('/api/resources')
        assert response.json()['history'][-1]['analysis']['rss_bytes'] == 45678
        assert '/private/music' not in response.text and 'anna' not in response.text
    finally:
        task.cancel()
        await asyncio.gather(task, return_exceptions=True)
        resources.reset()
    assert not resources.active()


async def test_live_preferences_rerank_aliases_but_never_supply_missing_exact_evidence(hub, audio):  # noqa: F811
    uid = hub['ids']['anna']
    a, b = cand(100), cand(200)
    a.nd_song_id, b.nd_song_id = 'ndK', 'ndM'
    span = moments.Span('ndK', 10, 25)
    await moments.update(uid, span, {'nd_song_id': 'ndK', 'start_s': 10, 'end_s': 25, 'weights': {'nd:ndM': .1}})
    client = hub['user']
    await client.put('/api/dna', json={'axes': {'melody': choice(100)}})
    audio.respond(json={'model': 'muq', 'contrasts': {'melody': {'nd:ndK': -.8, 'nd:ndM': .9}}})
    pool = [a, b]
    await build.personalize(uid, pool)
    for c in pool:
        build.apply_score(c, {'ytm_radio': 1}, None)
    assert build.select_songs(pool, 'normal', 1, 0, 1)[0] == [b]
    assert wave.pick(state(a, b), profile(), 'normal', {}, n=1) == [b]
    assert not build.select_songs(pool, 'exact', 1, 0, 1)[0]
    why = ' '.join(recommendations.explain_candidate(b))
    assert 'фрагмент' in why and 'ДНК' in why
    # The same instances can survive multiple rankings in a live wave.
    await moments.update(uid, span)
    await client.delete('/api/dna')
    await build.personalize(uid, pool)
    assert build.score(a, {}) == pytest.approx(build.score(b, {}))
    assert audio.call_count == 1
