/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The delay the client's playback adds, in milliseconds.
 *
 * AudioFrameProcessor, the source the WebSockets core hands `addModule`, plays
 * packets that each carry a marked sample, on a clock of render quanta, and the
 * time from a packet's arrival to the output of its mark is measured. On a
 * steady path that is the least reserve, one packet or 10 ms, whichever is less,
 * at every frame duration and wherever the arrivals fall between the quanta, and
 * never less however long the path stays steady; on a jittery one the jitter
 * more; and what a stall adds is given back once the path is steady again, with
 * nothing concealed on the way. A client whose sound clock runs fast hears a gap
 * a minute at the most. The playback context is asked for the smallest buffer the browser has where low latency is
 * on, and the pipeline is rebuilt where the settings that come after it was built
 * ask for another latency or another channel count.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { CORE, declaration, literal, readSource, workerSource } from './core_source.ts';

const RATE = 48000;
const QUANTUM = 128;
/** The sample of a packet that carries its mark: past the fade a dropped packet's head is blended over. */
const MARK_AT = 100;
/** One more than the blend after a cut has samples: a mark is one over a multiple of it, so no blended one is whole. */
const MARK_STEP = 97;

let passed = 0;
let failed = 0;

/** Prints one check's line and counts it. */
function check(label: string, ok: boolean, detail = ''): void {
  if (ok) passed++;
  else failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [audio-latency] ${label}  ${detail}`);
}

/** The fields of AudioFrameProcessor the checks read and drive. */
interface Processor {
  underrunSamples: number;
  port: { onmessage: ((event: { data: unknown }) => void) | null };
  enqueue(buffer: ArrayBuffer): void;
  process(inputs: Float32Array[][], outputs: Float32Array[][], parameters: object): boolean;
}

type ProcessorClass = new (options: { processorOptions: { channels: number; reserveMs: number } }) => Processor;

const core = readSource(CORE);
let registered: ProcessorClass | null = null;
/** The clock the processor reads, in milliseconds: that of the stream being played. */
let clock = 0;
Date.now = (): number => Math.floor(clock);
Object.assign(globalThis, {
  AudioWorkletProcessor: class {
    port = { onmessage: null, postMessage: (): void => {} };
  },
  registerProcessor: (_name: string, cls: ProcessorClass) => { registered = cls; },
  sampleRate: RATE,
});
vm.runInThisContext(workerSource(core, 'audioWorkletProcessorCode'), { filename: 'audio-worklet.js' });
if (!registered) throw new Error('the worklet registered no processor');
const Cls: ProcessorClass = registered;

/** One mark as it was heard: when its packet was due, and how long after that it played. */
interface Heard {
  /** Seconds. */
  due: number;
  /** Milliseconds. */
  delay: number;
}

/**
 * Plays a stream and measures every packet of it.
 * @param frame Samples in a packet.
 * @param seconds How long the stream is.
 * @param phase Samples the first packet arrives after the clock starts.
 * @param late Samples packet `i` is late by; packets keep their order, as on a TCP stream.
 * @param reserveMs The reserve the user picked, 0 for none.
 * @param picks Reserves picked while it plays, each `at` a second of the stream.
 * @param block Samples the output device asks for at once, which the quanta that fill them are run for.
 */
function play(frame: number, seconds: number, phase: number, late: (i: number) => number, reserveMs = 0,
              picks: { at: number; reserveMs: number }[] = [], block = QUANTUM): { heard: Heard[]; concealed: (from: number) => number; gaps: number } {
  const processor = new Cls({ processorOptions: { channels: 1, reserveMs } });
  const count = Math.floor(seconds * RATE / frame);
  const heard: Heard[] = [];
  const underruns: { at: number; samples: number }[] = [];
  let next = 0, arrival = phase + late(0), before = 0;
  const waiting = [...picks];
  for (let t = 0; t < seconds * RATE; t += QUANTUM) {
    clock = (t - t % block) * 1000 / RATE;
    if (waiting.length > 0 && t >= waiting[0].at * RATE) processor.port.onmessage?.({ data: { reserveMs: waiting.shift()!.reserveMs } });
    while (next < count && arrival <= t - t % block) {
      const packet = new Float32Array(frame);
      packet[MARK_AT] = next * MARK_STEP + 1;
      processor.enqueue(packet.buffer);
      next++;
      arrival = Math.max(arrival, phase + next * frame + late(next));
    }
    const out = new Float32Array(QUANTUM);
    processor.process([], [[out]], {});
    for (let i = 0; i < QUANTUM; i++) {
      if (out[i] < 1 || !Number.isInteger(out[i])) continue;
      const due = phase + (out[i] - 1) / MARK_STEP * frame;
      heard.push({ due: due / RATE, delay: (t + i - due - MARK_AT) * 1000 / RATE });
    }
    if (processor.underrunSamples > before) {
      underruns.push({ at: t / RATE, samples: processor.underrunSamples - before });
      before = processor.underrunSamples;
    }
  }
  return { heard, concealed: (from) => underruns.reduce((sum, u) => sum + (u.at >= from ? u.samples : 0), 0), gaps: underruns.length };
}

/** The greatest delay of the packets due from `from` to `to`, in seconds of the stream. */
function worst(heard: Heard[], from: number, to: number): number {
  const delays = heard.filter((h) => h.due >= from && h.due < to).map((h) => h.delay);
  return delays.length > 0 ? Math.max(...delays) : Infinity;
}

const ms = (samples: number): number => samples * 1000 / RATE;
/** Where the arrivals fall between the quanta: eight offsets over a quantum. */
const PHASES = Array.from({ length: 8 }, (_, i) => 1 + i * QUANTUM / 8);

/** The checks of one kind of path, over all of it but the first second: from the least delay to the greatest, with nothing concealed. */
function steady(label: string, frame: number, late: (i: number) => number, least: number, most: number): void {
  const runs = PHASES.map((phase) => play(frame, 60, phase, late));
  const delays = [Math.min(...runs.map((r) => r.heard.reduce((d, h) => (h.due >= 1 && h.due < 59 ? Math.min(d, h.delay) : d), Infinity))), worstOf(runs, 1, 59)];
  check(label, delays[0] >= least && delays[1] <= most && runs.every((r) => r.concealed(0) === 0),
        `${delays.map((d) => d.toFixed(1)).join(' to ')} ms of ${least.toFixed(1)} to ${most.toFixed(1)}`);
}

/** The greatest delay in any of `runs` from `from` to `to`. */
function worstOf(runs: { heard: Heard[] }[], from: number, to: number): number {
  return Math.max(...runs.map((r) => worst(r.heard, from, to)));
}

for (const frame of [120, 240, 480, 960, 1920]) {
  const reserve = Math.min(frame, 480);
  steady(`a steady path of ${ms(frame)} ms packets costs ${ms(reserve)} ms and no less`, frame, () => 0, ms(reserve), ms(reserve + 2 * QUANTUM));
}
steady('4 ms of jitter costs no more than it', 480, (i) => (i * 7919 % 97) / 97 * 192, ms(480), ms(480 + 192 + 2 * QUANTUM));

for (const stall of [30, 60, 90]) {
  // Every packet due in the stall arrives at its end, at 2 s.
  const first = 200 - stall / 10;
  const late = (i: number): number => (i >= first && i < 200 ? (200 - i) * 480 : 0);
  const runs = PHASES.map((phase) => play(480, 62, phase, late));
  const delays = [worstOf(runs, 15, 17), worstOf(runs, 58, 61)];
  const limits = [ms(3 * 480 + 2 * QUANTUM), ms(480 + 2 * QUANTUM)];
  check(`the delay a ${stall} ms stall adds is given back`, delays.every((d, i) => d <= limits[i]),
        `${delays.map((d) => d.toFixed(1)).join(' then ')} ms of ${limits.map((l) => l.toFixed(1)).join(' then ')}`);
  const concealed = Math.max(...runs.map((r) => r.concealed(2.1)));
  check(`giving back what a ${stall} ms stall added conceals nothing`, concealed === 0, `${ms(concealed).toFixed(1)} ms`);
}

for (const reserve of [20, 40, 80, 160]) {
  // The first stall is just inside what is picked, and the second comes after a clean minute.
  const late = (i: number): number => {
    for (const end of [200, 6200]) if (i >= end - reserve / 10 + 1 && i < end) return (end - i) * 480;
    return 0;
  };
  const runs = PHASES.map((phase) => play(480, 64, phase, late, reserve));
  const concealed = Math.max(...runs.map((r) => r.concealed(0)));
  check(`a picked reserve of ${reserve} ms rides out a stall inside it, also after a clean minute`, concealed === 0, `${ms(concealed).toFixed(1)} ms concealed`);
  const delay = worstOf(runs, 50, 58), limit = reserve + 5 + ms(2 * QUANTUM);
  check(`a picked reserve of ${reserve} ms costs that much delay`, delay >= reserve && delay <= limit, `${delay.toFixed(1)} ms of ${limit.toFixed(1)}`);
  const without = Math.max(...PHASES.map((phase) => play(480, 64, phase, late).concealed(0)));
  check(`without it the same ${reserve - 10} ms stalls are heard`, without > 0, `${ms(without).toFixed(1)} ms concealed`);
}

{
  // 80 ms picked at 5 s and dropped at 30 s, with a 70 ms stall at 15 s and none after.
  const late = (i: number): number => (i >= 1494 && i < 1500 ? (1500 - i) * 480 : 0);
  const picks = [{ at: 5, reserveMs: 80 }, { at: 30, reserveMs: 0 }];
  const runs = PHASES.map((phase) => play(480, 100, phase, late, 0, picks));
  const held = Math.min(...runs.flatMap((r) => r.heard.filter((h) => h.due >= 7 && h.due < 14).map((h) => h.delay)));
  const before = worstOf(runs, 3, 4.5), after = worstOf(runs, 90, 98);
  check('a reserve picked while the sound plays is held from then on', before < 20 && held >= 80, `${before.toFixed(1)} then ${held.toFixed(1)} ms`);
  const concealed = Math.max(...runs.map((r) => r.concealed(7)));
  check('it rides out a stall inside it, and dropping it conceals nothing', concealed === 0, `${ms(concealed).toFixed(1)} ms concealed`);
  check('and is given back once dropped', after < 20, `${after.toFixed(1)} ms`);
}

for (const frame of [120, 480]) {
  // Three packets on their own are 12 to 24 ms late while the page loads.
  const at = [0.6, 1.2, 1.8].map((s) => Math.round(s * RATE / frame));
  const runs = PHASES.map((phase) => play(frame, 72, phase, (i) => (at.includes(i) ? (at.indexOf(i) + 2) * 288 : 0)));
  // Under 2 ms left over is not worth a seam.
  const delay = worstOf(runs, 67, 71), limit = ms(480 + 2 * QUANTUM) + 2;
  check(`what late packets of ${ms(frame)} ms add while the page loads is given back after two clean stretches`, delay <= limit,
        `${delay.toFixed(1)} ms of ${limit.toFixed(1)}`);
}

{
  // The client's sound clock runs 100 ppm fast, so the queue drifts dry: refilled no deeper, it would again within
  // seconds where the device asks for 512 samples at once, as Chromium's does on Linux.
  const frame = 480, seconds = 240;
  const gaps = PHASES.map((phase) => play(frame, seconds, phase, (i) => i * frame / 1e4, 0, [], 512).gaps);
  check('a client whose sound clock runs fast hears a gap a minute at the most', Math.max(...gaps) <= seconds / 60, `${gaps.join(' ')} in ${seconds / 60} minutes`);
}

for (const [smallest, hint] of [[true, 0], [false, 'interactive']] as const) {
  const options: unknown = vm.runInThisContext(`(${literal(core, 'playbackContextOptions')})(${smallest})`);
  check(`the low latency hint ${smallest ? 'on asks for the smallest output buffer' : 'off leaves the output buffer to the browser'}`,
        JSON.stringify(options) === JSON.stringify({ sampleRate: RATE, latencyHint: hint }), JSON.stringify(options));
}

{
  const fits = (hint: unknown, channels: unknown, overWebTransport = false): unknown => {
    Object.assign(globalThis, { window: { audio_low_latency_hint: hint, audio_channels: channels } });
    return vm.runInThisContext(`(() => {
      const playbackLowLatency = false, playbackChannels = 2, webTransportWanted = ${overWebTransport};
      ${declaration(core, 'getAudioChannelCount')}
      const wantsLowLatencyAudio = ${literal(core, 'wantsLowLatencyAudio')};
      return (${literal(core, 'playbackFitsSettings')})();
    })()`);
  };
  check('a pipeline built before the settings came stays for low latency off and stereo', fits(undefined, undefined) === true && fits(false, 2) === true);
  check('and is rebuilt for a mono or surround session, whose raw samples it would misread', fits(false, 1) === false && fits(false, 6) === false);
  check('and for low latency on', fits(true, 2) === false);
  check('but not in the WebTransport mode, which takes no hint', fits(true, 2, true) === true);
}

console.log(`[audio-latency] ${passed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
