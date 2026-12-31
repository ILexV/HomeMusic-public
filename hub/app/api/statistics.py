"""Read-only statistics for the signed-in listener. Never accept a target account or a list id."""
from __future__ import annotations

from collections import Counter, defaultdict
from datetime import date, timedelta
from typing import Literal

from fastapi import APIRouter, Depends, Query, Response
from pydantic import BaseModel
from sqlalchemy.ext.asyncio import AsyncSession

from app.api.schemas import InsightsMapFacet
from app.auth import current_user
from app.config import get_settings
from app.db import get_session
from app.insights import analytics, launches, maps, names
from app.mixes.taste import artist_key
from app.models import User, utcnow


def _private(response: Response) -> None:
    response.headers["Cache-Control"] = "no-store"


router = APIRouter(prefix="/api/statistics", tags=["statistics"], dependencies=[Depends(_private)])
Period = Literal["today", "week", "month", "year"]
MAX_OFFSET = 1000


class Day(BaseModel):
    date: date
    heard: int = 0
    listened_ms: int = 0


class Song(BaseModel):
    artist: str
    title: str


class RankedSong(Song):
    count: int


class Discovery(Song):
    source: Literal["mix", "wave", "smart"]
    reason: Literal["like", "returns"]


class Artist(BaseModel):
    artist: str
    heard: int
    tracks: int


class Change(BaseModel):
    artist: str
    before: float
    after: float


class Overview(BaseModel):
    timezone: str
    current_ms: dict[Period, int]
    by_day: list[Day]
    first_weekday: int
    has_earlier: bool
    unique_tracks: int
    unique_artists: int
    new_artists: int
    top_artists: list[Artist]
    top_tracks: list[RankedSong]
    skipped: list[RankedSong]
    new: list[Artist]
    previous_start: date
    changes: list[Change]
    adopted_count: int
    adopted: list[Discovery]


def _start(today: date, period: Period, offset: int = 0) -> date:
    if period == "today":
        return today - timedelta(days=offset)
    if period == "week":
        return today - timedelta(days=today.weekday(), weeks=offset)
    if period == "month":
        year, month = divmod(today.year * 12 + today.month - 1 - offset, 12)
        return date(year, month + 1, 1)
    return date(today.year - offset, 1, 1)


