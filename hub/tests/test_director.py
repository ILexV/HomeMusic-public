"""The assistant previews only real, playable tracks, even when the models are unavailable."""
from datetime import datetime, timedelta

import pytest
import respx
from sqlalchemy import select

from tests.support import app_client

ARTIST = "Хочу что-нибудь похожее на 50 Cent, с глубоким басом, спокойным битом, без слишком агрессивного вокала."
DRIVE = ("Собери мне два часа музыки для вечерней поездки. Начни со спокойной электроники, потом постепенно "
         "переходи к энергичной музыке. Без песен, которые я слушал на этой неделе.")
URL = "/api/assistant/director"
NOW = datetime(2026, 7, 8, 18)


@pytest.fixture
async def env(hub_env, monkeypatch):
    from app.ai import director
    from app.config import get_settings
    from app.db import session_scope
    from app.main import create_app
    from app.models import User

    monkeypatch.setattr(director, "utcnow", lambda: NOW)
    monkeypatch.setattr(get_settings(), "timezone", "Europe/Moscow")
    app = create_app()
    async with app.router.lifespan_context(app):
        with respx.mock(assert_all_called=False) as mock:
            mock.route(host="navidrome.test").respond(200, json={"subsonic-response": {
                "status": "ok", "version": "1.16.1", "user": {"adminRole": False}}})
            async with app_client(app) as client:
                async with session_scope() as s:
                    me = await s.scalar(select(User))
                    other = User(nd_username="other", nd_password_enc="unused")
                    s.add(other)
                    await s.flush()
                yield client, me.id, other.id


def track(key, artist, title, genre, *, duration=600, dz=None):
    from app.matching.normalize import fingerprint
    from app.models import Track

    return Track(uid=key, path=f"library/{key}.mp3", nd_song_id=key, deezer_track_id=dz, artist=artist,
                 title=title, genre=genre, duration_s=duration, fingerprint=fingerprint(artist, title))


async def test_drive_orders_two_hours_and_excludes_only_my_current_local_week(env):
    from app.ai.director import week_start
    from app.db import session_scope
    from app.models import PlayEvent

    client, me, other = env
    # Monday 00:00 local, including a weekend with a DST transition.
    assert week_start(datetime(2026, 3, 29, 22, 30), "Europe/Berlin") == datetime(2026, 3, 29, 22)
    monday = week_start(NOW, "Europe/Moscow")
    async with session_scope() as s:
        for key in "abcdef":
            s.add(track(key, f"Artist {key}", f"Calm {key}", "Electronic"))
        for key in "ghijkl":
            s.add(track(key, f"Artist {key}", f"Energetic {key}", "Rock"))
        s.add(track("heard", "Known", "Calm intro", "Electronic", dz="72"))
        s.add(track("unknown", "No timing", "Calm unknown", "Electronic", duration=None))
        for user_id, key, ref, when in [(me, None, "dz:72", monday), (other, "a", None, NOW),
                                        (me, "b", None, monday - timedelta(seconds=1))]:
            s.add(PlayEvent(user_id=user_id, event_id=ref or key, kind="finish", ts=when, received_at=when,
                            nd_song_id=key, ref=ref, client="desktop", position_s=600))
    result = await client.post(URL, json={"text": DRIVE})
    assert result.status_code == 200, result.text
    data = result.json()
    assert data["duration_s"] == data["target_s"] == 7200
    songs = data["tracks"]
    assert {t["nd_song_id"] for t in songs[:6]} == set("abcdef")
    assert {t["nd_song_id"] for t in songs[6:]} == set("ghijkl")
    assert all(t["phase"].startswith("1. Спокойно") for t in songs[:6])
    assert all(t["phase"].startswith("2. Энергично") for t in songs[6:])
    assert "понедельника" in " ".join(data["notes"])
    assert "Аудиоанализ недоступен" in " ".join(data["notes"])


