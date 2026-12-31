"""Library-only fragment search and explicit personal preferences."""
from typing import Annotated

from fastapi import APIRouter, Depends, HTTPException
from pydantic import BaseModel, ConfigDict, Field, StringConstraints, model_validator

from app.auth import current_user
from app.mixes import moments
from app.models import User

router = APIRouter(prefix="/api/moments", tags=["moments"])
SongId = Annotated[str, StringConstraints(min_length=1, max_length=64, pattern=r"^[^/\\:\s\x00]+$")]


class Recording(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    nd_song_id: SongId


class Selection(Recording):
    start_s: int = Field(ge=0, le=86_396)
    end_s: int = Field(ge=4, le=86_400)

    @model_validator(mode="after")
    def validate_length(self):
        if not 4 <= self.end_s - self.start_s <= 30:
            raise ValueError("Выберите от 4 до 30 секунд")
        return self

    def span(self) -> moments.Span:
        return moments.Span(self.nd_song_id, self.start_s, self.end_s)


class Search(Selection):
    remember: bool = False
    exclude: list[SongId] = Field(default_factory=list, max_length=256)
    before_id: int | None = Field(default=None, gt=0, le=2**63 - 1)


@router.post("/marks")
async def marks(body: Recording, user: User = Depends(current_user)):
    # The recording ID belongs in the authenticated body, not in access logs.
    try:
        return await moments.marks(user.id, body.nd_song_id)
    except moments.MomentError as exc:
        raise HTTPException(exc.status, str(exc)) from exc


@router.get("")
async def saved(user: User = Depends(current_user)):
    return {"items": await moments.saved(user.id)}


@router.delete("")
async def forget(body: Selection, user: User = Depends(current_user)):
    return {"items": await moments.update(user.id, body.span())}


@router.post("")
async def search(body: Search, user: User = Depends(current_user)):
    try:
        return await moments.compare(user.id, body.span(), exclude=body.exclude, before_id=body.before_id,
                                     remember=body.remember)
    except moments.MomentError as exc:
        raise HTTPException(exc.status, str(exc)) from exc
