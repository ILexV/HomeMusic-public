"""Periodic maintenance: DB backup, trash/staging cleanup, cache purge, provider smoke test (NFR-5, NFR-6)."""

from __future__ import annotations

import asyncio
import logging
import re
import shutil
from datetime import date, datetime, timedelta
from pathlib import Path

from app.config import get_settings

log = logging.getLogger(__name__)

KEEP_BACKUPS = 7


def _is_daily_snapshot(path: Path) -> bool:
    match = re.fullmatch(r"hub-([0-9]{8})\.sqlite3", path.name)
    if not match:
        return False
    try:
        date.fromisoformat(match[1])
    except ValueError:
        return False
    return not path.is_symlink() and path.is_file()


def backup_hub_db() -> Path | None:
    from app.backup import BackupError, record_status, snapshot_sqlite

    s = get_settings()
    record_status("local", success=None)
    if not s.db_path.is_file():
        record_status("local", success=False, error="Hub database unavailable")
        return None
    dest_dir = s.backups_dir / "hub"
    dest_dir.mkdir(parents=True, exist_ok=True)
    dest = dest_dir / f"hub-{datetime.now():%Y%m%d}.sqlite3"
    tmp = dest_dir / ".hub-backup.part"
    local_tmp = s.data_dir / "backup.tmp.sqlite3"
    try:
        # SQLite locking on Windows mounts is unreliable: snapshot locally before copying.
        local_tmp.unlink(missing_ok=True)
        snapshot_sqlite(s.db_path, local_tmp)
        shutil.copyfile(local_tmp, tmp)
        tmp.chmod(0o600)
        tmp.replace(dest)
        snapshots = sorted(path for path in dest_dir.iterdir() if _is_daily_snapshot(path))
        for old in snapshots[:-KEEP_BACKUPS]:
            old.unlink(missing_ok=True)
        record_status("local", success=True)
        return dest
    except Exception as exc:
        record_status("local", success=False, error=str(exc) if isinstance(exc, BackupError) else type(exc).__name__)
        raise
    finally:
        local_tmp.unlink(missing_ok=True)
        tmp.unlink(missing_ok=True)


async def smoke_test_providers() -> dict[str, str]:
    """Search a well-known track on every provider; a parser that returns nothing means the layout changed."""
    from app import upkeep
    from app.net import Priority, priority_context
    from app.providers.base import TrackQuery
    from app.services import svc

    q = TrackQuery(artist="Кино", title="Группа крови")

    async def check(provider) -> str:
        try:
            async with asyncio.timeout(15):
                return "ok" if await provider.search(q, limit=5) else "empty"
        except TimeoutError:
            return "timeout"
        except Exception:
            # Provider errors can include request URLs, credentials or raw server output.
            return "error"

    tasks = {name: asyncio.create_task(check(p), context=priority_context(Priority(True)))
             for name, p in svc.providers.items()}
    out = dict(zip(tasks, await asyncio.gather(*tasks.values()), strict=True))
    (log.warning if any(v != "ok" for v in out.values()) else log.info)("provider smoke test: %s", out)
    await upkeep.report_sources(out)
    return out


async def run_daily() -> None:
    from app import light, listen
    from app.accounts import purge_email_codes
    from app.api.uploads import purge_stale_uploads
    from app.catalog.cache import cache_purge_expired
    from app.library.storage import purge_expired_trash

    try:
        path = await asyncio.to_thread(backup_hub_db)
        log.info("hub db backup: %s", path)
        if path:
            from app.backup import external_backup

            try:
                await asyncio.to_thread(external_backup)
            except Exception:
                log.error("external backup failed; see admin backup status")
    except Exception:
        log.exception("hub db backup failed")
    try:
        n = await asyncio.to_thread(purge_expired_trash)
        log.info("housekeeping: removed %s expired trash directories", n)
    except (OSError, ValueError):
        log.error("housekeeping: trash cleanup skipped; check retention settings")
    try:
        await light.trim_cache()
        await listen.trim_cache()
    except OSError:
        log.exception("audio cache cleanup failed")
    try:
        m = await asyncio.to_thread(purge_stale_uploads)
        c = await cache_purge_expired()
        e = await purge_email_codes()
        log.info("housekeeping: stale uploads %s, cache rows %s, email codes %s removed", m, c, e)
    except Exception:
        log.exception("housekeeping failed")
    try:
        await smoke_test_providers()
    except Exception:
        log.exception("provider report failed")


async def scheduler_loop() -> None:
    """Runs `run_daily` at cfg.library.backup_hour local time every day."""
    hour = get_settings().cfg.library.backup_hour
    while True:
        now = datetime.now()
        nxt = now.replace(hour=hour, minute=0, second=0, microsecond=0)
        if nxt <= now:
            nxt += timedelta(days=1)
        await asyncio.sleep((nxt - now).total_seconds())
        await run_daily()
