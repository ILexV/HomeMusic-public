"""Reversible recommendation-only restrictions, resolved against server-verified identities."""

from __future__ import annotations

from dataclasses import dataclass, field
from datetime import UTC, datetime, time, timedelta
from typing import Any
from zoneinfo import ZoneInfo

from sqlalchemy import or_, select
from sqlalchemy.ext.asyncio import AsyncSession

from app.catalog.models import CatalogTrack
from app.config import get_settings
from app.db import session_scope
from app.favorites import AliasIndex
from app.matching.normalize import artist_credits
from app.mixes.resolve import catalog_track
from app.mixes.taste import artist_key
from app.models import FavoriteSubject, Mix, MixItem, SmartItem, Track, User, WaveItem, utcnow
from app.plays import Ids
from app.recommendation_models import RecommendationPause


class PolicyError(Exception):
    def __init__(self, status: int, message: str):
        super().__init__(message)
        self.status = status


def expires_at(action: str, now: datetime | None = None, timezone: str | None = None) -> datetime | None:
    if action in ("block_artist", "block_track"):
        return None
    now = now or utcnow()
    utc = now.replace(tzinfo=UTC) if now.tzinfo is None else now.astimezone(UTC)
    if action == "today":
        zone = ZoneInfo(timezone or get_settings().timezone)
        tomorrow = utc.astimezone(zone).date() + timedelta(days=1)
        return datetime.combine(tomorrow, time.min, zone).astimezone(UTC).replace(tzinfo=None)
    if action not in ("week", "less_artist"):
        raise PolicyError(422, "Неизвестное ограничение")
    return (utc + timedelta(days=7 if action == "week" else 30)).replace(tzinfo=None)


def identity_aliases(ref: str | None, nd_song_id: str | None) -> set[str]:
    if ref and ref.startswith("nd:"):
        nd_song_id, ref = ref[3:], None
    return {x for x in (f"ref:{ref}" if ref else None, f"nd:{nd_song_id}" if nd_song_id else None) if x}


@dataclass
class Policy:
    blocked_aliases: set[str] = field(default_factory=set)
    quiet_artists: set[str] = field(default_factory=set)
    permanent_aliases: set[str] = field(default_factory=set)
    blocked_artists: set[str] = field(default_factory=set)

    def permanent(self, ref: str | None, nd_song_id: str | None, artist: str, title: str,
                  artists: list[str] | None = None) -> bool:
        if self.permanent_aliases and not self.permanent_aliases.isdisjoint(identity_aliases(ref, nd_song_id)):
            return True
        return bool(self.blocked_artists) and any(
            artist_key(name) in self.blocked_artists for name in artist_credits(artist, title, artists))

    def rejection(self, candidate: Any) -> str | None:
        t = candidate.track
        if self.permanent(t.ref, candidate.nd_song_id, t.artist, t.title, t.artists):
            return "permanent_block"
        if self.blocked_aliases and not self.blocked_aliases.isdisjoint(identity_aliases(t.ref, candidate.nd_song_id)):
            return "temporary_pause"
        return None

    def blocked(self, candidate: Any) -> bool:
        return self.rejection(candidate) is not None

    def multiplier(self, candidate: Any) -> float:
        return 0.25 if artist_key(candidate.track.artist) in self.quiet_artists else 1.0


async def _alias_index(s: AsyncSession, pairs: list[tuple[str | None, str | None]]) -> AliasIndex:
    subjects = list((await s.execute(select(FavoriteSubject).where(FavoriteSubject.target_type == "track"))).scalars())
    index = AliasIndex(subjects=subjects)
    ids = Ids(s)
    # Complete both directions separately; a submitted pair itself is never proof of identity.
    partial = [(ref, None) for ref, _ in pairs if ref and not ref.startswith("nd:")]
    partial += [(None, nd) for _, nd in pairs if nd]
    partial += [(None, ref[3:]) for ref, _ in pairs if ref and ref.startswith("nd:")]
    await ids.prime(partial)
    for ref, nd in partial:
        index.join("track", identity_aliases(*(await ids.complete(ref, nd))))
    # Several library files can carry the same verified catalog identity. Keep every
    # such alias, not only the newest row selected by Ids for ordinary playback.
    relevant = set().union(*(identity_aliases(ref, nd) for ref, nd in pairs))
    relevant = _expanded(index, relevant)
    dz = {key[7:] for key in relevant if key.startswith("ref:dz:")}
    songs = {key[3:] for key in relevant if key.startswith("nd:")}
    tracks = (await s.execute(select(Track).where(
        or_(Track.deezer_track_id.in_(dz), Track.nd_song_id.in_(songs))))).scalars()
    for track in tracks:
        ref = f"dz:{track.deezer_track_id}" if track.deezer_track_id else None
        index.join("track", identity_aliases(ref, track.nd_song_id))
    return index


def _expanded(index: AliasIndex, keys: set[str]) -> set[str]:
    roots = {index.root(("track", key)) for key in keys}
    return keys | {key for typ, key in list(index.parent) if typ == "track" and index.root((typ, key)) in roots}


