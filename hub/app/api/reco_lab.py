"""The signed-in listener's aggregate diagnostics only. No model-promotion endpoint."""
import asyncio

from fastapi import APIRouter, Depends, HTTPException, Response
from pydantic import BaseModel, ConfigDict

from app.auth import current_user
from app.mixes import reco_lab
from app.models import User


def _private(response: Response) -> None:
    response.headers["Cache-Control"] = "no-store"


router = APIRouter(prefix="/api/recommendations/lab", tags=["recommendations"], dependencies=[Depends(_private)])
_slots = asyncio.Semaphore(2)


class Comparison(BaseModel):
    model_config = ConfigDict(strict=True, extra="forbid")
    enabled: bool


@router.get("")
async def report(user: User = Depends(current_user)):
    if _slots.locked():
        raise HTTPException(429, "Хаб уже готовит отчёты. Повторите через минуту.")
    async with _slots:
        try:
            return await reco_lab.report(user.id)
        except reco_lab.ReportTooLarge as exc:
            raise HTTPException(422, "За 70 дней больше 32 000 событий. Полный отчёт не помещается в лимит Хаба.") from exc


@router.put("", response_model=Comparison)
async def comparison(settings: Comparison, user: User = Depends(current_user)):
    await reco_lab.configure(user.id, settings.enabled)
    return settings
