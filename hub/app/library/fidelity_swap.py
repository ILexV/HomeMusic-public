"""Pinned, same-directory atomic replacement. Originals are kept outside Navidrome and outside trash."""
from __future__ import annotations

import hashlib
import os
import re
import secrets
import stat
import time
from contextlib import ExitStack, suppress
from dataclasses import dataclass
from pathlib import Path, PurePosixPath
from typing import BinaryIO

from mutagen import MutagenError

from app.config import get_settings
from app.library import care, tagger
from app.library.fidelity_check import stamp
from app.models import Album, Track

_DIRECTORY = os.O_RDONLY | os.O_NOFOLLOW | os.O_DIRECTORY
_RESERVE = 64 * 2**20


class Refused(Exception):
    pass


def _folder(stack: ExitStack, path: Path | str, parent: int | None = None) -> int:
    fd = os.open(path, _DIRECTORY, dir_fd=parent)
    stack.callback(os.close, fd)
    return fd


def _new(folder: int, name: str) -> BinaryIO:
    fd = os.open(name, os.O_RDWR | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=folder)
    return os.fdopen(fd, "w+b")


def _space(folder: int) -> int:
    free = os.fstatvfs(folder)
    return free.f_bavail * free.f_frsize


def _copy(source: BinaryIO, dest: BinaryIO, expected: str, deadline: float) -> None:
    digest = hashlib.sha256()
    source.seek(0)
    while block := source.read(2**20):
        if time.monotonic() > deadline:
            raise Refused("Копирование заняло слишком много времени")
        digest.update(block)
        dest.write(block)
    dest.flush()
    if digest.hexdigest() != expected:
        raise Refused("Запись изменилась после сравнения. Сравните заново.")
    os.fsync(dest.fileno())


def _proc(file: BinaryIO) -> Path:
    return Path(f"/proc/self/fd/{file.fileno()}")


def _tags(file: BinaryIO, track: Track) -> dict:
    fields = tagger.read_tag_fields(_proc(file))
    if fields.get("track_uid") != track.uid:
        raise Refused("Идентификатор внутри файла не совпадает с библиотекой")
    return fields


def attributes(track: Track) -> dict:
    # Only the recording changes, never the user's track or its catalog/playlist references.
    return {"duration_s": track.duration_s, "codec": track.codec, "bitrate_kbps": track.bitrate_kbps,
            "source": track.source, "source_url": track.source_url,
            "source_upload_date": track.source_upload_date.isoformat() if track.source_upload_date else None}


@dataclass(frozen=True)
class Version:
    uid: str
    nd: str
    revision: tuple[int, ...]
    checksum: str
    metadata: tuple

    @classmethod
    def of(cls, track: Track, revision: tuple[int, ...], checksum: str) -> Version:
        return cls(track.uid, track.nd_song_id, revision, checksum,
                   (track.artist, track.title, track.album_id, track.album, track.album_artist, track.year, track.path,
                    track.isrc, track.deezer_track_id, track.explicit, track.locked, track.track_no, track.disc_no,
                    track.fingerprint, *attributes(track).values()))

    def check(self, track: Track, file: BinaryIO) -> None:
        if self != Version.of(track, stamp(os.fstat(file.fileno())), self.checksum):
            raise Refused("Запись изменена. Сравните заново.")

    def recheck(self, track: Track) -> None:
        with care._open(track.path)[0] as file:
            self.check(track, file)


