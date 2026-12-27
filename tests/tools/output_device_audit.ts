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

import { CORE, declaration, literal, readSource } from './core_source.ts';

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
  let preferredOutputDeviceId = null, outputRoute = null;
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
  let preferredOutputDeviceId = 'headset', outputRoute = null, playbackMuted = false, playbackSuspended = false, currentVolume = 0.5;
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
