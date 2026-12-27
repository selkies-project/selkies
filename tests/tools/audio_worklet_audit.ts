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
 * re-priming with a deeper reserve where the packet that ended it was late and
 * with the same one where sound was lost before it, the server's quiet
 * mark playing a sound shorter than the priming depth at once and making the
 * silence after it no underrun (also when the mark trails the queue running
 * dry), the standing-depth trim, the clean-stretch decay, the drop-oldest
 * ceiling, and the depths sized from the frame duration are pinned without a
 * browser, and so is the smoothing of every seam: a continuous tone stays
 * continuous through a trim, a ceiling drop, running dry, and the re-prime
 * after it. The frame the server sends behind the mark, carrying the end of
 * the sound and marked quiet too, is appended to that sound and never taken
 * for new sound or a late one. While the server says the path starves the
 * audio the reserve deepens past the ceiling, and the drop-oldest ceiling with
 * it; starved no more but still narrowed, both are back under the ceiling; once
 * the path is wide again the reserve is back where it stood before it narrowed,
 * and what is queued over it goes at once. A path only narrowed deepens no
 * further than a wide one. However long packets come on time, the reserve never
 * shrinks under the one it starts at. What it reports to the page names the
 * highest sample any channel put out since the last report. A processor told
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
  reserve: number;
  held: number;
  frameSamples: number;
  underrunPending: boolean;
  underrunSamples: number;
  suspect: number;
  priming: boolean;
  senderQuiet: boolean;
  path: string;
  audioBufferQueue: Float32Array[];
  droppedSamples: number;
  STEP: number;
  CLEAN_MIN: number;
  cleanNeeded: number;
  RESERVE_MIN: number;
  RESERVE_MAX: number;
  RESERVE_STARVED: number;
  HEADROOM: number;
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

// Drain to a mid-stream underrun: output re-primes with the reserve as it was
// until the packets after it tell whether it was late, and a second underrun
// before they do deepens the reserve by how late the two were.
for (let i = 0; i < 30; i++) run();
out.underrunSilent = silent(run());
out.judgedOnArrival = (p.reserve === p.RESERVE_MIN && p.underrunPending);
feed(0.25);
out.firstUnderrunJudged = (p.reserve === p.RESERVE_MIN && p.suspect >= 2 * p.STEP && p.underrunSamples === p.suspect);
feed(0.25);
for (let i = 0; i < 30; i++) run();
feed(0.25);
out.deepened = (p.reserve === p.RESERVE_MIN + 2 * p.STEP && p.suspect === 0);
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
const quietReserve = p.reserve, quietUnder = p.underrunSamples;
feed(0.3);
out.shortSoundHeld = silent(run());
post(p, { quiet: true });
out.quietPlaysShortSound = !silent(run());
for (let i = 0; i < 40; i++) run();
out.quietKeepsDepth = (p.priming && p.reserve === quietReserve && p.underrunSamples === quietUnder);
const primed = (reserve: number): number => 1 + reserve / PKT;
for (let i = 0; i < primed(quietReserve); i++) feed(0.3);
out.nextSoundPrimesAgain = p.senderQuiet === false && !silent(run());
for (let i = 0; i < 40; i++) run();
out.dryBeforeMarkPending = p.underrunPending;
post(p, { quiet: true });
out.markAfterDryKeepsDepth = (!p.underrunPending && p.reserve === quietReserve && p.underrunSamples === quietUnder);

// The frame that ends a sound, sent right behind the mark and marked too, is
// appended to that sound: the silence after it is still the sender's, and a
// queue that ran dry before it arrived is judged silence, not a late delivery.
for (let i = 0; i < 40; i++) run();
const endReserve = p.reserve, endUnder = p.underrunSamples;
const ending = (): void => post(p, { audioData: new Float32Array(PKT).fill(0.2).buffer, quiet: true });
feed(0.3);
post(p, { quiet: true });
ending();
out.endingFramePlays = !silent(run()) && p.audioBufferQueue.length === 1;
out.endingFrameKeepsQuiet = p.senderQuiet;
for (let i = 0; i < 40; i++) run();
out.endingFrameKeepsDepth = (p.priming && !p.underrunPending && p.reserve === endReserve && p.underrunSamples === endUnder);
for (let i = 0; i < primed(endReserve); i++) feed(0.3);
for (let i = 0; i < 40; i++) run();
out.dryBeforeEndingPending = p.underrunPending;
ending();
out.endingFrameEndsPendingAsSilence = (!p.underrunPending && p.senderQuiet && p.reserve === endReserve && p.underrunSamples === endUnder);

