/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The audio decoder worker's hand-off to the playback worklet, driven as plain logic.
 *
 * The worker source the WebSockets core starts runs under a stand-in WebCodecs
 * decoder whose output lags each decode, so it is pinned that a sound's PCM,
 * the server's bare quiet mark behind it (arriving while that decode is still
 * in flight), and the silent frame that ends the sound reach the worklet's
 * port in that order, the last one marked quiet; and that the socket's word that
 * the server paces a path starving the audio reaches the worklet once each time
 * it changes, in order with the PCM; that a new socket's audio is decoded where
 * the server's count started over, with nothing decoded twice where it runs on;
 * and that every decoder, a stereo
 * stream's and each elementary stream's of a surround one, is configured with
 * the OpusHead of its mono or stereo stream, without which WebKit's GStreamer
 * decoder fails every packet. A decoder an error closed is started again, once in
 * five seconds at most. The page's side runs too: a worker that ends on
 * an error it did not catch is followed by another, unless it had run for less
 * than a minute since the one before it did.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { CORE, declaration, literal, readSource, workerSource } from './core_source.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [audio-decoder-worker] ${label}  ${detail}`);
}

/** What the worker posts to the worklet's port. */
interface ToWorklet {
  audioData?: ArrayBuffer;
  quiet?: boolean;
  path?: string;
}

/** A message the worker takes on its own port or on the audio port it is handed. */
interface WorkerEvent {
  data: Record<string, unknown>;
}

/** The worker's global scope, as far as the checks drive it. */
interface WorkerScope {
  postMessage(message: unknown): void;
  onmessage: ((event: WorkerEvent) => unknown) | null;
  close(): void;
}

/** A decoded frame as the stand-in decoder outputs it. */
interface StandInFrame {
  allocationSize(): number;
  copyTo(destination: Float32Array): void;
  close(): void;
}

const toWorklet: ToWorklet[] = [];
/** Ends the newest decoder with an error. */
let breakDecoder = (): void => {};
let decodersMade = 0;
/** The decoders not closed yet. */
const open = new Set<object>();
// The description of each configure, in order.
const configured: (ArrayBuffer | undefined)[] = [];
const scope: WorkerScope = { postMessage() {}, onmessage: null, close() {} };
Object.assign(globalThis, {
  self: scope,
  EncodedAudioChunk: class {
    data: ArrayBuffer;
    constructor(init: { data: ArrayBuffer }) { this.data = init.data; }
  },
  AudioDecoder: class {
    output: (frame: StandInFrame) => void;
    state = 'unconfigured';
    constructor({ output, error }: { output: (frame: StandInFrame) => void; error: (e: Error) => void }) {
      this.output = output;
      // What WebCodecs does with a packet it cannot decode: the decoder closes and says so.
      open.add(this);
      breakDecoder = (): void => { this.state = 'closed'; open.delete(this); error(new Error('injected')); };
      decodersMade++;
    }
    static isConfigSupported(): Promise<{ supported: boolean }> { return Promise.resolve({ supported: true }); }
    configure(config: { description?: ArrayBuffer }): void {
      configured.push(config.description);
      this.state = 'configured';
    }
    decode(chunk: { data: ArrayBuffer }): void {
      const bytes = new Uint8Array(chunk.data).length;
      setTimeout(() => this.output({
        allocationSize: () => 4 * 960,
        copyTo: (dst) => { dst.fill(bytes); },
        close() {},
      }), 5);
    }
    close(): void { this.state = 'closed'; open.delete(this); }
  },
});
vm.runInThisContext(workerSource(readSource(CORE), 'audioDecoderWorkerCode'), { filename: 'audio-decoder-worker.js' });

/** Hands the worker a message on its own port. */
const message = (data: Record<string, unknown>): unknown => {
  if (!scope.onmessage) throw new Error('the worker listens on no port');
  return scope.onmessage({ data });
};
await message({ type: 'init', data: { initialPipelineStatus: true, channels: 2 } });
message({ type: 'pcmPort', port: { postMessage: (m: ToWorklet) => toWorklet.push(m) } });
const audioIn: { onmessage: ((event: WorkerEvent) => void) | null } = { onmessage: null };
message({ type: 'audioIn', port: audioIn });
const send = (bytes: number[], path = 'wide'): void => {
  if (!audioIn.onmessage) throw new Error('the worker listens on no audio port');
  audioIn.onmessage({ data: { buffer: new Uint8Array(bytes).buffer, path } });
};
send([0x01, 0x00, 0xfc, 1, 2, 3]);
send([0x01, 0x80]);
send([0x01, 0x80, 0xfc, 9]);
await new Promise((resolve) => setTimeout(resolve, 50));
const seq = toWorklet.map((m) => m.audioData
  ? (m.quiet ? 'ending:' : 'audio:') + String(new Float32Array(m.audioData)[0])
  : (m.quiet ? 'mark' : 'other'));
