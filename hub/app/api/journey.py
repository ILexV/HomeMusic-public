"""Bound simultaneous, on-demand audio comparisons; never enqueue a route on the Hub."""
import asyncio

from fastapi import APIRouter, Depends, HTTPException, Response

from app.auth import current_user
from app.mixes import embedder, journey
from app.models import User

router = APIRouter(prefix="/api/journey", tags=["journey"])
_slots = asyncio.Semaphore(2)


@router.post("", response_model=journey.Preview)
async def preview(body: journey.Request, response: Response, user: User = Depends(current_user)):
    response.headers["Cache-Control"] = "no-store"
    if _slots.locked():
        raise HTTPException(429, "Хаб уже строит маршруты. Попробуйте чуть позже.")
    async with _slots:
        try:
            return await journey.compose(user.id, body)
        except journey.Impossible as exc:
            raise HTTPException(422, str(exc)) from exc
        except embedder.EmbedderSpaceExpired as exc:
            raise HTTPException(503, "Аудиоданные обновились. Постройте маршрут заново.") from exc
        except (embedder.EmbedderDown, TimeoutError) as exc:
            raise HTTPException(503, "Сервис аудиоанализа недоступен. Повторите позже.") from exc
