"""Choose a recording without replacing a shared song or changing the user's taste."""

from typing import Annotated

import httpx
from fastapi import APIRouter, Depends, HTTPException, Response
from pydantic import BaseModel, ConfigDict, StringConstraints
from sqlalchemy import delete, select
from sqlalchemy.dialects.sqlite import insert

from app import listen, recording_feedback
from app.api.search import find_provider_files
from app.auth import current_user, user_navidrome
from app.catalog.cache import cache_get, cache_set
from app.db import session_scope
from app.library.navidrome import SubsonicError
from app.mixes.resolve import catalog_track
from app.models import Track, User
from app.providers.base import Candidate, file_ref
from app.recording_models import RecordingPreference

router = APIRouter(prefix="/api/recordings", tags=["recordings"])
TrackRef = Annotated[str, StringConstraints(pattern=r"^(dz|nd|hm):[a-zA-Z0-9_.-]+$", max_length=512)]


class Selection(BaseModel):
    model_config = ConfigDict(extra="forbid")
    ref: TrackRef
    file_ref: Annotated[str, StringConstraints(pattern=r"^file:[^:]+:.+$", max_length=512)]


async def _track(user: User, ref: str) -> tuple[str, str]:
    source, ident = ref.split(":", 1)
    if source == "hm":
        try:
            track = await listen.choose(ref)
        except listen.ListenError as exc:
            raise HTTPException(exc.status, str(exc)) from exc
        if track.candidate:
            return track.candidate.artist, track.candidate.title or track.title
    else:
        async with session_scope() as s:
            key = Track.nd_song_id if source == "nd" else Track.deezer_track_id
            row = (await s.execute(select(Track.artist, Track.title).where(key == ident).limit(1))).first()
            if row:
                return row.artist, row.title
        if source == "dz":
            song = await catalog_track(ref)
            if song:
                return song.artist, song.title
        else:
            nd = user_navidrome(user)
            try:
                entry = await nd.get_song(ident)
                if entry and entry.get("id") == ident and entry.get("title"):
                    return entry.get("artist") or "", entry["title"]
            except (httpx.HTTPError, SubsonicError) as exc:
                raise HTTPException(502, "Библиотека недоступна") from exc
            finally:
                await nd.aclose()
    raise HTTPException(404, "Песня не найдена")


def _offer_key(user_id: int, ref: str) -> str:
    return f"recording-offers:{user_id}:{ref}"


def _item(candidate: Candidate) -> dict:
    return {"file_ref": file_ref(candidate.provider, candidate.provider_id),
            **candidate.model_dump(include={"provider", "artist", "title", "duration_s", "bitrate_kbps"})}


@router.get("/preferences")
async def preferences(response: Response, user: User = Depends(current_user)):
    response.headers["Cache-Control"] = "no-store"
    selected = await recording_feedback.preferences(user.id)
    return {"items": [{"ref": ref, "file_ref": file_ref(c.provider, c.provider_id)} for ref, c in selected.items()]}


@router.get("")
async def recordings(ref: TrackRef, response: Response, user: User = Depends(current_user)):
    response.headers["Cache-Control"] = "no-store"
    rejected, saved, _ = await recording_feedback.recording_rules(user.id, ref)
    try:
        artist, title = await _track(user, ref)
    except HTTPException:
        if not saved:
            raise
        # The original catalog can disappear. The preference must still be visible and reversible.
        artist, title = saved.artist, saved.title
    result = await find_provider_files(f"{artist} - {title}", limit=12)
    offers = {file_ref(c.provider, c.provider_id): c for c in result.candidates
              if (c.provider, c.provider_id) not in rejected}
    selected = file_ref(saved.provider, saved.provider_id) if saved else None
    if saved and selected not in offers:
        offers[selected] = saved
        await listen.remember_files([saved])
    # Bind the specific provider results to this account AND track. The general files cache is shared.
    await cache_set(_offer_key(user.id, ref), list(offers), 1800)
    return {"selected": selected, "items": [_item(c) for c in offers.values()], "partial": bool(result.errors)}


@router.put("")
async def select_recording(body: Selection, user: User = Depends(current_user)):
    offered = await cache_get(_offer_key(user.id, body.ref))
    if not offered or body.file_ref not in offered:
        raise HTTPException(409, "Обновите список версий этой песни")
    c = await listen.file_candidate(body.file_ref)
    if not c or file_ref(c.provider, c.provider_id) != body.file_ref:
        raise HTTPException(409, "Запись устарела. Обновите список версий")
    if (c.provider, c.provider_id) in await recording_feedback.rejected_candidates(user.id, body.ref):
        raise HTTPException(409, "Сначала отмените сообщение о неверной записи")
    async with session_scope() as s:
        refs = await recording_feedback.aliases(s, body.ref)
        canonical = next((ref for ref in refs if ref.startswith("dz:")), body.ref)
        await s.execute(delete(RecordingPreference).where(RecordingPreference.user_id == user.id,
                        RecordingPreference.ref.in_(refs - {canonical})))
        stmt = insert(RecordingPreference).values(user_id=user.id, ref=canonical, candidate_json=c.model_dump(mode="json"))
        await s.execute(stmt.on_conflict_do_update(index_elements=["user_id", "ref"],
                                                 set_={"candidate_json": stmt.excluded.candidate_json}))
    return {"selected": body.file_ref}


@router.delete("")
async def reset_recording(ref: TrackRef, user: User = Depends(current_user)):
    async with session_scope() as s:
        refs = await recording_feedback.aliases(s, ref)
        await s.execute(delete(RecordingPreference).where(RecordingPreference.user_id == user.id,
                                                         RecordingPreference.ref.in_(refs)))
    return {"selected": None}
