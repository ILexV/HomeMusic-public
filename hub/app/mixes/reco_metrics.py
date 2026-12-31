"""Two rolling, non-overlapping cohorts of observed recommendations, not simulated plays."""
from __future__ import annotations

from collections import Counter, defaultdict, deque
from dataclasses import asdict, dataclass
from datetime import datetime, timedelta
from heapq import nlargest

from app import discovery_adoption, recommendations
from app.insights.launches import NOT_USER, Aliases, test_traffic
from app.mixes.taste import artist_key
from app.mixes.taste_math import _heard
from app.mixes.taste_snapshot import PLAYBACK_KINDS, TasteEvent, playback_attempts
from app.models import PlayEvent
from app.recommendations import Decision

PERIOD = timedelta(days=28)
FOLLOW_UP = discovery_adoption.WINDOW
HISTORY = 2 * PERIOD + FOLLOW_UP
CHANNELS = {"mix": "Микс дня", "wave": "Моя волна", "smart": "Умное перемешивание"}
ARTIST_GAP = 8


@dataclass
class _Totals:
    plays: float = 0
    completed: float = 0
    early: float = 0
    mature: float = 0
    returned: float = 0
    discoveries: float = 0
    liked: float = 0
    adopted: float = 0


class _Diversity:
    def __init__(self):
        self.recent = deque(maxlen=ARTIST_GAP)
        self.repeats = self.artists = 0
        self.genres = Counter()
        self.directions = Counter()

    def count(self, decision, metadata, journal):
        features = decision.decision_json or {}
        snapshot = features.get("track") or {}
        artist, genre = metadata
        name = artist_key(snapshot.get("artist") or journal.get("artist_credit") or artist or "")
        genre = journal.get("genre") or genre
        if name:
            self.artists += 1
            self.repeats += name in self.recent
        self.recent.append(name)
        if genre and (label := genre.strip().casefold()):
            self.genres[label] += 1
        # This is the facet assigned by affinity.attach at decision time, not a
        # cluster reconstructed from today's vectors or an inferred genre.
        direction = (features.get("score_parts") or {}).get("direction")
        if isinstance(direction, str) and direction.strip():
            self.directions[direction.strip()] += 1

    @staticmethod
    def _spread(counts):
        n = counts.total()
        # Probability that two different positions have different labels. Unlike
        # unique/N it doesn't routinely fall simply because the period got busier.
        diversity = 1 - sum(c * (c - 1) for c in counts.values()) / (n * (n - 1)) if n >= 2 else None
        return {"known": n, "distinct": len(counts), "diversity": diversity}

    def result(self):
        return {"artists": self.artists, "repeats": self.repeats,
                "genres": self._spread(self.genres), "directions": self._spread(self.directions)}


def _algorithm(decision):
    channel = CHANNELS[decision.context.partition(":")[0]]
    model = decision.policy_version if decision.policy_version in ("v1", "v2") else "версия неизвестна"
    return f"{channel} · {model}"


def _credits(decision, index, summary, algorithms, sources):
    yield summary[index], 1
    yield algorithms[_algorithm(decision)][index], 1
    for name, share in recommendations.source_shares(decision).items():
        title = recommendations.source_title(name)
        # Unrecognised legacy identifiers are not display strings.
        yield sources[title if title != name else "Прочие источники"][index], share


def _pair():
    return _Totals(), _Totals()


def _rows(entries):
    return [{"title": title, "current": asdict(pair[0]), "previous": asdict(pair[1])}
            for title, pair in sorted(entries.items(), key=lambda x: (-x[1][0].plays, -x[1][1].plays, x[0]))]


