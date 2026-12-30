import { useSyncExternalStore } from 'react';
import { ApiError, api, errorMessage, request } from '../api/client';
import type { MixMode, PlayEventIn, WaveOrigin, WaveOut, WavePreferences, WaveSeedIn, WaveTrackOut } from '../api/types';
import { readWaveGenreSeed, waveGenreIds, waveGenreTitle, type WaveGenreSeed } from '../api/waveGenres';
import { EMBEDDED } from './embedded';
import { hubEvents } from './events';
import { getListenState, listenAll, replaceUpcoming, type ListenState, type ListenTrack } from './listen';
import { canPlayAll, canPlayWave, NATIVE_PLAYING_EVENT, NATIVE_QUEUE_EVENT, playWave } from './player';
import { onPlayEvent } from './plays';
import { toastError } from './ui';

/** «Моя волна» (MIXES.md 7): an endless stream the Hub picks for the user, 5 tracks at a time
 * (`POST /api/wave/start`, then `POST /api/wave/{id}/next`).
 *
 * In a browser (and app versions whose player doesn't play catalog tracks) the page's own mini player plays it
 * (`lib/listen.ts`, context `wave:<id>`): each time a wave track starts, and after a ♥ of one, the events since the
 * last call go to the Hub with the refs still ahead, and the answer replaces them (`replaceUpcoming`) — so the
 * stream is picked again after every action. The same events go to /api/plays/events as always (the Hub stores an
 * event_id once).
 *
 * Inside the app (1.2.0+) one player plays, the native one: the wave is handed to it whole through the bridge
 * `playWave(waveJson)` (app 1.6.0+, `lib/player.ts`): the answer of /start; the app plays it and asks `next`
 * itself (`HubWave.kt`), with the same events. An app with `playQueue` but without `playWave` gets no wave
 * buttons (5 tracks without a continuation would be worse). Another list started in the page player ends the wave. */

/** The wave can play here: the page's own player, or the app's player that knows waves. */
export function canWave(): boolean {
  return !canPlayAll() || canPlayWave();
}

const RETRY_MS = 4000;

interface Session {
  id: string;
  mode?: MixMode;
  preferences: WavePreferences;
  requestedPreferences?: WavePreferences;
  preferencesStatus: string | null;
  preparation: WaveOut['preparation'] | null;
  error: string | null;
  title: string;
  genreSeed: WaveGenreSeed | null;
  context: string;
  refs: Set<string>;
  songs: Set<string>;
  /** events of the wave's tracks not yet handed to the Hub */
  pending: PlayEventIn[];
  inFlight: PlayEventIn[];
  busy: boolean;
  again: boolean;
}

interface Preview {
  before: ListenState;
  native: boolean;
  seen: string[];
  seed: WaveSeedIn | null;
  origin: WaveOrigin;
  wave: WaveOut | null;
  accepting: boolean;
  error: string | null;
  controller: AbortController;
  poll?: number;
}

// Never persist a draft or attach its tracks to the play-event journal.
let preview: Preview | null = null;
let nativeWaveId: string | null = null;
let session: Session | null = null;
let sessionAccount: number | null = null;
const SESSION_KEY = 'hm-wave-session:';
export const DEFAULT_WAVE_PREFERENCES: WavePreferences = { energy: 'any', vocals: 'any', discovery: 'balanced' };
let startPreferences = { ...DEFAULT_WAVE_PREFERENCES };
let generation = 0;
let policyRevision = 0;
let startStatus: string | null = null;
let startPreparation: WaveOut['preparation'] | null = null;
let pendingStart: { id: string; seed: string; mode?: MixMode; track: ListenTrack | null; context: string } | null = null;
let starting: string | null = null; // the seed being started ('' — the user's own wave)
const subscribers = new Set<() => void>();
let snapshot = waveSnapshot();

function waveSnapshot() {
  return { id: session?.id ?? null, title: session?.title ?? null, genreSeed: session?.genreSeed ?? null, starting, preview,
    mode: session?.mode,
    preferences: session?.preferences ?? startPreferences,
    startPreferences,
    preferencesStatus: session?.preferencesStatus ?? startStatus,
    preparation: session?.preparation ?? startPreparation,
    updating: !!session?.requestedPreferences, error: session?.error ?? null };
}

