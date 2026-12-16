// Keep the recording local until the user confirms this specific upload.
const RATE = 16_000;
export const SECONDS = 8;

export async function capture(signal: AbortSignal, started: () => void): Promise<Blob> {
  const stream = await navigator.mediaDevices.getUserMedia({
    audio: { channelCount: 1, echoCancellation: false, noiseSuppression: false, autoGainControl: false },
  });
  let encoded: Blob;
  try {
    // A permission prompt may outlive the sheet or the signed-in session.
    signal.throwIfAborted();
    const recorder = new MediaRecorder(stream);
    encoded = await new Promise<Blob>((resolve, reject) => {
      const stop = () => { if (recorder.state !== 'inactive') recorder.stop(); };
      const chunks: Blob[] = [];
      recorder.ondataavailable = (event) => chunks.push(event.data);
      recorder.onerror = () => reject(new Error('Не удалось записать звук.'));
      recorder.start();
      started();
      const timer = window.setTimeout(stop, SECONDS * 1000);
      signal.addEventListener('abort', stop, { once: true });
      recorder.onstop = () => {
        clearTimeout(timer);
        signal.removeEventListener('abort', stop);
        resolve(new Blob(chunks));
      };
    });
  } finally {
    for (const track of stream.getTracks()) track.stop();
  }
  signal.throwIfAborted();
  const decoder = new OfflineAudioContext(1, 1, RATE);
  const audio = await decoder.decodeAudioData(await encoded.arrayBuffer());
  const samples = Math.min(audio.length, SECONDS * RATE);
  if (samples < 2 * RATE) throw new Error('Слишком короткая запись. Попробуйте ещё раз.');
  const data = new DataView(new ArrayBuffer(44 + samples * 2));
  const tag = (offset: number, value: string) => {
    for (let i = 0; i < value.length; i++) data.setUint8(offset + i, value.charCodeAt(i));
  };
  tag(0, 'RIFF');
  data.setUint32(4, 36 + samples * 2, true);
  tag(8, 'WAVEfmt ');
  data.setUint32(16, 16, true);
  data.setUint16(20, 1, true);
  data.setUint16(22, 1, true);
  data.setUint32(24, RATE, true);
  data.setUint32(28, RATE * 2, true);
  data.setUint16(32, 2, true);
  data.setUint16(34, 16, true);
  tag(36, 'data');
  data.setUint32(40, samples * 2, true);
  const mono = audio.getChannelData(0);
  for (let i = 0; i < samples; i++) data.setInt16(44 + i * 2, Math.max(-1, Math.min(1, mono[i])) * 32767, true);
  return new Blob([data.buffer], { type: 'audio/wav' });
}
