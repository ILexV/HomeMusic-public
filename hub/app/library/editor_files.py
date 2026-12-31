"""Retag staged copies. Pin library directories; don't move a track or regenerate its persistent tags."""
from __future__ import annotations

import base64
import logging
import os
import re
import shutil
import stat
import time
from contextlib import contextmanager
from pathlib import Path, PurePosixPath

from fastapi import HTTPException
from mutagen.flac import FLAC
from mutagen.id3 import ID3
from mutagen.mp4 import MP4

from app.config import get_settings
from app.library import tagger

log = logging.getLogger(__name__)
MIB = 2**20
STALE = "После просмотра изменились файлы или коллекция. Откройте песни заново."


@contextmanager
def _parent(relative: str):
    rel = PurePosixPath(relative)
    if not rel.name or rel.is_absolute() or ".." in rel.parts or "\0" in relative or rel.as_posix() != relative:
        raise OSError("invalid library path")
    flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
    fd = os.open(get_settings().library_dir, flags)
    try:
        for part in rel.parts[:-1]:
            child = os.open(part, flags, dir_fd=fd)
            os.close(fd)
            fd = child
        yield fd, rel.name
    finally:
        os.close(fd)


def _stamp(st: os.stat_result) -> list[int]:
    if not stat.S_ISREG(st.st_mode) or st.st_size > 500 * MIB:
        raise OSError("not a regular library file within limits")
    return [st.st_dev, st.st_ino, st.st_size, st.st_mtime_ns, st.st_ctime_ns]


def _current(fd: int, name: str) -> list[int] | None:
    try:
        return _stamp(os.stat(name, dir_fd=fd, follow_symlinks=False))
    except FileNotFoundError:
        return None


@contextmanager
def opened(relative: str):
    with _parent(relative) as (folder, name):
        fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=folder)
        with os.fdopen(fd, "rb") as src:
            _stamp(os.fstat(fd))
            yield src


def cover_stamp(relative: str) -> list[int] | None:
    if PurePosixPath(relative).name != "cover.jpg":
        raise OSError("invalid album cover")
    with _parent(relative) as (fd, name):
        stamp = _current(fd, name)
        if stamp and stamp[2] > 20 * MIB:
            raise OSError("oversize album cover")
        return stamp


def inspect_track(track: dict, album: dict | None) -> tuple[list[int], dict]:
    with opened(track["path"]) as src:
        stamp = _stamp(os.fstat(src.fileno()))
        _, tags, _ = tagger._read_raw(src)
    if tags.get("HOMEMUSIC_TRACK_ID") != [track["uid"]] or (
        album and tags.get("HOMEMUSIC_ALBUM_ID") != [album["uid"]]
    ) or ", ".join(tags.get("ARTIST", [])) != track["artist"] or tags.get("TITLE") != [track["title"]]:
        raise HTTPException(409, "Метки Хаба в файле не совпадают с коллекцией. Проверьте запись.")
    return stamp, tags


def _patch(path: Path, changes: dict, image: bytes | None) -> None:
    # update_tags rebuilds from TagData, losing lyrics, replay gain and other unknown tags.
    audio, raw, _ = tagger._read_raw(path)
    tags = audio.tags
    values = {key: value for key, value in changes.items() if value}
    if isinstance(tags, ID3):
        for key, cls in tagger._ID3_TEXT.items():
            if key in changes:
                tags.delall(cls.__name__)
        for item in tags.getall("TXXX"):
            if item.desc.upper() in changes:
                del tags[item.HashKey]
        if image:
            for pic in tags.getall("APIC"):
                if pic.type == 3:
                    del tags[pic.HashKey]
            # An alternative picture may already have the description used by the import writer.
            front = tagger.APIC(encoding=3, mime="image/jpeg", type=3, desc="Cover", data=image)
            while front.HashKey in tags:
                front.desc += " "
            tags.add(front)
        tagger._fill_id3(tags, values, None)
    elif isinstance(audio, MP4):
        for key in list(tags):
            if key.startswith(tagger._MP4_FREEFORM) and key.removeprefix(tagger._MP4_FREEFORM).upper() in changes:
                del tags[key]
        extra = tags.get("covr", [])[1:] if image else []
        tagger._fill_mp4(tags, values, image)
        if extra:
            tags["covr"] += extra
    else:
        for key in changes:
            if key in tags:
                del tags[key]
        tagger._fill_vorbis(tags, values)
        if image:
            front = tagger._flac_picture(image)
            if isinstance(audio, FLAC):
                keep = [p for p in audio.pictures if p.type != 3]
                audio.clear_pictures()
                audio.add_picture(front)
                for picture in keep:
                    audio.add_picture(picture)
            else:
                others = [p for p in raw.get("METADATA_BLOCK_PICTURE", [])
                          if tagger.Picture(base64.b64decode(p)).type != 3]
                tags["METADATA_BLOCK_PICTURE"] = [base64.b64encode(front.write()).decode("ascii"), *others]
    audio.save()
    _, written, cover = tagger._read_raw(path)
    expected = {**changes, **{k: raw.get(k) for k in ("HOMEMUSIC_TRACK_ID", "HOMEMUSIC_ALBUM_ID")}}
    if any(written.get(k) != v for k, v in expected.items()) or (image and image != cover):
        raise HTTPException(409, "Не удалось проверить новые метки. Файлы не изменены.")


