/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * How often the client's playback runs dry, and the delay it holds, on uneven paths.
 *
 * AudioFrameProcessor, the source the WebSockets core hands `addModule`, plays
 * three streams of three minutes on each path: Wi-Fi's jitter and swings,
 * stalls, packets a retransmission holds up, a client whose sound clock runs
 * fast or slow, and an application that pauses, with an output device that asks
 * for its sound in blocks of one, four, or eight render quanta. The arrivals are
 * drawn from fixed seeds, so a run is the same every time. A path passes with
 * no more gaps than its bound and no more delay from a sample's capture to its
 * output: a player that buys either with the other fails.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';
import { CORE, readSource, workerSource } from './core_source.ts';

const RATE = 48000;
const QUANTUM = 128;
const SECONDS = 180;
const SEEDS = [1, 2, 3];

/** What the worklet's port carries here: a packet, and the server's quiet mark. */
interface Message {
  audioData?: ArrayBuffer;
  quiet?: boolean;
}

/** The part of AudioFrameProcessor the streams are played through. */
interface Processor {
  port: { onmessage: ((event: { data: Message }) => void) | null };
  process(inputs: Float32Array[][], outputs: Float32Array[][], parameters: object): boolean;
}

type ProcessorClass = new (options: { processorOptions: { channels: number } }) => Processor;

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
vm.runInThisContext(workerSource(readSource(CORE), 'audioWorkletProcessorCode'), { filename: 'audio-worklet.js' });
if (!registered) throw new Error('the worklet registered no processor');
const Cls: ProcessorClass = registered;

/** Numbers from 0 to 1 that a seed fixes. */
function random(seed: number): () => number {
  let state = seed * 7919;
  return () => {
    state = (state * 16807) % 2147483647;
    return state / 2147483647;
  };
}

/** A way for packets to be late: by how many milliseconds one sent at `ms` is. */
type Path = (ms: number, draw: () => number) => number;

const wait = (draw: () => number, mean: number): number => -Math.log(1 - draw()) * mean;
/** Nothing arrives for the first `length` ms of every `period`. */
const stall = (length: number, period: number): Path => (ms) => Math.max(0, length - ms % period);
const steady: Path = () => 0;
const jitter: Path = (_ms, draw) => draw() * 4;
const wifi: Path = (_ms, draw) => wait(draw, 2) + (draw() < 0.05 ? 20 : 0);
/** The path's own delay swings by 24 ms and back every 8 s, as Wi-Fi's does on the move. */
const swing: Path = (ms, draw) => 12 * (1 - Math.cos(ms * Math.PI / 4000)) + wait(draw, 1);
/** One in so many packets comes `late` ms late, and holds up those behind it. */
const resent = (share: number, late: number): Path => (_ms, draw) => (draw() < share ? late : 0);

/** One path with what it may cost. */
interface Case {
  name: string;
  path: Path;
  /** Render quanta the output device asks for at once. */
  block: number;
  /** Gaps in all streams together, at the most. */
  gaps: number;
  /** Mean milliseconds from capture to output, at the most. */
  delay: number;
  /** A packet's length in milliseconds, 10 unless given. */
  packet?: number;
  /** Millionths the client's sound clock runs fast. */
  drift?: number;
  /** Whether the application pauses 0.7 s of every 2.2. */
  pauses?: boolean;
}

/** What one stream cost. */
interface Cost {
  gaps: number;
  delay: number;
}

/** Whether the application plays at `ms`. */
const plays = (c: Case, ms: number): boolean => !c.pauses || ms % 2200 < 1500;

/**
 * Plays one stream. Its first channel is 1 throughout, so less is a gap or a
 * fade, and its second counts the samples, so what leaves tells when it was
 * captured.
 */