export function setStartPreferences(preferences: WavePreferences) {
  discardWavePreview();
  startPreferences = preferences;
  emit();
}

/** Only the server's upcoming choices change; the current audio element is untouched. */
export function updateWavePreferences(preferences: WavePreferences) {
  const s = session;
  if (!s || getListenState().context !== s.context) return;
  discardWavePreview();
  s.requestedPreferences = preferences;
  s.error = null;
  emit();
  void ask();
}

export function refreshWaveRecommendations() {
  discardWavePreview();
  policyRevision++;
  if (session && getListenState().context === session.context) void ask();
}

hubEvents.on('recommendation_blocks', refreshWaveRecommendations);
hubEvents.on('reconnect', refreshWaveRecommendations);

function emit(persist = true) {
  if (persist) persistWave();
  snapshot = waveSnapshot();
  for (const fn of subscribers) fn();
}

function persistWave() {
  if (sessionAccount === null) return;
  try {
    const key = SESSION_KEY + sessionAccount;
    if (!session) localStorage.removeItem(key);
    else localStorage.setItem(key, JSON.stringify({ id: session.id, title: session.title, genreSeed: session.genreSeed,
      mode: session.mode,
      preferences: session.preferences, preferencesStatus: session.preferencesStatus,
      preparation: session.preparation, refs: [...session.refs], songs: [...session.songs],
      pending: [...session.inFlight, ...session.pending] }));
  } catch { /* The current wave can still play without storage. */ }
}

/** Continue the same server session, including events that were still awaiting acknowledgement. */
export function restoreWave(account: number | null) {
  if (sessionAccount === account) return;
  discardWavePreview();
  nativeWaveId = null;
  generation++;
  starting = null;
  startPreferences = { ...DEFAULT_WAVE_PREFERENCES };
  startStatus = null;
  startPreparation = null;
  pendingStart = null;
  session = null;
  sessionAccount = account;
  const st = getListenState();
  if (account !== null && !canPlayAll() && st.track && st.context.startsWith('wave:')) {
    const id = st.context.slice('wave:'.length);
    let saved: { id?: string; title?: string; genreSeed?: WaveGenreSeed | null; refs?: string[]; songs?: string[]; pending?: PlayEventIn[];
      mode?: MixMode; preferences?: WavePreferences; preferencesStatus?: string | null; preparation?: WaveOut['preparation'] | null } | null = null;
    try { saved = JSON.parse(localStorage.getItem(SESSION_KEY + account) ?? 'null'); } catch { /* rebuild from the queue */ }
    if (saved?.id !== id) saved = null;
    let genreSeed = readWaveGenreSeed(saved?.genreSeed);
    if (saved && saved.genreSeed === undefined) {
      // Versions before genre blends saved only the title of a single-genre wave.
      const genre = waveGenreIds.find(genre => waveGenreTitle({ genre }) === saved?.title);
      if (genre) genreSeed = { genre };
    }
    session = { id, title: typeof saved?.title === 'string' ? saved.title : 'Моя волна', genreSeed, context: st.context,
      mode: saved?.mode,
      preferences: saved?.preferences ?? { ...DEFAULT_WAVE_PREFERENCES },
      preferencesStatus: saved?.preferencesStatus ?? null, preparation: saved?.preparation ?? null, error: null,
      refs: new Set([...(Array.isArray(saved?.refs) ? saved.refs.filter((r) => typeof r === 'string') : []), ...st.queue.map((t) => t.ref)]),
      songs: new Set(Array.isArray(saved?.songs) ? saved.songs.filter((r) => typeof r === 'string') : []),
      pending: Array.isArray(saved?.pending) ? saved.pending.filter((e) => e && typeof e.event_id === 'string') : [],
      inFlight: [], busy: false, again: false };
  }
  emit();
}

window.addEventListener('pagehide', persistWave);

function subscribe(fn: () => void) {
  subscribers.add(fn);
  return () => {
    subscribers.delete(fn);
  };
}

/** The playing wave's title (null — none) and the seed being started. */
export function useWave() {
  return useSyncExternalStore(subscribe, () => snapshot);
}

