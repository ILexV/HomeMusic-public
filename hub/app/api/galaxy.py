"""On-demand, read-only projection of library recordings for the current listener."""
import asyncio

from fastapi import APIRouter, Depends, HTTPException, Response

from app.auth import current_user
from app.mixes import embedder, galaxy
from app.models import User

router = APIRouter(prefix="/api/galaxy", tags=["galaxy"])
_slots = asyncio.Semaphore(2)


@router.get("", response_model=galaxy.Galaxy)
async def sky(response: Response, user: User = Depends(current_user)):
    response.headers["Cache-Control"] = "no-store"
    if _slots.locked():
        raise HTTPException(429, "Хаб уже строит карты. Попробуйте чуть позже.")
    try:
        async with _slots, asyncio.timeout(14):
            return await galaxy.galaxy(user.id)
    except galaxy.Unavailable as exc:
        raise HTTPException(422, str(exc)) from exc
    except embedder.EmbedderSpaceExpired as exc:
        raise HTTPException(503, "Аудиоданные обновились. Постройте карту заново.") from exc
    except (embedder.EmbedderDown, TimeoutError) as exc:
        raise HTTPException(503, "Не удалось получить карту звучания. Проверьте сервис аудиоанализа и повторите позже.") from exc
