"""Compose a finite queue from the shared, playable catalog and the listener's own evidence."""
from __future__ import annotations

import asyncio
import math
import re
from dataclasses import dataclass, field
from datetime import UTC, datetime, timedelta
from zoneinfo import ZoneInfo

import httpx
from pydantic import BaseModel
from sqlalchemy import func, select
from sqlalchemy.ext.asyncio import AsyncSession

from app.ai.director_intent import ENERGY, GENRES, Brief, Part, classify, interpret
from app.api.schemas import TrackOut
from app.catalog.deezer import CatalogNotFound, DeezerError
from app.config import get_settings
from app.mixes import embedder
from app.mixes.affinity import CLOSE
from app.mixes.build import Cand
from app.mixes.resolve import library_track
from app.mixes.taste import Profile, artist_key, build_profile
from app.mixes.wave import PREFERENCE_PROMPTS
from app.models import AiUsage, Album, Track, User, utcnow
from app.recommendation_policy import read_policy
from app.services import svc

MAX_SONGS = 120
AUDIO_LIMIT = 500  # /text limit; the same keys must be scored for each contrast
_ENERGY = {"calm": "Спокойно", "energetic": "Энергично", "any": "В основном ритме"}
_GENRE = {"electronic": "электроника", "hip-hop": "хип-хоп", "jazz": "джаз", "rock": "рок",
          "pop": "поп", "classical": "классика", "metal": "метал", "blues": "блюз", "reggae": "регги"}
_AGGRESSIVE = "aggressive shouted vocals, screaming and growling"
_SOFT = "gentle relaxed vocals or soft instrumental music"


class Selection(TrackOut):
    phase: str
    reason: str


class Playlist(BaseModel):
    summary: str
    target_s: int
    duration_s: int
    notes: list[str]
    tracks: list[Selection]
    cost_usd: float

    def chat_reply(self) -> dict:
        phases = " → ".join(dict.fromkeys(t.phase for t in self.tracks))
        return {"reply": "\n".join(filter(None, [self.summary, phases, *self.notes])), "done": [], "actions": [],
                "cost_usd": self.cost_usd, "tracks": [t.model_dump(mode="json", exclude_none=True,
                    exclude={"reason", "phase"}) for t in self.tracks]}


@dataclass
class Seed:
    artists: set[str] = field(default_factory=set)
    keys: list[str] = field(default_factory=list)


async def _seed(artist: str) -> Seed:
    # Only a verified exact artist can introduce related artists and audio anchors. No preview downloads.
    result = Seed()
    if not artist or svc.deezer is None:
        return result
    try:
        async with asyncio.timeout(2.5):
            matches = await svc.deezer.search(artist, kinds=("artist",), limit=5)
            hit = next((a for a in matches.artists if artist_key(a.name) == artist_key(artist)), None)
            if hit:
                related = await svc.deezer.get_artist_related(hit.id)
                result.artists.update(a.name for a in related)
                top = await svc.deezer.get_artist_top(hit.id)
                result.keys.extend(t.ref for t in top if t.artist_ref == hit.ref)
    except (TimeoutError, httpx.HTTPError, CatalogNotFound, DeezerError):
        pass  # local songs by this artist are also valid anchors
    return result


def week_start(now: datetime, timezone: str) -> datetime:
    local = now.replace(tzinfo=UTC).astimezone(ZoneInfo(timezone))
    monday = (local - timedelta(days=local.weekday())).replace(hour=0, minute=0, second=0, microsecond=0)
    return monday.astimezone(UTC).replace(tzinfo=None)


@dataclass
class Song:
    candidate: Cand
    key: str
    artist: str
    genre: str
    energy: str
    identity: str
    priority: float
    seed: str
    bass: bool

    def genre_matches(self, part: Part) -> bool:
        return bool(part.genre and part.genre.casefold() in self.genre)

    def metadata(self, part: Part) -> float:
        energy = 0 if not self.energy or part.energy == "any" else (1 if part.energy == self.energy else -1)
        return self.priority + 1.3 * self.genre_matches(part) + 1.6 * energy