export const seedKey = (seed?: WaveSeedIn | null) => seed?.genre
  ? `genre:${seed.genre}${seed.second_genre ? `:${seed.second_genre}:${seed.first_percent}` : ''}` :
  (seed?.by_artist ? 'artist:' : '') + (seed?.ref ?? seed?.nd_song_id ?? seed?.artist_ref ?? seed?.nd_artist_id ?? '');

type SeedTrack = { ref?: string | null; nd_song_id?: string | null; artist_ref?: string | null };
export function trackSeed(t: SeedTrack): WaveSeedIn | null {
  const ref = t.ref?.trim();
  if (ref && /^(dz|nd):.+/.test(ref)) return { ref };
  const id = t.nd_song_id?.trim();
  if (id) return { nd_song_id: id };
  return ref && /^file:[^:]+:.+/.test(ref) ? { ref } : null;
}
export function artistSeed(t: SeedTrack): WaveSeedIn | null {
  const ref = t.artist_ref?.trim();
  if (ref && /^dz:.+/.test(ref)) return { artist_ref: ref };
  const track = trackSeed(t);
  return track && !track.ref?.startsWith('file:') ? { ...track, by_artist: true } : null;
}

const listenTrack = (t: WaveTrackOut): ListenTrack => ({
  ref: t.ref,
  nd_song_id: t.nd_song_id,
  explanation: t.explanation,
  title: t.title,
  artist: t.artists?.length ? t.artists.join(', ') : t.artist,
  cover_url: t.cover_url,
  cover_small_url: t.cover_small_url,
  album_ref: t.album_ref,
  artist_ref: t.artist_ref,
  artists: (t.artists?.length ? t.artists : [t.artist]).map((name) =>
    ({ name, ...(t.artists?.length && name === t.artist && t.artist_ref ? { ref: t.artist_ref } : {}) })),
  album: t.album_title ?? undefined, isrc: t.isrc ?? undefined,
  year: t.release_date ? Number(t.release_date.slice(0, 4)) || undefined : undefined,
  duration_s: t.duration_s,
});

function remember(s: Session, w: WaveOut) {
  s.mode = w.mode;
  s.preferences = w.preferences ?? { ...DEFAULT_WAVE_PREFERENCES };
  s.preferencesStatus = w.preferences_status;
  s.preparation = w.preparation;
  s.error = null;
  for (const t of w.tracks) {
    s.refs.add(t.ref);
    if (t.nd_song_id) s.songs.add(t.nd_song_id);
  }
}

/** The only transition from an offer to a playing queue, shared by ordinary starts and accepted drafts. */
function launch(w: WaveOut, seed?: WaveSeedIn | null) {
  pendingStart = null;
  startStatus = w.preferences_status;
  startPreparation = w.preparation;
  if (canPlayWave()) {
    session = null;
    playWave(w);
    nativeWaveId = w.session_id;
    return;
  }
  const s: Session = { id: w.session_id, title: w.title, genreSeed: readWaveGenreSeed(w.seed ?? seed),
    context: `wave:${w.session_id}`, refs: new Set(), songs: new Set(), pending: [], inFlight: [], busy: false, again: false,
    preferences: w.preferences, preferencesStatus: w.preferences_status, preparation: w.preparation, error: null };
  remember(s, w);
  listenAll(w.tracks.map(listenTrack), { shuffle: false, context: s.context });
  session = s;
  startPreferences = { ...DEFAULT_WAVE_PREFERENCES };
}

export function discardWavePreview() {
  if (!preview) return;
  preview.controller.abort();
  clearTimeout(preview.poll);
  preview = null;
  emit(false);
}

window.addEventListener(NATIVE_QUEUE_EVENT, () => { nativeWaveId = null; });
window.addEventListener(NATIVE_PLAYING_EVENT, discardWavePreview);
window.addEventListener('pagehide', discardWavePreview);

