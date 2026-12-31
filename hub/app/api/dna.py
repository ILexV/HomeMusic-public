"""Musical DNA is private to the authenticated listener; profile measurements are on demand."""

from fastapi import APIRouter, Depends, Response
from sqlalchemy import delete
from sqlalchemy.dialects.sqlite import insert

from app.auth import current_user
from app.db import session_scope
from app.mixes import dna
from app.models import ListenerOption, User, utcnow


def _private(response: Response) -> None:
    response.headers["Cache-Control"] = "no-store"


router = APIRouter(prefix="/api/dna", tags=["dna"], dependencies=[Depends(_private)])


@router.get("")
async def settings(user: User = Depends(current_user)) -> dna.Settings:
    return await dna.settings(user.id)


@router.put("")
async def save(body: dna.Settings, user: User = Depends(current_user)) -> dna.Settings:
    value = body.model_dump()
    async with session_scope() as s:
        statement = insert(ListenerOption).values(user_id=user.id, key="dna", value=value)
        await s.execute(statement.on_conflict_do_update(index_elements=["user_id", "key"],
                                                       set_={"value": value, "updated_at": utcnow()}))
    return body


@router.delete("")
async def reset(user: User = Depends(current_user)) -> dna.Settings:
    async with session_scope() as s:
        await s.execute(delete(ListenerOption).where(ListenerOption.user_id == user.id, ListenerOption.key == "dna"))
    return dna.Settings(axes={})


@router.post("/profile")
async def profile(user: User = Depends(current_user)) -> dna.Report:
    return await dna.profile(user.id)
