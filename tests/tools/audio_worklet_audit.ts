/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The playback worklet's adaptive jitter depth, driven as plain logic.
 *
 * AudioFrameProcessor is the source the WebSockets core hands `addModule`,
 * run under a stand-in AudioWorkletProcessor, so priming, an underrun
 * re-priming one packet deeper once a late packet ends it, the server's quiet
 * mark playing a sound shorter than the priming depth at once and making the
 * silence after it no underrun (also when the mark trails the queue running
 * dry), the standing-depth trim, the clean-stretch decay, the drop-oldest
 * ceiling, and the depths sized from the frame duration are pinned without a
 * browser, and so is the smoothing of every seam: a continuous tone stays
 * continuous through a trim, a ceiling drop, running dry, and the re-prime
 * after it. The frame the server sends behind the mark, carrying the end of
 * the sound and marked quiet too, is appended to that sound and never taken
 * for new sound or a late one. While the server says the path starves the
 * audio the target deepens past the ceiling, and the drop-oldest ceiling with
 * it; starved no more but still narrowed, both are back under the ceiling; once
 * the path is wide again the target is back where it stood before it narrowed,
 * and what is queued over it goes at once. A path only narrowed deepens no
 * further than a wide one. What it reports to the page names the highest sample
 * any channel put out since the last report. A processor told
 * that it ends finishes.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { CORE, readSource, workerSource } from './core_source.ts';

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [audio-worklet] ${label}  ${detail}`);
}

/** What the worklet's port carries: decoded audio, the quiet mark, or a direct port. */
interface PortData {
  audioData?: ArrayBuffer;
  quiet?: boolean;
  path?: string;
  type?: string;
  port?: StandInPort;
}

/** The stand-in of a MessagePort, which the worklet answers on. */
interface StandInPort {
  onmessage: ((event: { data: PortData }) => void) | null;
}

/** The fields of AudioFrameProcessor the checks read and drive. */
interface Processor {
  port: StandInPort;
  target: number;
  underrunPending: boolean;
  underrunSamples: number;
  priming: boolean;
  senderQuiet: boolean;
  path: string;
  audioBufferQueue: Float32Array[];
  droppedOldest: number;
  MAX_BUFFER_PACKETS: number;
  TARGET_MIN: number;
  TARGET_MAX: number;
  TARGET_STARVED: number;
  MAX_STARVED_PACKETS: number;
  STEP: number;
  enqueue(buffer: ArrayBuffer): void;
  process(inputs: Float32Array[][], outputs: Float32Array[][], parameters: object): boolean;
}

type ProcessorClass = new (options: { processorOptions: { channels: number } }) => Processor;

let registered: ProcessorClass | null = null;
/** What the worklet last posted to the page. */
let report: { peak?: number } = {};
Object.assign(globalThis, {
  AudioWorkletProcessor: class {
    port: StandInPort & { postMessage(said: object): void } = { onmessage: null, postMessage(said) { report = said; } };
  },
  registerProcessor: (_name: string, cls: ProcessorClass) => { registered = cls; },
  sampleRate: 48000,
});
vm.runInThisContext(workerSource(readSource(CORE), 'audioWorkletProcessorCode'), { filename: 'audio-worklet.js' });
if (!registered) throw new Error('the worklet registered no processor');
const Cls: ProcessorClass = registered;

/** Hands the worklet a port message, as the main thread's port would. */
function post(p: Processor, data: PortData): void {
  if (!p.port.onmessage) throw new Error('the worklet listens on no port');
  p.port.onmessage({ data });
}

const p = new Cls({ processorOptions: { channels: 1 } });
const PKT = 480;
const feed = (v: number): void => p.enqueue(new Float32Array(PKT).fill(v).buffer);
const run = (): Float32Array => {
  const buf = new Float32Array(128);
  p.process([], [[buf]], {});
  return buf;
};
const silent = (b: Float32Array): boolean => b.every((x) => x === 0);
const out: Record<string, boolean> = {};

out.freshSilent = silent(run());
feed(0.5);
out.onePacketHolds = silent(run());
feed(0.5);
out.minTargetPlays = !silent(run());

// Drain to a mid-stream underrun: the late packet that ends it deepens the
// target by one, and output re-primes at the new depth.
for (let i = 0; i < 30; i++) run();
out.underrunSilent = silent(run());
out.judgedOnArrival = (p.target === 2 && p.underrunPending);
feed(0.25);
out.deepened = (p.target === 3 && p.underrunSamples > 0);
feed(0.25);
out.reprimeHolds = silent(run());
feed(0.25);
out.reprimePlays = !silent(run());

// The server's quiet mark: a one-packet sound, short of the priming depth,
// plays as soon as the mark says nothing more is coming, and running dry
// after it neither deepens the target nor counts as concealment; nor does
// running dry just before a mark that trails the last packet.
post(p, { quiet: true });
for (let i = 0; i < 40; i++) run();
const quietTarget = p.target, quietUnder = p.underrunSamples;
feed(0.3);
out.shortSoundHeld = silent(run());
post(p, { quiet: true });
out.quietPlaysShortSound = !silent(run());
for (let i = 0; i < 40; i++) run();
out.quietKeepsDepth = (p.priming && p.target === quietTarget && p.underrunSamples === quietUnder);
for (let i = 0; i < quietTarget; i++) feed(0.3);
out.nextSoundPrimesAgain = p.senderQuiet === false && !silent(run());
for (let i = 0; i < 40; i++) run();
out.dryBeforeMarkPending = p.underrunPending;
post(p, { quiet: true });
out.markAfterDryKeepsDepth = (!p.underrunPending && p.target === quietTarget && p.underrunSamples === quietUnder);

// The frame that ends a sound, sent right behind the mark and marked too, is
// appended to that sound: the silence after it is still the sender's, and a
// queue that ran dry before it arrived is judged silence, not a late delivery.
for (let i = 0; i < 40; i++) run();
const endTarget = p.target, endUnder = p.underrunSamples;
const ending = (): void => post(p, { audioData: new Float32Array(PKT).fill(0.2).buffer, quiet: true });
feed(0.3);
post(p, { quiet: true });
ending();
out.endingFramePlays = !silent(run()) && p.audioBufferQueue.length === 1;
out.endingFrameKeepsQuiet = p.senderQuiet;
for (let i = 0; i < 40; i++) run();
out.endingFrameKeepsDepth = (p.priming && !p.underrunPending && p.target === endTarget && p.underrunSamples === endUnder);
for (let i = 0; i < endTarget; i++) feed(0.3);
for (let i = 0; i < 40; i++) run();
out.dryBeforeEndingPending = p.underrunPending;
ending();
out.endingFrameEndsPendingAsSilence = (!p.underrunPending && p.senderQuiet && p.target === endTarget && p.underrunSamples === endUnder);

// Standing depth above target trims away and the deepened target decays
// over proven slack, under arrival exactly rate-matched to consumption
// (4 packets per 15 calls = 128 samples per call) -- with no audible
// probe: reclaiming latency must not itself conceal.
for (let v = 1; v <= 8; v++) feed(v / 10);
const before = p.audioBufferQueue.length;
const underBefore = p.underrunSamples;
for (let i = 0; i < 4600; i++) {
  run();
  if (i % 15 === 3 || i % 15 === 7 || i % 15 === 11 || i % 15 === 14) feed(0.9);
}
out.trimmed = (p.audioBufferQueue.length <= p.target + 1);
const trimStats = `before=${before} after=${p.audioBufferQueue.length} ` +
  `target=${p.target} underruns=${p.underrunSamples - underBefore}`;
out.decayedOverProvenSlack = (p.target <= 3);
out.reclaimWasSilentFree = (p.underrunSamples === underBefore);

// Drop-oldest ceiling is intact.
for (let v = 0; v < 12; v++) feed(v);
out.ringCapped = (p.audioBufferQueue.length === p.MAX_BUFFER_PACKETS);
out.droppedCounted = (p.droppedOldest > 0);

// The direct port line feeds the same queue and carries the quiet mark.
const fakePort: StandInPort = { onmessage: null };
post(p, { type: 'pcmPort', port: fakePort });
const direct = (data: PortData): void => {
  if (!fakePort.onmessage) throw new Error('the worklet listens on no direct port');
  fakePort.onmessage({ data });
};
direct({ audioData: new Float32Array(PKT).fill(0.7).buffer });
out.portFeeds = Math.abs(p.audioBufferQueue[p.audioBufferQueue.length - 1][0] - 0.7) < 1e-6;
direct({ quiet: true });
out.portMarksQuiet = p.senderQuiet;
direct({ path: 'starved' });
const starvedOnPort = p.path === 'starved';
direct({ path: 'wide' });
out.portCarriesThePath = starvedOnPort && p.path === 'wide';

// The path the server reads: underruns deepen the target past the ceiling
// while it starves the audio, and the drop-oldest ceiling goes with it; starved
// no more but narrowed, both are back under the ceiling; wide again, the target
// is back where it stood before the path narrowed and the queue over it is let
// go at once. Narrowed alone, underruns deepen it no further than a wide path.
{
  const q = new Cls({ processorOptions: { channels: 1 } });
  const fill = (n: number): void => { for (let i = 0; i < n; i++) q.enqueue(new Float32Array(PKT).fill(0.4).buffer); };
  const play = (n: number): void => { for (let i = 0; i < n; i++) q.process([], [[new Float32Array(128)]], {}); };
  const starve = (rounds: number): void => {
    for (let k = 0; k < rounds; k++) {
      fill(q.target);
      play(4 * q.target + 8);
    }
  };
  const path = (p: string): void => q.port.onmessage?.({ data: { path: p } });
  const depthBefore = q.target;
  path('narrowed');
  starve(40);
  out.narrowedKeepsCeiling = q.target === q.TARGET_MAX;
  path('starved');
  starve(40);
  out.starvedDeepensPastCeiling = q.target > q.TARGET_MAX && q.target <= q.TARGET_STARVED;
  const dropped = q.droppedOldest;
  fill(q.MAX_STARVED_PACKETS + 3);
  out.starvedCeilingDeeper = q.audioBufferQueue.length === q.MAX_STARVED_PACKETS && q.droppedOldest - dropped >= 3;
  path('narrowed');
  out.narrowedAgainUnderCeiling = q.target === q.TARGET_MAX && q.audioBufferQueue.length === q.MAX_BUFFER_PACKETS;
  path('wide');
  out.wideRestoresDepth = q.target === Math.max(depthBefore, q.TARGET_MIN) && q.audioBufferQueue.length <= q.target;
  path('starved');
  starve(40);
  path('wide');
  out.starvedToWideRestoresDepth = q.target === Math.max(depthBefore, q.TARGET_MIN) && q.audioBufferQueue.length <= q.target;
  starve(20);
  out.wideKeepsCeiling = q.target <= q.TARGET_MAX;
}

// The depths follow the frame duration: the default 10 ms frame keeps two to
// six packets under a ceiling of eight, 2.5 ms frames reach the same 50 ms of
// slack in twenty-one, and 60 ms frames stop at two.
const sized = (frames: number): string => {
  const q = new Cls({ processorOptions: { channels: 1 } });
  q.enqueue(new Float32Array(frames).buffer);
  return [q.TARGET_MIN, q.TARGET_MAX, q.STEP, q.MAX_BUFFER_PACKETS].join(',');
};
out.sized10ms = sized(480) === '2,6,1,8';
out.sized2_5ms = sized(120) === '2,21,2,29';
out.sized60ms = sized(2880) === '2,2,1,3';

// The peak the page is told: a sound on one channel alone counts, once.
{
  const q = new Cls({ processorOptions: { channels: 2 } });
  const peakOver = (calls: number): number | undefined => {
    for (let i = 0; i < calls; i++) q.process([], [[new Float32Array(128), new Float32Array(128)]], {});
    post(q, { type: 'getBufferSize' });
    return report.peak;
  };
  const right = new Float32Array(2 * PKT);
  right[2 * 200 + 1] = -0.25;
  for (let i = 0; i < q.TARGET_MIN; i++) q.enqueue(right.slice().buffer);
  out.reportsPeakOfAnyChannel = peakOver(8) === 0.25;
  out.reportsPeakOnce = peakOver(8) === 0;
}

// Seams on tonal content: a 1037 Hz tone (10 ms is not a whole number of its
// periods, so every dropped packet shifts its phase) must step from sample to
// sample no more than about its own slope, 0.068 at half scale, through a
// trim, a ceiling drop, running dry, and the fade back in.
let seamStats: string;
{
  const q = new Cls({ processorOptions: { channels: 1 } });
  let n = 0;
  const tone = (): ArrayBuffer => {
    const a = new Float32Array(PKT);
    for (let i = 0; i < PKT; i++, n++) a[i] = 0.5 * Math.sin(2 * Math.PI * 1037 * n / 48000);
    return a.buffer;
  };
  let prev = 0, maxStep = 0;
  const step = (): void => {
    const buf = new Float32Array(128);
    q.process([], [[buf]], {});
    for (const x of buf) { maxStep = Math.max(maxStep, Math.abs(x - prev)); prev = x; }
  };
  for (let i = 0; i < 12; i++) q.enqueue(tone());
  const droppedBefore = q.droppedOldest;
  for (let i = 0; i < 1200; i++) {
    step();
    if (i % 15 === 3 || i % 15 === 7 || i % 15 === 11 || i % 15 === 14) q.enqueue(tone());
  }
  out.seamsDropped = q.droppedOldest - droppedBefore >= 2;
  for (let i = 0; i < 60; i++) step();
  out.seamsRanDry = q.priming;
  for (let i = 0; i < 3; i++) q.enqueue(tone());
  for (let i = 0; i < 20; i++) step();
  out.seamsStepSmall = maxStep < 0.08;
  seamStats = `dropped=${q.droppedOldest - droppedBefore} maxStep=${maxStep.toFixed(4)}`;
}

// A processor told to end finishes, so that the engine lets go of its node and context.
{
  const q = new Cls({ processorOptions: { channels: 2 } });
  const outputs = [[new Float32Array(128), new Float32Array(128)]];
  out.runsUntilToldToEnd = q.process([], outputs, {});
  q.port.onmessage?.({ data: { type: 'end' } });
  out.endsWhenTold = !q.process([], outputs, {});
}

for (const [name, ok] of Object.entries(out)) {
  check(name, ok, name === 'trimmed' ? trimStats : name === 'seamsStepSmall' ? seamStats : '');
}
console.log(`[audio-worklet] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