class Swap:
    """Keep directory handles pinned between staging, the database transaction and compensation."""

    def __init__(self, track: Track, album: Album, original: Version):
        self.stack = ExitStack()
        self.track = track
        self.album = album
        self.original = original
        self.name = PurePosixPath(track.path).name
        self.temp = f".fidelity-{secrets.token_hex(16)}.part"
        self.backup = secrets.token_hex(24)
        self.swapped = False
        self.staged = False

    def _prepare(self, other: Track | None, candidate: Version | None, undo: dict | None) -> str:
        deadline = time.monotonic() + 15
        current = self.stack.enter_context(care._open(self.track.path)[0])
        self.original.check(self.track, current)
        root = _folder(self.stack, get_settings().music_root)
        folder = _folder(self.stack, "library", root)
        for part in PurePosixPath(self.track.path).parts[:-1]:
            folder = _folder(self.stack, part, folder)
        self.folder = folder
        with suppress(FileExistsError):
            os.mkdir(".fidelity", mode=0o700, dir_fd=root)
            os.fsync(root)
        self.vault = _folder(self.stack, ".fidelity", root)
        if undo is not None:
            if not re.fullmatch(r"[0-9a-f]{48}", undo["backup"]):
                raise Refused("Некорректная ссылка на резервную копию")
            fd = os.open(undo["backup"], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=self.vault)
            source = self.stack.enter_context(os.fdopen(fd, "rb"))
            expected = undo["before"]
        else:
            assert other is not None and candidate is not None
            source = self.stack.enter_context(care._open(other.path)[0])
            candidate.check(other, source)
            expected = candidate.checksum
        old, new = os.fstat(current.fileno()), os.fstat(source.fileno())
        if (not stat.S_ISREG(new.st_mode) or old.st_nlink != 1 or new.st_nlink != 1
                or max(old.st_size, new.st_size) > care._MAX_FILE):
            raise Refused("Небезопасная ссылка или превышен лимит размера файла")
        need = old.st_size + new.st_size + _RESERVE
        if min(_space(folder), _space(self.vault)) < need:
            raise Refused("Недостаточно места для замены и резервной копии")
        self.file = self.stack.enter_context(_new(folder, self.temp))
        self.staged = True
        _copy(source, self.file, expected, deadline)
        fields = _tags(current, self.track)
        if fields.get("album_uid") != self.album.uid:
            raise Refused("Идентификатор альбома внутри файла отличается")
        if other is not None:
            _tags(source, other)
            fields.update(source=other.source, source_url=other.source_url, source_date=other.source_upload_date)
            tagger.write_tags(_proc(self.file), tagger.TagData(**fields))
        if _tags(self.file, self.track).get("album_uid") != self.album.uid:
            raise Refused("Не удалось сохранить исходные идентификаторы")
        os.fchmod(self.file.fileno(), stat.S_IMODE(old.st_mode) & 0o777)
        os.fsync(self.file.fileno())
        self.file.seek(0)
        result = hashlib.file_digest(self.file, "sha256").hexdigest()
        if result == self.original.checksum or _space(self.vault) < old.st_size + _RESERVE:
            raise Refused("Файлы идентичны или недостаточно места для копии")
        with _new(self.vault, self.backup) as archive:
            _copy(current, archive, self.original.checksum, deadline)
        os.fsync(self.vault)
        self.prepared = stamp(os.fstat(self.file.fileno()))
        return result

    def prepare(self, other: Track | None, candidate: Version | None, undo: dict | None) -> str:
        try:
            return self._prepare(other, candidate, undo)
        except (MutagenError, ValueError) as exc:
            raise Refused("Не удалось проверить теги записи или сохранить её идентификаторы") from exc

    def install(self) -> None:
        if (stamp(os.stat(self.name, dir_fd=self.folder, follow_symlinks=False)) != self.original.revision
                or stamp(os.stat(self.temp, dir_fd=self.folder, follow_symlinks=False)) != self.prepared):
            raise Refused("Файл изменился перед заменой. Сравните заново.")
        os.replace(self.temp, self.name, src_dir_fd=self.folder, dst_dir_fd=self.folder)
        self.staged = False
        self.swapped = True
        os.fsync(self.folder)

    def compensate(self) -> None:
        if not self.swapped:
            return
        current = os.stat(self.name, dir_fd=self.folder, follow_symlinks=False)
        if stamp(current)[:4] != self.prepared[:4]:
            raise Refused("Запись снова изменилась. Оригинал сохранён в резерве.")
        fd = os.open(self.backup, os.O_RDONLY | os.O_NOFOLLOW, dir_fd=self.vault)
        with os.fdopen(fd, "rb") as source, _new(self.folder, self.temp) as destination:
            self.staged = True
            _copy(source, destination, self.original.checksum, time.monotonic() + 15)
            os.fchmod(destination.fileno(), stat.S_IMODE(current.st_mode) & 0o777)
        os.replace(self.temp, self.name, src_dir_fd=self.folder, dst_dir_fd=self.folder)
        self.staged = False
        os.fsync(self.folder)

    def close(self) -> None:
        with self.stack:
            if self.staged:
                with suppress(FileNotFoundError):
                    os.unlink(self.temp, dir_fd=self.folder)
