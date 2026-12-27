/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * When the page's feed to the video worker's decoder asks for a key frame.
 * Every key frame the encoder codes at a constrained rate is a picture the
 * viewer sees blur, so the feed asks for one only where the decoder has
 * nothing to start from: a configure brought on by a key frame is started by
 * that key frame, and one brought on by a delta frame is not. In avcC framing
 * a delta frame cannot configure at all, since the decoder's description
 * comes from a key frame's parameter sets, so it is dropped behind the
 * request. The first frame handed on starts the stream, which ends the key
 * frame requests the page makes while it waits for a first frame.
 *
 * `feedWorkerDecoder` is taken from the WebSockets core as the browser runs
 * it and driven over stand-ins for the worker and the page state it reads;
 * each case counts the configures and chunks it posts, the key frame
 * requests it sends, and the times it starts the stream.
 *
 * The worker's decoder, fed so, tells the page every second how many frames
 * it presented, as it does for the socket worker's feed: the page's no-output
 * watchdog reads that, and without it trips on a decoder that is presenting.
 * Of a decoder that fails past frames it was not given, as H.264's does on
 * WebKit's Linux ports, the page is told that a key frame is all it takes, and
 * so of no other. A decoder the fallback ladder rebuilds asks for its key frame
 * even where the stream stands refused, which the requests of a decoder waiting
 * on one do not.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { CORE, declaration, readSource, workerSource } from './core_source.ts';
import { h264Frame } from './h264_frames.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [worker-decoder-feed] ${label}  ${JSON.stringify(detail)}`);
}

/** What the feed posted to the worker and sent the server, in order. */
interface Feed {
  /** `config` for a decoder configure, `key`/`delta` for a chunk, `request` for `REQUEST_KEYFRAME`. */
  log: string[];
  /**
   * Feeds one frame.
   * @param isKey Whether it is a key frame.
   * @param w Its coded width.
   * @param h Its coded height.
   * @returns What the feed answered: true where the worker took it.
   */
  frame: (isKey: boolean, w?: number, h?: number) => boolean;
  /** @returns The log's entries since the last call. */
  take: () => string[];
  /** @returns How many times the feed started the stream. */
  starts: () => number;
}

const CODEC = 'avc1.42e01f';

/**
 * The feed over a fresh page state: a worker that is up and has configured
 * nothing yet.
 * @param framing The H.264 framing the engine takes.
 * @returns The feed.
 */
function feed(framing: 'annexb' | 'avcc'): Feed {
  const log: string[] = [];
  let taken = 0;
  let starts = 0;
  const context: Record<string, unknown> = vm.createContext({
    workerDecodeFailed: false,
    workerDecoderCodec: null,
    workerDecoderW: 0,
    workerDecoderH: 0,
    preferSoftwareDecode: false,
    videoWorker: {
      postMessage: (message: { type: string; key?: boolean }): void => {
        log.push(message.type === 'decoderConfig' ? 'config' : message.key ? 'key' : 'delta');
      },
    },
    ensureVideoWorker: (): boolean => true,
    activateWorkerSinkDisplay: (): boolean => true,
    h264Framing: (): string => framing,
    logWorkerDecoderConfig: (): void => undefined,
    avcDescription: (): Uint8Array => new Uint8Array([1]),
    annexbToAvcc: (bytes: Uint8Array): Uint8Array => bytes.slice(),
    chunkStamp: (): number => 0,
    requestKeyframe: (): void => { log.push('request'); },
    streamStarted: false,
    startStream: (): void => { starts++; context.streamStarted = true; },
  });
  const compiled: unknown = vm.runInContext(
    `${declaration(readSource(CORE), 'feedWorkerDecoder')}\nfeedWorkerDecoder`, context,
    { filename: 'selkies-ws-core.js' });
  if (typeof compiled !== 'function') throw new Error('feedWorkerDecoder is not a function in the core');
  let id = 0;
  return {
    log,
    frame: (isKey: boolean, w = 1280, h = 720): boolean => {
      id++;
      const handled: unknown = Reflect.apply(compiled, undefined,
        [isKey, new Uint8Array([0, 0, 0, 1, isKey ? 0x65 : 0x41]).buffer, w, h, CODEC, id, isKey ? id : id - 1, NaN]);
      return handled === true;
    },
    take: (): string[] => { const out = log.slice(taken); taken = log.length; return out; },
    starts: (): number => starts,
  };
}

const same = (a: string[], b: string[]): boolean => JSON.stringify(a) === JSON.stringify(b);

