import assert from 'node:assert/strict';
import { setImmediate } from 'node:timers/promises';
import test from 'node:test';
import vm from 'node:vm';
import { fileURLToPath } from 'node:url';
import { build } from 'vite';

// Exercise the real wave coordinator against deterministic transport/audio boundaries.
// A preference update must never invoke listenAll or let a stale response replace audio.
const stubs = {
  react: 'export const useSyncExternalStore = (_, snapshot) => snapshot();',
  '../api/client': `export class ApiError extends Error { constructor(status, message) { super(message); this.status = status; } }
    harness.ApiError = ApiError;
    export const request = (method, path, opts) => harness.request(path, opts);
    export const errorMessage = e => e.message;
    export const api = { waveStart: body => harness.start(body), waveNext: (id, body) => harness.next(id, body) };`,
  './embedded': 'export const EMBEDDED = false;',
  './events': 'export const hubEvents = { on(name, listener) { harness[name] = listener; } };',
  './listen': `export const getListenState = () => harness.state;
    export const listenAll = (tracks, options) => { harness.starts++; harness.state = { track: tracks[0], queue: tracks, index: 0, context: options.context }; };
    export const replaceUpcoming = tracks => { harness.replacements++; harness.state = { ...harness.state, queue: [...harness.state.queue.slice(0, harness.state.index + 1), ...tracks] }; };`,
  './player': `export const canPlayAll = () => !!harness.native; export const canPlayWave = canPlayAll;
    export const NATIVE_PLAYING_EVENT = 'hm:native-playing', NATIVE_QUEUE_EVENT = 'hm:native-queue';
    export const playWave = w => harness.native.push(w);`,
  './plays': 'export const onPlayEvent = listener => { harness.event = listener; };',
  './ui': 'export const toastError = message => harness.errors.push(message);',
};
const built = await build({
  configFile: false, logLevel: 'silent',
  plugins: [{ name: 'wave-boundaries', enforce: 'pre',
    resolveId(id, importer) { if (importer?.endsWith('/lib/wave.ts') && id in stubs) return '\0boundary:' + id; },
    load(id) { if (id.startsWith('\0boundary:')) return stubs[id.slice('\0boundary:'.length)]; },
  }],
  build: { write: false, minify: false, lib: {
    entry: fileURLToPath(new URL('../src/lib/wave.ts', import.meta.url)), name: 'Wave', formats: ['iife'],
  } },
});
const bundle = (Array.isArray(built) ? built[0] : built).output.find(item => item.type === 'chunk').code;
const neutral = { energy: 'any', vocals: 'any', discovery: 'balanced' };
const calm = { energy: 'calm', vocals: 'instrumental', discovery: 'new' };
const track = ref => ({ ref, title: ref, artist: 'Artist', explanation: ['Stored decision'] });
const response = (id, refs, preferences = neutral) => ({
  session_id: id, title: 'Моя волна', tracks: refs.map(track), pending: false, preferences,
  preferences_status: null, preparation: { ready: refs.length, pending: 0, unavailable: 0 },
});
const deferred = () => { let resolve, reject; const promise = new Promise((yes, no) => { resolve = yes; reject = no; }); return { promise, resolve, reject }; };
function tab() {
  const saved = new Map();
  const h = { state: { track: null, queue: [], index: -1, context: 'other' }, starts: 0, replacements: 0, errors: [],
    start: async () => response('first', ['dz:1', 'dz:2']), next: async () => response('first', ['dz:3']) };
  const context = vm.createContext({ harness: h, console, setTimeout: () => 0, AbortController, clearTimeout() {},
    window: { addEventListener(name, callback) { h[name] = callback; }, setTimeout(fn) { h.poll = fn; return 1; } },
    localStorage: { getItem: key => saved.get(key) ?? null, setItem: (key, value) => saved.set(key, value), removeItem: key => saved.delete(key) },
  });
  vm.runInContext(bundle, context);
  context.Wave.restoreWave(1);
  return { wave: context.Wave, h, saved };
}

