import { useEffect, useRef, useState } from 'react';
import { errorMessage, request, withQuery } from '../api/client';
import type { TrackOut } from '../api/types';
import { useAsync } from '../lib/hooks';
import { Button, Loading, Notice } from './ui';

interface Sound { bpm: number; camelot: string; energy: number }
interface Plan { order: number[]; features: (Sound | null)[] }
type Reply = Plan | { ticket: string; processed: number };

const describe = (sound: Sound) => `${Math.round(sound.bpm)} BPM · ${sound.camelot} · энергия ${Math.round(sound.energy * 100)}%`;

export function SongRhythm({ sourceRef }: { sourceRef: string }) {
  const [open, setOpen] = useState(false);
  const res = useAsync((signal) => request<Sound & { beats: number[] }>('GET',
    withQuery('/api/mixes/rhythm', { ref: sourceRef }), { signal }), [sourceRef], open);
  return <details className="text-sm" onToggle={(event) => setOpen(event.currentTarget.open)}>
    <summary className="cursor-pointer py-2 text-muted">Темп и тональность</summary>
    {open && <div className="pb-2">{res.loading ? <Loading text="Анализируем запись…" /> : res.error ? <p className="text-muted">{res.error}</p>
      : res.data && <><p>{describe(res.data)}</p><p className="text-xs text-muted">Тональность по Camelot · в сетке ударов: {res.data.beats.length}</p></>}</div>}
  </details>;
}

interface Props<T extends TrackOut> { tracks: readonly T[]; daily?: boolean; play: (ordered: T[]) => void }

/** Refetching a mix while it downloads must not restart a scan or apply an old permutation to a changed list. */
export function SmoothMix<T extends TrackOut>(props: Props<T>) {
  if (props.tracks.length < 3) return null;
  if (props.tracks.length > 5000) return <p className="px-4 text-xs text-muted">Для плавного микса выберите до 5000 треков.</p>;
  const refs = props.tracks.map(t => t.nd_song_id ? `nd:${t.nd_song_id}` : t.ref);
  return <Planner key={JSON.stringify(refs)} {...props} refs={refs} />;
}

function Planner<T extends TrackOut>({ tracks, refs, play, daily = false }: Props<T> & { refs: string[] }) {
  const [plan, setPlan] = useState<Plan | null>(null);
  const [progress, setProgress] = useState<number | null>(null);
  const [error, setError] = useState<string | null>(null);
  const pending = useRef<AbortController | null>(null);
  useEffect(() => () => pending.current?.abort(), []);

  function close() {
    pending.current?.abort();
    pending.current = null;
    setProgress(null);
    setError(null);
    setPlan(null);
  }

  async function prepare() {
    if (pending.current) return;
    const ctl = new AbortController();
    pending.current = ctl;
    setProgress(0);
    setError(null);
    try {
      const signal = ctl.signal;
      let result = await request<Reply>('POST', '/api/mixes/smooth', { json: { refs, daily }, signal });
      let processed = 0;
      while ('ticket' in result) {
        if (signal.aborted) return;
        if (!result.ticket || !Number.isInteger(result.processed) || result.processed <= processed || result.processed >= refs.length)
          throw new Error('Хаб не смог продолжить анализ');
        processed = result.processed;
        setProgress(processed);
        result = await request<Reply>('POST', `/api/mixes/smooth/${encodeURIComponent(result.ticket)}`, { signal });
      }
      if (signal.aborted) return;
      const { order, features } = result;
      if (order.length !== tracks.length || features.length !== tracks.length || new Set(order).size !== tracks.length ||
        order.some(i => !Number.isInteger(i) || i < 0 || i >= tracks.length)) throw new Error('Хаб вернул неполный список');
      if (features.filter(Boolean).length < 2) setError('Не хватает записей с определённым ритмом и тональностью. Порядок не изменён.');
      else setPlan(result);
    } catch (e) {
      if (!ctl.signal.aborted) setError(errorMessage(e));
    } finally {
      if (pending.current === ctl) { pending.current = null; setProgress(null); }
    }
  }

  return <div className="space-y-2 px-4 pb-3">
    {!plan && progress === null && <Button block onClick={() => void prepare()}>Плавный микс</Button>}
    {progress !== null && <div className="flex items-center justify-between gap-2"><span role="status">Анализ записей: {progress} из {tracks.length}</span><Button small onClick={close}>Отменить</Button></div>}
    {error && <Notice kind="info">{error}</Notice>}
    {plan && <section aria-label="Плавный микс" className="space-y-3 rounded-xl bg-raised p-4">
      <h2 className="font-semibold">Плавный микс</h2>
      <p className="text-sm text-muted">{daily ? 'Энергия нарастает к середине и затем снижается.' : 'Переходы подобраны по темпу, тональности и энергии.'} Изменится только очередь.</p>
      <ol className="max-h-56 space-y-2 overflow-auto">
        {plan.order.map((index, i) => {
          const t = tracks[index], audio = plan.features[index];
          return <li key={index}><p className="truncate text-sm">{i + 1}. {t.artist} — {t.title}</p>
            <p className="text-xs text-muted">{audio ? describe(audio) : 'Без анализа · исходная позиция'}</p></li>;
        })}
      </ol>
      <div className="flex flex-wrap gap-2"><Button variant="primary" icon="play" onClick={() => play(plan.order.map(i => tracks[i]))}>Слушать микс</Button>
        <Button onClick={close}>Закрыть</Button></div>
    </section>}
  </div>;
}
