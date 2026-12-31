import asyncio

from fastapi import APIRouter, Depends, HTTPException, Response

from app.auth import current_user
from app.mixes import blend, dna, embedder, journey
from app.models import User

router = APIRouter(prefix="/api/blend", tags=["recommendations"])
_slots = asyncio.Semaphore(2)


@router.post("")
async def match(body: blend.Request, response: Response, user: User = Depends(current_user)):
    response.headers["Cache-Control"] = "no-store"
    if _slots.locked():
        raise HTTPException(429, "Сейчас идёт другой подбор. Повторите запрос через несколько секунд.")
    try:
        async with _slots, asyncio.timeout(18):
            return await blend.build(user.id, body)
    except journey.Impossible as exc:
        raise HTTPException(422, str(exc)) from exc
    except dna.Unavailable as exc:
        raise HTTPException(503, str(exc)) from exc
    except embedder.EmbedderSpaceExpired as exc:
        raise HTTPException(503, "Состав библиотеки изменился. Повторите подбор.") from exc
    except (embedder.EmbedderDown, TimeoutError) as exc:
        raise HTTPException(503, "Аудиоанализ недоступен. Попробуйте позже.") from exc
