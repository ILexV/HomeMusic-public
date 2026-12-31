"""Opt-in prospective score experiments. Never import playback clients or change a candidate."""
from __future__ import annotations

import asyncio
import hashlib
import logging
import secrets
from collections import OrderedDict, defaultdict
from datetime import datetime, timedelta
from functools import partial
from itertools import islice
from typing import NamedTuple

from sqlalchemy import delete, select, update
from sqlalchemy.dialects.sqlite import insert
from sqlalchemy.exc import SQLAlchemyError

from app import recommendations
from app.db import session_scope
from app.mixes import evaluate, reco_metrics
from app.models import ListenerOption, Mix, PlayEvent, Track, utcnow

log = logging.getLogger(__name__)
KEY = "reco-lab"
BATCHES = 64
CANDIDATES = 300
PICKS = 10
TOP = 5
MAX_EVENTS = 32_000
VARIANTS = ("Базовая оценка", "Без вклада звучания", "Двойной вклад звучания")
_tasks: dict[asyncio.Task, int] = {}
_locks: dict[int, asyncio.Lock] = {}
_missed: OrderedDict[int, int] = OrderedDict()


class ReportTooLarge(Exception):
    pass


class _Score(NamedTuple):
    ref: str
    nd: str | None
    base: float
    audio: float
    measured: bool


def _freeze(c) -> _Score:
    # Both terms are frozen contributions from build.score_parts, including the
    # live affinity match to personal likes. No profile refresh or audio request.
    parts = c.parts
    return _Score(c.track.ref, c.nd_song_id, c.score, parts.get("sound", 0.) + parts.get("like_sound", 0.),
                  c.sim is not None or c.likeness is not None)


def _keys(salt, context, ref, nd):
    # Single-account, single-experiment join tokens. No track names, session IDs,
    # catalog IDs, vectors or event history in the stored comparison rows.
    return [hashlib.blake2s(f"{context}\0{key}".encode(), key=salt, digest_size=16).hexdigest()
            for key in {ref, f"nd:{nd}" if nd else None} if key]


def _trial(salt, context, at, pool, picks, truncated):
    from app.mixes import shadow

    unique = {c.ref: c for c in (*pool, *picks)}
    scores = {c.ref: (c.base, c.base - c.audio, c.base + c.audio) for c in unique.values()}
    top = [set(sorted(scores, key=lambda ref: -scores[ref][i])[:TOP]) for i in range(len(VARIANTS))]
    return {"at": at.isoformat(), "candidates": len(scores), "truncated": truncated, "top": len(top[0]),
            "measured": sum(c.measured for c in unique.values()),
            "changes": [len(shadow._diff(top[0], variant)["added"]) for variant in top],
            "selected": [[_keys(salt, context, c.ref, c.nd), scores[c.ref]] for c in picks]}


def _miss(user_id):
    _missed[user_id] = _missed.get(user_id, 0) + 1
    _missed.move_to_end(user_id)
    if len(_missed) > 256:
        _missed.popitem(last=False)
    log.warning("Recommendation laboratory missed a sample; playback unaffected")


async def _record(user_id, context, at, pool, picks, truncated):
    # Serialize handouts of the same account. The conditional UPDATE also guards
    # an opt-out or a new opt-in occurring after this task read its snapshot.
    lock = _locks.setdefault(user_id, asyncio.Lock())
    try:
        async with lock, session_scope() as s:
            option = await s.get(ListenerOption, (user_id, KEY))
            if not option or at < datetime.fromisoformat(option.value["since"]):
                return
            value = option.value
            trial = _trial(bytes.fromhex(value["salt"]), context, at, pool, picks, truncated)
            since = (at - reco_metrics.HISTORY).isoformat()
            trials = [r for r in value["trials"][-(BATCHES - 1):] if r["at"] > since]
            trials.append(trial)
            await s.execute(update(ListenerOption).where(
                ListenerOption.user_id == user_id, ListenerOption.key == KEY,
                ListenerOption.updated_at == option.updated_at,
                ListenerOption.value["salt"].as_string() == value["salt"]
            ).values(value={**value, "trials": trials}).execution_options(synchronize_session=False))
    except SQLAlchemyError:
        _miss(user_id)


def observe(user_id: int, candidates: list, chosen: list, context: str) -> None:
    """Accept only committed handouts. Copy bounded scalar inputs before returning to the caller."""
    if not chosen or not context.startswith(("wave:", "mix:")):
        return
    if len(_tasks) >= 16:
        _miss(user_id)
        return
    picks = tuple(_freeze(c) for c in islice(chosen, PICKS) if c.parts and "seed" not in c.gens)
    if not picks:
        return
    pool = tuple(_freeze(c) for c in islice(candidates, CANDIDATES) if c.parts and "seed" not in c.gens)
    task = asyncio.create_task(_record(user_id, context, utcnow(), pool, picks, len(candidates) > CANDIDATES))
    _tasks[task] = user_id
    task.add_done_callback(partial(_done, user_id))