def active_pauses(user_id: int):
    return select(RecommendationPause).where(
        RecommendationPause.user_id == user_id,
        or_(RecommendationPause.expires_at.is_(None), RecommendationPause.expires_at > utcnow()))


async def read_policy(s: AsyncSession, user_id: int, *, permanent_only: bool = False) -> Policy:
    query = active_pauses(user_id)
    if permanent_only:
        query = query.where(RecommendationPause.expires_at.is_(None))
    policy = Policy()
    pairs = []
    for row in await s.scalars(query):
        if row.action == "less_artist":
            policy.quiet_artists.add(row.artist_key)
            continue
        if row.action == "block_artist":
            policy.blocked_artists.add(row.artist_key)
        # Retain the verified source track too: a library copy can omit a featured credit.
        pairs.append((row.ref, row.nd_song_id))
        keys = policy.permanent_aliases if row.expires_at is None else policy.blocked_aliases
        keys.update(row.aliases or ())
        keys.update(identity_aliases(row.ref, row.nd_song_id))
    if pairs:
        index = await _alias_index(s, pairs)
        if policy.blocked_aliases:
            policy.blocked_aliases = _expanded(index, policy.blocked_aliases)
        if policy.permanent_aliases:
            policy.permanent_aliases = _expanded(index, policy.permanent_aliases)
    return policy


async def load_policy(user_id: int) -> Policy:
    """One batched read per recommendation selection; candidate checks never query the DB."""
    async with session_scope() as s:
        return await read_policy(s, user_id)


async def _offered_track(s: AsyncSession, user_id: int, ref: str) -> CatalogTrack | None:
    """An already handed-out recording remains manageable even if its catalog entry disappears."""
    for model in (WaveItem, SmartItem, MixItem):
        if model is MixItem:
            query = select(MixItem.features_json).join(Mix).where(Mix.user_id == user_id)
        else:
            query = select(model.decision_json).where(model.user_id == user_id)
        snapshot = await s.scalar(query.where(model.ref == ref).order_by(model.id.desc()).limit(1))
        track = (snapshot or {}).get("track")
        if track and track.get("ref") == ref:
            return CatalogTrack.model_validate(track)
    return None


async def resolve_target(s: AsyncSession, user: User, ref: str | None, nd_song_id: str | None,
                         *, with_artists: bool = False) -> dict[str, Any]:
    """Resolve authoritative metadata; reject unverified ref/song pairs rather than joining client aliases."""
    if ref and ref.startswith("nd:"):
        if nd_song_id and nd_song_id != ref[3:]:
            raise PolicyError(422, "Идентификаторы трека не совпадают")
        nd_song_id, ref = ref[3:], None
    if not ref and not nd_song_id:
        raise PolicyError(422, "Нужен ref или nd_song_id")
    index = await _alias_index(s, [(ref, nd_song_id)])
    if ref and nd_song_id:
        if index.root(("track", f"ref:{ref}")) != index.root(("track", f"nd:{nd_song_id}")):
            raise PolicyError(422, "Связь каталога с библиотекой не подтверждена")
    ids = Ids(s)
    ref, nd_song_id = await ids.complete(ref, nd_song_id)
    title = artist = None
    artists = None
    if nd_song_id:
        row = (await s.execute(select(Track).where(Track.nd_song_id == nd_song_id)
                               .order_by(Track.id.desc()).limit(1))).scalar_one_or_none()
        if row:
            title, artist = row.title, row.artist
        else:
            from app.auth import user_navidrome
            nd = user_navidrome(user)
            try:
                song = await nd.get_song(nd_song_id)
                title, artist = song.get("title"), song.get("artist")
                artists = [a["name"] for a in song.get("artists") or () if isinstance(a, dict) and a.get("name")]
            except Exception as exc:
                raise PolicyError(404, "Трек библиотеки не найден") from exc
            finally:
                await nd.aclose()
    if ref and ref.startswith("dz:") and (with_artists or not nd_song_id):
        track = await catalog_track(ref)
        if not track and not nd_song_id:
            track = await _offered_track(s, user.id, ref)
        if track and track.ref == ref:
            if artist and title and with_artists:
                artists = artist_credits(artist, title, artists) + artist_credits(track.artist, track.title, track.artists)
            else:
                title, artist, artists = track.title, track.artist, track.artists
    elif not nd_song_id and ref and ref.startswith(("hm:", "file:")):
        from app.mixes.wave import WaveError, track_seed

        try:
            track = await track_seed(ref, user)
        except WaveError as exc:
            raise PolicyError(exc.status, str(exc)) from exc
        title, artist, artists = track.title, track.artist, track.artists
    if not title or not artist or not artist_key(artist):
        raise PolicyError(404, "Не удалось определить трек и исполнителя")
    keys = _expanded(index, identity_aliases(ref, nd_song_id))
    target = {"ref": ref, "nd_song_id": nd_song_id, "artist": artist, "artist_key": artist_key(artist),
              "label": f"{artist} — {title}", "aliases": sorted(keys)}
    if with_artists:
        names = {}
        for name in artist_credits(artist, title, artists):
            if key := artist_key(name):
                names.setdefault(key, name.strip())
        if not names:
            raise PolicyError(404, "Не удалось определить исполнителей")
        target["artists"] = list(names.values())
    return target