// Standing depth above the reserve trims away and the deepened reserve shrinks
// over proven slack, under arrival exactly rate-matched to consumption
// (4 packets per 15 calls = 128 samples per call) -- with no audible
// probe: reclaiming latency must not itself conceal.
for (let v = 1; v <= 8; v++) feed(v / 10);
const before = p.audioBufferQueue.length;
const underBefore = p.underrunSamples;
for (let i = 0; i < 9200; i++) {
  run();
  if (i % 15 === 3 || i % 15 === 7 || i % 15 === 11 || i % 15 === 14) feed(0.9);
}
out.trimmed = (p.held <= p.reserve + PKT + 128);
const trimStats = `before=${before} after=${p.audioBufferQueue.length} ` +
  `reserve=${p.reserve} underruns=${p.underrunSamples - underBefore}`;
out.decayedOverProvenSlack = (p.reserve < quietReserve);
out.reclaimWasSilentFree = (p.underrunSamples === underBefore);

// Drop-oldest ceiling is intact.
for (let v = 0; v < 12; v++) feed(v);
const ceiling = (q: Processor, reserve: number): number => reserve + q.frameSamples + q.HEADROOM;
out.ringCapped = (p.held <= ceiling(p, p.RESERVE_MAX) && p.held > ceiling(p, p.RESERVE_MAX) - PKT);
out.droppedCounted = (p.droppedSamples > 0);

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

// The path the server reads: underruns deepen the reserve past the ceiling
// while it starves the audio, and the drop-oldest ceiling goes with it; starved
// no more but narrowed, both are back under the ceiling; wide again, the reserve
// is back where it stood before the path narrowed and the queue over it is let
// go at once. Narrowed alone, underruns deepen it no further than a wide path.
{
  const q = new Cls({ processorOptions: { channels: 1 } });
  const fill = (n: number): void => { for (let i = 0; i < n; i++) q.enqueue(new Float32Array(PKT).fill(0.4).buffer); };
  const play = (n: number): void => { for (let i = 0; i < n; i++) q.process([], [[new Float32Array(128)]], {}); };
  const starve = (rounds: number): void => {
    for (let k = 0; k < rounds; k++) {
      fill(primed(q.reserve));
      play(4 * primed(q.reserve) + 8);
    }
  };
  const path = (p: string): void => q.port.onmessage?.({ data: { path: p } });
  const reserveBefore = q.reserve;
  path('narrowed');
  starve(40);
  out.narrowedKeepsCeiling = q.reserve === q.RESERVE_MAX;
  path('starved');
  starve(40);
  out.starvedDeepensPastCeiling = q.reserve > q.RESERVE_MAX && q.reserve <= q.RESERVE_STARVED;
  const dropped = q.droppedSamples;
  fill(ceiling(q, q.RESERVE_STARVED) / PKT + 3);
  out.starvedCeilingDeeper = q.held <= ceiling(q, q.RESERVE_STARVED) && q.held > ceiling(q, q.RESERVE_MAX) && q.droppedSamples - dropped >= 3 * PKT;
  path('narrowed');
  out.narrowedAgainUnderCeiling = q.reserve === q.RESERVE_MAX && q.held === ceiling(q, q.RESERVE_MAX);
  path('wide');
  out.wideRestoresDepth = q.reserve === reserveBefore && q.held <= q.reserve + PKT;
  path('starved');
  starve(40);
  path('wide');
  out.starvedToWideRestoresDepth = q.reserve === reserveBefore && q.held <= q.reserve + PKT;
  starve(20);
  out.wideKeepsCeiling = q.reserve <= q.RESERVE_MAX;
}

