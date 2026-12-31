"""Hub-wide audio cache budgets and retention. Only generated copies and dated trash are disposable."""
from __future__ import annotations

import os
import stat
import tempfile
import threading
import time
from pathlib import Path

from pydantic import BaseModel, ConfigDict, Field

from app.config import get_settings

MIB = 2**20
_policy_lock = threading.Lock()


class Limits(BaseModel):
    model_config = ConfigDict(extra="forbid", strict=True)

    stream_mib: int = Field(ge=64, le=65536)
    light_mib: int = Field(ge=64, le=65536)
    trash_days: int = Field(ge=1, le=3650)


def _path() -> Path:
    return get_settings().data_dir / "library-limits.json"


def read_limits() -> Limits | None:
    """None means use the installation defaults. Invalid/unreadable overrides must not shorten retention."""
    try:
        raw = _path().read_bytes()
    except FileNotFoundError:
        return None
    return Limits.model_validate_json(raw)


def effective_limits() -> Limits:
    from app import light, listen

    return read_limits() or Limits(stream_mib=listen.LOCAL_MAX_BYTES // MIB, light_mib=light.MAX_BYTES // MIB,
                                   trash_days=get_settings().cfg.library.trash_days)


def save_limits(previous: Limits, limits: Limits) -> bool:
    # Serialize admins with the daily trash sweep. A stale confirmation must not override a newer decision.
    with _policy_lock:
        if effective_limits() != previous:
            return False
        path = _path()
        with tempfile.NamedTemporaryFile(dir=path.parent, delete_on_close=False) as tmp:
            tmp.write(limits.model_dump_json().encode())
            tmp.flush()
            os.fsync(tmp.fileno())
            tmp.close()
            os.replace(tmp.name, path)
        return True


def purge_expired_trash() -> int:
    from app.library.editor import purge_trash

    with _policy_lock:
        return purge_trash(effective_limits().trash_days)


def _size(root: Path) -> dict:
    """Report a lower bound, not a misleading zero, for unreadable or very large trees."""
    size = count = 0
    partial = False
    deadline = time.monotonic() + 1.5

    # Walk depth-first; no unbounded list of file names and never follow a symlink.
    def walk(directory: Path, depth: int) -> None:
        nonlocal count, size, partial
        if depth > 20:
            partial = True
            return
        try:
            with os.scandir(directory) as entries:
                for entry in entries:
                    count += 1
                    if count > 150_000 or time.monotonic() > deadline:
                        partial = True
                        return
                    try:
                        st = entry.stat(follow_symlinks=False)
                    except OSError:
                        partial = True
                        continue
                    if stat.S_ISDIR(st.st_mode):
                        walk(Path(entry.path), depth + 1)
                    elif stat.S_ISREG(st.st_mode):
                        size += st.st_size
        except OSError:
            partial = True

    if root.is_symlink() or root.parent.is_symlink():
        partial = True
    elif root.exists():
        walk(root, 0)
    return {"bytes": size, "partial": partial}


def overview() -> dict:
    from app import light, listen
    from app.health import disk_status

    cfg = get_settings()
    return {
        "limits": effective_limits(),
        "disk": disk_status(),
        "usage": {
            "stream": _size(cfg.staging_dir / listen.LOCAL_DIR),
            "light": _size(light.root()),
            "trash": _size(cfg.trash_dir),
            "library": _size(cfg.library_dir),
            "backups": _size(cfg.backups_dir),
        },
    }
