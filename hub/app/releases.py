"""Catalog feed from onboarding, favorites and explicit artist subscriptions.

Only public catalog responses are cached. Profile selection and seen flags are never
cached together, so account changes and read reversals are immediately visible.
"""

from __future__ import annotations

import asyncio
import re
from datetime import UTC, date, datetime, timedelta
from typing import Literal
from zoneinfo import ZoneInfo

from fastapi import HTTPException
from sqlalchemy import delete, select, update
from sqlalchemy.dialects.sqlite import insert
from sqlalchemy.ext.asyncio import AsyncSession

from app.catalog.cache import cache_set, cached
from app.catalog.deezer import CatalogNotFound, map_album
from app.catalog.models import CatalogAlbum, CatalogArtist
from app.config import get_settings
from app.favorites import snapshot
from app.matching.normalize import normalize_artist
from app.models import MixSettings, Track, utcnow
from app.release_models import ArtistSubscription, ReleaseNotification, ReleaseSeen
from app.services import svc

Period = Literal["week", "month"]
MAX_ARTISTS = 20
NOTIFICATION_LIMIT = 100
MAX_PAGES = 3
PAGE_SIZE = 100
CONCURRENCY = 4
ARTIST_TIMEOUT_S = 6.0
FEED_TIMEOUT_S = 15.0
CACHE_TTL_S = 3600
CATALOG_ERROR = "Часть каталога недоступна; показаны доступные релизы."
LIMIT_ERROR = "Достигнут лимит проверки исполнителей или релизов; список может быть неполным."
IDENTITY_ERROR = "Не для всех избранных исполнителей найдена точная запись в каталоге."


def catalog_ref(ref: str) -> tuple[str, str]:
    """Only album sources understood by the existing album navigation/API."""
    match = re.fullmatch(r"(dz|hm):([1-9][0-9]{0,19})", ref)
    if not match:
        raise ValueError("invalid catalog reference")
    return match[1], match[2]


def _local_day(now: datetime, timezone: str) -> date:
    aware = now.replace(tzinfo=UTC) if now.tzinfo is None else now
    return aware.astimezone(ZoneInfo(timezone)).date()


def date_window(period: Period, now: datetime, timezone: str) -> tuple[date, date]:
    if period not in ("week", "month"):
        raise ValueError("invalid release period")
    today = _local_day(now, timezone)
    return today - timedelta(days=(7 if period == "week" else 30) - 1), today


def release_date(value: object) -> date | None:
    # Catalog dates are calendar dates, not timestamps or incomplete years/months.
    if type(value) is date:
        return value
    if not isinstance(value, str) or not re.fullmatch(r"\d{4}-\d{2}-\d{2}", value):
        return None
    try:
        return date.fromisoformat(value)
    except ValueError:
        return None


async def _targets(s: AsyncSession, user_id: int, now: datetime) -> tuple[list[dict], bool]:
    settings = await s.get(MixSettings, user_id)
    targets = [{"ref": a.get("ref"), "name": a.get("name"), "kind": "artist"}
               for a in (settings.artists_json or [] if settings else []) if isinstance(a, dict)]
    states = sorted((x for x in (await snapshot(s, user_id, now)).values() if x.liked),
                    key=lambda x: x.since or datetime.min, reverse=True)
    # Read only metadata of library tracks actually favored by this account.
    nd_ids = {x.nd_id for x in states if x.target_type == "track" and x.nd_id}
    library = dict((await s.execute(select(Track.nd_song_id, Track.artist)
                                   .where(Track.nd_song_id.in_(nd_ids)))).all()) if nd_ids else {}
    for state in states:
        data = state.data or {}
        name = (data.get("name") or data.get("artist")) if state.target_type == "artist" else data.get("artist")
        name = name or (library.get(state.nd_id) if state.target_type == "track" else None)
        targets.append({"ref": data.get("artist_ref") or (state.ref if state.target_type == "artist" else None),
                        "name": name, "kind": "artist", "subject_ref": state.ref,
                        "subject_kind": state.target_type, "subject_nd_id": state.nd_id})
    unique = {}
    for target in targets:
        key = (target.get("ref") or str(target.get("name") or "").strip().casefold()
               or target.get("subject_ref") or
               (f"nd:{target.get('subject_kind')}:{target['subject_nd_id']}" if target.get("subject_nd_id") else None))
        if key:
            unique.setdefault(key, target)
    return list(unique.values())[:MAX_ARTISTS], len(unique) > MAX_ARTISTS


