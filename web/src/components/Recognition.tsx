import { useCallback, useEffect, useRef, useState } from 'react';
import { createPortal } from 'react-dom';
import { errorMessage, request } from '../api/client';
import { EMBEDDED } from '../lib/embedded';
import { useAsync } from '../lib/hooks';
import { capture, SECONDS } from '../lib/microphone';
import { nativeRecognition } from '../lib/player';
import { Button, Notice, Sheet } from './ui';

export function Recognition({ onMatch }: { onMatch: (query: string) => void }) {
  const [open, setOpen] = useState(false);
  const close = useCallback(() => setOpen(false), []);
  const status = useAsync((signal) => request<{ enabled: boolean }>('GET', '/api/recognition', { signal }), []);
  const prompt = EMBEDDED ? nativeRecognition() : () => setOpen(true);
  if (!status.data?.enabled || !prompt) return null;
  return <>
    <Button small icon="wave" onClick={prompt}>Распознать</Button>
    {open && createPortal(<CaptureSheet close={close} onMatch={onMatch} />, document.body)}
  </>;
}

function CaptureSheet({ close, onMatch }: { close: () => void; onMatch: (query: string) => void }) {
  const [phase, setPhase] = useState<'ready' | 'permission' | 'recording' | 'confirm' | 'sending'>('ready');
  const [error, setError] = useState('');
  const clip = useRef<Blob | null>(null);
  const active = useRef<AbortController | null>(null);
  useEffect(() => {
    const hide = () => { if (document.hidden) close(); };
    document.addEventListener('visibilitychange', hide);
    window.addEventListener('pagehide', close);
    return () => {
      document.removeEventListener('visibilitychange', hide);
      window.removeEventListener('pagehide', close);
      active.current?.abort();
      clip.current = null;
    };
  }, [close]);

  const record = async () => {
    const ctl = new AbortController();
    active.current = ctl;
    setError('');
    setPhase('permission');
    try {
      const wav = await capture(ctl.signal, () => setPhase('recording'));
      if (ctl.signal.aborted) return;
      clip.current = wav;
      setPhase('confirm');
    } catch (e) {
      if (ctl.signal.aborted) return;
      setError(e instanceof DOMException && e.name === 'NotAllowedError'
        ? 'Нет доступа к микрофону. Проверьте разрешения сайта.' : 'Не удалось записать фрагмент. Проверьте микрофон.');
      setPhase('ready');
    }
  };
  const send = async () => {
    const wav = clip.current;
    if (!wav || !active.current) return;
    clip.current = null;
    const { signal } = active.current;
    setPhase('sending');
    try {
      const song = await request<{ artist: string; title: string }>('POST', '/api/recognition', { consentedClip: wav, signal });
      if (signal.aborted) return;
      onMatch(`${song.artist} ${song.title}`);
      close();
    } catch (e) {
      if (signal.aborted) return;
      setError(errorMessage(e));
      setPhase('ready');
    }
  };
  const available = typeof navigator.mediaDevices?.getUserMedia === 'function' && typeof MediaRecorder !== 'undefined' && typeof OfflineAudioContext !== 'undefined';
  return <Sheet open title="Распознать музыку" onClose={close}>
    <div className="space-y-3 text-sm">
      {!available ? <Notice>Для записи нужен браузер с доступом к микрофону по HTTPS или приложение HomeMusic.</Notice> : <>
        {error && <Notice kind="error">{error}</Notice>}
        {phase === 'ready' && <>
          <p>Запишем {SECONDS} секунд с микрофона. До вашего подтверждения запись останется на устройстве.</p>
          <Button block onClick={record}>Записать фрагмент</Button>
        </>}
        {phase === 'confirm' && <>
          <p>Микрофон выключен. Хаб передаст фрагмент сервису AudD. В записи могут быть слышны голоса. Хаб не сохраняет звук.</p>
          <Button variant="primary" block onClick={send}>Отправить в AudD</Button>
        </>}
        <p role="status">{phase === 'permission' ? 'Ждём доступа к микрофону…' : phase === 'recording' ? 'Слушаем музыку…' : phase === 'sending' ? 'Ищем запись…' : ''}</p>
      </>}
      <Button block variant="ghost" onClick={close}>{phase === 'confirm' ? 'Удалить без отправки' : phase === 'sending' ? 'Закрыть' : 'Отмена'}</Button>
    </div>
  </Sheet>;
}
