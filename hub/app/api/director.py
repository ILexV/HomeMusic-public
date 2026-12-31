"""One read-only assistant request, playable immediately without enqueueing library changes."""
from typing import Annotated

from fastapi import APIRouter, Depends
from pydantic import BaseModel, StringConstraints
from sqlalchemy.ext.asyncio import AsyncSession

from app.ai.director import Playlist, compose
from app.ai.limits import MAX_MESSAGE_CHARS, reserve_message
from app.auth import current_user
from app.db import get_session
from app.models import User

router = APIRouter(prefix="/api/assistant", tags=["assistant"])


class DirectorIn(BaseModel):
    text: Annotated[str, StringConstraints(strip_whitespace=True, min_length=1, max_length=MAX_MESSAGE_CHARS)]


@router.post("/director", response_model=Playlist, response_model_exclude_none=True)
async def director(body: DirectorIn, user: User = Depends(current_user),
                   s: AsyncSession = Depends(get_session, scope="function")):
    await reserve_message(s, user)
    return await compose(s, user, body.text)
