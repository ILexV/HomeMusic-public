"""One batch of stored audio vectors against fixed, public musical descriptions."""

import asyncio
from typing import Annotated

import numpy as np
from fastapi import APIRouter, HTTPException, Request
from pydantic import BaseModel, Field, field_validator

router = APIRouter()

# High minus low. Presence is a separate question: an instrumental is not a soft singer.
_PROMPTS = {
    "bass": ("music with deep, sustained, rumbling sub bass", "music with tight, punchy, sharply accented bass"),
    "low_end": ("thin music with almost no bass", "music with a prominent bass line and strong low end"),
    "vocals": ("music with soft gentle soothing vocals", "music with aggressive, harsh, shouted vocals"),
    "voice": ("instrumental music without singing or vocals", "music with a singer and prominent vocals"),
    "melody": ("music with very little melody", "tuneful music with a distinctive flowing melody"),
    "rhythm": ("free flowing music without a clear beat", "rhythmic music with a prominent steady beat"),
    "timbre": ("music played on acoustic instruments", "electronic music with synthesizers and programmed sounds"),
    "mood": ("dark, gloomy, melancholic music", "bright, cheerful, uplifting music"),
    "tempo": ("music at a very slow tempo", "music at a very fast tempo"),
    "density": ("sparse arrangement with few instruments", "dense layered arrangement with many instruments"),
}


class ContrastRequest(BaseModel, extra="forbid"):
    keys: list[Annotated[str, Field(min_length=1, max_length=300)]] = Field(min_length=1, max_length=500)
    axes: list[str] = Field(min_length=1, max_length=len(_PROMPTS))

    @field_validator("axes")
    @classmethod
    def known_axes(cls, axes: list[str]) -> list[str]:
        if not set(axes) <= _PROMPTS.keys() or len(set(axes)) != len(axes):
            raise ValueError("expected distinct musical axes")
        return axes


class ContrastResult(BaseModel):
    model: str
    contrasts: dict[str, dict[str, float]]


class _Directions:
    """Bounded by _PROMPTS. Never retain a model, candidate vector or listener data."""

    def __init__(self, model: str):
        self.model = model
        self.vectors: dict[str, np.ndarray] = {}
        self.lock = asyncio.Lock()

    async def matrix(self, engine, axes: list[str]) -> np.ndarray:
        async with self.lock:
            missing = [a for a in axes if a not in self.vectors]
            if missing:
                texts = [text for axis in missing for text in _PROMPTS[axis]]
                try:
                    raw = await engine.run(lambda m, texts: m.embed_text(texts), texts)
                except (RuntimeError, OSError, ValueError) as exc:
                    raise HTTPException(503, "text model unavailable") from exc
                vectors = np.asarray(raw, dtype=np.float32)
                if (vectors.ndim != 2 or vectors.shape[0] != len(texts)
                        or not np.allclose(np.linalg.norm(vectors, axis=1), 1, atol=1e-4)):
                    raise HTTPException(503, "invalid text embeddings")
                directions = vectors[1::2] - vectors[::2]
                self.vectors.update(zip(missing, directions, strict=True))
            return np.stack([self.vectors[a] for a in axes])


@router.post("/contrasts")
async def contrasts(body: ContrastRequest, request: Request) -> ContrastResult:
    state = request.app.state
    engine = state.engine
    if not engine.name or engine.name == "fake":
        raise HTTPException(503, "real text/audio model required")
    scores = {a: {} for a in body.axes}
    audio = state.store.vectors(list(dict.fromkeys(body.keys)), engine.name)
    if audio:
        cached = getattr(state, "contrast_directions", None)
        if cached is None or cached.model != engine.name:
            state.contrast_directions = cached = _Directions(engine.name)
        directions = await cached.matrix(engine, body.axes)
        for key, vector in audio.items():
            if vector.shape != (directions.shape[1],) or not 0.9999 <= np.linalg.norm(vector) <= 1.0001:
                continue
            for axis, delta in zip(body.axes, directions @ vector, strict=True):
                scores[axis][key] = float(delta)
    return ContrastResult(model=engine.name, contrasts=scores)