def check_space(files: list[dict], image: bytes | None) -> None:
    root = get_settings().library_dir
    size = sum(item["stamp"][2] for item in files if item["stamp"])
    if size > 1024 * MIB:
        raise HTTPException(413, "За один раз можно изменить до 1 ГиБ музыки. Выберите меньше песен.")
    need = size * 2 + len(files) * (2 * len(image or b"") + 128 * 1024)
    if shutil.disk_usage(root).free < need + 512 * MIB or shutil.disk_usage(get_settings().data_dir).free < 32 * MIB:
        raise HTTPException(507, "На диске мало места для безопасного изменения и отмены.")


def backup_dir(token: str) -> Path:
    root = get_settings().backups_dir
    if root.is_symlink() or not re.fullmatch(r"[0-9a-f]{32}", token):
        raise OSError("invalid backup directory")
    folder = root / ("editor-" + token)
    if folder.is_symlink():
        raise OSError("invalid backup folder")
    return folder


def discard(token: str) -> None:
    try:
        shutil.rmtree(backup_dir(token))
    except FileNotFoundError:
        pass
    except OSError:
        log.warning("Could not remove obsolete editor backup")


def _copy(source, dest: Path) -> None:
    with dest.open("xb") as target:
        shutil.copyfileobj(source, target, MIB)
        os.fchmod(target.fileno(), os.fstat(source.fileno()).st_mode & 0o777)
        target.flush()
        os.fsync(target.fileno())


class Batch:
    def __init__(self, files: list[dict], token: str):
        self.files = files
        self.folder = backup_dir(token)
        self.published = 0
        self.remove: set[int] = set()

    def stage(self, image: bytes | None, undo_token: str | None) -> None:
        check_space(self.files, image)
        deadline = time.monotonic() + 17
        self.folder.mkdir(mode=0o700, parents=True)
        for i, item in enumerate(self.files):
            if time.monotonic() > deadline:
                raise HTTPException(408, "Подготовка заняла слишком много времени. Выберите меньше песен.")
            backup = self.folder / str(i)
            dest = self.folder / f"{i}.new"
            if item["stamp"]:
                with opened(item["path"]) as src:
                    if _stamp(os.fstat(src.fileno())) != item["stamp"]:
                        raise HTTPException(409, STALE)
                    _copy(src, backup)
            if undo_token:
                if not item["original"]:
                    self.remove.add(i)
                else:
                    original = backup_dir(undo_token) / str(i)
                    if _stamp(original.lstat()) != item["original"]:
                        raise HTTPException(409, "Копия для отмены изменилась. Текущие файлы сохранены.")
                    with original.open("rb") as src:
                        _copy(src, dest)
            elif "tags" in item:
                shutil.copy(backup, dest)
                _patch(dest, item["tags"], image)
            else:
                dest.write_bytes(image)
            if i not in self.remove:
                with dest.open("rb") as src:
                    os.fsync(src.fileno())
            item["original"] = _stamp(backup.stat()) if item["stamp"] else None

    def publish(self) -> None:
        for i, item in enumerate(self.files):
            with _parent(item["path"]) as (folder, name):
                if _current(folder, name) != item["stamp"]:
                    raise HTTPException(409, STALE)
                dest = self.folder / f"{i}.new"
                if i in self.remove:
                    os.unlink(name, dir_fd=folder)  # undo of a newly added sidecar
                else:
                    os.replace(dest, name, dst_dir_fd=folder)
                self.published += 1
                item["stamp"] = _current(folder, name)
                os.fsync(folder)

    def revert(self) -> None:
        for i in reversed(range(self.published)):
            item = self.files[i]
            with _parent(item["path"]) as (folder, name):
                if item["original"]:
                    os.replace(self.folder / str(i), name, dst_dir_fd=folder)
                else:
                    os.unlink(name, dir_fd=folder)
                os.fsync(folder)
