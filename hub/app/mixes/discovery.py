"""Metadata-only discovery. Neither browsing nor ranking creates a playback decision."""
from __future__ import annotations

import asyncio
import math
from collections import Counter, OrderedDict, defaultdict
from dataclasses import dataclass

from app import recommendations
from app.api.schemas import SimilarityOut, SimilarTrackOut, TrackOut
from app.config import get_settings
from app.db import session_scope
from app.library.owned import annotate_tracks
from app.matching.normalize import fingerprint
from app.mixes import affinity, build, embedder, recent_offers, rhythm, smooth, wave
from app.mixes.neighbors import neighbors
from app.mixes.taste import Profile, TasteTrack, artist_key, build_profile
from app.mixes.taste_math import V2Profile
from app.models import User
from app.recommendation_policy import Policy, load_policy

_PROVIDERS = {'yandex_similar': 'Яндекс Музыка', 'ytm_radio': 'YouTube Music', 'lastfm_similar': 'Last.fm'}


@dataclass
class Match:
    candidate: build.Cand
    anchor: TasteTrack
    sound: float | None
    sources: list[str]
    liked: bool
    score: float


async def _pool(seeds: list[TasteTrack], likes: list[TasteTrack], unheard_for: Profile | None):
    # Keep each provider's original anchor. Interleaving before resolution loses that evidence.
    async def radio(seed: TasteTrack):
        gens = build.track_generators([seed], limit=30 if len(seeds) == 1 else 12)
        return await build.run_generators({k: (lambda fn=fn: asyncio.wait_for(fn(), timeout=10))
                                           for k, fn in gens.items()})

    local, *radios = await asyncio.gather(neighbors(seeds, unheard_for=unheard_for, likes=likes),
                                         *(radio(t) for t in seeds))
    results = []
    evidence = defaultdict(dict)
    for seed, group in zip(seeds, radios, strict=True):
        for r in group:
            results.append(r)
            for rank, track in enumerate(r.tracks):
                fp = fingerprint(track.artist, track.title)
                ranks = evidence[fp].setdefault(seed.key, {})
                ranks.setdefault(r.name, rank)
    if not local and all(r.error for r in results):
        raise wave.WaveError(503, 'Источники похожих песен сейчас недоступны')
    results.append(build.GenResult('audio_neighbors', tracks=local))
    candidates = build.merge(results)
    await build.link_library(candidates)
    return candidates, evidence


def _rank(c: build.Cand, p: Profile, seeds: list[TasteTrack], evidence: dict[str, dict[str, int]],
          weights, vectors, policy: Policy, liked: bool, exact: bool) -> Match | None:
    v = vectors.get(c.key)
    # With one selected recording the direction of *that song* takes precedence over
    # the largest profile facet. A missing measurement is neutral, not a match.
    choices = []
    for seed in seeds:
        ranks = evidence.get(seed.key, {})
        sound = None
        if v and (sv := vectors.get(seed.key)):
            sound = max(-1., min(1., math.sumprod(v, sv)))
        if (exact or not ranks) and (sound is None or sound < affinity.CLOSE):
            continue
        agreement = sum(weights.get(g, .5) * (c.direction_weights or {}).get(g, 1.) / math.log2(pos + 2)
                        for g, pos in ranks.items())
        provider = min(1., agreement / 1.5)
        fit = c.sim or 0.
        if v and sound is not None and isinstance(p, V2Profile) and p.geometry and p.geometry.facets:
            center = max(p.geometry.facets, key=lambda f: math.sumprod(sv, f.center)).center
            if math.sumprod(sv, center) > 0:
                fit = .5 * (fit + math.sumprod(v, center))
        if c.likeness is not None:
            fit = .5 * (fit + c.likeness)
        value = .40 * (sound or 0.) + .25 * fit + .15 * provider
        choices.append((value, seed, sound, ranks))
    if not choices:
        return None
    value, seed, sound, ranks = max(choices, key=lambda x: x[0])
    known = p.find(ref=c.track.ref, nd_song_id=c.nd_song_id, fp=wave.fp_of(c))
    history = min(1., max(0., p.artists.get(c.artist, 0)) / 6)
    if known:
        history += min(1., known.score / 4) + min(.5, .25 * known.manual_returns)
    history -= min(1., .4 * p.artist_track_dislikes[c.artist])
    novelty = 0. if liked or c.familiar else .5 if known and known.last_played else 1.
    value += .10 * max(-1., min(1., history)) + .10 * novelty
    # This scale is 0..1, unlike the generator-weighted wave and daily mix.
    value += .2 * (c.dna_fit + c.moment_fit)
    if known:
        value -= .35 * known.fatigue
    factor = policy.multiplier(c)
    score = (value * factor if value >= 0 else value / factor) - c.recent_offer_penalty
    return Match(c, seed, sound, [_PROVIDERS[g] for g in sorted(ranks, key=ranks.get)], liked, score)


