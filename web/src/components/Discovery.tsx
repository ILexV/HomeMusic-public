import type { DiscoveryTrackOut } from '../api/types';
import { TrackRow } from './catalog';

const soundFormat = new Intl.NumberFormat('ru', { maximumFractionDigits: 3 });

/** Only evidence attached to this particular response. Older servers send plain tracks. */
function Evidence({ track }: { track: DiscoveryTrackOut }) {
  const { inspiration, explanation, similarity } = track;
  if (!inspiration && !explanation?.length && !similarity) return null;
  const { sound, tempo_bpm: tempo, seed_tempo_bpm: seedTempo, sources, familiar, liked } = similarity ?? {};
  return (
    <div className="space-y-1.5 px-4 pb-3 text-[13px] leading-snug text-muted [overflow-wrap:anywhere] sm:pl-[76px]">
      {inspiration && !explanation?.some(reason => reason.includes(inspiration)) &&
        <p>Похоже на <span className="font-medium text-fg">{inspiration}</span></p>}
      {!!explanation?.length && <p>{explanation.join(' · ')}</p>}
      {similarity && <div className="flex flex-wrap gap-1.5 text-xs tabular-nums">
        {sound != null && <span className="rounded-md bg-accent/10 px-2 py-1 text-accent" title="Косинусное сходство от −1 до 1; чем ближе к 1, тем больше сходство.">
          Сходство звучания: {soundFormat.format(sound)} <span className="sr-only">по шкале от −1 до 1</span>
        </span>}
        {tempo != null && <span className="rounded-md bg-fg/5 px-2 py-1">
          Темп: {tempo} BPM{seedTempo != null && ` · у исходного трека ${seedTempo} BPM`}
        </span>}
        {familiar != null && <span className="rounded-md bg-fg/5 px-2 py-1">{liked ? 'В понравившихся' : familiar ? 'Знакомый трек' : 'Для вас новый'}</span>}
      </div>}
      {!!sources?.length && <p className="text-xs">{sources.length === 1 ? 'Источник' : 'Источники'}: {sources.join(', ')}</p>}
    </div>
  );
}

export function DiscoveryList({ tracks }: { tracks: DiscoveryTrackOut[] }) {
  return <ul className="divide-y divide-line">
    {tracks.map(t => <li key={t.ref}>
      <TrackRow track={t} queue={tracks} showAlbum link={false} fullOnly />
      <Evidence track={t} />
    </li>)}
  </ul>;
}
