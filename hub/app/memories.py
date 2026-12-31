"""Personal playback archive. The persistent journal, not the rolling taste profile, is the source of truth."""
from __future__ import annotations

import asyncio
from collections import Counter, defaultdict
from dataclasses import dataclass, field
from datetime import date, datetime, timedelta
from itertools import batched

from sqlalchemy import and_, or_, select
from sqlalchemy.ext.asyncio import AsyncSession

from app.insights import analytics, launches
from app.mixes.taste import artist_key
from app.mixes.taste_snapshot import PLAYBACK_KINDS
from app.models import Dislike, PlayEvent, Track
from app.recommendation_policy import Policy, identity_aliases, read_policy

# Bound work per request, not retention. A narrow date query can reach older entries independently.
EVENT_LIMIT = 150_000
LIST_LIMIT = 50
MONTH_LIMIT = 120


class DenseRange(Exception):
    """Cannot return a complete selection within the read budget."""


@dataclass(slots=True)
class Recording:
    times: list[datetime] = field(default_factory=list)
    artist: str = ""
    title: str = ""
    genre: str = ""
    ref: str = ""
    nd_song_id: str = ""
    album: str = ""
    duration_s: int = 0
    blocked: bool = False

    def entry(self, day: date, count: int, label: str = "") -> dict:
        return {"date": day, "count": count, "label": label, "artist": self.artist,
                "title": self.title or "Неизвестный трек", "album_title": self.album,
                "ref": self.ref, "duration_s": self.duration_s,
                "nd_song_id": "" if self.blocked else self.nd_song_id, "blocked": self.blocked}


def _fold(rows, aliases, songs):
    for a in launches.attempts_of(rows, aliases):
        if not a.heard_at or not a.key:
            continue
        song = songs[a.key]
        song.times.append(a.heard_at)
        for e in a.events:
            meta = e.track_metadata or {}
            if not meta:
                continue
            song.title = song.title or meta.get("title") or ""
            song.artist = song.artist or meta.get("artist_credit") or meta.get("artist") or ", ".join(
                x["name"] for x in meta.get("artists") or () if isinstance(x, dict) and x.get("name"))
            song.genre = song.genre or (meta.get("genre") or "").strip()
            if song.title and song.artist and song.genre:
                break


def _legacy_batches(rows, aliases):
    # No attempt id. Keep starts and their terminal/retries together, including across SQL page boundaries.
    streams = defaultdict(list)
    for r in reversed(rows):
        streams[r.client, r.context, aliases.key(r.ref, r.nd_song_id)].append(r)
    batch = []
    for stream in streams.values():
        prev = None
        for r in stream:
            if len(batch) >= 800 and (prev is None or r.kind == "start" or
                                     (prev.kind in ("finish", "skip") and prev.ts != r.ts)):
                yield batch
                batch = []
            batch.append(r.id)
            prev = r
    if batch:
        yield batch