def _select(matches: list[Match], limit: int) -> list[Match]:
    artists, seeds = Counter(), Counter()
    out = []
    while matches and len(out) < limit:
        best = max(matches, key=lambda m: m.score - .12 * artists[m.candidate.artist] - .03 * seeds[m.anchor.key])
        matches.remove(best)
        artist = best.candidate.artist
        if artists[artist] >= 2:
            continue
        artists[artist] += 1
        seeds[best.anchor.key] += 1
        out.append(best)
    return out


# Pure recording features only, never personalized ranks, sources, or user history. A different
# geometry revision (including a replaced recording) cannot reuse yesterday's measurements.
_traits: OrderedDict[tuple[str, str], tuple[float, float]] = OrderedDict()
_trait_slot = asyncio.Lock()


async def _measure_traits(p: Profile, keys: list[str]) -> dict[str, tuple[float, float]]:
    if not keys or not isinstance(p, V2Profile) or not p.geometry or p.geometry.model == 'fake':
        return {}
    space = p.geometry.space_id
    try:
        async with asyncio.timeout(4), _trait_slot:
            missing = [k for k in keys if (space, k) not in _traits]
            if missing:
                model, axes = await wave.audio_contrasts(missing, ['energy', 'vocals'])
                if model == p.geometry.model:
                    for k in axes['energy'].keys() & axes['vocals'].keys():
                        _traits[space, k] = axes['energy'][k], axes['vocals'][k]
                    while len(_traits) > 512:
                        _traits.popitem(last=False)
    except (TimeoutError, embedder.EmbedderDown):
        # Optional evidence must never hold up the list when the text model is cold.
        pass
    return {k: _traits[space, k] for k in keys if (space, k) in _traits}


def _describe(m: Match, row: TrackOut, tempo: dict[str, rhythm.Rhythm],
              traits: dict[str, tuple[float, float]]) -> SimilarTrackOut:
    c, seed = m.candidate, m.anchor
    title = f'{seed.artist} — {seed.title}'
    why = []
    if m.sound is not None and m.sound >= affinity.CLOSE:
        why.append('Очень близкое звучание' if m.sound >= .65 else 'Близкое звучание')
    if seed.key in traits and c.key in traits:
        a_energy, a_voice = traits[seed.key]
        b_energy, b_voice = traits[c.key]
        shared = []
        if abs(a_energy - b_energy) <= .08:
            if min(a_energy, b_energy) >= .06:
                shared.append('энергичное звучание')
            elif max(a_energy, b_energy) <= -.06:
                shared.append('спокойное звучание')
        if min(a_voice, b_voice) >= .05:
            shared.append('выраженный вокал')
        elif max(a_voice, b_voice) <= -.05:
            shared.append('инструментальное звучание')
        if shared:
            why.append('По оценке модели у обоих треков ' + ' и '.join(shared))
    a, b = tempo.get(seed.key), tempo.get(c.key)
    if a and b:
        if abs(a.bpm - b.bpm) <= .05 * a.bpm:
            why.append(f'Близкий темп: {round(a.bpm)} и {round(b.bpm)} BPM')
        if a.camelot == b.camelot:
            why.append('Одинаковая тональность')
        if abs(a.energy - b.energy) <= .05:
            why.append('Сходная громкость записи')
    if c.artist and c.artist == artist_key(seed.artist):
        why.append('Тот же исполнитель')
    if seed.track and seed.track.album_ref and seed.track.album_ref == c.track.album_ref:
        why.append('С одного альбома')
    if c.inspiration and c.inspiration != title:
        why.append(f'По звучанию близко к «{c.inspiration}»')
    if c.moment_fit > 0:
        why.append('Есть участки, похожие на ваши любимые фрагменты')
    if c.dna_fit > 0:
        why.append('Соответствует вашим настройкам музыкальной ДНК')
    if len(m.sources) > 1:
        why.append('Несколько сервисов рекомендуют этот трек')
    elif not why and m.sources:
        why.append('Из радио по исходному треку' if m.sources == ['YouTube Music'] else 'В списке похожих песен сервиса')
    if not m.liked and c.novelty == build.NEW_TRACK_KNOWN_ARTIST:
        why.append('Новая песня знакомого исполнителя')
    if row.source == 'nd':
        row.owned, row.nd_song_id = True, row.id
    similarity = SimilarityOut(sound=m.sound, sources=m.sources, familiar=c.familiar or m.liked, liked=m.liked,
                               tempo_bpm=round(b.bpm) if b else None, seed_tempo_bpm=round(a.bpm) if a else None)
    return SimilarTrackOut(**row.model_dump(), inspiration=title, explanation=why, similarity=similarity)


