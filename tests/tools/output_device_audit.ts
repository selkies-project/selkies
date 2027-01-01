/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The device the WebSockets core plays on, where the AudioContext chooses it.
 *
 * `applyOutputDevice` runs as the core declares it over a stand-in context:
 * a picked device becomes the context's sink, picking the default one again
 * puts the sink back, and a context already on the default is left alone.
 * `initializeAudio` then builds playback twice, as a reconnect past the
 * server's hold does, where the last context's timer never comes due: the next
 * context stands without waiting for it, its processor told to end first, and
 * that context closing late leaves the new one its device, volume and audio
 * session.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { join } from 'node:path';

import { CORE, WEB, declaration, literal, readSource } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [output-device] ${label}  ${JSON.stringify(detail)}`);
}

/** The sinks a context was given, the last one its sink now. */
const sinks: string[] = [];

class FakeAudioContext {
  state = 'running';
  sinkId = '';
  setSinkId(id: string): Promise<void> {
    sinks.push(id);
    this.sinkId = id;
    return Promise.resolve();
  }
}

const load: unknown = vm.runInThisContext(`(function (AudioContext, audioContext, console) {
  let preferredOutputDeviceId = null, outputRoute = null, outputDeviceAttempt = 0;
  const audioGainNode = {};
  const errorName = String;
  async ${declaration(readSource(CORE), 'applyOutputDevice')}
  return (id) => { preferredOutputDeviceId = id; return applyOutputDevice(); };
})`);
if (typeof load !== 'function') throw new Error('applyOutputDevice is not a script');
const quiet = { log: (): void => {}, warn: (): void => {}, error: (): void => {} };
const pick: unknown = Reflect.apply(load, undefined, [FakeAudioContext, new FakeAudioContext(), quiet]);
if (typeof pick !== 'function') throw new Error('applyOutputDevice did not load');

for (const [label, id, expected] of [
  ['no pick leaves the context on the default device', null, []],
  ['a picked device becomes the sink', 'headset', ['headset']],
  ['the default picked again puts the sink back', 'default', ['headset', '']],
  ['the default picked once more changes nothing', 'default', ['headset', '']],
] as const) {
  await Reflect.apply(pick, undefined, [id]);
  check(label, JSON.stringify(sinks) === JSON.stringify(expected), sinks);
}

// A device choice can change while the browser is still applying the last one.
class SlowContext extends FakeAudioContext {
  finish: (() => void) | null = null;
  override setSinkId(id: string): Promise<void> {
    if (id === 'headset') return new Promise((resolve) => { this.finish = () => { this.sinkId = id; resolve(); }; });
    this.sinkId = id;
    return Promise.resolve();
  }
}
const slow = new SlowContext();
const slowPick: unknown = Reflect.apply(load, undefined, [SlowContext, slow, quiet]);
if (typeof slowPick !== 'function') throw new Error('slow applyOutputDevice did not load');
const pending: unknown = Reflect.apply(slowPick, undefined, ['headset']);
await Reflect.apply(slowPick, undefined, ['default']);
slow.finish?.();
await pending;
check('a late device switch honors the newer default selection', slow.sinkId === '', slow.sinkId);

const other = new SlowContext();
const otherPick: unknown = Reflect.apply(load, undefined, [SlowContext, other, quiet]);
if (typeof otherPick !== 'function') throw new Error('slow applyOutputDevice did not load');
const old: unknown = Reflect.apply(otherPick, undefined, ['headset']);
await Reflect.apply(otherPick, undefined, ['speakers']);
other.finish?.();
await old;
check('a late device switch honors a newer device selection', other.sinkId === 'speakers', other.sinkId);

// A fallback media element can also finish its sink switch out of order.
class FallbackElement {
  sinkId = '';
  srcObject: unknown = null;
  finish: (() => void) | null = null;
  fail: (() => void) | null = null;
  setSinkId(id: string): Promise<void> {
    if (id === 'headset') return new Promise((resolve, reject) => { this.finish = () => { this.sinkId = id; resolve(); }; this.fail = () => { reject(new Error('switch failed')); }; });
    this.sinkId = id;
    return Promise.resolve();
  }
  play(): Promise<void> { return Promise.resolve(); }
  pause(): void {}
}
class FallbackContext {
  destination = {};
  createMediaStreamDestination(): object { return { stream: {}, channelCount: 2 }; }
}
const elements: FallbackElement[] = [];
class NewAudio extends FallbackElement { constructor() { super(); elements.push(this); } }
Object.assign(globalThis, { HTMLMediaElement: FallbackElement, Audio: NewAudio });
const fallbackLoad: unknown = vm.runInThisContext(`(function (AudioContext, audioContext, console) {
  let preferredOutputDeviceId = null, outputRoute = null, outputDeviceAttempt = 0;
  const audioGainNode = { disconnect() {}, connect() {} }, getAudioChannelCount = () => 2, errorName = String;
  ${declaration(readSource(CORE), 'releaseOutputRoute')}
  async ${declaration(readSource(CORE), 'applyOutputDevice')}
  return (id) => { preferredOutputDeviceId = id; return applyOutputDevice(); };
})`);
if (typeof fallbackLoad !== 'function') throw new Error('fallback did not load');
const fallbackPick: unknown = Reflect.apply(fallbackLoad, undefined, [FallbackContext, new FallbackContext(), quiet]);
if (typeof fallbackPick !== 'function') throw new Error('fallback pick did not load');
const fallbackOld: unknown = Reflect.apply(fallbackPick, undefined, ['headset']);
await Reflect.apply(fallbackPick, undefined, ['speakers']);
elements[0].finish?.();
await fallbackOld;
check('a late media element switch honors a newer device selection', elements[0].sinkId === 'speakers', elements[0].sinkId);

const fallbackDefault: unknown = Reflect.apply(fallbackPick, undefined, ['headset']);
await Reflect.apply(fallbackPick, undefined, ['default']);
elements[0].finish?.();
await fallbackDefault;
check('a late media element switch leaves the default route in place', elements[0].srcObject === null);

const fallbackFailure: unknown = Reflect.apply(fallbackPick, undefined, ['headset']);
await Reflect.apply(fallbackPick, undefined, ['speakers']);
elements[1].fail?.();
await fallbackFailure;
check('an old media element failure leaves the newer route playing', elements[1].srcObject !== null && elements[1].sinkId === 'speakers', elements[1].sinkId);

// Returning to the same device does not make an earlier failed attempt current.
const firstA: unknown = Reflect.apply(fallbackPick, undefined, ['headset']);
const failFirstA = elements[1].fail;
await Reflect.apply(fallbackPick, undefined, ['speakers']);
const lastA: unknown = Reflect.apply(fallbackPick, undefined, ['headset']);
elements[1].finish?.();
await lastA;
failFirstA?.();
await firstA;
check('an obsolete A failure cannot tear down a successful A after A-B-A', elements[1].srcObject !== null && elements[1].sinkId === 'headset');

// WebRTC routes its bundled audio through the video element.
const wrLoad: unknown = vm.runInThisContext(`(function (videoElement, HTMLMediaElement, console) {
  let preferredOutputDeviceId = null, outputDeviceAttempt = 0;
  const errorName = String, messageOf = String;
  async ${declaration(readSource(join(WEB, 'selkies-wr-core.ts')), 'applyOutputDevice')}
  return (id) => { preferredOutputDeviceId = id; return applyOutputDevice(); };
})`);
if (typeof wrLoad !== 'function') throw new Error('WebRTC output device did not load');
const video = new FallbackElement();
const wrPick: unknown = Reflect.apply(wrLoad, undefined, [video, FallbackElement, quiet]);
if (typeof wrPick !== 'function') throw new Error('WebRTC pick did not load');
const priorVideo: unknown = Reflect.apply(wrPick, undefined, ['headset']);
await Reflect.apply(wrPick, undefined, ['default']);
video.finish?.();
await priorVideo;
check('WebRTC honors a newer default after a late device change', video.sinkId === '', video.sinkId);
const priorVideo2: unknown = Reflect.apply(wrPick, undefined, ['headset']);
await Reflect.apply(wrPick, undefined, ['speakers']);
video.finish?.();
await priorVideo2;
check('WebRTC honors a newer device after a late device change', video.sinkId === 'speakers', video.sinkId);

// A replaced or cleared WebRTC element is not touched by an old completion.
const wrLifecycleLoad: unknown = vm.runInThisContext(`(function (initial, HTMLMediaElement, console) {
  let videoElement = initial, preferredOutputDeviceId = null, outputDeviceAttempt = 0;
  const errorName = String, messageOf = String;
  async ${declaration(readSource(join(WEB, 'selkies-wr-core.ts')), 'applyOutputDevice')}
  return {
    pick: (id) => { preferredOutputDeviceId = id; return applyOutputDevice(); },
    replace: (element) => { videoElement = element; },
    clear: () => { videoElement = null; preferredOutputDeviceId = null; },
  };
})`);
if (typeof wrLifecycleLoad !== 'function') throw new Error('WebRTC lifecycle did not load');
const previousVideo = new FallbackElement();
const nextVideo = new FallbackElement();
const lifecycleLogs: string[] = [];
const lifecycle: unknown = Reflect.apply(wrLifecycleLoad, undefined, [previousVideo, FallbackElement, { ...quiet, log: (line: string) => lifecycleLogs.push(line), error: (line: string) => lifecycleLogs.push(line) }]);
const lifecycleCall = (method: string, ...args: unknown[]): unknown => {
  const fn: unknown = Reflect.get(Object(lifecycle), method);
  if (typeof fn !== 'function') throw new Error(`no ${method}`);
  return Reflect.apply(fn, undefined, args);
};
const pendingVideo: unknown = lifecycleCall('pick', 'headset');
lifecycleCall('replace', nextVideo);
await lifecycleCall('pick', 'speakers');
previousVideo.finish?.();
await pendingVideo;
check('a late switch on a replaced WebRTC element leaves its replacement alone', nextVideo.sinkId === 'speakers' && !lifecycleLogs.some((line) => line.includes('headset')), lifecycleLogs);
const pendingCleanup: unknown = lifecycleCall('pick', 'headset');
lifecycleCall('clear');
nextVideo.fail?.();
await pendingCleanup;
check('a late switch failure after WebRTC cleanup is ignored', !lifecycleLogs.some((line) => line.includes('Failed')), lifecycleLogs);

lifecycleCall('replace', nextVideo);
const pendingSuccess: unknown = lifecycleCall('pick', 'headset');
lifecycleCall('clear');
nextVideo.finish?.();
await pendingSuccess;
check('a late switch success after WebRTC cleanup is ignored', !lifecycleLogs.some((line) => line.includes('headset')), lifecycleLogs);

const logs: string[] = [];
const logged = new SlowContext();
const loggedPick: unknown = Reflect.apply(load, undefined, [SlowContext, logged, { ...quiet, log: (line: string) => logs.push(line) }]);
if (typeof loggedPick !== 'function') throw new Error('logged pick did not load');
const loggedOld: unknown = Reflect.apply(loggedPick, undefined, ['headset']);
await Reflect.apply(loggedPick, undefined, ['speakers']);
logged.finish?.();
await loggedOld;
check('an old switch is not logged as the current output', !logs.some((line) => line.includes('headset')), logs);

class FailingContext extends FakeAudioContext {
  fail: (() => void) | null = null;
  override setSinkId(id: string): Promise<void> {
    if (id === 'headset') return new Promise((_resolve, reject) => { this.fail = () => reject(new Error('switch failed')); });
    this.sinkId = id;
    return Promise.resolve();
  }
}
const errors: string[] = [];
const errorContext = new FailingContext();
const errorPick: unknown = Reflect.apply(load, undefined, [FailingContext, errorContext, { ...quiet, error: (line: string) => errors.push(line) }]);
if (typeof errorPick !== 'function') throw new Error('error pick did not load');
const errorOld: unknown = Reflect.apply(errorPick, undefined, ['headset']);
await Reflect.apply(errorPick, undefined, ['speakers']);
errorContext.fail?.();
await errorOld;
check('a failed switch is not attributed to the newer device', !errors.some((line) => line.includes('speakers')), errors);

/** What playback was built of, in the order it happened. */
const built: string[] = [];
/** The timers that never came due, for the audit to run when it chooses. */
const timers: (() => void)[] = [];

/** One context of the pipeline: what is connected, closed, or routed on it lands in `built`. */
class PipelineContext {
  static made: PipelineContext[] = [];
  readonly name = `context ${PipelineContext.made.length + 1}`;
  state = 'running';
  sinkId = '';
  sampleRate = 48000;
  onstatechange: (() => void) | null = null;
  gain = { gain: { value: 1 }, connect: () => {}, disconnect: () => {} };
  destination = { channelCount: 2, maxChannelCount: 2 };
  audioWorklet = { addModule: () => Promise.resolve() };
  constructor() { PipelineContext.made.push(this); built.push(`${this.name} made`); }
  createGain(): object { return this.gain; }
  setSinkId(id: string): Promise<void> { this.sinkId = id; return Promise.resolve(); }
  close(): Promise<void> {
    this.state = 'closed';
    built.push(`${this.name} closed`);
    this.onstatechange?.();
    return Promise.resolve();
  }
}

class PipelineNode {
  port: { postMessage: (message: { type?: string }) => void; onmessage: unknown };
  constructor(context: PipelineContext) {
    this.port = { onmessage: null, postMessage: ({ type }) => { if (type === 'end') built.push(`${context.name} told to end`); } };
  }
  connect(): void {}
}

const session = { type: 'auto' };
const core = readSource(CORE);
const loadPipeline: unknown = vm.runInThisContext(`(function (AudioContext, AudioWorkletNode, Worker, navigator, setTimeout, console) {
  const window = { AudioContext, isAudioInitializing: false };
  const playsAudio = () => true, isAudioPipelineActive = true, audioDecodable = () => true;
  let audioContext = null, audioWorkletNode = null, audioWorkletProcessorPort = null, audioDecoderWorker = null, audioGainNode;
  let preferredOutputDeviceId = 'headset', outputRoute = null, outputDeviceAttempt = 0, playbackMuted = false, playbackSuspended = false, currentVolume = 0.5;
  const workersBlocked = () => false, workletModuleURL = () => '', getAudioChannelCount = () => 2, errorName = String;
  let playbackLowLatency = false, playbackChannels = 2;
  const wantsLowLatencyAudio = () => false, playbackContextOptions = () => ({}), playbackFitsSettings = () => true, audioReserveMs = () => 10;
  const wireDecoderToWorklet = () => {}, wireSocketToDecoder = () => {}, startAudioDecoder = () => { audioDecoderWorker = new Worker(''); };
  const WORKLET_END_MS = ${literal(core, 'WORKLET_END_MS')};
  const AUDIO_STARVED_CEILING_MS = ${literal(core, 'AUDIO_STARVED_CEILING_MS')};
  ${declaration(core, 'setAudioSessionType')}
  ${declaration(core, 'releaseOutputRoute')}
  async ${declaration(core, 'closeWorkletContext')}
  async ${declaration(core, 'applyOutputDevice')}
  async ${declaration(core, 'initializeAudio')}
  return {
    build: () => { audioDecoderWorker = null; return initializeAudio(); },
    playing: () => audioContext,
  };
})`);
if (typeof loadPipeline !== 'function') throw new Error('initializeAudio is not a script');
const pipeline: unknown = Reflect.apply(loadPipeline, undefined, [
  PipelineContext, PipelineNode, class {}, { audioSession: session }, (due: () => void) => timers.push(due), quiet,
]);

/** Calls one of the pipeline's functions. */
function call(name: 'build' | 'playing'): unknown {
  const value: unknown = Reflect.get(Object(pipeline), name);
  if (typeof value !== 'function') throw new Error(`no ${name}`);
  return Reflect.apply(value, undefined, []);
}
/** Lets every settled promise run. */
const settle = (): Promise<void> => new Promise((resolve) => { setImmediate(resolve); });

void call('build');
await settle();
void call('build');
await settle();
const next = PipelineContext.made[1];
check('the next context stands without waiting for the last to close',
  built.join(', ') === 'context 1 made, context 1 told to end, context 2 made' && next !== undefined && call('playing') === next, built);
for (const due of timers.splice(0)) due();
await settle();
const now = { closed: built.at(-1), playing: call('playing') === next, sink: next?.sinkId, gain: next?.gain.gain.value, session: session.type };
check('the last one closing leaves the next its device, volume and audio session',
  JSON.stringify(now) === JSON.stringify({ closed: 'context 1 closed', playing: true, sink: 'headset', gain: 0.5, session: 'playback' }), now);

console.log(`[output-device] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
