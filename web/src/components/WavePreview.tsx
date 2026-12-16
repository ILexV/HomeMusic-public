import { useEffect } from 'react';
import type { WaveOrigin, WaveSeedIn } from '../api/types';
import { useDesktop } from '../lib/desktop';
import { EMBEDDED } from '../lib/embedded';
import { fmtDuration } from '../lib/format';
import { useListen } from '../lib/listen';
import { acceptWavePreview, checkWavePreview, discardWavePreview, previewWave, useWave } from '../lib/wave';
import { Button, Cover, Loading, Notice, Sheet } from './ui';

function useShortcut(enabled: boolean, seed: WaveSeedIn | null, origin: WaveOrigin) {
  useEffect(() => {
    if (EMBEDDED || !enabled) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'F5' || event.defaultPrevented || event.altKey || event.metaKey || event.ctrlKey || event.shiftKey) return;
      event.preventDefault();
      if (!event.repeat) void previewWave(seed, origin);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [enabled, seed, origin]);
}

export function WavePreviewButton({ seed = null, origin }: { seed?: WaveSeedIn | null; origin: WaveOrigin }) {
  const { preview, starting, updating } = useWave();
  const desktop = useDesktop();
  const active = useListen(s => !!s.track && s.context.startsWith('wave:'));
  // With no running wave, F5 follows the seed chosen on this card.
  useShortcut(!active && !preview, seed, origin);
  return <div className="mx-4 mt-2">
    <Button block icon="refresh" disabled={starting !== null || updating} aria-keyshortcuts={desktop ? 'F5' : undefined}
      onClick={() => void previewWave(seed, origin)}>
      Другой вариант{desktop && <kbd aria-hidden="true" className="ml-2 rounded border border-line px-1.5 text-xs text-muted">F5</kbd>}
    </Button>
  </div>;
}

/** Also reachable away from the card while a wave is playing. No track actions or stream prefetch in the sheet. */
export function WavePreviewDialog() {
  const { preview } = useWave();
  const active = useListen(s => !!s.track && s.context.startsWith('wave:'));
  const queue = useListen(s => preview && s.queue);
  const track = useListen(s => preview && s.track);
  const index = useListen(s => preview && s.index);
  const context = useListen(s => preview && s.context);
  useEffect(checkWavePreview, [queue, track, index, context]);
  useShortcut(active || !!preview, preview?.seed ?? null, preview?.origin ?? 'player');
  if (!preview) return null;
  const { wave, error, accepting, seed, origin } = preview;
  const waiting = !wave || (!wave.tracks.length && wave.pending);
  const close = () => { if (!accepting) discardWavePreview(); };
  return <Sheet open title="Другой вариант" onClose={close} footer={<div className="flex flex-wrap gap-2">
    {!!wave?.tracks.length && !error && <Button variant="primary" block busy={accepting} icon="play" onClick={() => void acceptWavePreview()}>
      Слушать этот вариант
    </Button>}
    <Button disabled={accepting} className="flex-1" onClick={() => void previewWave(seed, origin)}>Ещё вариант</Button>
    <Button variant="ghost" disabled={accepting} autoFocus onClick={close}>Оставить как есть</Button>
  </div>}>
    <p className="mb-3 text-sm text-muted">Пока вы выбираете, воспроизведение и очередь не меняются.</p>
    {wave && <h3 className="mb-2 font-semibold">{wave.title}</h3>}
    {error ? <div role="alert"><Notice kind="error">{error}</Notice></div>
      : waiting ? <div role="status"><Loading text={wave ? 'Готовим полные записи…' : 'Подбираем треки…'} /></div>
      : wave && (wave.tracks.length ? <>
        <ol className="space-y-2">{wave.tracks.map(t => <li key={t.ref} className="flex items-center gap-3">
          <Cover src={t.cover_small_url ?? t.cover_url} size={44} />
          <div className="min-w-0 flex-1"><p className="truncate font-medium">{t.title}</p>
            <p className="truncate text-sm text-muted">{t.artists?.length ? t.artists.join(', ') : t.artist}</p></div>
          <span className="text-xs tabular-nums text-muted">{fmtDuration(t.duration_s)}</span>
        </li>)}</ol>
        {wave.preferences_status && <p className="mt-3 text-sm text-muted">{wave.preferences_status}</p>}
      </> : <Notice kind="info">Других доступных треков не нашлось. Попробуйте ещё раз позже.</Notice>)}
  </Sheet>;
}
