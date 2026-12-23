/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The still screen's tiles lie over the video only where nothing changed
 * since they were read (lib/still-overlay.ts): a tile lands where it says, a
 * refresh's tiles land together once the one that ends it decoded, or a tile
 * of another refresh came or the server ended it, refreshes land in their order however they decode, a
 * tile sent in parts lands as one sent whole, a clear stamped later than a tile still decoding
 * clears its blocks again once it lands, a tile every block of which a later
 * clear reached is not decoded,
 * a reset drops a tile decoding across it, a server's that counts its stamps
 * from the beginning again included, and a tile of another frame size
 * starts the canvas over. The canvas is sized, put in the page and given a
 * context only by the first tile; it sits at the shown sink's box above it,
 * takes no pointer, and shows only while it holds a tile and a sink is shown. Over a `<video>` sink
 * that has presented no frame of its stream, tiles are drawn only once it presents one, and a
 * reset before that frame drops them. A tile decodes as an `ImageBitmap`, or as an `<img>` whose URL
 * is let go once decoded, or as a bitmap where the page refuses `blob:` images.
 * With worker decoding enabled, adjacent identical tiles share one bitmap
 * until their last draw. Each position honors its own clears, a reset drops
 * pending work, and a worker failure retries the shared decode on the page.
 * The script URL stays live until a reply or shutdown. An individual decode
 * failure and a full worker queue use the page for only the affected tile.
 * A virtual clock advances the timeout of a worker that never replies.
 * The canvas, its context, the decoder, the worker, and the observers are
 * stand-ins. The context keeps which tile covers each pixel.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { mock } from 'node:test';