test('preview, refresh and discard do not touch the playing queue, storage or event delivery', async () => {
  const { wave, h, saved } = tab();
  await wave.startWave(null, 'home_card');
  const before = h.state;
  const stored = saved.get('hm-wave-session:1');
  const calls = [];
  h.request = async (path, { json }) => {
    calls.push([path, json]);
    return response('draft', ['dz:8', 'dz:9']);
  };
  await wave.previewWave({ genre: 'rock' });
  assert.equal(calls[0][0], '/api/wave/preview');
  assert.equal(calls[0][1].session_id, 'first');
  assert.deepEqual([...calls[0][1].avoid], ['dz:1', 'dz:2']);
  await wave.previewWave();
  assert.deepEqual([...calls[1][1].avoid], ['dz:8', 'dz:9', 'dz:1', 'dz:2']);
  wave.discardWavePreview();
  await wave.acceptWavePreview();
  assert.equal(calls.length, 2);
  assert.equal(h.state, before);
  assert.equal(saved.get('hm-wave-session:1'), stored);
  assert.equal(h.starts, 1);
  assert.equal(h.replacements, 0);
  assert.equal(wave.useWave().id, 'first');
});

test('pending preview polls its own draft, then explicit acceptance starts exactly once', async () => {
  const { wave, h } = tab();
  const seed = { genre: 'rock' };
  const accepted = deferred();
  const ready = { ...response('draft', ['dz:5', 'dz:6'], calm), seed };
  const calls = [];
  h.request = async (path, { json }) => {
    calls.push(path);
    if (path.endsWith('/accept')) return accepted.promise;
    if (path === '/api/wave/draft/preview') return ready;
    assert.deepEqual(json.seed, seed);
    assert.deepEqual(json.preferences, calm);
    return { ...response('draft', []), pending: true };
  };
  wave.setStartPreferences(calm);
  await wave.previewWave(seed);
  await wave.acceptWavePreview();
  assert.equal(calls.length, 1);
  h.poll();
  await setImmediate();
  assert.equal(h.starts, 0);
  const first = wave.acceptWavePreview();
  await wave.acceptWavePreview();
  assert.deepEqual(calls, ['/api/wave/preview', '/api/wave/draft/preview', '/api/wave/draft/accept']);
  accepted.resolve(ready);
  await first;
  assert.equal(h.starts, 1);
  assert.deepEqual(Array.from(h.state.queue, t => t.ref), ['dz:5', 'dz:6']);
  assert.equal(h.state.context, 'wave:draft');
  assert.equal(wave.useWave().preview, null);
  assert.deepEqual({ ...wave.useWave().genreSeed }, seed);
});

test('late previews, stale accepts, new blocks and failed commits cannot replace playback', async () => {
  for (const change of ['account', 'queue', 'block', 'failure', 'different order']) {
    const { wave, h } = tab();
    await wave.startWave(null, 'home_card');
    const late = deferred(), accept = deferred();
    h.request = () => late.promise;
    const old = wave.previewWave();
    h.request = async () => response('new', ['dz:7', 'dz:8']);
    await wave.previewWave();
    late.resolve(response('old', ['dz:9']));
    await old;
    assert.equal(wave.useWave().preview.wave.session_id, 'new');
    h.request = () => accept.promise;
    const pending = wave.acceptWavePreview();
    if (change === 'account') wave.restoreWave(2);
    if (change === 'queue') h.state = { ...h.state, queue: [...h.state.queue, track('dz:10')] };
    if (change === 'block') h.recommendation_blocks();
    if (change === 'failure') accept.reject(new h.ApiError(409, 'blocked'));
    else accept.resolve(response('new', change === 'different order' ? ['dz:8', 'dz:7'] : ['dz:7', 'dz:8']));
    await pending;
    assert.equal(h.starts, 1, change);
    assert.equal(h.state.track.ref, 'dz:1');
    if (change === 'failure' || change === 'different order') assert.ok(wave.useWave().preview.error);
    else assert.equal(wave.useWave().preview, null);
  }
});

