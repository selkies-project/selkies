/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * JPEG stripes in the video worker, driven as plain logic.
 *
 * The worker source the WebSockets core starts runs over a stand-in canvas and
 * image decoder whose decodes land when the audit says, so it is pinned that a
 * decode still in flight as the stream leaves JPEG is let go without a trace:
 * nothing of it is drawn, no timer waits on it, and back on JPEG a lone stripe
 * is presented with no later frame to push it out. Frame ids start over with a
 * stream, so a row's order is its arrival's: a restarted stream's low ids are
 * drawn, whatever of the old one came before them, and a decode that lands
 * after a newer one of its row is not. Rows the page took before the worker
 * read the wire are drawn where the wire has brought none, and acknowledged by
 * the newest of their ids until it brings a frame.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { CORE, post, readSource, startWorker, workerSource, type WorkerScope } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [worker-stripes] ${label}  ${JSON.stringify(detail)}`);
}

/** The canvas the page hands over, and the worker's own back-buffer. */
class FakeCanvas {
  width: number;
  height: number;
  draws = 0;
  constructor(width = 0, height = 0) { this.width = width; this.height = height; }
  addEventListener(): void {}
  removeEventListener(): void {}
  getContext(): object {
    return { isContextLost: (): boolean => false, drawImage: (_image: unknown, _x: number, y: number): void => {
      this.draws++;
      if (this !== screen) drawnAt.push(y);
    } };
  }
}

/** Where each stripe was drawn on the back-buffer. */
const drawnAt: number[] = [];

/** Decodes the audit holds back, and whether it does. */
const held: (() => void)[] = [];
let hold = false;
let open = 0;

class FakeImageDecoder {
  decode(): Promise<object> {
    return new Promise((resolve) => {
      const land = (): void => {
        open++;
        resolve({ image: { displayWidth: 64, displayHeight: 64, close: (): void => { open--; } } });
      };
      if (hold) held.push(land); else land();
    });
  }
  close(): void {}
}

let armed = 0;
const later = globalThis.setTimeout;
Object.assign(globalThis, {
  OffscreenCanvas: FakeCanvas, ImageDecoder: FakeImageDecoder,
  setTimeout: (fn: () => void, ms: number) => { armed++; return later(fn, ms); },
});
const wait = (ms: number): Promise<void> => new Promise((resolve) => { later(resolve, ms); });

const scope: WorkerScope = { postMessage: () => {}, onmessage: null };
startWorker(workerSource(readSource(CORE), 'VIDEO_WORKER_SRC'), 'video-worker.js', scope);

/** The socket worker's line in, and the frame ids presented over it. */
const presented: unknown[] = [];
interface Port { postMessage: (m: { presentedId: number }) => void; onmessage: ((ev: { data: unknown }) => void) | null }
const wire = (gen: number): Port => {
  const port: Port = { postMessage: (m) => presented.push(m.presentedId), onmessage: null };
  post(scope, { type: 'wireIn', port, gen });
  return port;
};
const screen = new FakeCanvas(64, 128);
post(scope, { canvas: screen });
const port = wire(1);
post(scope, { type: 'wireGeom', w: 64, h: 128 });
post(scope, { type: 'wireMode', striped: true, codec: null });

/** One stripe of frame `id` at row `y`, off the wire. */
function stripe(on: Port, id: number, y: number): void {
  on.onmessage?.({ data: new Uint8Array([3, 0, id >> 8, id & 255, y >> 8, y & 255, 1, 2]).buffer });
}
/** A frame of both rows, and the time its decodes take to land. */
async function frame(on: Port, id: number): Promise<void> {
  stripe(on, id, 0);
  stripe(on, id, 64);
  await wait(20);
}

await frame(port, 100);
check('a frame is presented as its last row lands', JSON.stringify(presented) === '[100]', presented);

hold = true;
stripe(port, 101, 0);
stripe(port, 101, 64);
post(scope, { type: 'wireMode', striped: false, codec: 'h264' });
hold = false;
presented.length = 0;
const draws = screen.draws;
for (const land of held.splice(0)) land();
await wait(20);
check('a decode that lands after JPEG ended is closed and not shown', presented.length === 0 && screen.draws === draws && open === 0,
  { presented, drawn: screen.draws - draws, open });
armed = 0;
await wait(200);
check('and leaves no timer running', armed === 0, armed);

post(scope, { type: 'wireMode', striped: true, codec: null });
presented.length = 0;
stripe(port, 200, 0);
await wait(300);
check('back on JPEG, one stripe and then a still screen is presented', JSON.stringify(presented) === '[200]', presented);

await frame(port, 220);
presented.length = 0;
for (let id = 0; id < 3; id++) await frame(port, id);
check('a restarted stream is shown from its first frame', JSON.stringify(presented) === '[0,1,2]', presented);

hold = true;
stripe(port, 3, 0);
hold = false;
stripe(port, 0, 0);
await wait(20);
presented.length = 0;
const before = screen.draws;
for (const land of held.splice(0)) land();
await wait(20);
check('a row that lands after a newer one of its place is dropped', open === 0 && !presented.includes(3), { presented, drawn: screen.draws - before, open });

await frame(port, 230);
presented.length = 0;
await frame(wire(2), 5);
check('a new socket is shown from its first frame', JSON.stringify(presented) === '[5]', presented);

/** What the page hands over: one stripe's message. */
function handOver(id: number, y: number): void {
  post(scope, { type: 'stripe', buffer: new Uint8Array([3, 0, id >> 8, id & 255, y >> 8, y & 255, 1, 2]).buffer });
}
/** A worker back from the video codec, reading a socket of its own. */
function startOver(gen: number): Port {
  post(scope, { type: 'wireMode', striped: false, codec: 'h264' });
  post(scope, { type: 'wireMode', striped: true, codec: null });
  presented.length = 0;
  drawnAt.length = 0;
  return wire(gen);
}
const early = startOver(3);
handOver(8, 0);
handOver(0, 64);
await wait(20);
check('rows the page hands over are shown, by the newest of their ids', JSON.stringify([presented, [...drawnAt].sort()]) === '[[8],[0,64]]', { presented, drawnAt });
await frame(early, 9);
check('and the wire goes on from them', presented.at(-1) === 9, presented);

const late = startOver(4);
stripe(late, 9, 0);
handOver(8, 0);
handOver(0, 64);
await wait(20);
check('a row the wire has brought is not drawn over', JSON.stringify([...drawnAt].sort()) === '[0,64]' && presented.every((id) => id === 9), { presented, drawnAt });

console.log(`[worker-stripes] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
