"""No arbitrary path API: cleanup applies a short-lived, account-bound server plan once."""
from __future__ import annotations

import asyncio
import secrets
import sqlite3
import time
from contextlib import asynccontextmanager
from typing import Literal

from fastapi import APIRouter, Depends, HTTPException, Request, Response
from pydantic import BaseModel, ConfigDict, Field

from app import housekeeping, upkeep
from app.auth import admin_user
from app.models import User


async def _private(response: Response):
    response.headers['Cache-Control'] = 'no-store'


router = APIRouter(prefix='/api/admin/upkeep', tags=['admin'], dependencies=[Depends(admin_user), Depends(_private)])


class Clean(BaseModel):
    model_config = ConfigDict(extra='forbid')
    token: str = Field(pattern=r'^[A-Za-z0-9_-]{32}$')
    confirm: Literal['remove-abandoned-parts']


class Check(BaseModel):
    model_config = ConfigDict(extra='forbid')
    confirm: Literal['check-sources']


@asynccontextmanager
async def _operation(request: Request):
    state = request.app.state
    if getattr(state, 'upkeep_busy', False):
        raise HTTPException(409, 'Обслуживание уже идёт. Повторите через несколько секунд.')
    state.upkeep_busy = True
    try:
        yield state
    except (OSError, ValueError, sqlite3.Error, KeyError, TypeError) as exc:
        raise HTTPException(503, 'Не удалось прочитать данные обслуживания. Проверьте диски и настройки Хаба.') from exc
    finally:
        state.upkeep_busy = False


@router.get('')
async def overview(request: Request):
    async with _operation(request):
        return await upkeep.overview()


@router.post('/preview')
async def preview(request: Request, user: User = Depends(admin_user)):
    async with _operation(request) as state:
        items, partial = await asyncio.to_thread(upkeep.preview, upkeep.busy())
        now = time.monotonic()
        plans = getattr(state, 'upkeep_plans', {})
        state.upkeep_plans = plans = {uid: plan for uid, plan in plans.items() if plan[0] > now and uid != user.id}
        token = ''
        if items:
            if len(plans) >= 8:
                plans.pop(next(iter(plans)))
            token = secrets.token_urlsafe(24)
            plans[user.id] = (now + 300, token, items)
        return {'token': token, 'count': len(items), 'bytes': sum(i.size for i in items), 'partial': partial}


@router.post('/clean')
async def clean(request: Request, body: Clean, user: User = Depends(admin_user)):
    async with _operation(request) as state:
        plans = getattr(state, 'upkeep_plans', {})
        plan = plans.get(user.id)
        if not plan or plan[0] <= time.monotonic() or not secrets.compare_digest(body.token, plan[1]):
            raise HTTPException(409, 'Предпросмотр устарел. Проверьте временные файлы заново.')
        del plans[user.id]
        return await asyncio.to_thread(upkeep.clean, plan[2], upkeep.busy())


@router.post('/sources')
async def sources(request: Request, body: Check):
    state = request.app.state
    if time.monotonic() < getattr(state, 'upkeep_check_after', 0):
        raise HTTPException(429, 'Источники уже проверяли. Повторите через пять минут.')
    state.upkeep_check_after = time.monotonic() + 300
    try:
        async with asyncio.timeout(20):
            return {'status': await housekeeping.smoke_test_providers()}
    except (TimeoutError, OSError, ValueError) as exc:
        raise HTTPException(503, 'Не удалось завершить проверку источников.') from exc