@router.get("", response_model=Overview)
async def overview(period: Period = "month", offset: int = Query(0, ge=0, le=MAX_OFFSET),
                   user: User = Depends(current_user), s: AsyncSession = Depends(get_session, scope="function")):
    now, zone = utcnow(), get_settings().timezone
    today = analytics.local(now, zone).date()
    start = _start(today, period, offset)
    end = _start(today, period, offset - 1) - timedelta(days=1) if offset else today
    previous = start - (end - start) - timedelta(days=1)
    before, stop = analytics.bounds(previous, end, zone)
    begin, _ = analytics.bounds(start, None, zone)
    assert before and begin and stop
    h = await launches.load(s, user.id, now)
    days = [Day(date=start + timedelta(days=i)) for i in range((end - start).days + 1)]
    # The four shortcuts always describe *current* calendar periods, even in the archive.
    starts = {p: _start(today, p) for p in ("today", "week", "month", "year")}
    earliest = min(start, *starts.values())
    measured: Counter[date] = Counter()
    first: dict[str, launches.Attempt] = {}
    heard: Counter[str] = Counter()
    prior: Counter[str] = Counter()
    skipped: Counter[str] = Counter()
    track_ms: Counter[str] = Counter()
    pairs = {}
    for a in h.attempts:
        for ts, ms in a.deltas:
            day = analytics.local(ts, zone).date()
            if day >= earliest:
                measured[day] += ms
            if start <= day <= end:
                track_ms[a.key] += ms
        skip = (a.early_skip_at is not None or a.late_skip) and begin <= a.started_at < stop
        if skip:
            skipped[a.key] += 1
        if a.heard_at is None and not skip:
            continue
        # A ref-only event and a library event can be the same recording. Keep both names for lookup.
        ref, nd = pairs.get(a.key, (None, None))
        # The alias connecting an nd id to the ref may come from an earlier, unheard attempt.
        nd = a.nd_song_id or nd or (a.key[3:] if a.key.startswith("nd:") else None)
        pairs[a.key] = (a.ref or ref, nd)
        if a.heard_at is None:
            continue
        if a.key not in first or a.heard_at < first[a.key].heard_at:
            first[a.key] = a
        if begin <= a.heard_at < stop:
            heard[a.key] += 1
            days[(analytics.local(a.heard_at, zone).date() - start).days].heard += 1
        elif before <= a.heard_at < begin:
            prior[a.key] += 1

    for day in days:
        day.listened_ms = measured[day.date]
    current = {p: sum(ms for d, ms in measured.items() if d >= since) for p, since in starts.items()}
    resolved = await names.resolve(s, pairs.values(), user_id=user.id)
    artists: Counter[str] = Counter()
    prior_artists: Counter[str] = Counter()
    distinct = defaultdict(int)
    labels = {}
    known = set()
    cohort = {}
    for key, a in first.items():
        if begin <= a.heard_at < stop and analytics.source(a) in ("mix", "wave", "smart"):
            cohort[key] = a
        name = resolved.get(key)
        if not name or not name.artist or not (artist := artist_key(name.artist)):
            continue
        if a.heard_at < begin:
            known.add(artist)
        if heard[key]:
            artists[artist] += heard[key]
            distinct[artist] += 1
        if prior[key]:
            prior_artists[artist] += prior[key]
        labels.setdefault(artist, name.artist)

    def artist_rows(keys):
        return [Artist(artist=labels[k], heard=artists[k], tracks=distinct[k])
                for k in sorted(keys, key=lambda k: (-artists[k], k))[:analytics.TOP]]

    def song(key):
        n = resolved.get(key)
        return {"title": n.title if n else names.UNKNOWN, "artist": n.artist if n else ""}

    def ranked(counts):
        return [RankedSong(**song(k), count=counts[k])
                for k in sorted(counts, key=lambda k: (-counts[k], -track_ms[k], k))[:analytics.TOP]]

    changes = []
    old_total, total = prior_artists.total(), artists.total()
    if old_total and total:
        for k in artists.keys() | prior_artists.keys():
            old, new = prior_artists[k] / old_total, artists[k] / total
            if old != new:
                changes.append(Change(artist=labels[k], before=old, after=new))
        changes.sort(key=lambda x: (-abs(x.after - x.before), x.artist))
    new_artists = artists.keys() - known
    adopted = analytics.adopted_tracks(h, cohort)
    accepted = sorted(adopted, key=lambda k: (cohort[k].heard_at, k), reverse=True)[:analytics.DISCOVERIES]
    return Overview(timezone=zone, current_ms=current, by_day=days, first_weekday=start.weekday(),
                    has_earlier=offset < MAX_OFFSET and any(a.started_at < begin for a in h.attempts),
                    unique_tracks=len(heard), unique_artists=len(artists), new_artists=len(new_artists),
                    top_artists=artist_rows(artists), top_tracks=ranked(heard), skipped=ranked(skipped),
                    new=artist_rows(new_artists), previous_start=previous, changes=changes[:analytics.TOP],
                    adopted_count=len(adopted), adopted=[Discovery(**song(k), source=analytics.source(cohort[k]),
                                                                 reason=adopted[k]) for k in accepted])


class Point(Song):
    x: float
    y: float
    fx: float
    fy: float
    facet_id: str | None
    liked: bool


class SoundMap(BaseModel):
    available: bool
    reason: str | None
    facets: list[InsightsMapFacet]
    points: list[Point]
    missing: int
    truncated: bool


@router.get("/map", response_model=SoundMap)
async def sound_map(user: User = Depends(current_user), s: AsyncSession = Depends(get_session, scope="function")):
    data = await maps.build(s, user, model=None, basis="user", mix_id=None, wave_id=None,
                            limit=maps.DEFAULT_LIMIT, now=utcnow(), profile_only=True)
    data["missing"] = len(data["missing"])
    return data