async def _history(s: AsyncSession, user_id: int, now: datetime, zone: str, start: date | None, end: date | None):
    begin, stop = analytics.bounds(start, end, zone)
    plays = (PlayEvent.user_id == user_id, PlayEvent.target_type == "track", PlayEvent.ts <= now,
             PlayEvent.kind.in_(PLAYBACK_KINDS), PlayEvent.superseded_scrobble.is_(False))
    # Keep only identities in memory. Explicit attempts are fetched whole by indexed (user,device,playback),
    # so a later checkpoint, even after a long pause, never moves the hearing into the selected period.
    q = select(PlayEvent.id, PlayEvent.ts, PlayEvent.device_id, PlayEvent.playback_id, PlayEvent.client,
               PlayEvent.ref, PlayEvent.nd_song_id, PlayEvent.kind, PlayEvent.context).where(*plays)
    if begin and stop:
        q = q.where(PlayEvent.ts >= begin - timedelta(hours=6), PlayEvent.ts < stop + timedelta(hours=6))
    pairs = Counter()
    legacy = []
    aliases = launches.Aliases([])
    since = None
    scanned = 0
    cursor = await s.stream(q.order_by(PlayEvent.ts.desc(), PlayEvent.id.desc()).limit(EVENT_LIMIT + 1))
    async for batch in cursor.partitions(1024):
        scanned += len(batch)
        since = batch[-1].ts
        for r in batch:
            if launches.test_traffic(r.client):
                continue
            if r.ref and r.nd_song_id:
                aliases.songs[r.ref].add(r.nd_song_id)
                aliases.refs[r.nd_song_id].add(r.ref)
            if r.playback_id and r.device_id:
                pairs[r.device_id, r.playback_id] += 1
            else:
                legacy.append(r)
    # The limit counts test traffic too, never silently present a partial period as complete.
    truncated = scanned > EVENT_LIMIT
    if truncated and start:
        raise DenseRange
    boundary = analytics.local(since, zone).date() + timedelta(days=1) if truncated else None
    if boundary and boundary > analytics.local(now, zone).date():
        raise DenseRange
    songs = defaultdict(Recording)

    async def consume(condition):
        # playback_attempts orders by (ts,id); ordering here could force an account-wide time-index scan.
        query = select(PlayEvent).where(*plays, condition).limit(8193)
        rows = (await s.scalars(query)).all()
        if len(rows) > 8192:
            raise DenseRange
        await asyncio.to_thread(_fold, [r for r in rows if not launches.test_traffic(r.client)], aliases, songs)

    # Use the (user_id, device_id, playback_id) index with scalar IN, not a row-value IN scan per batch.
    for devices in _playback_batches(pairs):
        await consume(or_(*(and_(PlayEvent.device_id == device, PlayEvent.playback_id.in_(ids))
                            for device, ids in devices.items())))
    pairs.clear()
    legacy_batches = await asyncio.to_thread(list, _legacy_batches(legacy, aliases)) if legacy else []
    legacy.clear()
    for ids in legacy_batches:
        if len(ids) > 8192:
            raise DenseRange
        await consume(PlayEvent.id.in_(ids))
    return songs, boundary


def _playback_batches(pairs):
    devices = defaultdict(list)
    events = attempts = 0
    for (device, playback), n in pairs.items():
        if devices and (events + n > 1600 or attempts >= 500 or len(devices) >= 64):
            yield devices
            devices = defaultdict(list)
            events = attempts = 0
        devices[device].append(playback)
        events += n
        attempts += 1
    if devices:
        yield devices


async def _library(s, user_id, songs):
    # Only current library rows supply playable ids. Event snapshots are sufficient for history, not playback.
    if not songs:
        return {}, Policy()
    library = {}
    for keys in batched(songs, 400):
        nd = [k[3:] for k in keys if k.startswith("nd:")]
        dz = [k[3:] for k in keys if k.startswith("dz:")]
        if nd or dz:
            for tr in await s.execute(select(Track.nd_song_id, Track.deezer_track_id, Track.artist, Track.title,
                                              Track.album, Track.duration_s, Track.genre).where(or_(
                    Track.nd_song_id.in_(nd), Track.deezer_track_id.in_(dz))).order_by(Track.id)):
                if tr.nd_song_id:
                    library[f"nd:{tr.nd_song_id}"] = tr
                if tr.deezer_track_id:
                    library[f"dz:{tr.deezer_track_id}"] = tr
    policy = await read_policy(s, user_id)
    for dislike in await s.scalars(select(Dislike).where(Dislike.user_id == user_id)):
        policy.blocked_aliases.update(identity_aliases(dislike.ref, dislike.nd_song_id))
        if dislike.artist_ref and dislike.artist:
            policy.blocked_artists.add(artist_key(dislike.artist))
    return library, policy


def _resolve(songs, library, policy):
    resolved = {}
    for key, song in songs.items():
        tr = library.get(key)
        if tr:
            song.title, song.artist = tr.title, tr.artist
            song.genre = song.genre or (tr.genre or "").strip()
            song.ref = f"dz:{tr.deezer_track_id}" if tr.deezer_track_id else key
            song.nd_song_id = tr.nd_song_id or ""
            song.album, song.duration_s = tr.album or "", tr.duration_s or 0
            song.blocked = (policy.permanent(song.ref, song.nd_song_id, song.artist, song.title) or
                            not policy.blocked_aliases.isdisjoint(identity_aliases(song.ref, song.nd_song_id)))
        # Join disjoint ref-only and library-only attempts only by a real library identity.
        canonical = f"nd:{song.nd_song_id}" if song.nd_song_id else key
        if previous := resolved.get(canonical):
            previous.times.extend(song.times)
            previous.genre = previous.genre or song.genre
        else:
            resolved[canonical] = song
    return resolved