async def _artist(target: dict):
    dz = svc.deezer
    if dz is None:
        raise RuntimeError("catalog unavailable")
    ref, name = target.get("ref"), target.get("name")
    if ref:
        src, id_ = catalog_ref(ref)
        if src == "dz":
            artist = await dz.get_artist(id_)
            if not isinstance(artist, CatalogArtist) or (artist.ref, artist.source, artist.id) != (ref, src, id_):
                return None
            return artist
    if not name and target.get("subject_ref"):
        src, id_ = catalog_ref(target["subject_ref"])
        if src == "dz":
            if target.get("subject_kind") == "track":
                subject = await dz.get_track(id_)
            elif target.get("subject_kind") == "album":
                subject = await dz.get_album(id_)
            else:
                return None
            if subject.ref != target["subject_ref"]:
                return None
            if subject.artist_ref and subject.artist_ref.startswith("dz:"):
                return await dz.get_artist(catalog_ref(subject.artist_ref)[1])
            name = subject.artist
    if not name:
        return None
    results = await dz.search(name, kinds=("artist",), limit=5)
    want = normalize_artist(name)
    matches = []
    for artist in results.artists:
        got = normalize_artist(artist.name)
        if (got.text and got.text == want.text) or (got.latin and got.latin == want.latin):
            matches.append(artist)
    # Ambiguous names must not silently subscribe the user to a different artist.
    return matches[0] if len(matches) == 1 else None


async def _artist_releases(artist, *, fresh: bool = False) -> tuple[list[CatalogAlbum], bool]:
    """Use the existing rate-limited transport/cache but bounded pagination.

    get_artist_albums intentionally merges clean/explicit versions and reads every
    page. A release feed must retain distinct catalog identities and expose caps.
    """
    async def produce():
        albums = []
        more = False
        for page in range(MAX_PAGES):
            payload = await svc.deezer._get(f"artist/{artist.id}/albums",
                                           {"limit": PAGE_SIZE, "index": page * PAGE_SIZE})
            rows = payload.get("data")
            if not isinstance(rows, list):
                raise ValueError("invalid album listing")
            for row in rows[:PAGE_SIZE]:
                if not isinstance(row, dict) or not str(row.get("id", "")).isdigit():
                    continue
                album = map_album(row, {"id": artist.id, "name": artist.name})
                album.release_date = release_date(row.get("release_date"))
                albums.append(album.model_dump(mode="json"))
            more = bool(payload.get("next")) or len(rows) > PAGE_SIZE
            if not more:
                break
        return {"albums": albums, "limited": more}

    key = f"releases:v1:{artist.ref}"
    if fresh:
        # A pre-subscription cache hit can predate a release already on the artist page.
        result = await produce()
        await cache_set(key, result, CACHE_TTL_S)
    else:
        result = await cached(key, CACHE_TTL_S, produce)
    return [CatalogAlbum.model_validate(a) for a in result["albums"]], result["limited"]


async def _collect(targets: list[dict]) -> tuple[list[tuple[dict, list[CatalogAlbum]]], set[str]]:
    """One bounded pass. Retain the originating artist for collaborative releases."""
    errors = set()
    sem = asyncio.Semaphore(CONCURRENCY)

    async def one(target):
        async with sem:
            try:
                async with asyncio.timeout(ARTIST_TIMEOUT_S):
                    artist = await _artist(target)
                    if artist is None:
                        return [], IDENTITY_ERROR
                    albums, capped = await _artist_releases(artist)
                    return albums, LIMIT_ERROR if capped else None
            except (ValueError, CatalogNotFound):
                return [], IDENTITY_ERROR
            except Exception:
                # Never expose upstream URLs, credentials, exception text or account metadata.
                return [], CATALOG_ERROR

    tasks = [asyncio.create_task(one(target)) for target in targets]
    results = []
    if tasks:
        try:
            done, pending = await asyncio.wait(tasks, timeout=FEED_TIMEOUT_S)
            if pending:
                errors.add(CATALOG_ERROR)
            for task, target in zip(tasks, targets, strict=True):
                if task in done:
                    rows, error = task.result()
                    if error:
                        errors.add(error)
                    results.append((target, rows))
        finally:
            for task in tasks:
                if not task.done():
                    task.cancel()
            await asyncio.gather(*tasks, return_exceptions=True)
    return results, errors


