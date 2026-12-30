"""Recall by sound, even if none of the external radios return the recording."""
from __future__ import annotations

import asyncio
from datetime import timedelta
from heapq import nlargest

from pydantic import ValidationError
from sqlalchemy import select

from app.catalog.models import CatalogTrack
from app.db import session_scope
from app.mixes import embedder
from app.mixes.affinity import CLOSE, known_recordings
from app.mixes.resolve import library_track
from app.mixes.taste import Profile, TasteTrack
from app.models import CatalogCache, Track, utcnow

_PREFIX = 'mix:track:'
_LIMIT = 1000
_SHORTLIST = 80


async def _keys() -> list[str]:
    # Only public catalog matches and shared library songs; never search private uploads,
    # a different user's listening history or the embedder's unscoped key inventory.
    async with session_scope() as s:
        catalog = await s.scalars(select(CatalogCache.key).where(CatalogCache.key.like(_PREFIX + 'dz:%'))
                                  .order_by(CatalogCache.fetched_at.desc()).limit(_LIMIT))
        library = await s.scalars(select(Track.nd_song_id).where(Track.nd_song_id.is_not(None))
                                  .order_by(Track.id.desc()).limit(_LIMIT))
        return [*(k[len(_PREFIX):] for k in catalog), *(f'nd:{nd}' for nd in library)]


async def _tracks(keys: list[str]) -> list[CatalogTrack]:
    tracks = {}
    async with session_scope() as s:
        library = select(Track).where(Track.nd_song_id.in_([k[3:] for k in keys if k.startswith('nd:')]))
        for row in await s.scalars(library):
            tracks[f'nd:{row.nd_song_id}'] = library_track(row)
        catalog = select(CatalogCache).where(CatalogCache.key.in_([_PREFIX + k for k in keys if k.startswith('dz:')]))
        now = utcnow()
        for row in await s.scalars(catalog):
            if row.fetched_at + timedelta(seconds=row.ttl_s) < now:
                continue
            try:
                t = CatalogTrack.model_validate(row.payload_json.get('v'))
            except ValidationError:
                continue
            if t.source == 'dz' and _PREFIX + t.ref == row.key and t.ref == f'dz:{t.id}':
                tracks[t.ref] = t
    return [tracks[k] for k in keys if k in tracks]


async def neighbors(seeds: list[TasteTrack], *, unheard_for: Profile | None = None,
                    likes: list[TasteTrack] | None = None) -> list[CatalogTrack]:
    """Use equal-weight single-recording facets to get max cosine, not an average of unlike songs.

    Seed vectors and the index are one snapshot. The final ranker remeasures the shortlist in
    its own consistent space. No vectors are persisted here, and missing songs never queue jobs.
    """
    if not seeds or not embedder.configured():
        return []
    keys = list(dict.fromkeys(t.key for t in seeds[:5]))
    try:
        async with asyncio.timeout(4), embedder.EmbedderClient() as client:
            space = await client.profile_v2({}, [])
            anchors = (await client.vectors_v2(keys, space)).vectors
            if not anchors:
                return []
            space.facets = [embedder.TasteFacet(id=k, weight=1 / len(anchors), members=[k], center=v)
                            for k, v in anchors.items()]
            # Otherwise familiar recordings can occupy every slot before novelty is checked.
            candidates = await _keys()
            excluded = set(anchors)
            if unheard_for is not None:
                excluded.update(await known_recordings(unheard_for, set(candidates), likes or ()))
            remaining = [k for k in candidates if k not in excluded]
            if not remaining:
                return []
            scores = await client.similarity_v2(remaining, space)
    except (TimeoutError, embedder.EmbedderDown):
        return []
    best = nlargest(_SHORTLIST, (r for r in scores.results if r.pos >= CLOSE), key=lambda r: r.pos)
    return await _tracks([r.key for r in best]) if best else []
