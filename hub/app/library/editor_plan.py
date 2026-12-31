"""Calculate the exact Hub and file changes that an administrator can confirm."""
from __future__ import annotations

import re
import time
from pathlib import PurePosixPath
from typing import Annotated

from fastapi import HTTPException
from pydantic import BaseModel, ConfigDict, Field, StringConstraints, model_validator
from sqlalchemy import func, select
from sqlalchemy.ext.asyncio import AsyncSession

from app.library import editor_files as files
from app.matching.normalize import fingerprint
from app.models import Album, Track

MAX_TRACKS = 100
Text = Annotated[str, StringConstraints(strip_whitespace=True, min_length=1, max_length=512, pattern=r"^[^\x00-\x1f\x7f]+$")]
Token = Annotated[str, StringConstraints(pattern=r"^[0-9a-f]{32}$")]
TrackId = Annotated[int, Field(gt=0, le=2**63 - 1)]


class Change(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)
    ids: list[TrackId] = Field(min_length=1, max_length=MAX_TRACKS)
    artist: Text | None = None
    aliases: list[Text] = Field(default_factory=list, max_length=20)
    title: Text | None = None
    correction: bool = False
    album: Text | None = None
    year: int | None = Field(default=None, ge=1000, le=9999)
    genre: Text | None = Field(default=None, max_length=128)
    cover: Token | None = None

    @model_validator(mode="after")
    def valid_selection(self):
        if len(set(self.ids)) != len(self.ids) or (self.aliases and not self.artist):
            raise ValueError("Проверьте выбор песен и имя исполнителя")
        if (self.title or self.correction) and len(self.ids) != 1:
            raise ValueError("Для исправления названия выберите одну песню")
        if self.correction and not (self.title or self.artist):
            raise ValueError("Укажите правильное название или исполнителя")
        return self


_TRACK = ("id", "uid", "path", "nd_song_id", "album_id", "artist", "title", "album", "album_artist", "genre",
          "year", "fingerprint", "deezer_track_id", "isrc")
_ALBUM = ("id", "uid", "title", "album_artist", "genre", "year", "cover_path", "deezer_album_id", "upc")


async def snapshot(session: AsyncSession, ids: list[int]) -> tuple[dict, list[Track], list[Album]]:
    tracks = list(await session.scalars(select(Track).where(Track.id.in_(ids)).order_by(Track.id)))
    if len(tracks) != len(ids):
        raise HTTPException(409, files.STALE)
    linked = {t.nd_song_id for t in tracks if t.nd_song_id}
    if linked and await session.scalar(select(Track.nd_song_id).where(Track.nd_song_id.in_(linked))
                                       .group_by(Track.nd_song_id).having(func.count() > 1).limit(1)):
        raise HTTPException(409, "Одна песня связана с несколькими записями Хаба. Проверьте библиотеку.")
    album_ids = {t.album_id for t in tracks if t.album_id}
    albums = list(await session.scalars(select(Album).where(Album.id.in_(album_ids)).order_by(Album.id)))
    counts = dict((await session.execute(select(Track.album_id, func.count()).where(Track.album_id.in_(album_ids))
                                         .group_by(Track.album_id))).all())
    return {
        "tracks": [{key: getattr(t, key) for key in _TRACK} for t in tracks],
        "albums": [{**{key: getattr(a, key) for key in _ALBUM}, "count": counts[a.id]} for a in albums],
    }, tracks, albums


# Use the exact separator text on output. Never perform a substring replacement in a person's name.
_JOIN = re.compile(r"(\s*[,;&+×]\s*|\s+(?:x|и|and|/|vs\.?|feat(?:uring)?\.?|ft\.?|при участии)\s+)", re.I)


def _rename(display: str, old: set[str], name: str) -> str:
    # Do not replace a composite display value even if pasted verbatim into the alias list.
    parts = _JOIN.split(display)
    for i in range(0, len(parts), 2):
        if parts[i].casefold() in old:
            parts[i] = name
    return "".join(parts)


def _names(display: str, tags: dict, body: Change) -> tuple[str, list[str]]:
    credits = tags.get("ARTISTS") or (tags["ARTIST"] if len(tags.get("ARTIST", [])) > 1 else [])
    old = {alias.casefold() for alias in body.aliases} or {_JOIN.split(display, 1)[0].casefold()}
    result = _rename(display, old, body.artist)
    updated = [_rename(value, old, body.artist) for value in credits]
    if len(result) > 512:
        raise HTTPException(422, "Слишком длинное имя вместе с соавторами.")
    return result, updated


def _detail(label: str, old, new) -> str:
    return f"{label}: {old or '—'} → {new or '—'}"


