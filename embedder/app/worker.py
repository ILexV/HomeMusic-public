"""The model on demand (loaded lazily, unloaded when idle) and the queue worker: download/decode the next batch
while the current one is on the GPU."""

import asyncio
import logging
import math
import time
from collections.abc import Callable
from contextlib import asynccontextmanager
from dataclasses import dataclass

import httpx
import numpy as np

from . import audio, clip
from .config import Settings
from .db import Item, Store
from .inference import InferenceError, ModelProcess, model_error, rss_bytes
from .models import GpuBusy, Model, load_model

log = logging.getLogger("embedder.worker")

MAX_INTERACTIVE_WAITING = 16


async def _settle(job: asyncio.Task) -> None:
    """A second cancellation must not strand a native thread or interrupt process reaping."""
    cancelled = False
    while not job.done():
        try:
            await asyncio.shield(job)
        except asyncio.CancelledError:
            cancelled = True
    if cancelled:
        raise asyncio.CancelledError


class Engine:
    """One serialized model lifetime. Only injected test doubles can run in the HTTP process."""

    def __init__(self, settings: Settings, factory: Callable[[Settings], Model], *, name: str):
        self.settings = settings
        self.factory = factory
        # vectors are stored and compared under this name; it does not depend on the device
        self.name = name
        self.model: Model | None = None
        self.state = "idle"
        self.error: str | None = None
        self.last_used = time.monotonic()
        self.isolated = factory is load_model or settings.model != "fake"
        self._process: ModelProcess | None = None
        self.busy = asyncio.Lock()
        self._used = asyncio.Event()
        self._quiet = asyncio.Event()
        self._quiet.set()
        self._interactive_waiting = 0
        self._playback_until = 0.0
        self._closed = False

    def heartbeat(self, ttl_s: int) -> None:
        # One anonymous, extend-only lease across all players; one short heartbeat must
        # never resume analysis under another listener's playback.
        self._playback_until = max(self._playback_until, time.monotonic() + ttl_s)

    def playback_remaining(self) -> float:
        return max(0.0, self._playback_until - time.monotonic())

    async def wait_background(self) -> None:
        while True:
            await self._quiet.wait()
            remaining = self.playback_remaining()
            if not remaining:
                return
            await asyncio.sleep(remaining)

    @asynccontextmanager
    async def _slot(self, interactive: bool):
        if interactive:
            if self._interactive_waiting >= MAX_INTERACTIVE_WAITING:
                raise InferenceError("model queue full")
            self._interactive_waiting += 1
            self._quiet.clear()
            try:
                await self.busy.acquire()
            finally:
                self._interactive_waiting -= 1
                if not self._interactive_waiting:
                    self._quiet.set()
        else:
            while True:
                await self.wait_background()
                await self.busy.acquire()
                # A heartbeat or text request may have arrived while waiting for this slot.
                if not self._interactive_waiting and not self.playback_remaining():
                    break
                self.busy.release()
        try:
            if self._closed:
                raise RuntimeError("engine stopped")
            yield
        finally:
            self.last_used = time.monotonic()
            self._used.set()
            self.busy.release()

    def _check_child(self) -> None:
        if self.state == "ready" and self._process and not self._process.alive:
            # Already exited (e.g. OOM kill), so join cannot block. Never advertise a dead model.
            self._process.close()
            self._process = self.model = None
            self.state, self.error = "error", "model process exited"

    def resources(self) -> dict:
        if not self.busy.locked():
            self._check_child()
        service = rss_bytes()
        child = rss_bytes(self._process.pid) if self._process else 0
        remaining = math.ceil(self.playback_remaining())
        idle = self.settings.idle_unload_s
        busy = self.busy.locked()
        return {
            "service_rss_bytes": service,
            "model_rss_bytes": child,
            "rss_bytes": service + child if service is not None and child is not None else None,
            "isolated": self.isolated,
            "model_process_alive": self._process is not None and (
                self._process.alive if self.state != "unloading" else bool(child)
            ),
            "busy": busy,
            "interactive_waiting": self._interactive_waiting,
            "playback_active": remaining > 0,
            "background_paused": remaining > 0,
            "remaining_s": remaining,
            "idle_unload_s": idle,
            "idle_remaining_s": math.ceil(max(0, self.last_used + idle - time.monotonic()))
            if idle and self.model and not busy else None,
        }

    async def _thread(self, fn: Callable, *args):
        # Cancelling to_thread does not stop a running native call. Don't release the lock
        # or reuse the RPC stream until the thread has actually returned.
        job = asyncio.create_task(asyncio.to_thread(fn, *args))
        try:
            return await asyncio.shield(job)
        except asyncio.CancelledError:
            if self._process:
                self._process.abort()
            await _settle(asyncio.create_task(self._finish_cancelled_call(job)))
            raise

    async def _finish_cancelled_call(self, job: asyncio.Task) -> None:
        await asyncio.gather(job, return_exceptions=True)
        if self.state == "loading" and not self._process and not job.cancelled() and not job.exception():
            self.model = job.result()
        await self._discard()

    async def _load(self) -> Model:
        self._check_child()
        if self.model:
            return self.model
        self.state, self.error = "loading", None
        t = time.monotonic()
        try:
            if self.isolated:
                self._process = ModelProcess(self.settings, self.factory)
                self.model = await self._thread(self._process.load)
            else:
                self.model = await self._thread(self.factory, self.settings)
        except Exception as exc:
            await self._discard()
            self.state = "error"
            self.error = str(exc) if isinstance(exc, InferenceError) else model_error(exc)
            if isinstance(exc, GpuBusy):
                log.warning("model not loaded: %s", self.error)
            else:
                log.exception("model load failed")
            raise
        self.state = "ready"
        log.info("model %s loaded on %s in %.1f s", self.name, self.model.device, time.monotonic() - t)
        return self.model

    async def ensure(self) -> Model:
        async with self._slot(interactive=False):
            return await self._load()

    async def _discard(self) -> None:
        target = self._process or self.model
        if target:
            self.state = "unloading"
            closed = asyncio.create_task(asyncio.to_thread(target.close))
            try:
                await _settle(closed)
            finally:
                closed.result()
                self._process = self.model = None
                self.state = "idle"
                log.info("model unloaded")

    async def unload(self) -> None:
        async with self.busy:
            await self._discard()

    async def shutdown(self) -> None:
        self._closed = True
        if self.busy.locked() and self.state in ("loading", "ready") and self._process:
            self._process.abort()
        await self.unload()

    async def reap_idle(self) -> None:
        """Independent of queue polling, playback pauses, download failures and worker enablement."""
        idle = self.settings.idle_unload_s
        while True:
            await self._used.wait()
            self._used.clear()
            while self.model:
                delay = self.last_used + idle - time.monotonic()
                if delay > 0:
                    await asyncio.sleep(delay)
                async with self.busy:
                    if self.model and time.monotonic() - self.last_used >= idle:
                        await self._discard()

    async def run(self, fn: Callable, *args, interactive: bool = True):
        async with self._slot(interactive):
            model = await self._load()
            try:
                return await self._thread(fn, model, *args)
            except (EOFError, OSError) as exc:
                if self._process:
                    await self._discard()
                    self.state, self.error = "error", "model process exited"
                    raise InferenceError(self.error) from exc
                raise