check('the sound, the mark that waited for its decode, then the frame that ends it, marked quiet',
  JSON.stringify(seq) === JSON.stringify(['audio:4', 'mark', 'ending:2']),
  `[${seq.map((s) => `'${s}'`).join(', ')}]`);

// The path: told as it changes, not with every packet.
toWorklet.length = 0;
send([0x01, 0x00, 0xfc, 5], 'starved');
await new Promise((resolve) => setTimeout(resolve, 20));
send([0x01, 0x00, 0xfc, 5, 6], 'starved');
await new Promise((resolve) => setTimeout(resolve, 20));
send([0x01, 0x00, 0xfc, 5, 6, 7], 'wide');
await new Promise((resolve) => setTimeout(resolve, 50));
const told = toWorklet.map((m) => (m.path !== undefined ? `path:${m.path}` : m.audioData ? 'audio' : 'other'));
check('the path reaches the worklet once as it changes, in order with the PCM',
  JSON.stringify(told) === JSON.stringify(['path:starved', 'audio', 'audio', 'path:wide', 'audio']),
  `[${told.map((s) => `'${s}'`).join(', ')}]`);

// A server started again counts from zero, and a page can miss the packet without
// redundancy its capture opens with. A capture that ran on through the cut counts on.
/** A packet whose one redundant frame is the 10 ms before `pts`. */
const red = (pts: number): number[] => {
  const field = (480 << 10) | 2;
  return [0x01, 1, pts >>> 24, (pts >>> 16) & 255, (pts >>> 8) & 255, pts & 255, 0, field >> 16, (field >> 8) & 255, field & 255, 0, 0xfc, 1, 0xfc, 1, 2];
};
/** The PCM the worker puts out for packets at `ptss` on a new socket. */
async function decodedOn(ptss: number[]): Promise<number> {
  message({ type: 'audioIn', port: audioIn });
  toWorklet.length = 0;
  ptss.forEach((pts) => { send(red(pts)); });
  await new Promise((resolve) => setTimeout(resolve, 30));
  return toWorklet.filter((m) => m.audioData).length;
}
const HOUR = 48000 * 3600;
await decodedOn([HOUR, HOUR + 480]);
const onward = await decodedOn([HOUR + 960, HOUR + 1440]);
const recovered = await decodedOn([HOUR + 2400]);
const restarted = await decodedOn([48000, 48480, 48960]);
check('a new socket of the same capture decodes what is new, a lost frame off the redundancy with it',
  onward === 2 && recovered === 2, `${onward} and ${recovered}`);
check('a new socket of a restarted server decodes from its first packet', restarted === 3, String(restarted));

// Raw PCM reaches the worklet as the samples sent, its pause marked as Opus's
// is, and a message that is not whole frames is dropped.
toWorklet.length = 0;
const pcm = (flags: number, samples: number[]): number[] => [0x01, flags, ...new Uint8Array(new Float32Array(samples).buffer)];
send(pcm(0x40, [0.1, -0.2, 0.3, 1.5]));
send([0x01, 0x80]);
send(pcm(0xc0, [0, 0]));
send(pcm(0x40, [0.5]));
send([0x01, 0x40]);
const raw = toWorklet.map((m) => (m.audioData ? Array.from(new Float32Array(m.audioData), (x) => x.toFixed(1)).join(' ') : 'mark') + (m.audioData && m.quiet ? ' ending' : ''));
check('raw PCM goes to the worklet undecoded, in whole frames, with its marks',
  JSON.stringify(raw) === JSON.stringify(['0.1 -0.2 0.3 1.5', 'mark', '0.0 0.0 ending']), JSON.stringify(raw));

/** A description read as an OpusHead: its channels where it is a family-0 head at 48 kHz with no pre-skip, else what it is. */
const head = (description: ArrayBuffer | undefined): string => {
  if (!description) return 'none';
  const u8 = new Uint8Array(description);
  const dv = new DataView(description);
  const ok = u8.length === 19 && String.fromCharCode(...u8.subarray(0, 8)) === 'OpusHead' && u8[8] === 1
    && dv.getUint16(10, true) === 0 && dv.getUint32(12, true) === 48000 && dv.getInt16(16, true) === 0 && u8[18] === 0;
  return ok ? `head:${u8[9]}` : `other:${u8.length}`;
};
check('the stereo decoder is configured with the OpusHead of a stereo stream',
  configured.length === 1 && head(configured[0]) === 'head:2', configured.map(head).join(','));
