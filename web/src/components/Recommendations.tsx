import { useEffect, useRef, useState } from 'react';
import { errorMessage } from '../api/client';
import { recommendationsApi, type PauseAction } from '../api/recommendations';
import { hubEvents } from '../lib/events';
import { useAsync } from '../lib/hooks';
import { interruptRecording, pruneBlockedRecommendations, retryRecording } from '../lib/listen';
import { Link } from '../lib/router';
import { useSession } from '../lib/session';
import { refreshSmartRecommendations } from '../lib/smartShuffle';
import { refreshWaveRecommendations } from '../lib/wave';
import { Button, ErrorState, Loading, Notice } from './ui';

export const PAUSE_LABELS: Record<PauseAction, string> = {
  today: 'Не предлагать до конца дня',
  week: 'Пауза трека на 7 дней',
  less_artist: 'Меньше исполнителя на 30 дней',
  block_track: 'Не предлагать этот трек',
  block_artist: 'Не предлагать исполнителя',
};

// Connected tabs receive this change together, including the tab that made it.
export function refreshAfterRestriction(permanent: boolean) {
  if (permanent) {
    if (hubEvents.connected) return;
    void pruneBlockedRecommendations();
    refreshSmartRecommendations();
  }
  refreshWaveRecommendations();
}

/** Fetch only recorded reasons, and only when expanded; never guess from today's taste. */
export function RecommendationExplanation({ context, refId, songId, reasons }: {
  context: string; refId: string; songId?: string | null; reasons?: string[];
}) {
  const { me } = useSession();
  const [open, setOpen] = useState(false);
  const res = useAsync((signal) => recommendationsApi.explain(context, refId, songId, signal),
    [me.id, context, refId, songId], open && !reasons?.length);
  const shown = reasons?.length ? reasons : res.data?.reasons;
  return <details className="text-sm" onToggle={(e) => setOpen(e.currentTarget.open)}>
    <summary className="cursor-pointer py-2 text-muted">Почему этот трек?</summary>
    {open && (res.loading && !reasons?.length ? <Loading text="Ищем сохранённое объяснение…" />
      : res.error && !reasons?.length ? <ErrorState text={res.error} onRetry={() => res.reload()} />
      : shown?.length ? <ul className="list-disc space-y-1 pb-2 pl-5 text-muted">{shown.map((r, i) => <li key={i}>{r}</li>)}</ul>
      : <p className="pb-2 text-muted">Для этого решения объяснение не сохранено.</p>)}
  </details>;
}

type TrackIdentity = { refId: string; songId?: string | null };

export function TemporaryTrackActions({ refId, songId }: TrackIdentity) {
  const { me } = useSession();
  return <TrackRestrictions key={`${me.id}:${refId}:${songId ?? ''}`} refId={refId} songId={songId} />;
}