/** Guard async responses as well as the open sheet: an intervening queue edit wins over an old choice. */
export function checkWavePreview() {
  if (!preview) return;
  const { before, native } = preview;
  const now = getListenState();
  if (native !== canPlayWave() || !canWave() || now.track !== before.track || now.context !== before.context ||
      now.index !== before.index || (now.queue !== before.queue && (now.queue.length !== before.queue.length ||
        now.queue.some((t, i) => t.ref !== before.queue[i].ref || t.addedByHand !== before.queue[i].addedByHand)))) {
    discardWavePreview();
  }
}

async function loadPreview(p: Preview, path: string, json: unknown) {
  try {
    const w = await request<WaveOut>('POST', path, { json, signal: p.controller.signal });
    if (preview !== p) return;
    checkWavePreview();
    if (!preview) return;
    preview = { ...p, wave: w };
    if (!w.tracks.length && w.pending) {
      const current = preview;
      current.poll = window.setTimeout(() => {
        checkWavePreview();
        if (preview === current) void loadPreview(current, `/api/wave/${encodeURIComponent(w.session_id)}/preview`, {});
      }, RETRY_MS);
    }
  } catch (e) {
    if (preview !== p) return;
    preview = { ...p, error: errorMessage(e) };
  }
  emit(false);
}

export async function previewWave(seed: WaveSeedIn | null = null, origin: WaveOrigin = 'player') {
  if (!canWave() || sessionAccount === null || starting !== null || session?.requestedPreferences || preview?.accepting) return;
  const previous = preview?.wave?.tracks ?? [];
  const seen = [...previous.map(t => t.ref), ...(preview?.seen ?? [])].slice(0, 40);
  discardWavePreview();
  const before = getListenState();
  const native = canPlayWave();
  const id = native ? nativeWaveId : before.track && before.context.startsWith('wave:') ? before.context.slice(5) : null;
  const p: Preview = { before, native, seen, seed, origin, controller: new AbortController(), wave: null, accepting: false, error: null };
  preview = p;
  emit(false);
  const avoid = new Set(seen);
  for (let i = Math.max(0, before.index); i < before.queue.length && avoid.size < 50; i++) {
    const track = before.queue[i];
    avoid.add(track.ref);
    if (track.nd_song_id && avoid.size < 50) avoid.add(`nd:${track.nd_song_id}`);
  }
  await loadPreview(p, '/api/wave/preview', {
    ...(id ? { session_id: id } : { seed, preferences: startPreferences }),
    avoid: [...avoid], origin, client: EMBEDDED ? 'pwa-app' : 'pwa',
  });
}

export async function acceptWavePreview() {
  checkWavePreview();
  const w = preview?.wave;
  if (!preview || !w?.tracks.length || preview.accepting || preview.error) return;
  const p = preview = { ...preview, accepting: true };
  emit(false);
  try {
    const accepted = await request<WaveOut>('POST', `/api/wave/${encodeURIComponent(w.session_id)}/accept`,
      { json: {}, signal: p.controller.signal });
    checkWavePreview();
    if (preview !== p) return;
    if (accepted.session_id !== w.session_id || accepted.tracks.length !== w.tracks.length ||
        accepted.tracks.some((t, i) => t.ref !== w.tracks[i].ref)) {
      throw new Error('Подборка изменилась. Подберите другой вариант.');
    }
    launch(accepted);
    preview = null;
    emit();
  } catch (e) {
    if (preview !== p) return;
    preview = { ...p, accepting: false, error: errorMessage(e) };
    emit(false);
  }
}

/** Starts the user's own wave, or one from a genre, track or artist. `origin` — where it was started
 * (INSIGHTS.md 6.3: analytics only, the Hub keeps it with the session). */