def _in_window(album: CatalogAlbum, start: date, end: date) -> bool:
    rd = release_date(album.release_date)
    if rd is None or not start <= rd <= end:
        return False
    try:
        return catalog_ref(album.ref) == (album.source, album.id)
    except ValueError:
        return False


async def feed(s: AsyncSession, user_id: int, *, period: Period = "week", unseen: bool = False) -> dict:
    now = utcnow()
    start, end = date_window(period, now, get_settings().timezone)
    targets, limited = await _targets(s, user_id, now)
    # An explicit subscription must not evict an existing favorite from the feed.
    sub = ArtistSubscription
    refs = (await s.scalars(select(sub.ref).where(sub.user_id == user_id)
                            .order_by(sub.subscribed_at.desc(), sub.ref).limit(MAX_ARTISTS + 1))).all()
    known = {target.get("ref") for target in targets}
    targets.extend({"ref": ref} for ref in refs[:MAX_ARTISTS] if ref not in known)
    results, errors = await _collect(targets)
    if limited or len(refs) > MAX_ARTISTS:
        errors.add(LIMIT_ERROR)
    albums = {}
    for _, rows in results:
        for album in rows:
            if not _in_window(album, start, end):
                continue
            # Catalog identity only: remasters, clean versions and singles stay distinct.
            albums.setdefault(album.ref, album)
    seen = set((await s.execute(select(ReleaseSeen.ref).where(ReleaseSeen.user_id == user_id,
                                                            ReleaseSeen.ref.in_(albums)))).scalars()) if albums else set()
    items = [{"ref": a.ref, "title": a.title, "artist": a.artist, "artist_ref": a.artist_ref,
              "cover_url": a.cover_small_url or a.cover_url, "release_date": a.release_date,
              "track_count": a.nb_tracks, "seen": a.ref in seen}
             for a in sorted(albums.values(), key=lambda a: (a.release_date, a.ref), reverse=True)
             if not unseen or a.ref not in seen]
    return {"period": period, "generated_at": now.replace(tzinfo=UTC), "partial": bool(errors),
            "errors": sorted(errors), "items": items}


async def mark_seen(s: AsyncSession, user_id: int, ref: str, seen: bool) -> dict:
    try:
        source, id_ = catalog_ref(ref)
    except ValueError:
        raise HTTPException(422, "Неверная ссылка на альбом") from None
    if not seen:
        await s.execute(delete(ReleaseSeen).where(ReleaseSeen.user_id == user_id, ReleaseSeen.ref == ref))
        return {"ref": ref, "seen": False}
    client = svc.deezer if source == "dz" else svc.hitmoz_catalog
    if client is None:
        raise HTTPException(503, "Каталог недоступен")
    try:
        async with asyncio.timeout(ARTIST_TIMEOUT_S):
            album = await client.get_album(id_)
    except CatalogNotFound:
        raise HTTPException(404, "Альбом не найден") from None
    except Exception:
        raise HTTPException(503, "Каталог недоступен") from None
    if not isinstance(album, CatalogAlbum) or album.ref != ref or album.source != source or album.id != id_:
        raise HTTPException(404, "Альбом не найден")
    stmt = insert(ReleaseSeen).values(user_id=user_id, ref=ref, seen_at=utcnow())
    await s.execute(stmt.on_conflict_do_nothing(index_elements=[ReleaseSeen.user_id, ReleaseSeen.ref]))
    return {"ref": ref, "seen": seen}


async def subscriptions(s: AsyncSession, user_id: int):
    sub = ArtistSubscription
    return (await s.execute(select(sub.ref, sub.name).where(sub.user_id == user_id)
                            .order_by(sub.subscribed_at.desc(), sub.ref))).all()