@dataclass
class Prepared:
    items: list[Item]
    wavs: list[np.ndarray]
    seconds_fetch: float


@dataclass
class Stats:
    songs: int = 0
    seconds_gpu: float = 0.0
    last_rate: float | None = None  # songs per second of model time, last batch


class Worker:
    def __init__(self, settings: Settings, store: Store, engine: Engine, client: httpx.AsyncClient, sr: int):
        self.s = settings
        self.store = store
        self.engine = engine
        self.client = client
        self.sr = sr
        self.wake = asyncio.Event()
        self.stats = Stats()
        self._sem = asyncio.Semaphore(settings.downloads)
        self.activity: dict[str, float] = {}
        self.last_progress = time.monotonic()

    def health(self, *, paused: bool = False) -> dict:
        now = time.monotonic()
        active = {name: round(now - since, 1) for name, since in self.activity.items()}
        phase = "loading" if self.engine.state == "loading" else "embedding" if "embedding" in active else "preparing" if active else "idle"
        # Model loading has its own state; a quiet unloaded worker is not a stuck batch.
        if paused and phase != "loading":
            phase = "paused"
        stalled = phase not in {"idle", "loading", "paused"} and now - self.last_progress > 900
        return {"phase": phase, "active_seconds": active, "stalled": stalled,
                "seconds_since_progress": round(now - self.last_progress, 1) if active else None}

    async def _prepare_one(self, it: Item) -> np.ndarray | None:
        async with self._sem:
            await self.engine.wait_background()
            self.last_progress = time.monotonic()
            try:
                if it.kind == "clip":
                    return await audio.decode(clip.clip_path(self.store.clip_dir, it.key), sr=self.sr, clip_s=self.s.clip_s)
                return await audio.load(
                    self.client, it.kind, it.source, music_root=self.s.music_root, sr=self.sr,
                    clip_s=self.s.clip_s, max_bytes=self.s.max_download_mb * 2**20,
                )
            except audio.AudioError as e:
                self._fail(it.key, str(e), retry=e.retry)
            except Exception as e:  # a bad file must not stop the queue
                log.exception("prepare %s", it.key)
                self._fail(it.key, f"{type(e).__name__}: {e}", retry=False)
            return None

    def _fail(self, key: str, error: str, *, retry: bool) -> None:
        log.info("item %s failed: %s", key, error)
        self.store.fail(key, error, retry=retry, max_attempts=self.s.max_attempts, retry_s=self.s.retry_s)

    async def prepare(self, items: list[Item]) -> Prepared:
        t = time.monotonic()
        self.activity["preparing"] = t
        self.last_progress = t
        try:
            async with asyncio.TaskGroup() as group:
                tasks = [group.create_task(self._prepare_one(it)) for it in items]
            ok = [(it, w) for it, task in zip(items, tasks, strict=True) if (w := task.result()) is not None]
            return Prepared([it for it, _ in ok], [w for _, w in ok], time.monotonic() - t)
        finally:
            self.activity.pop("preparing", None)
            self.last_progress = time.monotonic()

    async def embed(self, p: Prepared) -> None:
        if not p.items:
            return
        self.last_progress = self.activity["embedding"] = time.monotonic()
        dt = 0.0
        try:
            model = await self.engine.ensure()
            # Finish only a small in-flight unit after a heartbeat. Commit each unit before
            # yielding, so shutdown while paused doesn't force a whole batch to be decoded again.
            chunk = 1 if model.device == "cpu" else 4
            for start in range(0, len(p.items), chunk):
                await self.engine.wait_background()
                t = self.last_progress = time.monotonic()
                wavs = p.wavs[start : start + chunk]
                vecs = await self.engine.run(lambda m, w: m.embed_audio(w), wavs, interactive=False)
                self.last_progress = time.monotonic()
                dt += self.last_progress - t
                for i, (wav, vector) in enumerate(zip(wavs, vecs, strict=True), start):
                    self.store.finish(p.items[i].key, vector, self.engine.name, len(wav) / self.sr)
        except Exception as e:
            # out of GPU memory and the like: the batch is retried later; the queue goes on
            log.exception("embedding a batch of %d failed", len(p.items))
            for it in p.items:
                self._fail(it.key, f"model: {type(e).__name__}: {e}", retry=True)
            return
        finally:
            self.activity.pop("embedding", None)
            self.last_progress = time.monotonic()
        self.stats.songs += len(p.items)
        self.stats.seconds_gpu += dt
        self.stats.last_rate = len(p.items) / dt if dt > 0 else None
        log.info(
            "embedded %d in %.2f s on %s (%.1f songs/s; fetch+decode %.2f s)",
            len(p.items), dt, getattr(self.engine.model, "device", "?"), self.stats.last_rate or 0, p.seconds_fetch,
        )

    async def step(self) -> int:
        """One batch, sequentially (tests drive the queue with this). Returns the number of items taken."""
        if self.engine.playback_remaining():
            return 0
        items = self.store.claim(self.s.batch)
        if items:
            try:
                await self.embed(await self.prepare(items))
            except BaseException:
                self.store.release([it.key for it in items])
                raise
        return len(items)

    async def _load_or_wait(self) -> bool:
        try:
            await self.engine.ensure()
            return True
        except Exception:
            await asyncio.sleep(self.s.retry_s)
            return False

    async def _drain(self) -> None:
        """Keep at most one batch of prefetch. Return interrupted claims without spending attempts."""
        current: list[Item] = []
        items = self.store.claim(self.s.batch)
        pending = None
        try:
            while items:
                prepared = await pending if pending else await self.prepare(items)
                current, items = items, []
                if not self.engine.playback_remaining():
                    items = self.store.claim(self.s.batch)
                pending = asyncio.create_task(self.prepare(items)) if items else None
                await self.embed(prepared)
                current = []
                del prepared
        finally:
            if pending:
                pending.cancel()
                await asyncio.gather(pending, return_exceptions=True)
            if current or items:
                self.store.release([it.key for it in current + items])

    async def run(self) -> None:
        while True:
            try:
                await self.engine.wait_background()
                if not self.store.pending():
                    await self._idle()
                elif await self._load_or_wait():
                    if not self.engine.playback_remaining():
                        await self._drain()
            except Exception:
                log.exception("worker loop")
                await asyncio.sleep(self.s.retry_s)

    async def _idle(self) -> None:
        self.wake.clear()
        if self.store.pending():  # queued between the check and clear()
            return
        try:
            await asyncio.wait_for(self.wake.wait(), self.s.poll_s)
        except TimeoutError:
            pass