// The reserve is a duration, whatever the packets': a packet or 10 ms at the
// least, whichever is less, and up to 50, or the 60 ms of the longest packet.
const sized = (frames: number): string => {
  const q = new Cls({ processorOptions: { channels: 1 } });
  q.enqueue(new Float32Array(frames).buffer);
  return [q.RESERVE_MIN, q.reserve, q.RESERVE_MAX].map((n) => n / 48).join(',');
};
out.sized10ms = sized(480) === '10,10,50';
out.sized2_5ms = sized(120) === '2.5,2.5,50';
out.sized60ms = sized(2880) === '10,10,60';

// What an underrun says of the path is told by the packets after it. Sound the
// sender lost moves them all, so a loss that runs the queue dry deepens no
// reserve and adds no delay; one late packet leaves them on time,
// and deepens it. The quiet mark coming first settles it as a late one.
let lossStats: string;
{
  const steady = (seconds: number, delay: (packet: number) => number): { q: Processor; held: number } => {
    const q = new Cls({ processorOptions: { channels: 1 } });
    let next = 0, held = 0;
    for (let i = 0; i < seconds * 375; i++) {
      while (next * PKT + delay(next) <= i * 128) {
        held = q.held;
        q.enqueue(new Float32Array(PKT).fill(0.4).buffer);
        next++;
      }
      q.process([], [[new Float32Array(128)]], {});
    }
    return { q, held };
  };
  const clean = steady(60, () => 0);
  out.neverShrinksUnderTheLeast = clean.q.reserve === clean.q.RESERVE_MIN && clean.held > clean.q.RESERVE_MIN - 128 && clean.q.underrunSamples === 0;
  const lossy = steady(60, (n) => 256 * Math.floor(n / 500));
  out.lostSoundKeepsReserve = lossy.q.underrunSamples > 0 && lossy.q.reserve <= lossy.q.RESERVE_MIN && lossy.q.cleanNeeded === lossy.q.CLEAN_MIN;
  out.lostSoundAddsNoDelay = lossy.held <= clean.held + 256;
  const late = steady(20, (n) => (n === 1800 ? 1200 : 0));
  out.latePacketDeepens = late.q.underrunSamples > 0 && late.q.reserve > late.q.RESERVE_MIN && late.q.cleanNeeded === 2 * late.q.CLEAN_MIN;
  lossStats = `clean=${clean.q.reserve}/${clean.held} lossy=${lossy.q.reserve}/${lossy.held} late=${late.q.reserve}`;
  const marked = steady(18.1, (n) => (n === 1800 ? 1200 : 0)).q;
  const suspected = marked.suspect > 0 && marked.reserve === marked.RESERVE_MIN;
  post(marked, { quiet: true });
  out.markSettlesItAsLate = suspected && marked.suspect === 0 && marked.reserve > marked.RESERVE_MIN;
}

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
  while (q.held < q.RESERVE_MIN + PKT) q.enqueue(right.slice().buffer);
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
  const droppedBefore = q.droppedSamples;
  for (let i = 0; i < 1200; i++) {
    step();
    if (i % 15 === 3 || i % 15 === 7 || i % 15 === 11 || i % 15 === 14) q.enqueue(tone());
  }
  out.seamsDropped = q.droppedSamples - droppedBefore >= PKT;
  for (let i = 0; i < 60; i++) step();
  out.seamsRanDry = q.priming;
  for (let i = 0; i < 3; i++) q.enqueue(tone());
  for (let i = 0; i < 20; i++) step();
  out.seamsStepSmall = maxStep < 0.08;
  seamStats = `dropped=${q.droppedSamples - droppedBefore} maxStep=${maxStep.toFixed(4)}`;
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
  check(name, ok, name === 'trimmed' ? trimStats : name === 'seamsStepSmall' ? seamStats : name === 'lostSoundKeepsReserve' ? lossStats : '');
}
console.log(`[audio-worklet] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
