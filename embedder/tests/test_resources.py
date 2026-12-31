import asyncio
import os
import sys
from dataclasses import replace
from threading import Event
from types import SimpleNamespace

import numpy as np
import pytest

from app import worker
from app.models import FakeModel

from .support import running

RESIDENT_BYTES = 24 * 2**20


class ResidentModel(FakeModel):
    """Touch each page and retain it even after close, like a native allocator cache."""

    def __init__(self, _settings):
        super().__init__()
        self.pages = np.full(RESIDENT_BYTES, 42, dtype=np.uint8)

    def close(self):
        type(self).cache = self.pages

    def embed_text(self, texts):
        if texts == ["block"]:
            Event().wait(30)
        return super().embed_text(texts)


@pytest.mark.skipif(sys.platform != "linux", reason="measures current RSS through procfs")
async def test_idle_reaps_resident_child_without_a_queue_worker(settings):
    s = replace(settings, model="muq-mulan", idle_unload_s=0.25)
    async with running(s, factory=ResidentModel) as c:
        engine = c.app.state.engine
        # Larger than the pipe buffer; verify that audio survives the IPC roundtrip.
        wav = np.linspace(-1, 1, 64_000, dtype=np.float32)
        vectors = await engine.run(lambda m: m.embed_audio([wav]))
        assert np.allclose(vectors, FakeModel().embed_audio([wav]))
        pid = engine.model.pid
        engine.heartbeat(45)
        before = engine.resources()
        assert before["isolated"] and before["model_process_alive"]
        assert before["model_rss_bytes"] >= RESIDENT_BYTES
        async with asyncio.timeout(5):
            while engine.state != "idle":  # noqa: ASYNC110
                await asyncio.sleep(0.02)
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
        health = (await c.get("/healthz")).json()
        after = health["resources"]
        assert not health["loaded"] and not after["model_process_alive"]
        assert after["background_paused"] and after["model_rss_bytes"] == 0
        assert before["rss_bytes"] - after["rss_bytes"] >= RESIDENT_BYTES
        # A real reload, not a stale proxy. Text remains available while playback is active.
        assert (await c.post("/text", json={"text": "calm"})).status_code == 200
        reloaded = engine.model.pid
    with pytest.raises(ProcessLookupError):
        os.kill(reloaded, 0)


async def test_cancelled_rpc_kills_child_before_reusing_model_slot(settings):
    async with running(replace(settings, model="muq-mulan"), factory=ResidentModel) as c:
        engine = c.app.state.engine
        pid = (await engine.ensure()).pid
        entered = asyncio.Event()
        loop = asyncio.get_running_loop()

        def blocked(model):
            loop.call_soon_threadsafe(entered.set)
            return model.embed_text(["block"])

        task = asyncio.create_task(engine.run(blocked))
        async with asyncio.timeout(5):
            await entered.wait()
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        with pytest.raises(ProcessLookupError):
            os.kill(pid, 0)
        assert not engine.resources()["busy"]
        answer = await engine.run(lambda m: m.embed_text(["next"]))
        assert np.allclose(answer, FakeModel().embed_text(["next"]))


async def test_heartbeat_auth_expiry_and_interactive_bypass(settings, library, monkeypatch):
    now = 100.0
    monkeypatch.setattr(worker, "time", SimpleNamespace(monotonic=lambda: now))
    async with running(replace(settings, token="example")) as c:
        assert (await c.post("/activity", json={})).status_code == 401
        c.headers["Authorization"] = "Bearer example"
        for bad in ({"ttl_s": 121}, {"ttl_s": 0}, {"ttl_s": True}, {"user": "private"}):
            assert (await c.post("/activity", json=bad)).status_code == 422
        assert not (await c.get("/healthz")).json()["resources"]["playback_active"]
        assert (await c.post("/activity", json={"ttl_s": 40})).json()["remaining_s"] == 40
        now += 10
        assert (await c.post("/activity", json={"ttl_s": 5})).json()["remaining_s"] == 30
        await c.post("/embed", json={"items": [{"key": "test", "path": "Artist/Album/a440.wav"}]})
        assert await c.app.state.worker.step() == 0
        health = (await c.get("/healthz")).json()
        assert health["worker"]["phase"] == "paused" and not health["worker"]["stalled"]
        assert health["queue"]["queued"] == 1 and not health["loaded"]
        async with asyncio.timeout(2):
            assert (await c.post("/text", json={"text": "soft"})).status_code == 200
        now += 30
        assert await c.app.state.worker.step() == 1
        health = (await c.get("/healthz")).json()
        assert not health["resources"]["background_paused"] and health["queue"]["done"] == 1