test('WebView keeps the native station and hands off only the accepted wave', async () => {
  const { wave, h } = tab();
  h.native = [];
  await wave.startWave({ ref: 'dz:100' }, 'player');
  const bodies = [];
  h.request = async (_, { json }) => { bodies.push(json); return response('next', ['dz:7']); };
  await wave.previewWave();
  assert.equal(bodies[0].session_id, 'first');
  assert.equal(h.native.length, 1);
  await wave.acceptWavePreview();
  assert.deepEqual(h.native.map(w => w.session_id), ['first', 'next']);
  assert.equal(h.starts, 0);
  h['hm:native-queue']();
  await wave.previewWave();
  assert.equal(bodies.at(-1).session_id, undefined);
  h['hm:native-playing']();
  assert.equal(wave.useWave().preview, null);
});

test('preference changes replace only upcoming and persist within the active wave', async () => {
  const { wave, h, saved } = tab();
  wave.setStartPreferences(calm);
  h.start = async body => { assert.deepEqual(JSON.parse(JSON.stringify(body.preferences)), calm); return response('first', ['dz:1', 'dz:2'], calm); };
  assert.equal(await wave.startWave(null, 'home_card'), true);
  const current = h.state.track;
  h.next = async (id, body) => {
    assert.equal(id, 'first');
    assert.deepEqual(JSON.parse(JSON.stringify(body.preferences)), neutral);
    return response('first', ['dz:3']);
  };
  wave.updateWavePreferences(neutral);
  await setImmediate();
  assert.equal(h.starts, 1);
  assert.equal(h.state.track, current);
  assert.deepEqual(Array.from(h.state.queue, t => t.ref), ['dz:1', 'dz:3']);
  assert.deepEqual(JSON.parse(saved.get('hm-wave-session:1')).preferences, neutral);
  h.start = async body => { assert.deepEqual(JSON.parse(JSON.stringify(body.preferences)), neutral); return response('second', ['dz:4']); };
  assert.equal(await wave.startWave(null, 'home_card'), true);
});

test('switching to exact never continues a pending ordinary wave with the same seed', async () => {
  const { wave, h } = tab();
  const seed = { genre: 'rock' };
  h.start = async ({ mode }) => mode === 'exact'
    ? { ...response('strict', ['dz:2']), mode }
    : { ...response('ordinary', []), mode: 'normal', pending: true };
  h.next = async () => response('ordinary', ['dz:1']);
  assert.equal(await wave.startWave(seed, 'home_card'), false);
  assert.equal(await wave.startWave(seed, 'home_card', 'exact'), true);
  assert.equal(h.state.track.ref, 'dz:2');
  assert.equal(wave.useWave().mode, 'exact');
});

test('a Hub ignoring the exact mode cannot replace the playing queue with an ordinary wave', async () => {
  const { wave, h } = tab();
  await wave.startWave(null, 'home_card');
  const before = h.state;
  h.start = async () => ({ ...response('fallback', ['dz:3']), mode: 'normal' });
  assert.equal(await wave.startWave(null, 'home_card', 'exact'), false);
  assert.equal(h.state, before);
  assert.equal(wave.useWave().id, 'first');
  assert.match(h.errors[0], /Точно в мой вкус/);
});

test('late start after account switch cannot start music or paint another account', async () => {
  const { wave, h } = tab();
  const request = deferred(); h.start = () => request.promise;
  const starting = wave.startWave(null, 'home_card');
  wave.restoreWave(2);
  request.resolve(response('old-account', ['dz:1']));
  assert.equal(await starting, false);
  assert.equal(h.starts, 0);
  assert.equal(wave.useWave().title, null);
});

test('late failed next from old wave cannot end a newer wave', async () => {
  const { wave, h } = tab();
  await wave.startWave(null, 'home_card');
  const request = deferred(); h.next = () => request.promise;
  wave.updateWavePreferences(calm);
  h.start = async () => response('second', ['dz:9']);
  await wave.startWave(null, 'home_card');
  request.reject(new h.ApiError(404, 'expired'));
  await setImmediate();
  assert.equal(wave.useWave().id, 'second');
  assert.equal(h.state.track.ref, 'dz:9');
  assert.equal(h.errors.length, 0);
});