function play(c: Case, seed: number): Cost {
  const draw = random(seed);
  const frame = (c.packet ?? 10) * RATE / 1000;
  const block = c.block * QUANTUM;
  const phase = Math.floor(draw() * block);
  const messages: { at: number; data: Message }[] = [];
  let arrival = 0, sounding = false;
  for (let first = 0; first + frame <= SECONDS * RATE; first += frame) {
    const ms = (first + frame) * 1000 / RATE;
    arrival = Math.max(arrival, first + frame + phase + c.path(ms, draw) * RATE / 1000);
    const sound = plays(c, ms);
    if (!sound && !sounding) continue;
    const samples = new Float32Array(2 * frame);
    for (let i = 0; i < frame; i++) samples.set([sound ? 1 : 0.5, first + i], 2 * i);
    // The mark and the frame that ends a sound come together.
    if (!sound) messages.push({ at: arrival, data: { quiet: true } });
    messages.push({ at: arrival, data: { audioData: samples.buffer, quiet: !sound } });
    sounding = sound;
  }
  const processor = new Cls({ processorOptions: { channels: 2 } });
  const speed = 1 + (c.drift ?? 0) / 1e6;
  let next = 0, gaps = 0, dry = false, last = -1, delays = 0, heard = 0;
  for (let t = 0; t < SECONDS * RATE; t += QUANTUM) {
    const now = (t - t % block) / speed;
    clock = now * 1000 / RATE;
    for (; next < messages.length && messages[next].at <= now; next++) processor.port.onmessage?.({ data: messages[next].data });
    const out = [new Float32Array(QUANTUM), new Float32Array(QUANTUM)];
    processor.process([], [out], {});
    for (let i = 0; i < QUANTUM; i++) {
      if (out[0][i] === 1) {
        dry = false;
        last = out[1][i];
      } else if (out[0][i] < 0.5 && !dry && last >= 0 && plays(c, (last + 2 * frame) * 1000 / RATE)) {
        dry = true;
        gaps++;
      }
    }
    if (out[0][64] === 1) {
      delays += (t + 64) / speed - phase - out[1][64];
      heard++;
    }
  }
  return { gaps, delay: delays / heard * 1000 / RATE };
}

const CASES: Case[] = [
  { name: 'a steady path', path: steady, block: 4, gaps: 0, delay: 25 },
  { name: 'a steady path', path: steady, block: 8, gaps: 1, delay: 41 },
  { name: '4 ms of jitter', path: jitter, block: 4, gaps: 1, delay: 32 },
  { name: 'Wi-Fi jitter', path: wifi, block: 1, gaps: 9, delay: 51 },
  { name: 'Wi-Fi jitter', path: wifi, block: 4, gaps: 10, delay: 58 },
  { name: 'Wi-Fi jitter', path: wifi, block: 8, gaps: 10, delay: 64 },
  { name: 'a 30 ms stall every 4 s', path: stall(30, 4000), block: 4, gaps: 4, delay: 42 },
  { name: 'a 60 ms stall every 10 s', path: stall(60, 10000), block: 4, gaps: 53, delay: 56 },
  { name: 'a 15 ms stall every 23 s', path: stall(15, 23000), block: 4, gaps: 4, delay: 36 },
  { name: 'a 15 ms stall every 23 s', path: stall(15, 23000), block: 8, gaps: 4, delay: 47 },
  { name: 'Wi-Fi whose delay swings', path: swing, block: 4, gaps: 7, delay: 56 },
  { name: 'one packet in 333 resent, 45 ms late', path: resent(0.003, 45), block: 4, gaps: 20, delay: 66 },
  { name: 'one packet in 100 resent, 25 ms late', path: resent(0.01, 25), block: 4, gaps: 9, delay: 53 },
  { name: 'a sound clock 100 ppm fast', path: jitter, block: 4, drift: 100, gaps: 5, delay: 30 },
  { name: 'a sound clock 100 ppm slow', path: jitter, block: 4, drift: -100, gaps: 1, delay: 40 },
  { name: 'Wi-Fi jitter and pauses', path: wifi, block: 4, pauses: true, gaps: 10, delay: 59 },
  { name: 'a steady path, 5 ms packets', path: steady, block: 4, packet: 5, gaps: 1, delay: 20 },
  { name: 'Wi-Fi jitter, 5 ms packets', path: wifi, block: 4, packet: 5, gaps: 18, delay: 49 },
  { name: 'a steady path, 2.5 ms packets', path: steady, block: 4, packet: 2.5, gaps: 3, delay: 20 },
  { name: 'Wi-Fi jitter, 2.5 ms packets', path: wifi, block: 4, packet: 2.5, gaps: 15, delay: 47 },
];

let failed = 0;
for (const c of CASES) {
  const costs = SEEDS.map((seed) => play(c, seed));
  const gaps = costs.reduce((sum, cost) => sum + cost.gaps, 0);
  const delay = costs.reduce((sum, cost) => sum + cost.delay, 0) / costs.length;
  const ok = gaps <= c.gaps && delay <= c.delay;
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [audio-paths] ${c.name}, blocks of ${c.block * QUANTUM}: `
    + `${gaps} gaps of ${c.gaps}, ${delay.toFixed(1)} ms of ${c.delay}`);
}
console.log(`[audio-paths] ${CASES.length - failed} passed, ${failed} failed`);
process.exit(failed ? 1 : 0);