import { createStillOverlay } from '../../web/selkies-web-core/lib/still-overlay.ts';
import { standIn, type StandIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [still-overlay] ${label}  ${JSON.stringify(detail)}`);
}

/** Which tile covers each pixel of the canvas, by the tag its bitmap carries. */
let owner: (string | null)[] = [];
let width = 0;
const canvas = {
    id: '', style: { display: '', cssText: '' }, parentElement: null as unknown,
    get width(): number { return width; },
    set width(w: number) { width = w; owner = []; },
    height: 0,
};
const paint = (x: number, y: number, w: number, h: number, tag: string | null): void => {
    for (let yy = y; yy < y + h; yy++) for (let xx = x; xx < x + w; xx++) owner[yy * width + xx] = tag;
};
const at = (x: number, y: number): string | null => owner[y * width + x] ?? null;
let draws = 0;
const context = {
    clearRect: (x: number, y: number, w: number, h: number): void => { paint(x, y, w, h, null); },
    drawImage: (bitmap: { tag: string; width: number; height: number }, x: number, y: number): void => {
        draws++;
        paint(x, y, bitmap.width, bitmap.height, bitmap.tag);
    },
};
let contexts = 0;
Object.assign(canvas, { getContext: () => { contexts++; return context; } });

/** The decodes asked for, settled by hand. */
const decodes: { tag: string; settle: () => void }[] = [];
let decoded = 0;
const container = {
    clientLeft: 0, clientTop: 0,
    appendChild: (): void => { canvas.parentElement = container; },
    getBoundingClientRect: () => ({ left: 10, top: 20 }),
};
const sink = {
    isConnected: true, parentElement: container,
    getBoundingClientRect: () => ({ left: 10, top: 60, width: 64, height: 32 }),
};
let sinkShown = true;
/** The stand-in for the `<video>` class, which the overlay tells its sinks apart by. */
class VideoStandIn {}
Object.assign(globalThis, {
    HTMLVideoElement: VideoStandIn,
    document: { createElement: () => canvas },
    getComputedStyle: () => ({ display: sinkShown ? 'block' : 'none', objectFit: 'contain', imageRendering: 'pixelated' }),
    ResizeObserver: class { observe(): void {} disconnect(): void {} },
    MutationObserver: class { observe(): void {} disconnect(): void {} },
    createImageBitmap: (blob: Blob): Promise<unknown> => new Promise((resolve) => {
        void blob.arrayBuffer().then((bytes) => {
            const [w, h, tag] = new TextDecoder().decode(bytes).split(',');
            decoded++;
            decodes.push({ tag, settle: () => { resolve({ tag, width: Number(w), height: Number(h), close: () => {} }); } });
        });
    }),
});

const overlay = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);

/** A `0x08` message: kind, stamp, the frame's size, then rectangles, then a tile's stand-in PNG. */
function message(kind: number, stamp: number, frame: [number, number], rects: number[][], png = ''): ArrayBuffer {
    const body = new TextEncoder().encode(png);
    const out = new DataView(new ArrayBuffer(10 + rects.length * 8 + body.length));
    out.setUint8(0, 8); out.setUint8(1, kind); out.setUint32(2, stamp); out.setUint16(6, frame[0]); out.setUint16(8, frame[1]);
    rects.flat().forEach((v, i) => { out.setUint16(10 + i * 2, v); });
    new Uint8Array(out.buffer).set(body, 10 + rects.length * 8);
    return out.buffer;
}
const FRAME: [number, number] = [64, 32];
const tile = (stamp: number, x: number, y: number, w: number, h: number, tag: string, more = false): ArrayBuffer =>
    message(more ? 3 : 0, stamp, FRAME, [[x, y, w, h]], `${w},${h},${tag}`);
const clear = (stamp: number, ...rects: number[][]): ArrayBuffer => message(1, stamp, FRAME, rects);
/** Lets the stand-in decoder see what was asked of it, then settles every decode. */
async function land(): Promise<void> {
    await new Promise((resolve) => setTimeout(resolve, 0));
    for (const d of decodes.splice(0)) d.settle();
    await new Promise((resolve) => setTimeout(resolve, 0));
}

overlay.receive(message(2, 1, FRAME, []));
check('a reset leaves the canvas unsized, out of the page and without a context until a tile comes',
    canvas.width === 0 && canvas.parentElement === null && contexts === 0, { width: canvas.width, contexts });

overlay.receive(tile(2, 0, 0, 32, 16, 'a'));
await land();
check('a tile lands where it says', at(0, 0) === 'a' && at(31, 15) === 'a' && at(32, 0) === null, [at(0, 0), at(31, 15), at(32, 0)]);
check('the first tile gives the canvas its context, sizes it for the frame and shows it at the sink\'s box', contexts === 1 && canvas.width === 64 && canvas.height === 32
    && canvas.parentElement === container && canvas.style.cssText.includes('display:block')
    && canvas.style.cssText.includes('left:0px') && canvas.style.cssText.includes('top:40px')
    && canvas.style.cssText.includes('width:64px') && canvas.style.cssText.includes('object-fit:contain')
    && canvas.style.cssText.includes('image-rendering:pixelated') && canvas.style.cssText.includes('pointer-events:none')
    && canvas.style.cssText.includes('z-index:2'), canvas.style.cssText);

overlay.receive(clear(3, [16, 0, 16, 16]));
check('a clear takes the tile off the blocks it names', at(15, 0) === 'a' && at(16, 0) === null, [at(15, 0), at(16, 0)]);

overlay.receive(tile(4, 32, 0, 32, 32, 'b'));
await new Promise((resolve) => setTimeout(resolve, 0));
overlay.receive(clear(5, [48, 16, 16, 16]));
await land();
check('a clear stamped later than a tile still decoding clears its blocks again once it lands',
    at(32, 0) === 'b' && at(47, 31) === 'b' && at(48, 16) === null && at(63, 31) === null, [at(32, 0), at(47, 31), at(48, 16), at(63, 31)]);

const before = decoded;
overlay.receive(tile(4, 48, 16, 16, 16, 'stale'));
await land();
check('a tile every block of which a later clear reached is not decoded', decoded === before && at(48, 16) === null, decoded - before);

overlay.receive(tile(7, 0, 16, 16, 16, 'r1', true));
overlay.receive(tile(7, 16, 16, 16, 16, 'r2', true));
await land();
const early = [at(0, 16), at(16, 16)];
overlay.receive(tile(7, 48, 16, 16, 16, 'r3'));
await new Promise((resolve) => setTimeout(resolve, 0));
decodes.reverse();
await land();
check('a refresh\'s tiles are drawn together once the tile that ends it decoded, in whatever order they decoded',
    early.every((t) => t === null) && at(0, 16) === 'r1' && at(16, 16) === 'r2' && at(48, 16) === 'r3', [early, at(0, 16), at(16, 16), at(48, 16)]);

overlay.receive(tile(8, 16, 0, 16, 16, 'e1', true));
overlay.receive(tile(9, 32, 0, 16, 16, 'e2'));
await land();
check('a tile of another refresh ends the one whose last tile never came', at(16, 0) === 'e1' && at(32, 0) === 'e2', [at(16, 0), at(32, 0)]);

overlay.receive(tile(10, 0, 0, 64, 16, 'old'));
await new Promise((resolve) => setTimeout(resolve, 0));
overlay.receive(clear(11, [0, 0, 16, 16]));
overlay.receive(tile(12, 0, 0, 16, 16, 'new'));
await new Promise((resolve) => setTimeout(resolve, 0));
decodes.pop()?.settle();
await new Promise((resolve) => setTimeout(resolve, 0));
await land();
check('a refresh decoded before the one ahead of it is drawn after it', at(0, 0) === 'new' && at(16, 0) === 'old', [at(0, 0), at(16, 0)]);

/** The messages that carry `whole` in parts of `size` bytes. */
const parts = (whole: ArrayBuffer, size: number): ArrayBuffer[] => {
    const out: ArrayBuffer[] = [];
    for (let o = 0; o < whole.byteLength; o += size) {
        const body = new Uint8Array(whole.slice(o, o + size));
        const part = new Uint8Array(3 + body.length);
        part.set([8, 4, (o === 0 ? 1 : 0) | (o + size >= whole.byteLength ? 2 : 0)]);
        part.set(body, 3);
        out.push(part.buffer);
    }
    return out;
};
const asked0 = decoded;
overlay.receive(parts(tile(13, 0, 0, 16, 16, 'cut'), 9)[0]);
for (const p of parts(tile(13, 16, 0, 16, 16, 'p1', true), 9)) overlay.receive(p);
await land();
check('a tile in parts waits for the rest of its refresh, and a first part drops an unfinished message', decoded === asked0 + 1 && at(16, 0) === 'old', [decoded - asked0, at(16, 0)]);
const end = new DataView(new ArrayBuffer(6));
end.setUint8(0, 8); end.setUint8(1, 5); end.setUint32(2, 13);
overlay.receive(end.buffer);
await land();
check('and is drawn once the server ends the refresh without its last tile', at(16, 0) === 'p1', at(16, 0));

// A server started anew counts its stamps from the beginning again.
overlay.receive(tile(6, 0, 16, 16, 16, 'c'));
await new Promise((resolve) => setTimeout(resolve, 0));
overlay.receive(message(2, 1, FRAME, []));
await land();
check('a reset drops what was shown and a tile decoding across it, whatever their stamps', at(0, 0) === null && at(0, 16) === null && at(32, 0) === null, [at(0, 0), at(0, 16)]);

overlay.receive(message(0, 2, [128, 64], [[0, 0, 16, 16]], '16,16,d'));
await land();
check('a tile of another frame size starts the canvas over at that size', canvas.width === 128 && canvas.height === 64 && at(0, 0) === 'd', [canvas.width, canvas.height, at(0, 0)]);

overlay.receive(message(1, 3, [128, 64], [[0, 0, 16, 16]]));
check('the canvas hides once a clear took its last tile off', canvas.style.cssText.includes('display:none'), canvas.style.cssText);

sinkShown = false;
overlay.reset();
check('with no sink shown the canvas hides', canvas.style.display === 'none' || canvas.style.cssText.includes('display:none'), canvas.style);

sinkShown = true;
/** The video's frame callbacks asked for, called by hand as it presents, and the frames it presented. */
const frames: (() => void)[] = [];
let presentedFrames = 0;
const video = Object.assign(new VideoStandIn(), {
    isConnected: true, parentElement: container,
    getBoundingClientRect: () => ({ left: 10, top: 60, width: 64, height: 32 }),
    requestVideoFrameCallback: (callback: () => void): number => frames.push(callback),
    getVideoPlaybackQuality: () => ({ totalVideoFrames: presentedFrames }),
});
const overVideo = createStillOverlay(() => [standIn<HTMLElement>(video)], true);
overVideo.receive(message(2, 1, FRAME, []));
const asked = decoded;
overVideo.receive(tile(2, 0, 0, 16, 16, 'v'));
await land();
check('over a <video> that presented no frame yet, a tile waits for its first', decoded === asked && at(0, 0) === null, decoded - asked);
presentedFrames++;
for (const presented of frames.splice(0)) presented();
await land();
check('and is drawn once the video presents it', at(0, 0) === 'v', at(0, 0));

overVideo.receive(message(2, 3, FRAME, []));
overVideo.receive(tile(4, 16, 0, 16, 16, 'w'));
await land();
check('once the video presents, a tile after a reset is drawn at once', at(16, 0) === 'w' && frames.length === 0, [at(16, 0), frames.length]);

presentedFrames = 0;
overVideo.receive(message(2, 5, FRAME, []));
overVideo.receive(tile(6, 32, 0, 16, 16, 'x'));
overVideo.receive(message(2, 7, FRAME, []));
presentedFrames++;
for (const presented of frames.splice(0)) presented();
await land();
check('a reset before that first frame drops the tiles waiting for it', at(32, 0) === null, at(32, 0));

/** The blobs behind the object URLs given out, until revoked. */
const urls = new Map<string, Blob>();
let urlSerial = 0;
const revoked: string[] = [];
/** Whether the page's policy refuses `blob:` images, failing every `<img>` decode. */
let refuseBlobImages = false;
/** The stand-in `<img>`: its decode reads the tile's stand-in PNG, settled by hand. */
class ImageStandIn {
    src = '';
    tag = '';
    width = 0;
    height = 0;
    decode(): Promise<void> {
        const blob = refuseBlobImages ? undefined : urls.get(this.src);
        return new Promise((resolve, reject) => {
            if (!blob) { reject(new Error('no such URL')); return; }
            void blob.arrayBuffer().then((bytes) => {
                const [w, h, tag] = new TextDecoder().decode(bytes).split(',');
                decodes.push({ tag, settle: () => { Object.assign(this, { tag, width: Number(w), height: Number(h) }); resolve(); } });
            });
        });
    }
}
Object.assign(globalThis, { Image: ImageStandIn });
Object.assign(URL, {
    createObjectURL: (blob: Blob): string => { const url = `blob:${++urlSerial}`; urls.set(url, blob); return url; },
    revokeObjectURL: (url: string): void => { revoked.push(url); urls.delete(url); },
});
const overImages = createStillOverlay(() => [standIn<HTMLElement>(sink)], false);
overImages.receive(message(2, 1, FRAME, []));
const bitmapsBefore = decoded;
overImages.receive(tile(2, 0, 16, 16, 16, 'i'));
await land();
check('without bitmaps a tile is drawn as an <img> once decoded, and its URL let go', at(0, 16) === 'i' && decoded === bitmapsBefore && urls.size === 0,
    [at(0, 16), decoded - bitmapsBefore, urls.size]);

refuseBlobImages = true;
overImages.receive(tile(3, 16, 16, 16, 16, 'j'));
await land();
await land();
check('where the page refuses blob: images, the tile is drawn as a bitmap instead', at(16, 16) === 'j' && decoded === bitmapsBefore + 1 && urls.size === 0,
    [at(16, 16), decoded - bitmapsBefore, urls.size]);

/** The workers the overlay started, newest last. */
const workers: TileWorker[] = [];
/** A successful reply hands the page one bitmap whose dimensions go to zero on close. */
class TileWorker implements StandIn<Worker> {
    onmessage: ((event: StandIn<MessageEvent<{ id: number; bitmap?: ImageBitmap }>>) => void) | null = null;
    onerror: ((event: StandIn<ErrorEvent>) => void) | null = null;
    replies: ((failedDecode?: boolean) => void)[] = [];
    closed = 0;
    stopped = false;
    readonly url: string;
    constructor(url: string) { this.url = url; workers.push(this); }
    /** Holds each reply until the check releases it, even across a reset. */
    postMessage({ id, png }: { id: number; png: Uint8Array }): void {
        const [w, h, tag] = new TextDecoder().decode(png).split(',');
        const bitmap = { tag, width: Number(w), height: Number(h), close: (): void => {
            bitmap.width = bitmap.height = 0;
            this.closed++;
        } };
        this.replies.push((failedDecode) => this.onmessage?.({ data: failedDecode ? { id } : { id, bitmap } }));
    }
    terminate(): void { this.stopped = true; }
}
Object.assign(globalThis, { Worker: TileWorker });
const byDefault = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);
byDefault.receive(tile(1, 0, 0, 16, 16, 'local'));
await land();
check('bitmap decoding stays on the page by default', workers.length === 0 && at(0, 0) === 'local');
byDefault.reset();

Object.assign(globalThis, { location: { search: '?still_worker=true' } });
const inWorker = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);
inWorker.receive(message(2, 1, FRAME, []));
inWorker.receive(tile(2, 0, 0, 32, 16, 'pair', true));
inWorker.receive(tile(2, 32, 0, 32, 16, 'pair'));
const first = workers[0];
check('the worker script URL stays live until the first reply', urls.has(first.url));
inWorker.receive(clear(3, [48, 0, 16, 16]));
first.replies[0]();
check('the first reply releases the worker script URL', !urls.has(first.url));
await land();
check('one bitmap serves both positions, honors a partial clear, and closes once after both draws',
    first.replies.length === 1 && first.closed === 1 && at(0, 0) === 'pair' && at(47, 0) === 'pair' && at(48, 0) === null);

const drawnBefore = draws;
inWorker.receive(tile(4, 0, 0, 32, 16, 'pair'));
inWorker.receive(clear(5, [0, 0, 32, 16]));
check('a clear takes effect while the next decode is pending', at(0, 0) === null && at(32, 0) === 'pair');
first.replies[1]();
await land();
check('a fully cleared tile closes without drawing', draws === drawnBefore && first.closed === 2 && at(0, 0) === null);

inWorker.receive(tile(6, 0, 0, 16, 16, 'late'));
inWorker.reset();
inWorker.receive(tile(1, 0, 16, 16, 16, 'fresh'));
workers[1].replies[0]();
await land();
check('a reset stops the old worker and releases the next refresh without its pending reply',
    first.stopped && at(0, 16) === 'fresh');
first.replies[2]();
await land();
check('a late reply closes without painting over the new generation', first.closed === 3 && at(0, 0) === null);

const localBefore = decoded;
inWorker.receive(tile(2, 0, 0, 32, 16, 'retry', true));
inWorker.receive(tile(2, 32, 0, 32, 16, 'retry'));
workers[1].onerror?.({});
await land();
check('worker failure retries a shared decode once on the page', workers[1].stopped && decoded === localBefore + 1
    && at(0, 0) === 'retry' && at(63, 0) === 'retry' && urls.size === 0);
inWorker.reset();

/** Include a repeated 4K RGB strip, the size limit, a last-byte change, and two over the limit. */
const bounded = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);
const tags = ['a'.repeat(1043), 'a'.repeat(1043), 'b'.repeat(2042), 'b'.repeat(2042),
    'b'.repeat(2041) + 'c', 'd'.repeat(2043), 'd'.repeat(2043)];
for (const [i, tag] of tags.entries()) bounded.receive(tile(1, 0, 0, 16, 16, tag, i < tags.length - 1));
const batch = workers[2];
for (const reply of batch.replies.reverse()) reply();
await land();
check('reuse includes 1,049 and 2,048 bytes, compares the last byte, and excludes 2,049 bytes',
    batch.replies.length === 5 && batch.closed === 5 && at(0, 0) === tags.at(-1), batch.replies.length);
bounded.reset();

const recovery = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);
recovery.receive(tile(1, 0, 0, 16, 16, 'canceled'));
const canceled = workers[3];
recovery.reset();
check('reset releases the script URL even before the first reply', canceled.stopped && !urls.has(canceled.url));
const beforeMiss = decoded;
recovery.receive(tile(1, 0, 0, 16, 16, 'miss', true));
recovery.receive(tile(1, 16, 0, 16, 16, 'hit'));
const next = workers[4];
canceled.replies[0]();
canceled.onerror?.({});
check('a late reply and error cannot release the new script or stop its worker',
    canceled.closed === 1 && urls.has(next.url) && !next.stopped);
next.replies[0](true);
await land();
check('a reply without a bitmap releases the URL and retries only that tile while the refresh waits',
    !urls.has(next.url) && decoded === beforeMiss + 1 && at(0, 0) === null);
next.replies[1]();
await land();
check('both positions land together after the other worker reply',
    at(0, 0) === 'miss' && at(16, 0) === 'hit' && next.closed === 1 && !next.stopped);

const beforeOverflow = decoded;
for (let i = 0; i < 160; i++) recovery.receive(tile(2, 0, 0, 16, 16, String(i), true));
recovery.receive(tile(2, 16, 0, 16, 16, 'overflow'));
await land();
check('the 161st pending decode alone uses the page and waits for its refresh',
    next.replies.length === 2 + 160 && decoded === beforeOverflow + 1 && at(16, 0) === 'hit');
for (const reply of next.replies.slice(2).reverse()) reply();
await land();
check('overflow preserves draw order and the worker results close once',
    at(0, 0) === '159' && at(16, 0) === 'overflow' && next.closed === 161);
recovery.reset();
recovery.receive(tile(1, 0, 0, 16, 16, 'error'));
const broken = workers[5];
broken.onerror?.({});
await land();
check('an error before the first reply releases the script and falls back', broken.stopped && !urls.has(broken.url) && at(0, 0) === 'error');
recovery.reset();

const stalled = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);
const beforeTimeout = decoded;
mock.timers.enable({ apis: ['setTimeout'] });
stalled.receive(tile(1, 0, 0, 16, 16, 'left', true));
stalled.receive(tile(1, 16, 0, 16, 16, 'right'));
const silent = workers[6];
mock.timers.tick(1999);
check('a worker that has yet to reply keeps its script until the deadline', !silent.stopped && urls.has(silent.url));
mock.timers.tick(1);
mock.timers.reset();
await land();
check('at two seconds the page retries both pending requests once and the worker stops',
    silent.stopped && !urls.has(silent.url) && decoded === beforeTimeout + 2 && at(0, 0) === 'left' && at(16, 0) === 'right');
stalled.receive(tile(2, 0, 0, 16, 16, 'page'));
await land();
check('after a timeout the page handles later refreshes without restarting the worker',
    workers.at(-1) === silent && decoded === beforeTimeout + 3 && at(0, 0) === 'page');
stalled.reset();
check('each worker script URL was released exactly once', workers.every(({ url }) => revoked.filter((u) => u === url).length === 1)
    && urls.size === 0);

const beforeThrow = revoked.length;
Object.assign(globalThis, { Worker: class {
    constructor() { throw new DOMException('Worker creation refused', 'SecurityError'); }
} });
const refused = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);
refused.receive(tile(1, 0, 0, 16, 16, 'refused'));
await land();
check('a worker constructor that throws releases its script once and uses the page decoder',
    urls.size === 0 && revoked.length === beforeThrow + 1 && at(0, 0) === 'refused');
refused.reset();

process.exit(failed ? 1 : 0);