def _done(user_id, task):
    _tasks.pop(task)
    if user_id not in _tasks.values():
        _locks.pop(user_id, None)
    if not task.cancelled() and task.exception() is not None:
        _miss(user_id)


async def settle() -> None:
    if _tasks:
        await asyncio.gather(*_tasks, return_exceptions=True)
    _missed.clear()


async def configure(user_id: int, enabled: bool) -> None:
    async with session_scope() as s:
        if enabled:
            value = {"since": utcnow().isoformat(), "salt": secrets.token_hex(16), "trials": []}
            await s.execute(insert(ListenerOption).values(user_id=user_id, key=KEY, value=value).on_conflict_do_nothing())
        else:
            await s.execute(delete(ListenerOption).where(ListenerOption.user_id == user_id, ListenerOption.key == KEY))
            _missed.pop(user_id, None)


class _FollowUp:
    """Paired outcome proxy on actually exposed choices. Unplayed alternatives never become negatives."""

    def __init__(self, value, now, missed):
        self.enabled = value is not None
        self.missed = missed
        self.index = defaultdict(list)
        self.rows = []
        self.used = set()
        self.trials = []
        if value is None:
            return
        self.salt = bytes.fromhex(value["salt"])
        for trial in value["trials"]:
            at = datetime.fromisoformat(trial["at"])
            if not now - reco_metrics.HISTORY < at <= now:
                continue
            self.trials.append(trial)
            for keys, scores in trial["selected"]:
                for key in keys:
                    self.index[key].append((at, keys[0], scores))

    def outcome(self, d, attempt):
        if not self.index:
            return
        start = attempt.first.ts
        # One handout belongs to at most one outcome. Never reuse an older score
        # after a re-offer or a late skip that has no binary evaluation label.
        matches = (r for key in _keys(self.salt, d.context, d.ref, d.nd_song_id) for r in self.index.get(key, ())
                   if r[0] <= start and attempt.outcome.ts <= r[0] + reco_metrics.FOLLOW_UP)
        match = max(matches, key=lambda row: row[0], default=None)
        if not match or match[:2] in self.used:
            return
        self.used.add(match[:2])
        outcome = attempt.outcome
        if outcome.kind == "finish" or outcome.early_skip:
            self.rows.append((int(outcome.kind == "finish"), start.date().isoformat(), match[2]))

    def result(self):
        if not self.enabled:
            return {"enabled": False}
        variants = []
        for i, title in enumerate(VARIANTS):
            sample = [{"label": label, "day": day, "score": scores[i]} for label, day, scores in self.rows]
            estimate = evaluate.bootstrap_days(sample, seed=31)
            variants.append({"title": title, "auc": estimate["auc"], "ci95": estimate["ci95"],
                             "changes": sum(t["changes"][i] for t in self.trials)})
        return {"enabled": True, "batches": len(self.trials), "missed": self.missed,
                "selected": sum(len(t["selected"]) for t in self.trials), "played": len(self.used),
                "completed": sum(r[0] for r in self.rows), "labels": len(self.rows), "variants": variants,
                **{key: sum(t[key] for t in self.trials) for key in ("candidates", "measured", "truncated", "top")}}


async def _metadata(s, decisions):
    ids = {d.nd_song_id for d in decisions if d.nd_song_id}
    refs = {d.ref[3:] for d in decisions if d.ref and d.ref.startswith("dz:")}
    result = {}
    for column, keys, prefix in ((Track.nd_song_id, ids, "nd:"), (Track.deezer_track_id, refs, "dz:")):
        it = iter(keys)
        while chunk := list(islice(it, 800)):
            rows = await s.execute(select(column, Track.artist, Track.genre).where(column.in_(chunk)).order_by(Track.id))
            for ident, artist, genre in rows:
                result.setdefault(prefix + ident, (artist, genre))
    return result


async def report(user_id: int):
    now = utcnow()
    async with session_scope() as s:
        # Avoid materialising an oversized ORM journal or overflowing SQLite's
        # parameter budget for contexts. Do not silently cut either cohort short.
        overflow = await s.scalar(select(PlayEvent.id).where(
            PlayEvent.user_id == user_id, PlayEvent.target_type == "track", PlayEvent.ts <= now,
            PlayEvent.ts >= now - reco_metrics.HISTORY - timedelta(hours=6),
            PlayEvent.received_at <= now, PlayEvent.superseded_scrobble.is_(False),
        ).offset(MAX_EVENTS).limit(1))
        if overflow is not None:
            raise ReportTooLarge
        events, decisions = await recommendations.load_data(s, user_id, now, reco_metrics.HISTORY.days)
        playlists = set(await s.scalars(select(Mix.nd_playlist_id).where(
            Mix.user_id == user_id, Mix.nd_playlist_id.is_not(None), Mix.created_at <= now)))
        option = await s.get(ListenerOption, (user_id, KEY))
        metadata = await _metadata(s, decisions)
    follow = _FollowUp(option.value if option else None, now, _missed.get(user_id, 0))
    return await asyncio.to_thread(reco_metrics.summarize, user_id, events, decisions, now=now,
                                   metadata=metadata, playlists=playlists, shadow=follow)