export async function startWave(seed: WaveSeedIn | null | undefined, origin: WaveOrigin, mode?: MixMode): Promise<boolean> {
  if (starting !== null || preview?.accepting) return false;
  discardWavePreview();
  const epoch = ++generation;
  const account = sessionAccount;
  const before = getListenState();
  starting = seedKey(seed);
  startStatus = null;
  startPreparation = null;
  emit();
  try {
    const pending = pendingStart;
    let revision = policyRevision;
    let w = pending && pending.mode === mode && pending.seed === seedKey(seed) && pending.track === before.track && pending.context === before.context
      ? await api.waveNext(pending.id, { played: [], queued: [], preferences: startPreferences })
      : await api.waveStart({ seed: seed ?? null, mode, origin, client: EMBEDDED ? 'pwa-app' : 'pwa', preferences: startPreferences });
    while (revision !== policyRevision && generation === epoch) {
      revision = policyRevision;
      w = await api.waveNext(w.session_id, { played: [], queued: [], preferences: startPreferences });
    }
    if (generation !== epoch || sessionAccount !== account || getListenState().track !== before.track || getListenState().context !== before.context) return false;
    if (mode === 'exact' && w.mode !== 'exact') {
      pendingStart = null;
      throw new Error('Хаб не подтвердил режим «Точно в мой вкус». Текущая очередь не изменена.');
    }
    startPreparation = w.preparation;
    startStatus = w.preferences_status;
    if (!w.tracks.length) {
      pendingStart = w.pending ? { id: w.session_id, seed: seedKey(seed), mode, track: before.track, context: before.context } : null;
      startStatus = w.pending ? 'Полные записи ещё готовятся. Попробуйте запустить волну позже.' : 'Нет доступных полных записей для этой волны.';
      toastError(startStatus);
      return false;
    }
    launch(w, seed);
    return true;
  } catch (e) {
    if (generation === epoch && sessionAccount === account) {
      if (e instanceof ApiError && e.status === 404) pendingStart = null;
      startStatus = mode === 'exact' && e instanceof ApiError && e.status === 422
        ? 'Хаб не принял режим «Точно в мой вкус». Проверьте версию Хаба.' : errorMessage(e);
      toastError(startStatus);
    }
    return false;
  } finally {
    if (generation === epoch) {
      starting = null;
      emit();
    }
  }
}

/** The events since the last call and the refs still ahead go to the Hub; its picks replace them. */
async function ask() {
  const s = session;
  if (!s || getListenState().context !== s.context) return;
  if (s.busy) {
    s.again = true;
    return;
  }
  s.busy = true;
  const played = s.pending.splice(0);
  s.inFlight = played;
  const preferences = s.requestedPreferences;
  persistWave();
  const st = getListenState();
  const queued = st.queue.slice(st.index + 1).filter((t) => !t.addedByHand).map((t) => t.ref);
  try {
    const revision = policyRevision;
    const w = await api.waveNext(s.id, { played, queued, preferences });
    // A block arrived while audio was being prepared. The queued follow-up ask will use the new policy.
    if (session !== s || getListenState().context !== s.context || revision !== policyRevision) return;
    remember(s, w);
    if (s.requestedPreferences === preferences) s.requestedPreferences = undefined;
    // Empty means there is no verified reserve, not permission to keep stale choices.
    if (getListenState().track !== st.track) s.again = true;
    else replaceUpcoming(w.tracks.map(listenTrack));
    if (w.pending) setTimeout(() => { if (session === s) void ask(); }, RETRY_MS);
  } catch (e) {
    if (session !== s || getListenState().context !== s.context) return;
    s.error = errorMessage(e);
    if (s.requestedPreferences === preferences) s.requestedPreferences = undefined;
    if (e instanceof ApiError && e.status === 404) {
      toastError('Сессия волны завершена. Запустите новую волну.');
      end(); // the session is over (a day without it): the queue plays out
    } else s.pending.unshift(...played); // offline: with the next call
  } finally {
    s.inFlight = [];
    persistWave();
    s.busy = false;
    if (session === s) emit();
    if (s.again && session === s) {
      s.again = false;
      void ask();
    }
  }
}

function end() {
  discardWavePreview();
  session = null;
  emit();
}

onPlayEvent((e) => {
  if (e.kind === 'progress' || e.kind === 'interrupted') return;
  if ((e.target_type && e.target_type !== 'track') || e.reverts_event_id) return;
  const s = session;
  if (!s) return;
  if (getListenState().context !== s.context) return end(); // another list plays now
  if (!(e.ref && s.refs.has(e.ref)) && !(e.nd_song_id && s.songs.has(e.nd_song_id))) return;
  s.pending.push(e);
  persistWave();
  if (e.kind === 'start' || e.kind === 'like' || e.kind === 'dislike' || e.kind === 'error') void ask();
});
