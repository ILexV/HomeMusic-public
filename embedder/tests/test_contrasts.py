from dataclasses import replace

import numpy as np
import pytest

from .support import running, store_vectors


async def test_contrasts_require_auth_and_reject_fake_and_private_prompts(settings):
    async with running(replace(settings, token="test-key")) as c:
        body = {"keys": ["nd:a"], "axes": ["tempo"]}
        assert (await c.post("/contrasts", json=body)).status_code == 401
        c.headers["Authorization"] = "Bearer test-key"
        assert (await c.post("/contrasts", json=body)).status_code == 503
        assert (await c.post("/contrasts", json={**body, "axes": ["my playlist"]})).status_code == 422
        assert (await c.post("/contrasts", json={**body, "keys": ["nd:a"] * 501})).status_code == 422


async def test_batch_norms_direction_cache_and_fresh_audio(client, monkeypatch):
    state = client.app.state
    monkeypatch.setattr(state.engine, "name", "synthetic")
    batches = []

    def encode(texts):
        batches.append(len(texts))
        return np.asarray([[1, 0] if "slow" in text else [0, 1] if "fast" in text else [-1, 0] for text in texts])

    monkeypatch.setattr(client.model, "embed_text", encode)
    body = {"keys": ["nd:slow", "dz:fast", "dz:old", "nd:short", "nd:zero", "nd:invalid"], "axes": ["tempo", "mood"]}
    store_vectors(state.store, {"dz:old": [1, 0]}, model="old")
    empty = (await client.post("/contrasts", json=body)).json()
    assert empty["contrasts"]["tempo"] == {} and not batches
    store_vectors(state.store, {"nd:slow": [1, 0], "dz:fast": [0, 1], "nd:short": [1], "nd:zero": [0, 0],
                                "nd:invalid": [float("nan"), 1]}, model="synthetic")
    first = (await client.post("/contrasts", json=body)).json()
    assert first["contrasts"]["tempo"] == pytest.approx({"nd:slow": -1, "dz:fast": 1})
    store_vectors(state.store, {"nd:slow": [0, 1]}, model="synthetic")
    second = (await client.post("/contrasts", json={"keys": ["nd:slow"], "axes": ["tempo"]})).json()
    assert second["contrasts"]["tempo"] == {"nd:slow": 1}
    assert batches == [4]