async def test_assistant_artist_uses_real_neighbors_and_filters_harsh_voice(env, monkeypatch):
    from app.catalog.models import SearchResults
    from app.config import get_settings
    from app.db import session_scope
    from app.models import DownloadItem
    from app.services import svc
    from tests.support import FakeDeezer

    class Catalog(FakeDeezer):
        async def search(self, q, **kwargs):
            return SearchResults(artists=[self.artist("15", "50 Cent")])

        async def get_artist_related(self, id_):
            return [self.artist("16", "G-Unit")]

    client, _, _ = env
    monkeypatch.setattr(get_settings(), "embedder_url", "http://audio.test")
    async with session_scope() as s:
        s.add_all([track("seed", "50 Cent", "Reference", "Rap"), track("soft", "G-Unit", "Quiet", "Rap"),
                   track("sound", "Other", "Twin", "Rap"), track("loud", "G-Unit", "Loud", "Rap"),
                   track("unrelated", "Somebody", "Else", "Pop")])
    geometry = {"model": "MuQ", "space_id": "snapshot", "dim": 2,
                "diagnostics": {"available": 5, "zero_residual": [], "invalid": []}, "missing": []}
    with respx.mock() as audio, monkeypatch.context() as patch:
        patch.setattr(svc, "deezer", Catalog())
        audio.post("http://audio.test/v2/profile").respond(200, json={**geometry, "negatives": [], "facets": [
            {"id": "seed", "center": [1, 0], "weight": 1, "members": ["nd:seed"]}]})
        keys = ["seed", "soft", "sound", "loud", "unrelated"]
        audio.post("http://audio.test/v2/similarity").respond(200, json={**geometry, "results": [
            {"key": f"nd:{k}", "pos": val, "neg": 0, "score": val}
            for k, val in zip(keys, [1, .1, .8, .4, .01], strict=True)]})

        def scores(request):
            import json

            import httpx

            body = json.loads(request.content)
            if "shouted" in body["text"]:
                values = [0, 0, 0, .9, .1]
            elif "deep powerful sub bass" in body["text"] and "relaxed beat" in body["text"]:
                values = [.1, .8, .9, 1, .2]
            else:
                values = [.1] * 5
            return httpx.Response(200, json={"model": "MuQ", "results": [
                {"key": f"nd:{k}", "sim": v} for k, v in zip(keys, values, strict=True)]})

        audio.post("http://audio.test/text").mock(side_effect=scores)
        response = await client.post("/api/assistant/chat", json={"messages": [{"role": "user", "content": ARTIST}]})
    assert response.status_code == 200, response.text
    result = response.json()
    assert [t["nd_song_id"] for t in result["tracks"]] == ["sound", "soft", "seed"]
    assert "Не хватает" in result["reply"] and "вокала" in result["reply"]
    assert not result["actions"] and not result["done"]
    async with session_scope() as s:
        assert await s.scalar(select(DownloadItem.id)) is None


async def test_prose_becomes_a_gradual_progression_with_only_library_tracks(env, monkeypatch):
    import json

    import httpx

    from app.ai import llm
    from app.config import get_settings
    from app.db import session_scope
    from app.mixes.wave import PREFERENCE_PROMPTS

    client, _, _ = env
    async with session_scope() as s:
        for key in ("dawn", "noon", "sunset", "night"):
            s.add(track(key, key, key, "Piano", duration=300))

    async def plan(self, **kwargs):
        # The model infers the form but cannot replace the explicit duration or supply an unrelated artist.
        return ({"minutes": 180, "artist": "Imagined", "parts": [
            {"energy": "calm", "sound": "sparse piano"}, {"energy": "energetic", "sound": "rhythmic piano"}]},
                llm.LLMUsage())

    monkeypatch.setattr(llm, "configured", lambda: True)
    monkeypatch.setattr(llm.LLMClient, "call_tool", plan)
    monkeypatch.setattr(get_settings(), "embedder_url", "http://audio.test")

    def contrast(request):
        text = json.loads(request.content)["text"]
        low, high = PREFERENCE_PROMPTS["energy"]
        slope = -1 if text == low else 1 if text == high else 0
        return httpx.Response(200, json={"model": "MuQ", "results": [
            {"key": f"nd:{key}", "sim": value * slope} for key, value in
            (("noon", -.1), ("dawn", -.6), ("night", .7), ("sunset", .3), ("nonexistent", 1))]})

    with respx.mock() as audio:
        audio.post("http://audio.test/text").mock(side_effect=contrast)
        result = await client.post(URL, json={"text": "От робких нот пианино до фейерверка аккордов на 20 минут."})
    assert result.status_code == 200, result.text
    assert result.json()["target_s"] == 1200
    assert [t["nd_song_id"] for t in result.json()["tracks"]] == ["dawn", "noon", "sunset", "night"]


async def test_untrusted_model_cannot_inject_tracks_or_clear_constraints_and_is_billed(env, monkeypatch):
    from app.ai import llm
    from app.db import session_scope
    from app.models import AiUsage, AssistantDailyUsage

    client, me, _ = env
    async with session_scope() as s:
        s.add(track("song", "Real", "Calm coast", "Electronic"))

    async def bad_plan(self, **kwargs):
        return ({"parts": [{}], "tracks": [{"ref": "dz:777", "title": "Fabrication"}]},
                llm.LLMUsage(tokens_in=123, tokens_out=10, cost_usd=.01))

    monkeypatch.setattr(llm, "configured", lambda: True)
    monkeypatch.setattr(llm.LLMClient, "call_tool", bad_plan)
    assert (await client.post(URL, json={"text": "  "})).status_code == 422
    result = (await client.post(URL, json={"text": DRIVE})).json()
    assert [t["ref"] for t in result["tracks"]] == ["nd:song"]
    assert result["target_s"] == 7200 and result["duration_s"] == 600
    assert "ключевые слова" in " ".join(result["notes"])
    async with session_scope() as s:
        assert await s.scalar(select(AiUsage.tokens_in).where(AiUsage.user_id == me)) == 123
        assert await s.scalar(select(AssistantDailyUsage.messages).where(AssistantDailyUsage.user_id == me)) == 1