async def _output(p: Profile, matches: list[Match]) -> list[SimilarTrackOut]:
    if not matches:
        return []
    # Only check existing, file-versioned rhythm records for the displayed shortlist.
    keys = list(dict.fromkeys(k for m in matches for k in (m.candidate.key, m.anchor.key)))
    measured = list(dict.fromkeys(k for m in matches if m.sound is not None for k in (m.candidate.key, m.anchor.key)))
    files, traits = await asyncio.gather(smooth.sources(p.user_id, keys), _measure_traits(p, measured))
    values = await asyncio.gather(*(rhythm.cached(src.path) for src in files.values()))
    tempo = {k: v for k, v in zip(files, values, strict=True) if v}
    async with session_scope() as s:
        rows = await annotate_tracks(s, [m.candidate.track for m in matches], p.user_id)
    return [_describe(m, row, tempo, traits) for m, row in zip(matches, rows, strict=True)]


async def discover(user: User, *, ref: str | None = None, songs: list[TrackOut] | None = None,
                   exact: bool = False) -> list[SimilarTrackOut]:
    cfg = get_settings().cfg.mixes
    async with session_scope() as s:
        p = await build_profile(s, user, model=cfg.taste_model)
    if ref:
        track = await wave.track_seed(ref, user)
        c = build.Cand(track)
        await build.link_library({track.ref: c})
        seed = wave.taste_of(track)
        seed.nd_song_id = ref[3:] if ref.startswith('nd:') else c.nd_song_id
        seed.key = f'nd:{seed.nd_song_id}' if seed.nd_song_id else track.ref
        seeds = [seed]
        likes = await affinity.exact_likes(p)
    else:
        likes = []
        for song in songs or []:
            if not song.artist or not song.title or p.disliked(ref=song.ref, nd_song_id=song.nd_song_id,
                                                               artist=song.artist, artist_ref=song.artist_ref):
                continue
            t = p.find(ref=song.ref, nd_song_id=song.nd_song_id)
            key = f'nd:{song.nd_song_id}' if song.nd_song_id else song.ref
            likes.append(TasteTrack(key, song.ref, song.nd_song_id, song.artist, song.title, song.duration_s,
                                    liked=bool(t and t.liked), track=song))
        likes = affinity.rotate(p, likes, len(likes))
        seeds = likes[:4]
    if not seeds:
        return []
    pool, evidence = await _pool(seeds, likes, p if exact else None)
    policy = await load_policy(user.id)
    exclude = {k for seed in (seeds if ref else likes) for k in (seed.key, seed.ref, seed.fp) if k}
    candidates = [c for c in pool.values() if c.track.ref not in exclude and c.key not in exclude
                  and wave.fp_of(c) not in exclude and not policy.blocked(c) and build.keep(c, p, cfg)]
    if exact:
        unheard = await affinity.unplayed(p, candidates, likes)
        candidates = [c for c in candidates if c.track.ref in unheard]
    if not candidates:
        return []
    vectors = await affinity.measure(p, candidates, likes, [t.key for t in seeds])
    await affinity.attach(p, candidates, vectors, likes, exact=exact)
    await build.personalize(user.id, candidates)
    weights = await recommendations.adapted_weights(user.id, cfg.weights)
    offered = await recent_offers.load(user.id, now=p.now)
    liked = {k for t in likes for k in (t.key, t.ref, t.fp) if k}
    matches = []
    for c in candidates:
        c.recent_offer_penalty = recent_offers.penalty(offered, c.track.ref, c.nd_song_id)
        fp = wave.fp_of(c)
        if match := _rank(c, p, seeds, evidence[fp], weights, vectors, policy,
                          c.key in liked or c.track.ref in liked or fp in liked, exact):
            matches.append(match)
    return await _output(p, _select(matches, 12 if ref else 24))
