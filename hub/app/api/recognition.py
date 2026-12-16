"""Recognize a consented microphone clip in memory. Never choose a recording or start a download."""

from __future__ import annotations

import asyncio
import json
import struct
from collections import deque
from contextlib import contextmanager
from io import BytesIO
from time import monotonic

import httpx
from fastapi import APIRouter, Depends, HTTPException, Request, Response
from pydantic import BaseModel, ConfigDict
from starlette.requests import ClientDisconnect

from app.auth import current_user
from app.config import get_settings
from app.models import User
from app.net import make_client

router = APIRouter(prefix="/api/recognition", tags=["recognition"])

_SAMPLE_RATE = 16_000
_BYTES_PER_SECOND = 2 * _SAMPLE_RATE
_HEADER = struct.Struct("<4sI8sIHHIIHH4sI")
_MAX_BYTES = _HEADER.size + 10 * _BYTES_PER_SECOND
_TOO_LONG = "Фрагмент должен быть не длиннее 10 секунд"
_UNAVAILABLE = "Сервис распознавания недоступен. Попробуйте позже"


class Recognition(BaseModel):
    # Leave room for a separator in the Hub's 512-character search query.
    model_config = ConfigDict(str_strip_whitespace=True, str_min_length=1, str_max_length=254)
    artist: str
    title: str


class RecognitionLimits:
    """Per Hub process. No waiting queue, no persisted history or discarded clips held in memory."""

    def __init__(self) -> None:
        self._active: set[int] = set()
        self._recent: deque[tuple[float, int]] = deque()

    @contextmanager
    def reserve(self, user_id: int):
        # Check and reserve without yielding to another request on the event loop.
        if user_id in self._active or len(self._active) >= 4:
            raise HTTPException(429, "Распознавание уже идёт. Попробуйте чуть позже")
        now = monotonic()
        while self._recent and now - self._recent[0][0] >= 60:
            self._recent.popleft()
        if len(self._recent) >= 30 or sum(uid == user_id for _, uid in self._recent) >= 6:
            raise HTTPException(429, "Слишком много попыток распознавания. Подождите минуту")
        self._recent.append((now, user_id))
        self._active.add(user_id)
        try:
            yield
        finally:
            self._active.remove(user_id)


async def _read_clip(request: Request, clip: BytesIO) -> None:
    declared = None
    if (length := request.headers.get("content-length")) is not None:
        try:
            declared = int(length)
        except ValueError:
            raise HTTPException(400, "Некорректный Content-Length") from None
        if not length.isdigit():
            raise HTTPException(400, "Некорректный Content-Length")
        if declared > _MAX_BYTES:
            raise HTTPException(413, _TOO_LONG)
    try:
        async with asyncio.timeout(15):
            async for chunk in request.stream():
                if clip.tell() + len(chunk) > _MAX_BYTES:
                    raise HTTPException(413, _TOO_LONG)
                clip.write(chunk)
    except TimeoutError:
        raise HTTPException(408, "Не успели получить запись. Попробуйте ещё раз") from None
    except ClientDisconnect:
        raise HTTPException(400, "Передача записи прервана") from None

    size = clip.tell()
    if declared is not None and size != declared:
        raise HTTPException(400, "Размер записи не совпадает с Content-Length")
    pcm_size = size - _HEADER.size
    if pcm_size < 2 * _BYTES_PER_SECOND:
        raise HTTPException(400, "Нужен фрагмент длиной не менее 2 секунд")
    # Only a canonical 44-byte header followed by whole samples; no metadata, extra chunks or trailing bytes.
    header = _HEADER.pack(
        b"RIFF", size - 8, b"WAVEfmt ", 16, 1, 1, _SAMPLE_RATE, _BYTES_PER_SECOND, 2, 16, b"data", pcm_size
    )
    if pcm_size % 2 or clip.getbuffer()[:_HEADER.size] != header:
        raise HTTPException(400, "Нужна запись WAV: моно, 16 кГц, PCM 16 бит")
    clip.seek(0)


async def _identify(clip: BytesIO, token: str) -> Recognition:
    # Only one billable request, never replay the token or clip across a redirect.
    try:
        async with asyncio.timeout(12), make_client(headers={"Accept-Encoding": "identity"}, timeout=10) as client:
            async with client.stream(
                "POST", "https://api.audd.io/", follow_redirects=False,
                data={"api_token": token}, files={"file": ("clip.wav", clip, "audio/wav")},
            ) as response:
                encoding = response.headers.get("content-encoding", "identity").lower()
                if response.status_code != 200 or encoding != "identity":
                    raise HTTPException(502, _UNAVAILABLE)
                body = bytearray()
                async for chunk in response.aiter_bytes():
                    if len(body) + len(chunk) > 64 * 1024:
                        raise HTTPException(502, _UNAVAILABLE)
                    body.extend(chunk)
        match json.loads(body):
            case {"status": "success", "result": None | []}:
                raise HTTPException(404, "Не удалось узнать трек. Попробуйте другой фрагмент")
            case {"status": "success", "result": result}:
                track = Recognition.model_validate(result)
                if all(value.isprintable() and token not in value for value in (track.artist, track.title)):
                    return track
    except (TimeoutError, httpx.TimeoutException):
        raise HTTPException(504, "Сервис распознавания не ответил вовремя. Попробуйте ещё раз") from None
    except (httpx.HTTPError, httpx.InvalidURL, ValueError, RecursionError):
        # Provider errors and invalid responses can contain echoed credentials.
        raise HTTPException(502, _UNAVAILABLE) from None
    raise HTTPException(502, _UNAVAILABLE)


@router.get("", response_model=dict[str, bool])
async def recognition_status(response: Response, user: User = Depends(current_user)):
    response.headers["Cache-Control"] = "no-store"
    return {"enabled": bool(get_settings().audd_api_token.strip())}


@router.post("", response_model=Recognition, openapi_extra={
    "parameters": [{"in": "header", "name": "X-HomeMusic-Consent", "required": True,
                    "schema": {"type": "string", "enum": ["audd"]}}],
    "requestBody": {"required": True, "content": {"audio/wav": {"schema": {"type": "string", "format": "binary"}}}},
})
async def recognize(request: Request, response: Response, user: User = Depends(current_user)):
    token = get_settings().audd_api_token.strip()
    if not token:
        raise HTTPException(503, "Распознавание музыки не настроено на сервере")
    if request.headers.getlist("x-homemusic-consent") != ["audd"]:
        raise HTTPException(403, "Нужно согласие на отправку этого фрагмента в AudD")
    media_type = request.headers.get("content-type", "").partition(";")[0].strip().lower()
    if media_type != "audio/wav" or request.headers.get("content-encoding", "identity").lower() != "identity":
        raise HTTPException(415, "Ожидается запись в формате audio/wav")
    response.headers["Cache-Control"] = "no-store"
    with request.app.state.recognition_limits.reserve(user.id), BytesIO() as clip:
        await _read_clip(request, clip)
        return await _identify(clip, token)