async def test_text_overtakes_background_already_waiting_for_model(client):
    engine = client.app.state.engine
    calls = []
    async with engine.busy:
        background = asyncio.create_task(engine.run(lambda _: calls.append("batch"), interactive=False))
        await asyncio.sleep(0)
        interactive = asyncio.create_task(engine.run(lambda _: calls.append("text")))
        await asyncio.sleep(0)
    await asyncio.gather(background, interactive)
    assert calls == ["text", "batch"]


async def test_heartbeat_during_gpu_batch_stops_at_a_safe_boundary(client, monkeypatch):
    st = client.app.state
    loop = asyncio.get_running_loop()
    paused = asyncio.Event()
    wait_background = st.engine.wait_background
    embed_audio = client.model.embed_audio

    async def observe_pause():
        if st.engine.playback_remaining():
            paused.set()
        await wait_background()

    async def prepare(_item):
        return np.ones(8000, dtype=np.float32)

    def audio(wavs):
        loop.call_soon_threadsafe(st.engine.heartbeat, 45)
        return embed_audio(wavs)

    monkeypatch.setattr(st.engine, "wait_background", observe_pause)
    monkeypatch.setattr(st.worker, "_prepare_one", prepare)
    monkeypatch.setattr(client.model, "device", "cuda")
    monkeypatch.setattr(client.model, "embed_audio", audio)
    st.store.enqueue([(str(i), "path", "song") for i in range(8)], force=False, model="fake")
    batch = asyncio.create_task(st.worker.step())
    try:
        async with asyncio.timeout(3):
            await paused.wait()
            assert (await client.post("/text", json={"text": "bright"})).status_code == 200
        assert not batch.done()
    finally:
        batch.cancel()
        with pytest.raises(asyncio.CancelledError):
            await batch
    counts = st.store.counts()
    assert 0 < counts["done"] < 8 and counts["queued"] == 8 - counts["done"]


async def test_model_failure_does_not_publish_paths_in_health(settings):
    def broken(_settings):
        raise OSError("/private/library/user")

    async with running(settings, factory=broken) as c:
        response = await c.post("/text", json={"text": "soft"})
        assert response.status_code == 503 and "/private" not in response.text
        health = (await c.get("/healthz")).json()
        assert health["state"] == "error" and health["error"] and "/private" not in health["error"]


async def test_worker_cancel_releases_current_and_prefetched_items(settings, monkeypatch):
    async with running(replace(settings, batch=1)) as c:
        st = c.app.state
        st.store.enqueue([("first", "path", "one"), ("next", "path", "two")], force=False, model="fake")
        prefetched = asyncio.Event()
        started = asyncio.Event()
        release = Event()
        loop = asyncio.get_running_loop()

        calls = 0

        async def prepare(_item):
            nonlocal calls
            calls += 1
            if calls == 2:
                prefetched.set()
                await asyncio.Event().wait()
            return np.zeros(8000, dtype=np.float32)

        def audio(wavs):
            loop.call_soon_threadsafe(started.set)
            assert release.wait(5)
            return FakeModel().embed_audio(wavs)

        monkeypatch.setattr(st.worker, "_prepare_one", prepare)
        monkeypatch.setattr(c.model, "embed_audio", audio)
        task = asyncio.create_task(st.worker.run())
        try:
            async with asyncio.timeout(3):
                await asyncio.gather(started.wait(), prefetched.wait())
        finally:
            task.cancel()
            release.set()
            with pytest.raises(asyncio.CancelledError):
                await task
        assert st.store.counts()["queued"] == 2
        assert all(st.store.get(key).attempts == 0 for key in ("first", "next"))
        assert not st.worker.activity
