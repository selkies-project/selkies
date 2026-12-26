/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * JPEG stripes the page decodes itself, where the video worker does not: the
 * WebSockets core's `decodeAndQueueJpegStripe` and `paintVideoFrame` over a
 * decoder that lands when the audit says and a screen of two rows.
 *
 * Pinned: a row is not drawn over by a stripe that arrived before the one it
 * shows, and shows a new stream from its first frame, whose ids start over,
 * also where a decode of the last stream lands after the reset between them.
 * The race for the fastest decode leaves the `<img>` out where a worker
 * composites the stripes, as an element cannot be handed to it: each stripe
 * would be lost.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import vm from 'node:vm';

import { fields } from '../../web/selkies-web-core/lib/narrow.ts';
import { bind, CORE, declaration, readSource } from './core_source.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, got: unknown, want: unknown): void {
  const ok = JSON.stringify(got) === JSON.stringify(want);
  if (!ok) failed++;
  console.log(`${ok ? 'PASS' : 'FAIL'}  [page-stripes] ${label}  ${JSON.stringify(ok ? got : { got, want })}`);
}

/** What each row shows, by its offset. */
const screen: Record<number, string> = {};
/** The decodes begun and not landed, by the picture each holds. */
const decoding = new Map<string, () => void>();

const core = readSource(CORE);
const load: unknown = vm.runInThisContext(`(function (screen, decoding) {
  const window = { devicePixelRatio: 1 }, canvas = { width: 64, height: 32 }, canvasContext = {};
  const isSharedMode = false, mstgActive = false, videoWorkerActive = false, USE_OFFSCREEN_WORKER = false, currentEncoderMode = 'jpeg', streamStarted = true;
  const stripeClock = { settled: () => true }, streamStats = { open: false }, jpegStripesTaken = new Set();
  const stripeCompositeBegin = () => true, stripeCompositePresent = () => {}, schedulePaintVideoFrame = () => {};
  const stripeCompositeDraw = (image, y) => { screen[y] = image.name; };
  const jpegRoute = 'audit', JPEG_ROUTES = { audit: (name) => new Promise((land) => { decoding.set(name, () => land({ name, height: 16, width: 64, close: () => {} })); }) };
  let jpegStripeRenderQueue = [], jpegStripeDecodesPending = 0, jpegStripesArrived = 0, lastDrawnJpegStripe = {};
  let stripePendingFrameId = null, stripePendingDirty = false, compositeArrival = -Infinity;
  async ${declaration(core, 'decodeAndQueueJpegStripe')}
  ${declaration(core, 'paintVideoFrame')}
  ${declaration(core, 'cleanupJpegStripeQueue')}
  return { stripe: decodeAndQueueJpegStripe, paint: paintVideoFrame, reset: cleanupJpegStripeQueue };
})`);
if (typeof load !== 'function') throw new Error('the core decodes no stripes');
const { stripe, paint, reset } = fields(Reflect.apply(load, undefined, [screen, decoding]));

/** Calls one of the core's functions. */
function call(fn: unknown, ...args: unknown[]): void {
  if (typeof fn !== 'function') throw new Error('the core decodes no stripes');
  Reflect.apply(fn, undefined, args);
}

/** A stripe off the wire, its decode begun. */
const arrive = (picture: string, frameId: number, y: number): void => { call(stripe, y, picture, frameId, Number.NaN); };

/** The decodes of these pictures land, and the page paints. */
async function land(...pictures: string[]): Promise<void> {
  for (const picture of pictures) decoding.get(picture)?.();
  await new Promise((resolve) => { setImmediate(resolve); });
  call(paint);
}

arrive('old top', 199, 0);
arrive('old bottom', 199, 16);
await land('old top', 'old bottom');
check('a frame is shown', screen, { 0: 'old top', 16: 'old bottom' });

arrive('older', 200, 0);
arrive('newer', 201, 0);
await land('newer');
await land('older');
check('a stripe that lands after a later one of its row is not drawn', screen[0], 'newer');

arrive('straggler', 202, 16);
call(reset);
arrive('new top', 0, 0);
arrive('new bottom', 0, 16);
await land('straggler');
await land('new top', 'new bottom');
check('a new stream is shown from its first frame', screen, { 0: 'new top', 16: 'new bottom' });

/** The route the core's race settles on where the `<img>` is the fastest. */
function route(worker: boolean): unknown {
  const takes = (ms: number) => (): Promise<object> => new Promise((land) => { setTimeout(() => { land({ close: () => {} }); }, ms); });
  const context = { fillRect: () => {}, beginPath: () => {}, moveTo: () => {}, lineTo: () => {}, stroke: () => {}, drawImage: () => {} };
  const settle = bind(`async ${declaration(core, 'settleJpegRoute')}`, {
    JPEG_ROUTES: { bitmap: takes(30), img: takes(1) },
    ImageDecoder: undefined, createImageBitmap: () => {}, Image: class {},
    ensureStripeWorker: () => worker,
    uniqueJpeg: (jpeg: ArrayBuffer) => jpeg,
    document: { createElement: () => ({ getContext: () => context, toBlob: (done: BlobCallback) => { done(new Blob(['jpeg'])); } }) },
  });
  return settle();
}

check('the fastest decode is an element, and the page composites', await route(false), 'img');
check('the fastest decode is an element, and a worker composites', await route(true), 'bitmap');

console.log(`[page-stripes] ${failed ? 'FAILED' : 'OK'}`);
process.exit(failed ? 1 : 0);