test('empty verified reserve removes stale upcoming without replacing current audio', async () => {
  const { wave, h } = tab();
  await wave.startWave(null, 'home_card');
  const current = h.state.track;
  h.next = async () => ({ ...response('first', [], calm), pending: true, preparation: { ready: 0, pending: 2, unavailable: 1 } });
  wave.updateWavePreferences(calm);
  await setImmediate();
  assert.equal(h.state.track, current);
  assert.equal(h.state.queue.length, 1);
  assert.equal(h.starts, 1);
  assert.equal(wave.useWave().preparation.pending, 2);
});

test('late next after playback advances is re-requested rather than requeueing current track', async () => {
  const { wave, h } = tab();
  await wave.startWave(null, 'home_card');
  const request = deferred(); let calls = 0;
  h.next = () => ++calls === 1 ? request.promise : Promise.resolve(response('first', ['dz:4']));
  wave.updateWavePreferences(calm);
  const current = h.state.queue[1]; h.state = { ...h.state, track: current, index: 1 };
  request.resolve(response('first', ['dz:2', 'dz:3'], calm));
  await setImmediate();
  assert.equal(h.state.track, current);
  assert.equal(calls, 2);
  assert.deepEqual(Array.from(h.state.queue, t => t.ref), ['dz:1', 'dz:2', 'dz:4']);
  assert.equal(h.replacements, 1);
});

test('a block invalidates already preparing choices without interrupting the current song', async () => {
  const { wave, h } = tab();
  await wave.startWave(null, 'home_card');
  const current = h.state.track;
  const stale = deferred(), fresh = deferred();
  let calls = 0;
  h.next = () => ++calls === 1 ? stale.promise : fresh.promise;
  wave.updateWavePreferences(calm);
  h.recommendation_blocks();
  stale.resolve(response('first', ['dz:blocked'], calm));
  await setImmediate();
  assert.equal(h.replacements, 0);
  fresh.resolve(response('first', ['dz:allowed'], calm));
  await setImmediate();
  assert.equal(h.starts, 1);
  assert.equal(h.state.track, current);
  assert.deepEqual(Array.from(h.state.queue, t => t.ref), ['dz:1', 'dz:allowed']);
});

test('retrying a pending explicit seed continues its existing server session', async () => {
  const { wave, h } = tab();
  let starts = 0;
  h.start = async () => {
    starts++;
    return { ...response('pending-seed', []), pending: true };
  };
  assert.equal(await wave.startWave({ ref: 'dz:7' }, 'player'), false);
  assert.equal(h.starts, 0);
  h.next = async (id, body) => {
    assert.equal(id, 'pending-seed');
    assert.equal(body.queued.length, 0);
    return response('pending-seed', ['dz:7']);
  };
  assert.equal(await wave.startWave({ ref: 'dz:7' }, 'player'), true);
  assert.equal(starts, 1);
  assert.equal(h.state.track.ref, 'dz:7');
});

test('changing the genre ratio starts a distinct pending wave; retry and restore keep the new ratio', async () => {
  const { wave, h, saved } = tab();
  const seed = { genre: 'classical', second_genre: 'pop', first_percent: 70 };
  const starts = [];
  h.start = async body => {
    starts.push(body.seed);
    return { ...response(`mix-${body.seed.first_percent}`, []), pending: true };
  };
  assert.equal(await wave.startWave({ ...seed, first_percent: 30 }, 'catalog_card'), false);
  assert.equal(await wave.startWave(seed, 'catalog_card'), false);
  assert.deepEqual(starts, [{ ...seed, first_percent: 30 }, seed]);
  assert.equal(h.starts, 0);
  h.next = async id => {
    assert.equal(id, 'mix-70');
    return { ...response(id, ['dz:70']), seed };
  };
  assert.equal(await wave.startWave(seed, 'catalog_card'), true);
  assert.equal(h.starts, 1);
  assert.deepEqual(JSON.parse(saved.get('hm-wave-session:1')).genreSeed, seed);
  wave.restoreWave(null);
  wave.restoreWave(1);
  assert.deepEqual({ ...wave.useWave().genreSeed }, seed);
  assert.equal(h.starts, 1);
});