function TrackRestrictions({ refId, songId }: TrackIdentity) {
  const [open, setOpen] = useState(false);
  const participants = useAsync((signal) => recommendationsApi.artists(refId, songId, signal), [refId, songId], open);
  const [busy, setBusy] = useState<string | null>(null);
  const [feedback, setFeedback] = useState<{ permanent: boolean; message: string; error?: boolean } | null>(null);
  const request = useRef<AbortController | null>(null);
  useEffect(() => () => request.current?.abort(), []);
  const pause = async (action: PauseAction, artist?: string) => {
    if (request.current) return;
    const ctl = new AbortController();
    request.current = ctl;
    setBusy(artist ?? action); setFeedback(null);
    try {
      const saved = await recommendationsApi.pause(action, { ref: refId, nd_song_id: songId, artist }, ctl.signal);
      if (ctl.signal.aborted) return;
      const permanent = saved.expires_at === null;
      const message = saved.expires_at ? `${saved.label} · до ${new Date(saved.expires_at).toLocaleString()}`
        : `Больше не предлагаем: ${saved.label}. Блокировку можно снять в любой момент.`;
      setFeedback({ permanent, message });
      refreshAfterRestriction(permanent);
    } catch (e) {
      if (!ctl.signal.aborted) setFeedback({ permanent: action.startsWith('block_'), message: errorMessage(e), error: true });
    } finally { if (!ctl.signal.aborted) { request.current = null; setBusy(null); } }
  };
  const status = feedback &&
    <div className="mt-2" role="status"><Notice kind={feedback.error ? 'error' : 'info'}>{feedback.message}</Notice></div>;
  return <>
    <details className="text-sm">
      <summary className="cursor-pointer py-2 text-muted">Временно не рекомендовать</summary>
      <p className="mb-2 text-xs text-muted">Это не дизлайк. Песня продолжит играть; вручную её можно слушать всегда. До конца дня — по часовому поясу сервера.</p>
      <div className="flex flex-wrap gap-2">{(['today', 'week', 'less_artist'] as const).map((action) =>
        <Button key={action} small busy={busy === action} disabled={!!busy} onClick={() => void pause(action)}>{PAUSE_LABELS[action]}</Button>)}</div>
      {!feedback?.permanent && status}
      <Link to="/recommendations/pauses" className="mt-2 inline-block py-2 text-accent hover:underline">Все паузы и отмена</Link>
    </details>
    <details className="text-sm" onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="cursor-pointer py-2 text-muted">Исключить из рекомендаций</summary>
      <p className="mb-2 text-xs text-muted">До отмены. Текущая песня продолжит играть. Лайки, плейлисты и ручное воспроизведение не изменятся.</p>
      <Button small busy={busy === 'block_track'} disabled={!!busy} onClick={() => void pause('block_track')}>{PAUSE_LABELS.block_track}</Button>
      {open && (participants.loading ? <Loading text="Ищем исполнителей…" />
        : participants.error ? <ErrorState text={participants.error} onRetry={() => participants.reload()} />
        : <div className="mt-3 space-y-2">
          <p className="text-xs text-muted">Или выберите исполнителя. Исключим и совместные треки с его участием.</p>
          <div className="flex flex-wrap gap-2">{participants.data?.artists.map((artist) =>
            <Button key={artist} small busy={busy === artist} disabled={!!busy} onClick={() => void pause('block_artist', artist)}>Не предлагать: {artist}</Button>)}</div>
        </div>)}
      {feedback?.permanent && status}
      <Link to="/recommendations/pauses" className="mt-2 inline-block py-2 text-accent hover:underline">Паузы и блокировки</Link>
    </details>
  </>;
}

export function RecordingFeedback({ refId, sourceRef = refId, binding }: { refId: string; sourceRef?: string; binding?: string | null }) {
  const { me } = useSession();
  const [saved, setSaved] = useState<{ id: number; message: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const active = useRef<AbortController | null>(null);
  useEffect(() => {
    setSaved(null); setError(null); setBusy(false);
    return () => { active.current?.abort(); active.current = null; };
  }, [me.id, refId, sourceRef]);
  const submit = async (undo = false) => {
    if (active.current || (!undo && !binding)) return;
    const ctl = new AbortController(); active.current = ctl;
    setBusy(true); setError(null);
    try {
      if (undo && saved) {
        await recommendationsApi.undoRecording(saved.id, ctl.signal);
        if (!ctl.signal.aborted) setSaved(null);
      } else if (binding) {
        const actual = await recommendationsApi.currentRecording(sourceRef, ctl.signal);
        const result = await recommendationsApi.wrongRecording(sourceRef, actual.binding, ctl.signal);
        if (!ctl.signal.aborted) {
          setSaved(result);
          interruptRecording(refId, binding);
        }
      }
    } catch (e) { if (!ctl.signal.aborted) setError(errorMessage(e)); }
    finally { if (!ctl.signal.aborted) { active.current = null; setBusy(false); } }
  };
  if (!binding && !saved) return null;
  return <details className="text-sm">
    <summary className="cursor-pointer py-2 text-muted">Не та версия записи</summary>
    <p className="mb-2 text-xs text-muted">Ремикс вместо оригинала, live или другой файл? Это сообщение о записи, не дизлайк песни. Неверный файл будет исключён только для вас.</p>
    {!saved ? <Button small busy={busy} disabled={busy || !binding} onClick={() => void submit()}>Подтвердить неверную запись</Button>
      : <div className="space-y-2"><Notice kind="info">{saved.message}</Notice>
        <div className="flex flex-wrap gap-2">
          <Button small onClick={() => retryRecording(refId)}>Найти другую запись</Button>
          <Button small busy={busy} disabled={busy} onClick={() => void submit(true)}>Отменить сообщение</Button>
        </div>
      </div>}
    {error && <Notice kind="error">{error}</Notice>}
  </details>;
}
