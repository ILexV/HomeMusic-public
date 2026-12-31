"""Transport pings carry no track data. Machine counters are for administrators only."""
from fastapi import APIRouter, Depends, Response

from app import resources
from app.auth import admin_user, current_user

router = APIRouter(prefix='/api/resources', tags=['resources'])


@router.get('', dependencies=[Depends(admin_user)])
async def usage(response: Response):
    response.headers['Cache-Control'] = 'no-store'
    return {'interval_s': resources.INTERVAL, 'history': resources.history()}


@router.post('/activity', dependencies=[Depends(current_user)])
async def activity(response: Response):
    resources.playback()
    response.headers['Cache-Control'] = 'no-store'
    return {'ttl_s': resources.TTL}