async def _pool(s: AsyncSession, p: Profile, brief: Brief, seed: Seed) -> list[Song]:
    policy = await read_policy(s, p.user_id)
    since = week_start(p.now, get_settings().timezone) if brief.skip_week else None
    recent = {fp for t in p.tracks.values() if t.last_heard and t.last_heard >= since and (fp := t.fp)} if since else set()
    anchor = artist_key(brief.artist)
    related = {artist_key(name) for name in seed.artists}
    # Read only public catalog columns, not file paths or another user's private uploads. Include
    # older reference artists and requested styles before filling the bounded pool from recent additions.
    tag = func.coalesce(func.nullif(func.trim(Track.genre), ""), Album.genre, "")
    query = select(Track.id, Track.nd_song_id, Track.deezer_track_id, Track.artist, Track.title, Track.album,
                   Track.duration_s, Track.fingerprint, Track.explicit, Track.isrc, tag.label("tag")).where(
        Track.nd_song_id != "", Track.duration_s > 0, Track.title != "").outerjoin(Album, Album.id == Track.album_id)
    if anchor:
        query = query.order_by((func.unicode_casefold(Track.artist) == brief.artist.casefold()).desc())
        if seed.artists:
            query = query.order_by(func.unicode_casefold(Track.artist).in_([a.casefold() for a in seed.artists]).desc())
    genres = {part.genre.casefold() for part in brief.parts if part.genre}
    if genres:
        genres.update(_GENRE.get(g, g) for g in tuple(genres))
        query = query.order_by(func.unicode_casefold(tag).in_(genres).desc())
    songs = []
    tags = {}
    for row in await s.execute(query.order_by(Track.id.desc()).limit(2000)):
        track = library_track(row)
        candidate = Cand(track, nd_song_id=row.nd_song_id, library_track_id=row.id)
        artist = candidate.artist
        if anchor and artist == anchor and len(seed.keys) < 32:
            seed.keys.append(candidate.key)
        if policy.blocked(candidate) or p.disliked(ref=track.ref, nd_song_id=row.nd_song_id,
                                                  artist=track.artist, artist_ref=track.artist_ref):
            continue
        known = p.find(ref=track.ref, nd_song_id=row.nd_song_id, fp=row.fingerprint)
        if since and (row.fingerprint in recent or (known and known.last_heard and known.last_heard >= since)):
            continue
        labels = f"{row.title} {row.tag}".casefold()
        if brief.gentle_vocals and re.search(r"\b(?:scream\w*|growl\w*|скрим\w*|гроул\w*|агрессивн\w*)\b", labels):
            continue
        source = "Похожий исполнитель" if artist in related else "Исполнитель из запроса" if anchor and artist == anchor else ""
        energy = classify(labels, ENERGY)
        bass = bool(re.search(r"\b(?:bass\w*|dubstep|trap|бас\w*)\b", labels))
        priority = .35 * math.tanh(p.artists.get(artist, 0)) + (.4 * math.tanh(known.score) if known else 0)
        priority += (1.4 if source else 0) + (.65 if brief.deep_bass and bass else 0)
        if brief.driving and not energy and re.search(r"\b(?:drive|driving|road|дорог\w*|шоссе)\b", labels):
            priority += .5
        if policy.multiplier(candidate) < 1:
            priority -= 1.5
        if row.tag not in tags:
            tags[row.tag] = f"{row.tag.casefold()} {classify(row.tag, GENRES)}"
        songs.append(Song(candidate, candidate.key, artist, tags[row.tag], energy, row.fingerprint, priority, source, bass))
    if len(songs) <= AUDIO_LIMIT:
        return songs
    # Interleave per-section shortlists so the opening genre cannot occupy all scoring slots.
    short = {}
    ranked = [sorted(songs, key=lambda song: -song.metadata(part)) for part in brief.parts]
    for group in zip(*ranked, strict=True):
        for song in group:
            short[song.key] = song
            if len(short) == AUDIO_LIMIT:
                return list(short.values())
    return list(short.values())


def _prompt(brief: Brief, part: Part) -> str:
    descriptors = [part.genre, part.sound,
        {"calm": "calm gentle music with a relaxed beat", "energetic": "energetic intense upbeat music",
         "any": ""}[part.energy],
        "deep powerful sub bass" if brief.deep_bass else "", _SOFT if brief.gentle_vocals else "",
        "steady rhythm for an evening road trip" if brief.driving else ""]
    return ", ".join(x for x in descriptors if x)


@dataclass
class Audio:
    text: dict[str, dict[str, float]] = field(default_factory=dict)
    similar: dict[str, float] = field(default_factory=dict)
    energy: dict[str, float] = field(default_factory=dict)