def plan(before: dict, body: Change, cover: dict | None) -> dict:
    deadline = time.monotonic() + 12
    albums = {a["id"]: a.copy() for a in before["albums"]}
    previous = {a["id"]: a for a in before["albums"]}
    tracks, changes, rows = [], [], []
    for album in albums.values():
        members = [t for t in before["tracks"] if t["album_id"] == album["id"]]
        full = len(members) == album["count"]
        if not full and (body.album or body.year or cover):
            raise HTTPException(409, "Альбом, год и обложка общие. Выберите альбом целиком.")
        if not full:
            continue
        if body.album:
            album["title"] = body.album
        if body.year:
            album["year"] = body.year
        if body.genre:
            album["genre"] = body.genre
        if body.correction:
            album["deezer_album_id"] = album["upc"] = None
        if body.artist:
            aliases = {s.casefold() for s in body.aliases} or {_JOIN.split(t["artist"], 1)[0].casefold() for t in members}
            album["album_artist"] = _rename(album["album_artist"], aliases, body.artist)
            if len(album["album_artist"]) > 512:
                raise HTTPException(422, "Слишком длинное имя исполнителя альбома.")
        if cover:
            folders = {PurePosixPath(t["path"]).parent for t in members}
            if len(folders) != 1 or PurePosixPath(".") in folders:
                raise HTTPException(409, "Нет отдельной общей папки альбома для обложки.")
            path = (folders.pop() / "cover.jpg").as_posix()
            if album["cover_path"] and album["cover_path"] != path:
                raise HTTPException(409, "Проверьте расположение обложки альбома.")
            album["cover_path"] = path
            changes.append({"path": path, "stamp": files.cover_stamp(path)})
    for original in before["tracks"]:
        if time.monotonic() > deadline:
            raise HTTPException(408, "Проверка заняла слишком много времени. Выберите меньше песен.")
        track = original.copy()
        tracks.append(track)
        album = albums.get(track["album_id"])
        stamp, raw = files.inspect_track(original, album)
        tags, details = {}, []
        if body.artist:
            track["artist"], credits = _names(track["artist"], raw, body)
            if credits and credits != raw.get("ARTISTS", raw.get("ARTIST")):
                tags["ARTISTS"] = credits
                details.append(_detail("Участники", ", ".join(raw.get("ARTISTS") or raw["ARTIST"]), ", ".join(credits)))
        if body.title:
            track["title"] = body.title
        if body.album:
            if not album:
                raise HTTPException(409, "Сначала добавьте песню в альбом Хаба.")
            track["album"] = body.album
        if album and album["album_artist"] != previous[album["id"]]["album_artist"]:
            track["album_artist"] = album["album_artist"]
        if body.genre:
            track["genre"] = body.genre
        if body.year:
            track["year"] = body.year
        if body.correction:
            track["deezer_track_id"] = track["isrc"] = None
            tags.update(DEEZER_TRACK_ID=None, ISRC=None)
            if album and album["count"] == 1:
                tags["DEEZER_ALBUM_ID"] = None
            details.append("Отвязать ошибочную запись от каталога и убрать код записи; звук не меняется.")
            if album and album["count"] == 1:
                details.append("Убрать также привязку альбома из одной песни к каталогу.")
        if cover:
            if not album:
                raise HTTPException(409, "Сначала добавьте песню в альбом Хаба.")
            details.append("Новая обложка: " + cover["label"])
        for field, tag, label in (("artist", "ARTIST", "Исполнитель"), ("title", "TITLE", "Название"),
                                  ("album", "ALBUM", "Альбом"), ("album_artist", "ALBUMARTIST", "Артист альбома"),
                                  ("genre", "GENRE", "Жанр"), ("year", "DATE", "Год")):
            if original[field] != track[field]:
                value = str(track[field])
                if tag == "DATE" and raw.get(tag):
                    value += raw[tag][0][4:]
                tags[tag] = [value]
                details.append(_detail(label, original[field], track[field]))
        if track["artist"] != original["artist"] or body.title:
            track["fingerprint"] = fingerprint(track["artist"], track["title"])
        if tags or cover:
            changes.append({"path": track["path"], "stamp": stamp, "tags": tags})
            rows.append({"label": f"{original['artist']} — {original['title']}", "detail": "\n".join(details)})
    if not rows:
        raise HTTPException(409, "Нет изменений. Проверьте варианты имени и новые значения.")
    if len({item["path"] for item in changes}) != len(changes):
        raise HTTPException(409, "Папка с обложкой используется несколькими альбомами.")
    files.check_space(changes, cover["image"] if cover else None)
    return {"before": before, "after": {"albums": list(albums.values()), "tracks": tracks}, "files": changes, "rows": rows}
