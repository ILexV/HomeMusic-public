"""On-demand taste directions. No client-provided song ids, weights or cluster assignments."""
import asyncio
from typing import Annotated

from fastapi import APIRouter, Depends, HTTPException, Path, Response

from app.auth import current_user
from app.mixes import dna, embedder, worlds
from app.models import User

router = APIRouter(prefix="/api/worlds", tags=["worlds"])
_slots = asyncio.Semaphore(2)


async def _report(user_id: int, response: Response, change: tuple[str, dna.Settings] | None = None) -> worlds.Report:
    response.headers["Cache-Control"] = "no-store"
    if _slots.locked():
        raise HTTPException(429, "Хаб уже сравнивает направления. Повторите чуть позже.")
    try:
        async with _slots, asyncio.timeout(22):
            return await worlds.report(user_id, change)
    except worlds.Unavailable as exc:
        raise HTTPException(exc.status, str(exc)) from exc
    except embedder.EmbedderSpaceExpired as exc:
        raise HTTPException(503, "Аудиоданные обновились. Запросите направления заново.") from exc
    except (embedder.EmbedderDown, TimeoutError) as exc:
        raise HTTPException(503, "Не удалось сравнить звучание. Проверьте доступность сервиса аудиоанализа.") from exc


@router.post("")
async def measure(response: Response, user: User = Depends(current_user)) -> worlds.Report:
    return await _report(user.id, response)


@router.put("/{world_id}")
async def save(world_id: Annotated[str, Path(pattern=r"^[0-9a-f]{20}$")], body: dna.Settings,
               response: Response, user: User = Depends(current_user)) -> worlds.Report:
    return await _report(user.id, response, (world_id, body))