async def _audio(brief: Brief, songs: list[Song], seed: Seed, notes: list[str]) -> Audio:
    audio = Audio()
    if not songs:
        return audio
    prompts = [_prompt(brief, part) for part in brief.parts]
    if brief.gentle_vocals:
        prompts.extend([_AGGRESSIVE, _SOFT])
    progression = {p.energy for p in brief.parts} >= {"calm", "energetic"}
    if progression:
        prompts.extend(PREFERENCE_PROMPTS["energy"])
    prompts = list(dict.fromkeys(filter(None, prompts)))
    if not prompts and not seed.keys:
        return audio
    if not embedder.configured():
        notes.append("Аудиоанализ недоступен: учитываем только теги и ваш вкус.")
        return audio
    keys = [song.key for song in songs]
    wanted = set(keys)
    try:
        async with asyncio.timeout(10), embedder.EmbedderClient() as client:
            if seed.keys:
                try:
                    profile = await client.profile_v2(dict.fromkeys(seed.keys, 1.0), [])
                    if profile.facets and profile.model and profile.model != "fake":
                        audio.similar = (await client.similarity_v2(keys, profile)).scores
                except embedder.EmbedderDown:
                    notes.append("Звучание исполнителя недоступно для сравнения. Используем связи каталога.")
            if not prompts:
                return audio
            responses = await asyncio.gather(*(client._post("/text", {"text": text, "keys": keys, "limit": len(keys)})
                                                for text in prompts))
            model = None
            for text, response in zip(prompts, responses, strict=True):
                if not isinstance(response, dict) or not isinstance(response.get("results"), list):
                    raise embedder.EmbedderDown("invalid prompt response")
                name = response.get("model")
                if not isinstance(name, str) or name in ("", "fake") or (model and name != model):
                    raise embedder.EmbedderDown("inconsistent audio model")
                model = name
                audio.text[text] = {r["key"]: r["sim"] for r in response["results"] if isinstance(r, dict)
                    and isinstance(r.get("key"), str) and r["key"] in wanted and type(r.get("sim")) in (float, int)
                    and -1.0001 <= r["sim"] <= 1.0001}
            if progression:
                calm, energetic = (audio.text[t] for t in PREFERENCE_PROMPTS["energy"])
                audio.energy = {k: energetic[k] - calm[k] for k in energetic.keys() & calm.keys()}
    except (TimeoutError, embedder.EmbedderDown):
        audio.text.clear()
        notes.append("Аудиоанализ недоступен: звуковые признаки учтены не полностью.")
    return audio


def _phase(index: int, part: Part) -> str:
    genre = _GENRE.get(part.genre.casefold(), part.genre)
    return f"{index + 1}. {_ENERGY[part.energy]}" + (f" · {genre}" if genre else "")


