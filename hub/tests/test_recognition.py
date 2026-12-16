"""Authenticated, one-shot recognition. All AudD traffic is intercepted locally."""

from __future__ import annotations

import io
import wave
from datetime import timedelta
from email import policy
from email.parser import BytesParser

import httpx
import pytest

from app.api import recognition
from app.config import get_settings
from app.db import dispose, init_engine, session_scope
from app.main import create_app
from app.models import Session, User, utcnow
from app.security import hash_token
from tests.support import app_client

PATH = "/api/recognition"
AUDD = "https://api.audd.io/"
TOKEN = "private-audd-token"
HEADERS = {"Content-Type": "audio/wav", "X-HomeMusic-Consent": "audd"}
MATCH = {"artist": "Кино", "title": "Группа крови"}


@pytest.fixture
async def client(hub_env, db_file, monkeypatch):
    monkeypatch.setenv("AUDD_API_TOKEN", TOKEN)
    init_engine(db_file)
    try:
        async with session_scope() as session:
            for name in ("alice", "bob"):
                user = User(nd_username=name, nd_password_enc="unused")
                session.add(user)
                await session.flush()
                session.add(Session(id=hash_token(name), user_id=user.id, expires_at=utcnow() + timedelta(days=1)))
        async with app_client(create_app(), login=None) as client:
            client.cookies.set("hm_session", "alice")
            yield client
    finally:
        await dispose()


def _clip(frames=32_000):
    output = io.BytesIO()
    with wave.open(output, "wb") as wav:
        wav.setnchannels(1)
        wav.setsampwidth(2)
        wav.setframerate(16_000)
        wav.writeframes(b"\x01\x80" * frames)
    return output.getvalue()


async def _unread():
    pytest.fail("rejected request body was read")
    yield b""


async def test_auth_and_disabled_recognition_precede_body_read(client, respx_mock, monkeypatch):
    client.cookies.clear()
    assert (await client.get(PATH)).status_code == 401
    assert (await client.post(PATH, headers=HEADERS, content=_unread())).status_code == 401
    client.cookies.set("hm_session", "alice")
    monkeypatch.setattr(get_settings(), "audd_api_token", "  ")
    assert (await client.get(PATH)).json() == {"enabled": False}
    assert (await client.post(PATH, headers=HEADERS, content=_unread())).status_code == 503
    assert not respx_mock.calls


@pytest.mark.parametrize("frames", [32_000, 160_000])
async def test_only_consented_clip_reaches_audd_and_only_match_returns(client, respx_mock, frames):
    clip = _clip(frames)

    async def upload():
        yield clip[:17]
        yield clip[17:]

    async def audd(request):
        assert str(request.url) == AUDD
        assert "cookie" not in request.headers and "authorization" not in request.headers
        body = await request.aread()
        message = BytesParser(policy=policy.default).parsebytes(
            b"Content-Type: " + request.headers["content-type"].encode() + b"\r\n\r\n" + body
        )
        parts = {part.get_param("name", header="content-disposition"): part for part in message.iter_parts()}
        assert parts.keys() == {"api_token", "file"}
        assert parts["api_token"].get_payload(decode=True) == TOKEN.encode()
        assert parts["file"].get_content_type() == "audio/wav"
        assert parts["file"].get_payload(decode=True) == clip
        return httpx.Response(200, json={"status": "success", "result": {**MATCH, "song_link": TOKEN}})

    route = respx_mock.post(AUDD).mock(side_effect=audd)
    assert (await client.get(PATH)).json() == {"enabled": True}
    response = await client.post(PATH, content=upload(), headers=HEADERS)
    assert response.status_code == 200 and response.json() == MATCH
    assert response.headers["cache-control"] == "no-store"
    # A prior consent is never permission for a new clip, even on the same session.
    for headers, status in [({"Content-Type": "audio/wav"}, 403),
                            ({**HEADERS, "X-HomeMusic-Consent": "yes"}, 403),
                            ({**HEADERS, "Content-Type": "audio/webm"}, 415)]:
        assert (await client.post(PATH, headers=headers, content=_unread())).status_code == status
    assert route.call_count == 1