for (const framing of ['annexb', 'avcc'] as const) {
  const f = feed(framing);
  let out = f.frame(true);
  let got = f.take();
  check(`${framing}: a key frame configures the decoder and is decoded, with no key frame request`,
        out && same(got, ['config', 'key']), got);
  f.frame(false);
  got = f.take();
  check(`${framing}: the delta frames after it are decoded without a request`, same(got, ['delta']), got);
  out = f.frame(true, 1920, 1080);
  got = f.take();
  check(`${framing}: a key frame at a new size reconfigures, again with no request`,
        out && same(got, ['config', 'key']), got);
  check(`${framing}: the first frame handed on starts the stream, once`, f.starts() === 1, f.starts());
}

{
  const f = feed('annexb');
  const out = f.frame(false);
  const got = f.take();
  check('annexb: a delta frame that configures the decoder asks for a key frame',
        out && same(got, ['config', 'request', 'delta']), got);
  f.frame(true);
  const after = f.take();
  check('and the key frame it asked for is decoded as it comes, with no further request',
        same(after, ['key']), after);
}

{
  const f = feed('avcc');
  const out = f.frame(false);
  const got = f.take();
  check('avcc: a delta frame before any key frame is dropped behind a key frame request',
        out && same(got, ['request']), got);
  check('and starts no stream, since nothing was handed on', f.starts() === 0, f.starts());
  f.frame(true);
  f.frame(false, 1920, 1080);
  const resized = f.take();
  check('avcc: a delta frame at a new size is dropped behind a request too, leaving the decoder as it is',
        same(resized, ['config', 'key', 'request']), resized);
}

/** The video worker over a stand-in for the engine's decoder. */
interface Worker {
  /** What it told the page, in order. */
  posted: Record<string, unknown>[];
  /** The ids of the frames its decoders were given, in order. */
  given: number[];
  /** Hands it a frame as the page does, for a decoder of a 720p stream built with the first. */
  frame: (id: number, reference: number) => void;
  /** Hands it a frame of a 720p stream as the socket's thread does, its `frame_num` being `number`. */
  wire: (id: number, reference: number, number: number) => void;
  /** Closes a second of its stream. */
  second: () => void;
}

