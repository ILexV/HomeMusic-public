"""Optional, device-local context for the authenticated listener's ordinary wave."""

from fastapi import APIRouter, Depends, HTTPException, Response
from pydantic import BaseModel, ConfigDict, StrictBool
from sqlalchemy import delete
from sqlalchemy.dialects.sqlite import insert

from app.auth import current_user
from app.db import session_scope
from app.mixes.atmosphere import KEY, enabled_since
from app.models import ListenerOption, User


def _private(response: Response) -> None:
    response.headers["Cache-Control"] = "no-store"


router = APIRouter(prefix="/api/atmosphere", tags=["wave"], dependencies=[Depends(_private)])


class Change(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    expected_user_id: int
    enabled: StrictBool


@router.get("")
async def settings(user: User = Depends(current_user)):
    async with session_scope() as s:
        return {"user_id": user.id, "enabled": await enabled_since(s, user.id) is not None}


@router.put("")
async def change(body: Change, user: User = Depends(current_user)):
    if body.expected_user_id != user.id:
        raise HTTPException(409, "Настройка относится к другой учётной записи.")
    async with session_scope() as s:
        if body.enabled:
            # Retrying an acknowledged opt-in must not move the start of the listening window.
            await s.execute(insert(ListenerOption).values(user_id=user.id, key=KEY, value={"enabled": True})
                            .on_conflict_do_nothing())
        else:
            await s.execute(delete(ListenerOption).where(ListenerOption.user_id == user.id, ListenerOption.key == KEY))
    return {"user_id": user.id, "enabled": body.enabled}
