import { useEffect, useRef, useState } from 'react';
import { errorMessage, request, withQuery } from '../api/client';
import { fmtDuration, providerLabel } from '../lib/format';
import { useAsync } from '../lib/hooks';
import { compareRecording, reloadRecording, type ListenTrack } from '../lib/listen';
import { Button, ErrorState, Loading, Notice } from './ui';

interface Version {
  file_ref: string;
  provider: string;
  artist: string;
  title: string;
  duration_s: number | null;
  bitrate_kbps: number | null;
}
interface Versions { items: Version[]; selected: string | null; partial: boolean }

/** A comparison never enters the queue or the playback event journal. */
export function RecordingPicker({ track, sourceRef }: { track: ListenTrack; sourceRef: string }) {
  const [open, setOpen] = useState(false);
  const [playing, setPlaying] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const stopPreview = useRef<(() => void) | undefined>(undefined);
  const saving = useRef<AbortController | null>(null);
  const path = withQuery('/api/recordings', { ref: sourceRef });
  const res = useAsync((signal) => request<Versions>('GET', path, { signal }), [path], open);

  function stop() { stopPreview.current?.(); }
  useEffect(() => () => {
    saving.current?.abort();
    stop();
  }, []);
  useEffect(() => { if (!open) stop(); }, [open]);

  function compare(file: string) {
    stop();
    if (file === playing) return;
    setError(null);
    const url = withQuery('/api/listen/stream', { ref: file, audition: true });
    stopPreview.current = compareRecording(url, (failed) => {
      stopPreview.current = undefined;
      setPlaying(null);
      if (failed) setError('Не удалось прослушать эту запись. Попробуйте другой источник.');
    });
    if (stopPreview.current) setPlaying(file);
  }

  async function select(item: Version | null) {
    if (saving.current) return;
    stop();
    const ctl = new AbortController();
    saving.current = ctl;
    setError(null);
    setBusy(true);
    try {
      const result = await request<{ selected: string | null }>(item ? 'PUT' : 'DELETE', item ? '/api/recordings' : path,
        { signal: ctl.signal, json: item ? { ref: sourceRef, file_ref: item.file_ref } : undefined });
      if (ctl.signal.aborted) return;
      res.setData((old) => old && { ...old, selected: result.selected });
      reloadRecording(track, item ? item.duration_s : track.duration_s);
    } catch (e) {
      if (!ctl.signal.aborted) setError(errorMessage(e));
    } finally {
      saving.current = null;
      if (!ctl.signal.aborted) setBusy(false);
    }
  }

  return <details className="text-sm" onToggle={(e) => setOpen(e.currentTarget.open)}>
    <summary className="cursor-pointer py-2 text-muted">Выбрать другую запись</summary>
    {open && <div className="space-y-2 pb-3">
      <p className="text-xs text-muted">Только для вашего аккаунта. Сравнение ставит плеер на паузу и не влияет на рекомендации.</p>
      {res.loading ? <Loading text="Ищем версии…" /> : res.error ? <ErrorState text={res.error} onRetry={() => res.reload()} /> : res.data && <>
        {res.data.selected && <Button small disabled={busy} onClick={() => void select(null)}>Вернуть автоподбор</Button>}
        {res.data.items.map((item) => {
          const chosen = res.data?.selected === item.file_ref;
          return <div key={item.file_ref} className="space-y-1 rounded-xl bg-fg/5 p-3">
            <p className="break-words font-medium">{item.artist} — {item.title}</p>
            <p className="text-xs text-muted">{[providerLabel(item.provider), fmtDuration(item.duration_s),
              item.bitrate_kbps && `${item.bitrate_kbps} кбит/с`].filter(Boolean).join(' · ')}</p>
            <div className="flex flex-wrap items-center gap-2">
              <Button small disabled={busy} onClick={() => compare(item.file_ref)}>{playing === item.file_ref ? 'Остановить' : 'Слушать 30 с'}</Button>
              {chosen ? <span className="text-accent">Выбрано</span>
                : <Button small disabled={busy} onClick={() => void select(item)}>Выбрать</Button>}
            </div>
          </div>;
        })}
        {!res.data.items.length && <p>Других записей не нашлось.</p>}
        {res.data.partial && <p className="text-xs text-muted">Ответили не все источники.</p>}
        <Button small disabled={busy} onClick={() => { stop(); res.reload(); }}>Обновить список</Button>
      </>}
      {error && <Notice kind="error">{error}</Notice>}
    </div>}
  </details>;
}
