"""Real Hub/SQLite for browser regressions; only external providers are simulated.

Run from hub/. Every invocation owns a temporary library and never reads the deployment's .env.
The server binds loopback only. No test-only routes are installed in the production application.
"""
from __future__ import annotations

import asyncio
import hashlib
import json
import os
import sys
import tempfile
import wave
from contextlib import asynccontextmanager
from datetime import UTC, datetime, timedelta
from pathlib import Path

import httpx
import respx
import uvicorn
from cryptography.fernet import Fernet

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

ACCOUNTS = ("offline", "expiry", "alice", "bob", "handoff", "listener", "recovery", "seek", "pagination", "operator",
            "genre", "genre-embedded", "versions", "blocks", "fuzzy", "assistant-search", "compare-handoff",
            "variant", "smooth", "subscriptions")
RHYTHMS = (120, 96, 120)
PASSWORD = "browser-test-password"
ND = "http://navidrome.browser.test"


def navidrome(request: httpx.Request) -> httpx.Response:
    user = request.url.params.get("u", "")
    salt = request.url.params.get("s", "")
    token = hashlib.md5((PASSWORD + salt).encode()).hexdigest()
    if user not in ACCOUNTS or request.url.params.get("t") != token:
        return httpx.Response(200, json={"subsonic-response": {
            "status": "failed", "error": {"code": 40, "message": "Invalid credentials"}}})
    song = {"id": "browser-tone", "title": "Browser tone", "artist": "HomeMusic test",
            "album": "Browser regression", "duration": 120, "starred": "2026-01-01T00:00:00Z"}
    songs = [{**song, "id": f"pulse{i}", "title": f"Pulse {i}", "duration": 16,
              "starred": f"2026-01-0{4 - i}T00:00:00Z"} for i in range(1, 4)]
    starred = songs if user == "smooth" else [song] if user != "bob" else []
    song = next((t for t in songs if t["id"] == request.url.params.get("id")), song)
    endpoint = request.url.path.rsplit("/", 1)[-1].removesuffix(".view")
    responses = {
        "ping": {}, "getUser": {"user": {"username": user, "adminRole": user == "operator"}},
        "getStarred2": {"starred2": {"song": starred, "album": [], "artist": []}},
        "getSong": {"song": song}, "getAlbumList2": {"albumList2": {"album": []}},
        "getArtists": {"artists": {"index": []}}, "getPlaylists": {"playlists": {"playlist": []}},
        "scrobble": {}, "getScanStatus": {"scanStatus": {"scanning": False}},
    }
    if endpoint not in responses:
        raise AssertionError(f"Unexpected Navidrome endpoint: {endpoint}")
    return httpx.Response(200, json={"subsonic-response": {"status": "ok", **responses[endpoint]}})


async def genre_radios(request: httpx.Request) -> httpx.Response:
    # A slow catalog with no local matches gives the real Hub a pending classical/jazz session.
    if request.url.path in {"/genre/98/radios", "/genre/129/radios"}:
        await asyncio.sleep(5)
        return httpx.Response(404)  # A later test run must get a new slow lookup, not a cached empty catalog.
    return httpx.Response(200, json={"data": []})