def summarize(user_id: int, events: list[PlayEvent], decisions: list[Decision], *, now: datetime,
              metadata: dict, playlists: set[str], shadow) -> dict:
    """Use the quality journal's attempt identity, recorded source credit and adoption rules.

    Play rates use the latest 2 × 28 days. Each distinct recommendation has 14
    more days to earn a return/like, so those cohorts end 14 days earlier.
    """
    since = now - HISTORY
    rows = {e.event_id: e for e in events if e.user_id == user_id and e.target_type == "track" and
            not e.superseded_scrobble and since - timedelta(hours=6) <= e.ts <= now and
            e.received_at and e.received_at <= now and (e.ref or e.nd_song_id) and
            (not test_traffic(e.client) or (e.client == "import" and e.kind in ("like", "unlike")))}
    decisions = [d for d in decisions if d.user_id == user_id and d.at <= now and (d.ref or d.nd_song_id)
                 and d.context.partition(":")[0] in CHANNELS and d.context.partition(":")[2]]
    aliases = Aliases([*rows.values(), *decisions])

    def key(row):
        return aliases.key(row.ref, row.nd_song_id)

    offers = defaultdict(list)
    for d in decisions:
        offers[key(d), d.context].append(d)
    marks = defaultdict(list)
    plays = []
    for e in rows.values():
        if e.kind in ("like", "unlike"):
            marks[key(e)].append(e)
        elif e.kind in PLAYBACK_KINDS and e.context not in NOT_USER and (e.target_data or {}).get("provenance") != "import":
            plays.append(TasteEvent.from_row(e))

    summary, algorithms, sources = _pair(), defaultdict(_pair), defaultdict(_pair)
    diversity = _Diversity(), _Diversity()
    heard, first, returns = set(), {}, defaultdict(list)
    pending = unknown_returns = unverified = 0
    for a in playback_attempts(plays, key):
        outcome = a.outcome
        if outcome is None:
            continue
        track = key(outcome)
        if any(key(e) != track for e in a.events):
            continue
        is_heard = _heard(outcome, outcome.duration_s)
        earlier = track in heard
        if is_heard:
            heard.add(track)
        if (a.context or "").partition(":")[0] not in CHANNELS:
            if is_heard and track in first:
                organic = discovery_adoption._organic(a, rows, playlists)
                if organic is not False:
                    returns[track].append((a.first.ts, outcome.ts, organic))
            continue
        at = a.first.ts
        d = max((d for d in offers.get((track, a.context), ()) if d.at <= at), key=lambda d: d.at, default=None)
        if d is None:
            unverified += at > now - 2 * PERIOD
            continue
        if d.generator == "seed":
            continue
        shadow.outcome(d, a)
        if at > now - 2 * PERIOD:
            index = int(at <= now - PERIOD)
            for counter, weight in _credits(d, index, summary, algorithms, sources):
                counter.plays += weight
                counter.completed += weight * (outcome.kind == "finish")
                counter.early += weight * outcome.early_skip
            info = metadata.get(track) or metadata.get(d.ref) or (None, None)
            journal = rows[a.first.event_id].track_metadata or rows[outcome.event_id].track_metadata or {}
            diversity[index].count(d, info, journal)
        # Anchor a return to one recommendation, never every intervening re-offer.
        if is_heard and outcome.ts > since and track not in first:
            first[track] = d, a, d.is_new_track and not earlier

    revisited = []
    for track, (d, a, new) in first.items():
        at = a.outcome.ts
        deadline = at + FOLLOW_UP
        manual = uncertain = 0
        last = at
        for started, finished, organic in returns.get(track, ()):
            if started > at and finished <= deadline:
                if organic:
                    last = max(last, finished)
                    manual += 1
                else:
                    uncertain += 1
        if manual:
            revisited.append((last, at, d, manual))
        if deadline > now:
            pending += 1
            continue
        unknown_returns += not manual and bool(uncertain)
        liked = False
        if track in marks:
            names = {alias for e in [d, *marks[track]] for alias in discovery_adoption._keys(e.ref, e.nd_song_id)}
            liked = discovery_adoption._liked(marks[track], names, a.first.ts, deadline)
        index = int(at <= now - FOLLOW_UP - PERIOD)
        for counter, weight in _credits(d, index, summary, algorithms, sources):
            counter.mature += weight
            counter.returned += weight * (manual > 0)
            counter.discoveries += weight * new
            counter.liked += weight * liked
            counter.adopted += weight * (new and (liked or manual >= 2))

    # Return only the public music credits from the original decision. No session,
    # account, launch, path, provider, listening-event or experimental identifiers.
    tracks = []
    for last, at, d, manual in nlargest(20, revisited, key=lambda item: item[0]):
        song = (d.decision_json or {}).get("track") or {}
        tracks.append({"title": song.get("title") or "Неизвестная запись", "artist": song.get("artist") or "",
                       "algorithm": _algorithm(d), "first": at.date(), "last": last.date(),
                       "manual": manual, "pending": at + FOLLOW_UP > now})
    return {"days": PERIOD.days, "follow_up_days": FOLLOW_UP.days, "until": now.isoformat() + "Z",
            "revisited": tracks,
            "artist_gap": ARTIST_GAP, "pending": pending, "unknown_returns": unknown_returns, "unverified": unverified,
            "current": asdict(summary[0]) | diversity[0].result(),
            "previous": asdict(summary[1]) | diversity[1].result(),
            "algorithms": _rows(algorithms), "sources": _rows(sources), "shadow": shadow.result()}