def _compose(brief: Brief, songs: list[Song], audio: Audio, target: int, notes: list[str]) -> list[Selection]:
    selected = []
    fingerprints, refs, keys = set(), set(), set()
    artists = []
    elapsed = 0
    ascending = next((p.energy == "calm" for p in brief.parts if p.energy != "any"), True)
    span = max(map(abs, audio.energy.values()), default=0)
    unverified = 0
    gentle = audio.text.get(_SOFT, {})
    aggressive = audio.text.get(_AGGRESSIVE, {})
    for index, part in enumerate(brief.parts):
        phase = _phase(index, part)
        scores = audio.text.get(_prompt(brief, part), {})
        low, high = min(scores.values(), default=0), max(scores.values(), default=0)
        ranked = []
        for song in songs:
            key = song.key
            similar = audio.similar.get(key, 0)
            if brief.artist and not song.seed and similar < CLOSE:
                continue
            if brief.gentle_vocals and key in aggressive and key in gentle and aggressive[key] > gentle[key]:
                continue
            if part.energy != "any" and song.energy and song.energy != part.energy:
                continue
            reason = []
            score = song.metadata(part)
            if span and key in audio.energy and part.energy != "any":
                direction = 1 if part.energy == "energetic" else -1
                score += 2 * direction * audio.energy[key] / span
            if similar >= CLOSE:
                score += similar * 2
                reason.append("Похожее звучание")
            elif song.seed:
                reason.append(song.seed)
            if key in scores and high > low:
                score += 3 * (scores[key] - low) / (high - low)
                reason.append("Сравнение по звуку")
            if song.genre_matches(part):
                reason.append("Жанр")
            if song.energy and part.energy == song.energy:
                reason.append("Ритм по тегам")
            if brief.deep_bass and song.bass:
                reason.append("Бас по тегам")
            ranked.append((score, song, " · ".join(reason)))
        ranked.sort(key=lambda item: -item[0])
        start = len(selected)
        until = round(target * (index + 1) / len(brief.parts))
        # Prefer artist spacing while still allowing a small library to fill the requested time.
        tagged = False
        while elapsed < until and len(selected) < MAX_SONGS:
            first = None
            remaining = until - elapsed
            recent_artists = artists[-2:]
            for _, song, reason in ranked:
                c = song.candidate
                if song.identity in fingerprints or song.key in keys or c.track.ref in refs:
                    continue
                duration = c.track.duration_s
                if duration >= 2 * remaining:
                    continue
                if first is None or abs(duration - remaining) < abs(first[0].candidate.track.duration_s - remaining):
                    first = (song, reason)
                if song.artist not in recent_artists and duration <= remaining:
                    first = (song, reason)
                    break
            if first is None:
                break
            song, reason = first
            c = song.candidate
            fingerprints.add(song.identity)
            keys.add(song.key)
            refs.add(c.track.ref)
            tagged |= song.genre_matches(part)
            artists.append(song.artist)
            elapsed += c.track.duration_s
            if song.key not in scores or (brief.gentle_vocals and (song.key not in aggressive or song.key not in gentle)):
                unverified += 1
            selected.append(Selection(**c.track.model_dump(), owned=True, library_track_id=c.library_track_id,
                                      nd_song_id=c.nd_song_id, phase=phase, reason=reason or "Приблизительный подбор"))
        if len(selected) == start:
            notes.append(f"{phase}: не удалось заполнить часть подборки.")
        elif part.genre and not tagged:
            notes.append(f"{phase}: жанр не подтверждён тегами.")
        if audio.energy:
            # Keep the sections intact but make the transition gradual within each one.
            selected[start:] = sorted(selected[start:], reverse=not ascending,
                                      key=lambda t: audio.energy.get(embedder.song_key(t.nd_song_id), 0))
    if brief.artist and not selected:
        notes.append(f"Не нашлось доступных записей с подтверждённой связью с «{brief.artist}».")
    if unverified and any(_prompt(brief, part) for part in brief.parts):
        notes.append(f"Без оценки по звуку: {unverified} из {len(selected)}. Ритм и тембр могут отличаться.")
    if brief.gentle_vocals and selected:
        notes.append("Отбор без агрессивного вокала приблизительный: это не проверка текста и голоса.")
    return selected


def _clock(seconds: int) -> str:
    return f"{seconds // 60}:{seconds % 60:02d}"


async def compose(s: AsyncSession, user: User, text: str) -> Playlist:
    """Caller reserves one shared assistant message. No mutations of playlists, downloads or taste."""
    brief, notes, usage = await interpret(text)
    if usage.tokens_in or usage.tokens_out or usage.cost_usd:
        s.add(AiUsage(user_id=user.id, kind="chat", tokens_in=usage.tokens_in, tokens_out=usage.tokens_out,
                      cost_usd=usage.cost_usd))
        await s.commit()  # release the SQLite writer before catalog and audio calls
    target = (brief.minutes or 60) * 60
    details = [f"ориентир — {brief.artist}" if brief.artist else "", "глубокий бас" if brief.deep_bass else "",
               "для поездки" if brief.driving else ""]
    if any(details):
        notes.insert(0, "Запрос: " + ", ".join(filter(None, details)) + ".")
    if not brief.minutes:
        notes.append("Длительность не указана: цель — один час.")
    if brief.skip_week:
        notes.append("Исключены прослушанные с понедельника по истории Хаба.")
    if not (brief.artist or brief.minutes or brief.skip_week or any(_prompt(brief, part) for part in brief.parts)):
        notes.append("Уточните исполнителя, жанр, звучание или длительность.")
        return Playlist(summary="Не удалось разобрать описание", target_s=target, duration_s=0, notes=notes,
                        tracks=[], cost_usd=usage.cost_usd)
    seed = await _seed(brief.artist)
    profile = await build_profile(s, user, now=utcnow(), model="v2")
    songs = await _pool(s, profile, brief, seed)
    await s.commit()  # do not hold a connection while waiting for the embedder
    audio = await _audio(brief, songs, seed, notes)
    tracks = _compose(brief, songs, audio, target, notes)
    total = sum(t.duration_s for t in tracks)
    if not songs:
        notes.append("Нет подходящих треков с известной длительностью в библиотеке Navidrome.")
    if total != target:
        notes.append(f"{'Не хватает' if total < target else 'Дольше на'} {_clock(abs(total - target))} мин.")
    return Playlist(summary=f"Треков: {len(tracks)} · {_clock(total)} из {_clock(target)} мин", target_s=target,
                    duration_s=total, notes=notes, tracks=tracks, cost_usd=usage.cost_usd)