configured.length = 0;
const surround = new Uint8Array(27);
surround.set([0x4f, 0x70, 0x75, 0x73, 0x48, 0x65, 0x61, 0x64, 1, 6]);
surround[18] = 1; surround[19] = 4; surround[20] = 2;
surround.set([0, 4, 1, 2, 3, 5], 21);
await message({ type: 'init', data: { initialPipelineStatus: true, channels: 6, description: surround.buffer } });
check('each elementary stream of 5.1 is configured with the OpusHead of its stereo or mono stream',
  configured.map(head).join(',') === 'head:2,head:2,head:1,head:1', configured.map(head).join(','));

// A decoder that closes on an error, with audio still coming from the socket.
{
  await message({ type: 'init', data: { initialPipelineStatus: true, channels: 2 } });
  const now = performance.now.bind(performance);
  let later = 0;
  performance.now = () => now() + later;
  toWorklet.length = 0;
  /** The decoders made and the packets that sound once the decoder fails and `count` more packets come. */
  const packetsAfterError = async (count: number): Promise<[number, number]> => {
    const made = decodersMade;
    toWorklet.length = 0;
    console.error = (): void => {};
    breakDecoder();
    for (let i = 0; i < count; i++) {
      send([0x01, 0x00, 0xfc, 5]);
      await new Promise((resolve) => setTimeout(resolve, 10));
    }
    return [decodersMade - made, toWorklet.filter((m) => m.audioData).length];
  };
  later += 5000;
  const [made, heard] = await packetsAfterError(4);
  check('a decoder closed by an error is started again by the next packet, and the ones behind it sound', made === 1 && heard === 3, `${made} ${heard}`);
  const [again, none] = await packetsAfterError(4);
  check('one that fails again at once is not', again === 0 && none === 0, `${again} ${none}`);
  later += 5000;
  const made2 = decodersMade;
  send([0x01, 0x00, 0xfc, 5]);
  await new Promise((resolve) => setTimeout(resolve, 10));
  check('until five seconds after its start', decodersMade - made2 === 1, String(decodersMade - made2));
}

// A surround decoder one of whose streams' own failed lets go of the others.
await message({ type: 'init', data: { initialPipelineStatus: true, channels: 6, description: surround.buffer } });
breakDecoder();
await message({ type: 'reinitialize' });
check('a surround decoder started again leaves none of the last one open', open.size === 4, String(open.size));

/** What the page starts for the decoder's worker, as far as the checks drive it. */
class PageWorker {
  static made: PageWorker[] = [];
  ended = false;
  onerror: ((e: { message: string }) => void) | null = null;
  constructor() { PageWorker.made.push(this); }
  postMessage(): void {}
  terminate(): void { this.ended = true; }
}
const lines: string[] = [];
let clock = 0;
const core = readSource(CORE);
const page: unknown = vm.runInThisContext(`(function (Worker, performance, console, lines) {
  let audioDecoderWorker = null, audioDecoderStartedAt = 0, audioDecoderFailures = 0, decoderSaysPath = 'starved', isAudioPipelineActive = true;
  const audioDecoderWorkerCode = '', audioWorkletProcessorPort = { postMessage: (m) => lines.push('path:' + m.path) };
  const workersBlocked = () => false, playbackChannels = 2, opusWasmUrl = () => '';
  const wireDecoderToWorklet = () => lines.push('worklet'), wireSocketToDecoder = () => lines.push('socket');
  const AUDIO_DECODER_PROVEN_MS = ${literal(core, 'AUDIO_DECODER_PROVEN_MS')}, audioDecodable = ${literal(core, 'audioDecodable')};
  ${declaration(core, 'startAudioDecoder')}
  startAudioDecoder();
})`);
if (typeof page !== 'function') throw new Error('startAudioDecoder is not a script');
Reflect.apply(page, undefined, [PageWorker, { now: () => clock }, { log() {}, warn() {}, error() {} }, lines]);
/** The newest worker throws after it ran for `seconds`; the workers made since. */
const failAfter = (seconds: number): number => {
  clock += seconds * 1000;
  const { length } = PageWorker.made;
  PageWorker.made.at(-1)?.onerror?.({ message: 'injected' });
  return PageWorker.made.length - length;
};
lines.length = 0;
const first = failAfter(5);
check('another worker takes the place of one that threw, on both its lines, its path the wide one it starts with',
  first === 1 && lines.join() === 'path:wide,worklet,socket' && PageWorker.made[0].ended, `${first} [${lines.join()}]`);
const proven = [failAfter(61), failAfter(61)];
check('and of one that ran for a minute since', proven.join() === '1,1', proven.join());
const again = failAfter(59);
check('and of none that threw sooner', again === 0 && PageWorker.made.every((w) => w.ended), String(again));
console.log(`[audio-decoder-worker] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