def _section(rows, start=None, end=None):
    # Keep historical items visible, but never let missing files crowd out the entire playable list.
    selected = []
    playable = missing = 0
    for row in rows:
        if row["nd_song_id"]:
            playable += 1
            if playable <= LIST_LIMIT:
                selected.append(row)
        else:
            missing += 1
            if missing <= 12:
                selected.append(row)
    return {"start": start, "end": end, "items": selected, "total": playable + missing, "playable": playable}


def _ranked(songs, counts, first, start, end):
    keys = sorted(counts, key=lambda k: (-counts[k], first[k], k))
    return _section((songs[k].entry(first[k].date(), counts[k]) for k in keys), start, end)


def _build(songs, library, policy, zone, today, boundary, start, end):
    songs = _resolve(songs, library, policy)
    # A leap day has no anniversary in the preceding calendar year. Do not substitute February 28.
    anniversary = None if (today.month, today.day) == (2, 29) else today.replace(year=today.year - 1)
    winter_end = date(today.year - int(today.month < 3), 3, 1) - timedelta(days=1)
    winter_start = date(winter_end.year - 1, 12, 1)
    counts, first = Counter(), {}
    winter, winter_first = Counter(), {}
    months = Counter()
    genres = {}
    artists = defaultdict(Counter)
    artist_days = defaultdict(set)
    latest = {}
    earliest = None
    for key, song in songs.items():
        artist = artist_key(song.artist) if not start and song.artist else None
        genre = song.genre.casefold()
        for ts in song.times:
            local = analytics.local(ts, zone)
            day = local.date()
            if start:
                if start <= day <= end:
                    counts[key] += 1
                    first[key] = min(first.get(key, local), local)
                continue
            if boundary and day < boundary:
                continue
            earliest = min(earliest or day, day)
            months[day.replace(day=1)] += 1
            if day == anniversary:
                counts[key] += 1
                first[key] = min(first.get(key, local), local)
            if winter_start <= day <= winter_end:
                winter[key] += 1
                winter_first[key] = min(winter_first.get(key, local), local)
            if genre and genre not in {"unknown", "неизвестно", "без жанра", "-"}:
                genres[genre] = min(genres.get(genre, (ts, key)), (ts, key))
            if artist:
                artists[artist][key] += 1
                artist_days[artist].add(day)
                latest[artist] = max(latest.get(artist, day), day)
    if start:
        return _ranked(songs, counts, first, start, end)
    old = []
    for artist, tracks in artists.items():
        number = tracks.total()
        if number >= 5 and len(artist_days[artist]) >= 3 and latest[artist] <= today - timedelta(days=90):
            best = min(tracks, key=lambda k: (not songs[k].nd_song_id or songs[k].blocked, -tracks[k], k))
            old.append(songs[best].entry(latest[artist], number))
    old.sort(key=lambda x: (-x["count"], x["artist"]))
    discoveries = (songs[key].entry(analytics.local(ts, zone).date(), 1, songs[key].genre)
                   for ts, key in sorted(genres.values(), reverse=True))
    timeline = []
    for month in sorted(months, reverse=True)[:MONTH_LIMIT]:
        following = (month + timedelta(days=32)).replace(day=1)
        timeline.append({"start": month, "end": min(today, following - timedelta(days=1)), "heard": months[month]})
    return {"timezone": zone, "today": today, "first": earliest, "since": boundary,
            "months": timeline, "month_count": len(months), "heard": months.total(),
            "day": _ranked(songs, counts, first, anniversary, anniversary),
            "winter": _ranked(songs, winter, winter_first, winter_start, winter_end),
            "artists": _section(old), "genres": _section(discoveries)}


async def report(s, user_id: int, now: datetime, zone: str, start: date | None = None, end: date | None = None):
    songs, boundary = await _history(s, user_id, now, zone, start, end)
    library, policy = await _library(s, user_id, songs)
    return await asyncio.to_thread(_build, songs, library, policy, zone, analytics.local(now, zone).date(),
                                   boundary, start, end)
