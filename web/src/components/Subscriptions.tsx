import { useEffect, useRef, useState } from 'react';
import { errorMessage } from '../api/client';
import { subscriptionsApi, type Subscription } from '../api/subscriptions';
import { useAsync } from '../lib/hooks';
import { Link, enc } from '../lib/router';
import { Button, ErrorState, Loading, Notice } from './ui';

function useSubscriptions() {
  const list = useAsync(subscriptionsApi.list, []);
  const active = useRef<AbortController | null>(null);
  const [busy, setBusy] = useState<string>();
  const [error, setError] = useState<string>();
  useEffect(() => () => active.current?.abort(), []);

  const change = async (artist: Subscription, subscribed: boolean) => {
    if (active.current) return;
    const ctl = new AbortController();
    active.current = ctl;
    setBusy(artist.ref);
    setError(undefined);
    try {
      const result = await subscriptionsApi.set(artist.ref, subscribed, ctl.signal);
      if (ctl.signal.aborted) return;
      list.setData((prev) => prev && ({ items: result.subscribed
        ? [artist, ...prev.items] : prev.items.filter((item) => item.ref !== result.ref) }));
    } catch (e) {
      if (!ctl.signal.aborted) setError(errorMessage(e));
    } finally {
      active.current = null;
      if (!ctl.signal.aborted) setBusy(undefined);
    }
  };
  const button = (artist: Subscription, subscribed: boolean) => (
    <Button small icon="bell" busy={busy === artist.ref} disabled={!!busy}
      onClick={() => void change(artist, !subscribed)}>
      {subscribed ? 'Отписаться' : 'Подписаться'}
    </Button>
  );
  const problem = list.error ? <ErrorState text={list.error} onRetry={() => list.reload()} />
    : error ? <Notice kind="error">{error}</Notice> : null;
  return { artists: list.data?.items, loading: list.loading, problem, button };
}

export function FindSubscription({ name }: { name: string }) {
  // Library IDs and Hitmoz pages have no dated discography. Let the listener choose a catalog identity.
  return <div className="py-2 text-sm text-muted">
    Для подписки нужна страница исполнителя в Deezer.{' '}
    <Link className="text-accent hover:underline" to={`/search?q=${enc(name)}`}>Найти в каталоге</Link>
  </div>;
}

export function ArtistSubscription({ artist }: { artist: Subscription }) {
  const { artists, loading, problem, button } = useSubscriptions();
  return <div className="space-y-2">
    {loading && <p className="text-sm text-muted">Проверяем подписку…</p>}
    {problem}
    {artists && button(artist, artists.some((item) => item.ref === artist.ref))}
    <p className="text-xs text-muted">Уведомления о релизах без скачивания.{' '}
      <Link className="text-accent hover:underline" to="/releases?tab=subscriptions">Мои подписки</Link>
    </p>
  </div>;
}

export function SubscriptionList() {
  const { artists, loading, problem, button } = useSubscriptions();
  return <>
    <p className="text-sm text-muted">Подпишитесь на странице исполнителя в каталоге, чтобы узнавать о новых релизах. Подписка не добавляет лайк и не скачивает музыку.</p>
    <Link className="inline-block py-2 font-semibold text-accent hover:underline" to="/search">Найти исполнителя</Link>
    {loading && <Loading />}
    {problem}
    {artists && (!artists.length ? <p className="text-center text-muted">Пока нет подписок.</p> :
      <ul className="space-y-2">{artists.map((artist) => <li key={artist.ref} className="flex items-center gap-2 rounded-xl bg-surface p-3">
        <Link className="min-w-0 flex-1 break-words py-2 font-semibold hover:underline" to={`/artist/${enc(artist.ref)}`}>{artist.name}</Link>
        {button(artist, true)}
      </li>)}</ul>)}
  </>;
}
