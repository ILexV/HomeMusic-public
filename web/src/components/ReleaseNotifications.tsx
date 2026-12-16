import { createContext, useCallback, useContext, useEffect, useRef, useState, type ReactNode } from 'react';
import { errorMessage } from '../api/client';
import { subscriptionsApi, type ReleaseNotification } from '../api/subscriptions';
import { useAsync } from '../lib/hooks';
import { notify, notifyPermission } from '../lib/notify';
import { Link, enc } from '../lib/router';
import { useSession } from '../lib/session';
import { Button, ErrorState, IconButton, Loading, Notice } from './ui';

const POLL_MS = 10 * 60 * 1000;
const HISTORY = '/releases?tab=notifications';
const albumRoute = (item: ReleaseNotification) => `/album/${enc(item.ref)}`;
const PollContext = createContext<{
  check: () => void;
  checking: boolean;
  errors: string[];
  revision: number;
} | null>(null);

/** Mounted only inside the account-keyed session. Neither the banner nor a late result can cross logins. */
export function ReleaseNotifications({ children }: { children: ReactNode }) {
  const { me } = useSession();
  const [notices, setNotices] = useState<ReleaseNotification[]>([]);
  const [errors, setErrors] = useState<string[]>([]);
  const [checking, setChecking] = useState(false);
  const [revision, setRevision] = useState(0);
  const active = useRef<AbortController | null>(null);
  const lastCheck = useRef(0);

  const check = useCallback(async () => {
    if (active.current || (document.hidden && notifyPermission() !== 'granted')) return;
    const ctl = new AbortController();
    active.current = ctl;
    lastCheck.current = Date.now();
    setChecking(true);
    try {
      const result = await subscriptionsApi.claim(ctl.signal);
      if (ctl.signal.aborted) return;
      setErrors(result.errors);
      setRevision((v) => v + 1);
      if (!result.items.length) return;
      if (document.hidden && notifyPermission() === 'granted') {
        for (const item of result.items) {
          if (ctl.signal.aborted) return;
          await notify('Новый релиз', `${item.artist} — ${item.title}`, albumRoute(item), `release-${me.id}-${item.ref}`);
        }
      } else {
        setNotices((prev) => [...result.items, ...prev]);
      }
    } catch (e) {
      lastCheck.current = 0;
      if (!ctl.signal.aborted) setErrors([errorMessage(e)]);
    } finally {
      active.current = null;
      if (!ctl.signal.aborted) setChecking(false);
    }
  }, [me.id]);

  useEffect(() => {
    const wake = () => {
      if (Date.now() - lastCheck.current >= POLL_MS) void check();
    };
    // StrictMode can unmount a first render immediately. Never spend a claim on that render.
    const first = window.setTimeout(wake, 0);
    const interval = window.setInterval(check, POLL_MS);
    document.addEventListener('visibilitychange', wake);
    window.addEventListener('online', wake);
    return () => {
      active.current?.abort();
      window.clearTimeout(first);
      window.clearInterval(interval);
      document.removeEventListener('visibilitychange', wake);
      window.removeEventListener('online', wake);
    };
  }, [check]);

  const latest = notices[0];
  const dismiss = () => setNotices([]);
  return <PollContext.Provider value={{ check, checking, errors, revision }}>
    {children}
    {latest && <aside role="status" className="pt-safe fixed inset-x-0 top-0 z-50 mx-auto max-w-lg px-3">
      <div className="mt-2 flex items-center gap-2 rounded-xl bg-raised px-3 py-2 shadow-xl">
        <div className="min-w-0 flex-1">
          <div className="flex items-center gap-3 text-xs font-semibold text-accent">
            Новый релиз
            {notices.length > 1 && <Link className="py-1 underline" to={HISTORY} onClick={dismiss}>Ещё {notices.length - 1}</Link>}
          </div>
          <Link className="block truncate py-1 font-semibold hover:underline" to={albumRoute(latest)} onClick={dismiss}>
            {latest.artist} — {latest.title}
          </Link>
        </div>
        <IconButton icon="x" label="Закрыть уведомление" onClick={dismiss} />
      </div>
    </aside>}
  </PollContext.Provider>;
}

export function NotificationHistory() {
  const poll = useContext(PollContext);
  if (!poll) throw new Error('NotificationHistory outside of ReleaseNotifications');
  const history = useAsync(subscriptionsApi.history, [poll.revision]);
  return <>
    <p className="text-sm text-muted">Пока приложение открыто, проверяем релизы по подпискам. Каждый релиз показываем один раз на аккаунт. История доступна на всех устройствах.</p>
    <Button small icon="refresh" busy={poll.checking} onClick={poll.check}>Проверить сейчас</Button>
    {poll.errors.map((message) => <Notice key={message}>{message}</Notice>)}
    {history.loading && <Loading />}
    {history.error && <ErrorState text={history.error} onRetry={() => history.reload()} />}
    {history.data?.errors.map((message) => <Notice key={message}>{message}</Notice>)}
    {history.data && (!history.data.items.length ? <p className="text-center text-muted">Уведомлений пока нет.</p> :
      <ul className="space-y-2">{history.data.items.map((item) => <li key={item.ref}>
        <Link className="block break-words rounded-xl bg-surface p-3 hover:underline" to={albumRoute(item)}>
          <span className="font-semibold">{item.title}</span>
          <span className="block text-sm text-muted">{item.artist} · {item.release_date}</span>
        </Link>
      </li>)}</ul>)}
  </>;
}
