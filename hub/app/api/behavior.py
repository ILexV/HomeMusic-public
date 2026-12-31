"""Optional listening cues. Private playback itself never leaves the player."""
from fastapi import APIRouter, Depends, HTTPException
from pydantic import BaseModel, StrictBool

from app.auth import current_user
from app.db import session_scope
from app.models import ListenerOption, User
from app.plays import behavior_enabled

router = APIRouter(prefix="/api/plays/behavior", tags=["plays"])


class BehaviorIn(BaseModel):
    expected_user_id: int
    enabled: StrictBool


@router.get("")
async def settings(user: User = Depends(current_user)):
    async with session_scope() as s:
        return {"user_id": user.id, "enabled": await behavior_enabled(s, user.id)}


@router.put("")
async def change(body: BehaviorIn, user: User = Depends(current_user)):
    if user.id != body.expected_user_id:
        raise HTTPException(409, "Настройки относятся к другой учётной записи")
    async with session_scope() as s:
        row = await s.get(ListenerOption, (user.id, "behavior"))
        if row is None:
            row = ListenerOption(user_id=user.id, key="behavior")
            s.add(row)
        row.value = {"enabled": body.enabled}
    return {"user_id": user.id, "enabled": body.enabled}