const CHROME = { userAgent: 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0 Safari/537.36', platform: 'Linux x86_64' };
const WEBKIT = { userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15', platform: 'Linux x86_64' };
const H264 = 1;
const H265 = 5;

/**
 * The worker as the browser runs it.
 * @param navigator The engine it runs in.
 * @param codec The wire id of its stream's codec.
 * @param fails Whether the decoder fails at the frame `id`.
 * @returns The worker.
 */
function videoWorker(navigator: { userAgent: string; platform: string }, codec = H264, fails: (id: number) => boolean = () => false): Worker {
  const posted: Record<string, unknown>[] = [];
  const given: number[] = [];
  const ticks: Array<() => void> = [];
  const scope: Record<string, unknown> = {
    ArrayBuffer,
    Uint8Array,
    VideoDecoder: class {
      static isConfigSupported(): Promise<{ supported: boolean }> { return Promise.resolve({ supported: true }); }
      state = 'unconfigured';
      decodeQueueSize = 0;
      private readonly init: { output: (frame: object) => void; error: (e: Error) => void };
      constructor(init: { output: (frame: object) => void; error: (e: Error) => void }) { this.init = init; }
      configure(): void { this.state = 'configured'; }
      decode({ id }: { id: number }): void {
        given.push(id);
        if (fails(id)) {
          this.state = 'closed';
          this.init.error(new Error('Decode error'));
          return;
        }
        this.init.output({ format: 'I420', timestamp: id, displayWidth: 1280, displayHeight: 720, close: (): void => undefined });
      }
      reset(): void { this.state = 'unconfigured'; }
      close(): void { this.state = 'closed'; }
    },
    EncodedVideoChunk: class {
      /** The frame's last byte (`h264Frame`). */
      readonly id: number;
      constructor(init: { data: ArrayBuffer }) { this.id = new Uint8Array(init.data).at(-1)!; }
    },
    performance,
    setInterval: (fn: () => void): number => ticks.push(fn),
    clearInterval: (): void => undefined,
    setTimeout,
    clearTimeout,
    console,
    navigator,
  };
  const self: { postMessage: (m: Record<string, unknown>) => void; onmessage: ((e: { data: Record<string, unknown> }) => void) | null } = {
    postMessage: (m: Record<string, unknown>): void => { posted.push(m); },
    onmessage: null,
  };
  scope.self = self;
  vm.createContext(scope);
  new vm.Script(workerSource(readSource(CORE), 'VIDEO_WORKER_SRC'), { filename: 'video-worker.js' }).runInContext(scope);
  const port: { onmessage: ((e: { data: ArrayBuffer }) => void) | null; postMessage: () => void } = { onmessage: null, postMessage: (): void => undefined };
  let built = false;
  return {
    posted, given,
    frame: (id: number, reference: number): void => {
      if (!built) self.onmessage?.({ data: { type: 'decoderConfig', codec: CODEC, codedWidth: 1280, codedHeight: 720, software: false, description: null } });
      built = true;
      self.onmessage?.({ data: { type: 'chunk', key: id === reference, data: Uint8Array.of(id).buffer, timestamp: id, frameId: id, reference, at: NaN } });
    },
    wire: (id: number, reference: number, number: number): void => {
      if (!port.onmessage) self.onmessage?.({ data: { type: 'wireIn', port } });
      const key = id === reference;
      const head = Uint8Array.of(4, (codec << 4) | (key ? 1 : 0), 0, id, 0, 0, 1280 >> 8, 1280 & 0xff, 720 >> 8, 720 & 0xff, 0, reference);
      port.onmessage?.({ data: Uint8Array.of(...head, ...h264Frame(key, number, {}, id)).buffer });
    },
    second: (): void => { for (const tick of ticks) tick(); },
  };
}

{
  const w = videoWorker({ userAgent: '', platform: '' });
  for (let id = 1; id <= 30; id++) w.frame(id, id === 1 ? 1 : id - 1);
  w.second();
  const stats = w.posted.filter((m) => m.type === 'wireStats');
  check('a decoder the page feeds reports the frames it presented each second, with no socket worker wired to it',
        stats.length === 1 && stats[0].presents === 30, stats);
}

// A key frame and three behind it, then the frame 9 that the decoder fails at: the
// frames 5 to 8 were left out on their way, or were ticks that coded nothing.
for (const [what, engine, codec, number, cured] of [
  ['H.264 on WebKit\'s Linux ports, failing past frames left out', WEBKIT, H264, 8, true],
  ['the same decoder failing past ticks that coded nothing', WEBKIT, H264, 4, false],
  ['another codec\'s there', WEBKIT, H265, 8, false],
  ['another engine\'s', CHROME, H264, 8, false],
] as const) {
  const w = videoWorker(engine, codec, (id): boolean => id === 9);
  for (let id = 1; id <= 4; id++) w.wire(id, id === 1 ? 1 : id - 1, id - 1);
  w.wire(9, 4, number);
  const failures = w.posted.filter((m) => m.type === 'decoderError').map((m) => m.gap);
  check(`${what}: the page is told ${cured ? 'that a key frame is all it takes' : 'of a decoder that failed'}`,
        failures.length === 1 && failures[0] === cured, failures);
  w.wire(10, 9, number + 1);
  w.wire(11, 11, 0);
  w.wire(12, 11, 1);
  check('and a decoder built in its place starts from the key frame, not from what comes before it',
        same(w.given.map(String), ['1', '2', '3', '4', '9', '11', '12']), w.given);
}

{
  const sent: string[] = [];
  const context: Record<string, unknown> = vm.createContext({
    performance,
    isSharedMode: false,
    codecRefusalUnanswerable: true,
    lastKeyframeRequestTime: 0,
    WebSocket: { OPEN: 1 },
    websocket: { readyState: 1, send: (m: string): void => { sent.push(m); } },
    requests: { keyframes: 0 },
    videoWorker: null,
    clearAllVncStripeDecoders: (): void => undefined,
  });
  const core = readSource(CORE);
  vm.runInContext(`${declaration(core, 'requestKeyframe')}\n${declaration(core, 'restartDecodersForAcceleration')}`, context,
    { filename: 'selkies-ws-core.js' });
  const run = (call: string): number => { const before = sent.length; vm.runInContext(call, context); return sent.length - before; };
  check('a stream refused with no encoder to step to asks for no key frame for a decoder waiting on one',
        run('requestKeyframe()') === 0, sent);
  check('the decoder the fallback ladder rebuilt in its place asks for one at once',
        run('restartDecodersForAcceleration()') === 1, sent);
  context.codecRefusalUnanswerable = false;
  check('where nothing is refused, a waiting decoder asking right after a rebuild is held to the debounce, and a rebuild is not',
        run('requestKeyframe()') === 0 && run('restartDecodersForAcceleration()') === 1, sent);
}

console.log(`[worker-decoder-feed] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