def run(root: Path) -> None:
    os.environ.update({
        "MUSIC_ROOT": str(root / "music"), "DATA_DIR": str(root / "data"),
        "CONFIG_FILE": str(root / "config.yaml"), "STATIC_DIR": str(root / "no-static"),
        "NAVIDROME_URL": ND, "NAVIDROME_ADMIN_USER": "alice", "NAVIDROME_ADMIN_PASSWORD": PASSWORD,
        "HUB_SECRET_KEY": Fernet.generate_key().decode(), "DISABLE_BACKGROUND": "true",
        "LLM_API_KEY": "browser-test", "LLM_BASE_URL": "https://llm.browser.test/v1",
        "EMBEDDER_URL": "", "LASTFM_API_KEY": "", "SMTP_HOST": "",
        "WAVE_WAIT_S": "0.5",
        "AUDD_API_TOKEN": "browser-test",
        "OUTBOUND_PROXY": "", "OUTBOUND_PROXY_HOSTS": "", "PUBLIC_HUB_URL": "", "PUBLIC_MUSIC_URL": "",
    })
    from app import db
    from app.main import create_app
    from app.models import DownloadBatch, DownloadItem, Track, User
    from app.release_models import ArtistSubscription
    from app.security import encrypt

    app = create_app()
    original_lifespan = app.router.lifespan_context

    @asynccontextmanager
    async def lifespan(application):
        with respx.mock(assert_all_called=False, assert_all_mocked=True) as external:
            external.route(host="navidrome.browser.test").mock(side_effect=navidrome)
            external.post(host="api.audd.io").mock(return_value=httpx.Response(200, json={
                "status": "success", "result": {"artist": "HomeMusic test", "title": "Browser tone"},
            }))
            external.get(host="api.deezer.com", path__regex=r"^/genre/\d+/radios$").mock(side_effect=genre_radios)
            # Only the external language model/catalog are scripted; chat history, player and actions use the Hub.
            from tests.test_ai_agent import completion, tool_call

            def assistant(request: httpx.Request) -> httpx.Response:
                turn = json.loads(request.content)["messages"][-1]
                result = (completion("Нашёл записи.") if turn["role"] == "tool" else completion(calls=[
                    tool_call("list_library", q="Browser rock"),
                    tool_call("search_catalog", q="Browser finds", kind="track"),
                ]))
                return httpx.Response(200, json=result)

            external.post("https://llm.browser.test/v1/chat/completions").mock(side_effect=assistant)
            external.get(host="api.deezer.com", path="/search/track", params__contains={"q": "Browser finds"}).mock(
                return_value=httpx.Response(200, json={"data": [
                    {"id": 710, "title": "Browser single", "artist": {"name": "Browser band"}},
                    {"id": 711, "title": "Browser demo", "artist": {"name": "Browser band"}},
                ]}))
            artist = {"id": 151, "name": "Northern Lights"}
            album = {"id": 901, "artist": artist, "title": "Midnight Sun", "record_type": "album",
                     "release_date": datetime.now(UTC).date().isoformat()}
            for path, data in [("artist/151", artist), ("artist/151/albums", {"data": [album]}),
                               ("artist/151/top", {"data": []}), ("album/901", album),
                               ("album/901/tracks", {"data": []})]:
                external.get(host="api.deezer.com", path=f"/{path}").mock(return_value=httpx.Response(200, json=data))
            async with original_lifespan(application):
                library = root / "music" / "library"
                with wave.open(str(library / "tone.wav"), "wb") as audio:
                    audio.setparams((1, 2, 8000, 0, "NONE", "not compressed"))
                    audio.writeframes(b"\0\0" * 8000 * 120)
                (library / "rock.wav").hardlink_to(library / "tone.wav")
                from app.providers.base import Candidate
                from app.services import svc
                from tests.support import FakeProvider

                # The browser must actually decode the alternate source; no interception of Hub endpoints.
                url = "https://audio.browser.test/alternative.wav"
                external.get(url).mock(return_value=httpx.Response(
                    200, content=(library / "tone.wav").read_bytes(), headers={"content-type": "audio/wav"}))
                alt = Candidate(provider="hitmoz", provider_id="tone", artist="HomeMusic test",
                                title="Browser tone", duration_s=120, bitrate_kbps=128,
                                page_url="https://audio.browser.test/tone", download_url=url)
                providers = svc.providers
                upstream = httpx.AsyncClient()
                svc.providers = {"hitmoz": FakeProvider(cands=lambda q: [alt] if q.title == alt.title else [],
                                                       client=upstream)}
                async with db.session_scope() as session:
                    users = {}
                    for name in ACCOUNTS:
                        user = User(nd_username=name, nd_password_enc=encrypt(PASSWORD))
                        session.add(user)
                        await session.flush()
                        users[name] = user
                    session.add(Track(uid="browser-tone", path="tone.wav", nd_song_id="browser-tone",
                                      artist="HomeMusic test", title="Browser tone", duration_s=120,
                                      fingerprint="homemusic test|browser tone", codec="wav", source="upload"))
                    session.add(Track(uid="browser-rock", path="rock.wav", nd_song_id="browser-rock",
                                      artist="Genre test", title="Browser rock", genre="Rock", duration_s=120,
                                      fingerprint="genre test|browser rock", codec="wav", source="upload"))
                    from tests.test_rhythm import _A_MINOR, _C_MAJOR, _record

                    for i, bpm in enumerate(RHYTHMS, 1):
                        name = f"pulse{i}"
                        _record(library / f"{name}.wav", _C_MAJOR if bpm == 120 else _A_MINOR, bpm)
                        session.add(Track(uid=name, path=f"{name}.wav", nd_song_id=name, artist="HomeMusic test",
                                          title=f"Pulse {i}", duration_s=16, fingerprint=f"homemusic test|pulse {i}",
                                          codec="wav", source="upload"))
                    session.add(ArtistSubscription(user_id=users["subscriptions"].id, ref="dz:151", name=artist["name"],
                                                   subscribed_at=datetime.now(UTC).replace(tzinfo=None) - timedelta(days=2),
                                                   baseline_refs=[]))
                    for name, user in users.items():
                        batch = DownloadBatch(user_id=user.id, origin="search")
                        session.add(batch)
                        await session.flush()
                        # The oldest failure must remain discoverable beyond the former latest-200 cutoff.
                        total = 225 if name == "pagination" else 1
                        for number in range(total):
                            session.add(DownloadItem(user_id=user.id, batch_id=batch.id,
                                status="failed" if number == 0 else "done",
                                error="Source unavailable" if number == 0 else None,
                                query_json={"query": {"artist": name, "title": f"{name} download {number}"}}))
                try:
                    yield
                finally:
                    svc.providers = providers
                    await upstream.aclose()

    app.router.lifespan_context = lifespan
    uvicorn.run(app, host="127.0.0.1", port=18080, log_level="warning")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="homemusic-browser-") as directory:
        run(Path(directory))