async def set_subscription(s: AsyncSession, user_id: int, ref: str, subscribed: bool) -> None:
    sub = ArtistSubscription
    if not subscribed:
        await s.execute(delete(sub).where(sub.user_id == user_id, sub.ref == ref))
        return
    if await s.get(sub, (user_id, ref)) is not None:
        return
    # Only a concrete Deezer artist has a dated discography. Never guess by display name.
    try:
        async with asyncio.timeout(ARTIST_TIMEOUT_S):
            artist = await _artist({"ref": ref})
            if artist is None or not artist.name.strip():
                raise CatalogNotFound()
            albums, _ = await _artist_releases(artist, fresh=True)
    except CatalogNotFound:
        raise HTTPException(404, "Исполнитель не найден") from None
    except Exception:
        raise HTTPException(503, "Не удалось проверить релизы исполнителя. Попробуйте позже.") from None
    now = utcnow()
    today = _local_day(now, get_settings().timezone)
    # Dates have no time of day. Snapshot already published albums, not pre-announcements.
    baseline = [a.ref for a in albums if _in_window(a, date.min, today)]
    stmt = insert(sub).values(user_id=user_id, ref=ref, name=artist.name, subscribed_at=now,
                              baseline_refs=baseline)
    await s.execute(stmt.on_conflict_do_nothing())


async def claim_notifications(s: AsyncSession, user_id: int) -> dict:
    """The first polling device claims an album; history survives a lost reply or re-subscription."""
    sub = ArtistSubscription
    refs = (await s.scalars(select(sub.ref).where(sub.user_id == user_id)
                            .order_by(sub.checked_at, sub.ref).limit(MAX_ARTISTS + 1))).all()
    results, errors = await _collect([{"ref": ref} for ref in refs[:MAX_ARTISTS]])
    if len(refs) > MAX_ARTISTS:
        errors.add(LIMIT_ERROR)
    if not results:
        return {"items": [], "partial": bool(errors), "errors": sorted(errors)}

    now = utcnow()
    zone = get_settings().timezone
    today = _local_day(now, zone)
    # Rotate even failed artists to the back. Only subscriptions still active *after*
    # catalog I/O qualify; no SQLite write lock is held while contacting a provider.
    active = await s.execute(update(sub).where(
        sub.user_id == user_id, sub.ref.in_([target["ref"] for target, _ in results])
    ).values(checked_at=now).returning(sub.ref, sub.subscribed_at, sub.baseline_refs, sub.name))
    current = {r.ref: r for r in active}
    candidates = {}
    for target, albums in results:
        subscription = current.get(target["ref"])
        if not subscription:
            continue
        start = _local_day(subscription.subscribed_at, zone)
        baseline = set(subscription.baseline_refs)
        for a in albums:
            if a.ref in candidates or a.ref in baseline or not _in_window(a, start, today) or not a.title.strip():
                continue
            candidates[a.ref] = {"user_id": user_id, "ref": a.ref, "artist_ref": subscription.ref,
                                 "artist": a.artist or subscription.name, "title": a.title,
                                 "release_date": a.release_date, "claimed_at": now}
    delivered = []
    n = ReleaseNotification
    if candidates:
        for ref in await s.scalars(select(n.ref).where(n.user_id == user_id, n.ref.in_(candidates))):
            del candidates[ref]
    if candidates:
        rows = sorted(candidates.values(), key=lambda r: (r["release_date"], r["ref"]), reverse=True)
        if len(rows) > NOTIFICATION_LIMIT:
            errors.add(LIMIT_ERROR)
            del rows[NOTIFICATION_LIMIT:]
        stmt = insert(n).values(rows).on_conflict_do_nothing().returning(n.ref)
        won = set(await s.scalars(stmt))
        delivered = [r for r in rows if r["ref"] in won]
    return {"items": delivered, "partial": bool(errors), "errors": sorted(errors)}


async def notification_history(s: AsyncSession, user_id: int) -> dict:
    n = ReleaseNotification
    rows = (await s.scalars(select(n).where(n.user_id == user_id)
                            .order_by(n.claimed_at.desc(), n.release_date.desc(), n.ref.desc())
                            .limit(NOTIFICATION_LIMIT + 1))).all()
    partial = len(rows) > NOTIFICATION_LIMIT
    return {"items": rows[:NOTIFICATION_LIMIT], "partial": partial,
            "errors": [f"Показаны последние {NOTIFICATION_LIMIT} уведомлений."] if partial else []}
