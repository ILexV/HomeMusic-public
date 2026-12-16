"""Tolerant search for a listener, never for deciding whether two recordings are the same."""

from __future__ import annotations

import re
import unicodedata
from collections import Counter
from collections.abc import Iterable
from functools import cache, lru_cache
from heapq import nlargest

from rapidfuzz.distance import OSA

from app.matching.normalize import to_latin

_EN = "`qwertyuiop[]asdfghjkl;'zxcvbnm,."
_RU = "ёйцукенгшщзхъфывапролджэячсмитьбю"
_LAYOUT = str.maketrans(_EN + _RU, _RU + _EN)
_WORDS = re.compile(r"[^\W_]+")
_REPEATS = re.compile(r"(.)\1+")


def _clean(s: str) -> str:
    # Keep guests, version labels and text in parentheses: a listener can search for those, too.
    s = unicodedata.normalize("NFKC", s).replace("ё", "е").replace("$", "s")
    return " ".join(_WORDS.findall(s))


# Only immutable spellings survive a request. A rename, import or deletion needs no invalidation,
# and neither account history nor a track id ever enters these caches.
@lru_cache(maxsize=65536)
def _field(raw: str) -> tuple[str, str, tuple[str, ...]]:
    literal = raw.casefold()
    text = _clean(literal)
    words = tuple(text.split())
    if len(words) > 1:
        words += (text.replace(" ", ""),)
    return literal, text, words


@lru_cache(maxsize=65536)
def _spelling(word: str) -> tuple[str, str]:
    latin = to_latin(word).replace(" ", "")
    sound = latin.replace("ee", "i").replace("ph", "f").replace("w", "v").replace("y", "i")
    return latin, _REPEATS.sub(r"\1", sound)


def _similar(word: str, layout: str, target: str) -> int:
    if word == target:
        return 80
    if len(word) >= 3 and word in target:
        return 70
    if len(word) < 3 or len(target) < 3 or not word.isalpha() or not target.isalpha():
        return 0
    if layout == target:
        return 65
    latin, sound = _spelling(word)
    other, heard = _spelling(target)
    size = min(len(latin), len(other))
    if size >= 3 and latin == other:
        return 65
    if size < 4:
        return 0
    # One adjacent transposition counts as one edit. Permit a second error only in long names.
    edits = 2 if size >= 8 else 1
    distance = OSA.distance(latin, other, score_cutoff=edits)
    if distance <= edits:
        return 60 - 5 * distance
    # Stylized spellings (Oxxxymiron), and a missing vowel after phonetic folding (Weeknd).
    if size >= 5 and (sound == heard or (
        sound[0] == heard[0] and abs(len(sound) - len(heard)) == 1
        and OSA.distance(sound, heard, score_cutoff=1) == 1
    )):
        return 45
    return 0


def rank_library(rows: Iterable[tuple[int, str, str, str | None, str | None, str | None]], q: str,
                 plays: Iterable[tuple[str | None, str | None]], limit: int) -> list[int]:
    """Rank current library rows before truncation. Recent completed listens break relevance ties only."""
    history = Counter(f"nd:{song}" if song else ref for song, ref in plays)
    literal = q.casefold()
    text = _clean(literal)
    layout = _clean(literal.translate(_LAYOUT)) if len(text) >= 3 else ""
    words = {word: word.translate(_LAYOUT) for word in text.split()}
    compact = text.replace(" ", "")
    # Score each distinct vocabulary word once per query term, not once per track or album.
    similar = lru_cache(maxsize=65536)(_similar)

    @cache
    def field_score(raw: str) -> tuple[int, tuple[str, ...]]:
        folded, clean, tokens = _field(raw)
        if literal == folded:
            score = 100
        elif text and text == clean:
            score = 95
        elif literal in folded:
            score = 90 if text and f" {text} " in f" {clean} " else 85
        elif text and text in clean:
            score = 82
        elif layout and layout == clean:
            score = 65
        elif len(words) > 1 and len(compact) >= 4 and tokens and compact in tokens[-1]:
            # Missing spaces are fine, but don't treat a short additional word as an edit to drop.
            score = 80
        else:
            score = 0
        return score, tokens

    def matches():
        for track_id, title, artist, album, song, deezer in rows:
            fields = field_score(title), field_score(artist), field_score(album or "")
            score = max(fields[0][0], fields[1][0], fields[2][0])
            if score < 80 and words:
                # All query terms must be accounted for; title, artist and album can each supply some.
                weakest = 80
                for word, keys in words.items():
                    best = max((similar(word, keys, t) for _, tokens in fields for t in tokens), default=0)
                    weakest = min(weakest, best)
                    if weakest <= score:
                        break
                score = max(score, weakest)
            if score:
                heard = (history[f"nd:{song}"] if song else 0) + (history[f"dz:{deezer}"] if deezer else 0)
                yield score, heard, -track_id

    return [-neg_id for _, _, neg_id in nlargest(limit, matches())]
