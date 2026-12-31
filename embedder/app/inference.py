"""Process lifetime is the memory boundary for torch, CUDA and their native thread pools."""

import logging
import multiprocessing
import os
from collections.abc import Callable
from dataclasses import replace
from multiprocessing.connection import Connection
from pathlib import Path
from typing import Self

import numpy as np

from .config import Settings
from .models import GpuBusy, Model

log = logging.getLogger("embedder.inference")


def rss_bytes(pid: int | None = None) -> int | None:
    """Current RSS, not the process high-water mark. Missing procfs is not zero usage."""
    try:
        pages = int(Path(f"/proc/{pid or 'self'}/statm").read_text().split()[1])
        return pages * os.sysconf("SC_PAGE_SIZE")
    except (OSError, ValueError, IndexError, AttributeError):
        return None


def model_error(exc: Exception) -> str:
    # Never publish paths, URLs, user text or tracebacks from a third-party library in /healthz.
    if isinstance(exc, GpuBusy):
        return f"GpuBusy: {exc}"
    if "CUDA out of memory" in str(exc):
        return "CUDA out of memory"
    return type(exc).__name__


def _infer(conn: Connection, model: Model) -> None:
    # The pipe is private to these two processes. A waveform can be several MB; send the
    # contiguous float32 buffer directly rather than pickling a second copy of a whole batch.
    while True:
        op, payload = conn.recv()
        if op == "audio":
            payload = [np.frombuffer(conn.recv_bytes(), dtype=np.float32) for _ in range(payload)]
        try:
            result = model.embed_audio(payload) if op == "audio" else model.embed_text(payload)
        except Exception as exc:
            log.exception("model inference failed")
            conn.send(("error", model_error(exc)))
        else:
            conn.send(("ok", result))
            del result
        finally:
            del payload


def _serve(conn: Connection, settings: Settings, factory: Callable[[Settings], Model]) -> None:
    with conn:
        try:
            model = factory(settings)
        except GpuBusy as exc:
            conn.send(("busy", str(exc)))
            return
        except Exception as exc:
            log.exception("model load failed")
            conn.send(("error", model_error(exc)))
            return
        try:
            conn.send(("ok", (model.name, model.device, model.dim, model.sr)))
            _infer(conn, model)
        except (EOFError, BrokenPipeError, ConnectionResetError):
            # Normal unload or the HTTP service has exited.
            return
        finally:
            model.close()


class InferenceError(RuntimeError):
    """Sanitized failure reported by the child."""


class ModelProcess:
    """One private RPC stream, serialized by Engine. Never fork an initialized CUDA runtime."""

    def __init__(self, settings: Settings, factory: Callable[[Settings], Model]):
        ctx = multiprocessing.get_context("spawn")
        self._conn, child = ctx.Pipe()
        self._process = ctx.Process(target=_serve, args=(child, replace(settings, token=""), factory), daemon=True)
        try:
            self._process.start()
        except BaseException:
            self._conn.close()
            self._process.close()
            raise
        finally:
            child.close()
        self.pid = self._process.pid

    @property
    def alive(self) -> bool:
        return self._process.is_alive()

    def _receive(self):
        status, value = self._conn.recv()
        if status == "busy":
            raise GpuBusy(value)
        if status == "error":
            raise InferenceError(value)
        return value

    def load(self) -> Self:
        self.name, self.device, self.dim, self.sr = self._receive()
        return self

    def embed_audio(self, wavs: list[np.ndarray]) -> np.ndarray:
        self._conn.send(("audio", len(wavs)))
        for wav in wavs:
            self._conn.send_bytes(np.ascontiguousarray(wav, dtype=np.float32))
        return self._receive()

    def embed_text(self, texts: list[str]) -> np.ndarray:
        self._conn.send(("text", texts))
        return self._receive()

    def abort(self) -> None:
        # Unblocks even a sender with a full pipe when the caller is cancelled mid-inference.
        if self.alive:
            self._process.kill()

    def close(self) -> None:
        self._conn.close()
        self._process.join(3)
        if self.alive:
            self.abort()
            self._process.join()
        self._process.close()