async def test_check_declared_and_streamed_sizes_before_forwarding(client, respx_mock):
    largest = _clip(160_000)

    async def oversized():
        yield largest
        yield b"x"
        pytest.fail("oversized stream drained")

    declared = {**HEADERS, "Content-Length": str(len(largest) + 1)}
    assert (await client.post(PATH, headers=declared, content=_unread())).status_code == 413
    for headers in (HEADERS, {**HEADERS, "Content-Length": "64044"}):
        assert (await client.post(PATH, headers=headers, content=oversized())).status_code == 413
    assert not respx_mock.calls


async def test_noncanonical_or_short_wav_never_leaves_hub(client, respx_mock):
    clip = _clip()
    for invalid in (_clip(31_999), clip + b"xx", clip[:36] + b"LIST" + clip[40:],
                    clip[:22] + b"\x02" + clip[23:], clip[:24] + b"\x44\xac" + clip[26:],
                    clip[:34] + b"\x08" + clip[35:]):
        response = await client.post(PATH, headers=HEADERS, content=invalid)
        assert response.status_code == 400
    assert not respx_mock.calls


async def test_no_match_is_not_a_provider_error(client, respx_mock):
    route = respx_mock.post(AUDD)
    for result in (None, []):
        route.respond(json={"status": "success", "result": result})
        assert (await client.post(PATH, headers=HEADERS, content=_clip())).status_code == 404


@pytest.mark.parametrize("upstream,status", [
    (httpx.Response(307, headers={"Location": "https://elsewhere.invalid/"}), 502),
    (httpx.Response(429, text=TOKEN), 502),
    (httpx.Response(200, json={"status": "error", "error": {"error_message": TOKEN}}), 502),
    (httpx.Response(200, json={"status": "success", "result": {**MATCH, "title": TOKEN}}), 502),
    (httpx.Response(200, json={"status": "success", "result": {**MATCH, "artist": "  "}}), 502),
    (httpx.Response(200, text="not json"), 502),
    (httpx.Response(200, json={"status": "success", "result": MATCH, "large": "x" * 65536}), 502),
    (httpx.ReadTimeout(TOKEN), 504),
    (httpx.ConnectError(TOKEN), 502),
])
async def test_provider_failures_are_private_and_not_retried(client, respx_mock, upstream, status, caplog):
    route = respx_mock.post(AUDD)
    if isinstance(upstream, Exception):
        route.mock(side_effect=upstream)
    else:
        route.mock(return_value=upstream)
    response = await client.post(PATH, headers=HEADERS, content=_clip())
    assert response.status_code == status and route.call_count == 1
    assert TOKEN not in response.text and TOKEN not in caplog.text


async def test_parallel_and_minute_limits_are_per_account_and_expire(client, respx_mock, monkeypatch):
    now = 0
    monkeypatch.setattr(recognition, "monotonic", lambda: now)
    route = respx_mock.post(AUDD).respond(json={"status": "success", "result": MATCH})
    clip = _clip()

    async def upload():
        assert (await client.post(PATH, headers=HEADERS, content=_unread())).status_code == 429
        yield clip

    assert (await client.post(PATH, headers=HEADERS, content=upload())).status_code == 200
    for _ in range(5):
        assert (await client.post(PATH, headers=HEADERS, content=clip)).status_code == 200
    assert (await client.post(PATH, headers=HEADERS, content=_unread())).status_code == 429
    assert route.call_count == 6
    client.cookies.set("hm_session", "bob")
    assert (await client.post(PATH, headers=HEADERS, content=clip)).status_code == 200
    client.cookies.set("hm_session", "alice")
    now += 60
    assert (await client.post(PATH, headers=HEADERS, content=clip)).status_code == 200
