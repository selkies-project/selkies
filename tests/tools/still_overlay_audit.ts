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
 * clear reached is not decoded, even across a wrap of the frame counter,
 * a reset drops a tile decoding across it, a server's that counts its stamps
 * from the beginning again included, and a tile of another frame size
 * starts the canvas over. The canvas is sized, put in the page and given a
 * context only by the first tile; it sits at the shown sink's box above it,
 * takes no pointer, and shows only while it holds a tile and a sink is shown. Over a `<video>` sink
 * that has presented no frame of its stream, tiles and their refresh ends wait until it presents
 * one, and a reset before that frame drops both. A tile decodes as an `ImageBitmap`, or as an `<img>` whose URL
 * is let go once decoded, or as a bitmap where the page refuses `blob:` images.
 * Adjacent identical tiles decoded as bitmaps share one until their last
 * draw, and one that failed is not shared further. Each position honors its
 * own clears. The canvas, its context, the decoder, and the observers are
 * stand-ins. The context keeps which tile covers each pixel.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */
import { createStillOverlay } from '../../web/selkies-web-core/lib/still-overlay.ts';
import { standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [still-overlay] ${label}  ${JSON.stringify(detail)}`);
}

/** Which tile covers each pixel of the canvas, by the tag its bitmap carries. */
let owner: (string | null)[] = [];
let width = 0;
/** What the canvas' context is told of, and whether it is lost. */
const events = new EventTarget();
let lost = false;
let told = 0;
const canvas = {
    addEventListener: events.addEventListener.bind(events), removeEventListener: events.removeEventListener.bind(events),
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
    isContextLost: (): boolean => lost,
    drawImage: (bitmap: { tag: string; width: number; height: number }, x: number, y: number): void => {
        if (lost) return;
        draws++;
        paint(x, y, bitmap.width, bitmap.height, bitmap.tag);
    },
};
let contexts = 0;
Object.assign(canvas, { getContext: () => { contexts++; return context; } });

/** The decodes asked for, settled by hand. */
const decodes: { tag: string; settle: () => void; fail: () => void }[] = [];
let decoded = 0;
let closed = 0;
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
    document: { createElement: () => canvas, hidden: false, addEventListener: (): void => {} },
    getComputedStyle: () => ({ display: sinkShown ? 'block' : 'none', objectFit: 'contain', imageRendering: 'pixelated' }),
    ResizeObserver: class { observe(): void {} disconnect(): void {} },
    MutationObserver: class { observe(): void {} disconnect(): void {} },
    createImageBitmap: (blob: Blob): Promise<unknown> => new Promise((resolve, reject) => {
        void blob.arrayBuffer().then((bytes) => {
            const [w, h, tag] = new TextDecoder().decode(bytes).split(',');
            decoded++;
            const bitmap = { tag, width: Number(w), height: Number(h), close: (): void => {
                bitmap.width = bitmap.height = 0;
                closed++;
            } };
            decodes.push({ tag, settle: () => resolve(bitmap), fail: () => reject(new Error('decode failed')) });
        });
    }),
});

const overlay = createStillOverlay(() => [standIn<HTMLElement>(sink)], true, () => { told++; });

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
const end = (stamp: number): ArrayBuffer => {
    const out = new DataView(new ArrayBuffer(6));
    out.setUint8(0, 8); out.setUint8(1, 5); out.setUint32(2, stamp);
    return out.buffer;
};
overlay.receive(end(13));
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

presentedFrames = 0;
overVideo.receive(message(2, 8, FRAME, []));
const beforeFrame = decoded;
overVideo.receive(tile(9, 0, 0, 32, 16, 'pending', true));
overVideo.receive(clear(10, [16, 0, 16, 16]));
overVideo.receive(end(9));
await land();
check('a server end before the first frame keeps the refresh waiting', decoded === beforeFrame && at(0, 0) === null, decoded - beforeFrame);
presentedFrames++;
for (const presented of frames.splice(0)) presented();
await land();
check('the first frame releases the ended refresh with the cleared blocks still clear',
    at(0, 0) === 'pending' && at(16, 0) === null, [at(0, 0), at(16, 0)]);

presentedFrames = 0;
overVideo.receive(message(2, 11, FRAME, []));
overVideo.receive(tile(12, 0, 0, 16, 16, 'discard', true));
overVideo.receive(end(12));
overVideo.receive(message(2, 13, FRAME, []));
overVideo.receive(tile(14, 16, 0, 16, 16, 'next', true));
overVideo.receive(end(12));
presentedFrames++;
for (const presented of frames.splice(0)) presented();
await land();
check('a reset drops a waiting refresh and a late end cannot flush another one',
    at(0, 0) === null && at(16, 0) === null, [at(0, 0), at(16, 0)]);
overVideo.receive(end(14));
await land();
check('only the matching end releases the new refresh', at(16, 0) === 'next', at(16, 0));

/** The blobs behind the object URLs given out, until revoked. */
const urls = new Map<string, Blob>();
let urlSerial = 0;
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
                decodes.push({
                    tag,
                    settle: () => { Object.assign(this, { tag, width: Number(w), height: Number(h) }); resolve(); },
                    fail: () => reject(new Error('decode failed')),
                });
            });
        });
    }
}
Object.assign(globalThis, { Image: ImageStandIn });
Object.assign(URL, {
    createObjectURL: (blob: Blob): string => { const url = `blob:${++urlSerial}`; urls.set(url, blob); return url; },
    revokeObjectURL: (url: string): void => { urls.delete(url); },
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

const inPage = createStillOverlay(() => [standIn<HTMLElement>(sink)], true);
const pageStart = { decoded, closed, draws, urlSerial };
inPage.receive(tile(1, 0, 0, 32, 16, 'same', true));
inPage.receive(tile(1, 32, 0, 32, 16, 'same', true));
inPage.receive(clear(2, [0, 0, 32, 16], [48, 0, 16, 16]));
await land();
check('page reuse waits for the end with one decode and creates no object URL',
    decoded === pageStart.decoded + 1 && closed === pageStart.closed && draws === pageStart.draws
    && urlSerial === pageStart.urlSerial);
inPage.receive(end(1));
await land();
check('the remaining position draws before the shared page bitmap closes once',
    at(0, 0) === null && at(32, 0) === 'same' && at(48, 0) === null && draws === pageStart.draws + 1
    && closed === pageStart.closed + 1);
inPage.receive(tile(3, 0, 0, 32, 16, 'same', true));
inPage.receive(tile(3, 32, 0, 32, 16, 'same'));
inPage.reset();
await land();
check('a new refresh decodes again and reset closes its shared page bitmap without a draw',
    decoded === pageStart.decoded + 2 && closed === pageStart.closed + 2 && draws === pageStart.draws + 1 && at(32, 0) === null);

const pageBound = decoded;
const limit = 'p'.repeat(2042);
const samples = [limit, limit, limit.slice(1) + 'q', limit + 'r', limit + 'r'];
for (const [i, tag] of samples.entries()) inPage.receive(tile(1, 0, 0, 16, 16, tag, i < samples.length - 1));
await land();
check('page reuse compares all 2,048 bytes and never shares an oversized PNG',
    decoded === pageBound + 4 && at(0, 0) === samples.at(-1));
const afterLimit = decoded;
inPage.receive(tile(2, 0, 0, 16, 16, 'x', true));
inPage.receive(tile(2, 16, 0, 16, 16, 'y', true));
inPage.receive(tile(2, 32, 0, 16, 16, 'x', true));
inPage.receive(tile(3, 48, 0, 16, 16, 'x'));
await land();
check('page reuse ends on a different PNG or a new stamp even without an explicit end',
    decoded === afterLimit + 4 && at(0, 0) === 'x' && at(16, 0) === 'y' && at(32, 0) === 'x' && at(48, 0) === 'x');
inPage.reset();

const misses = { decoded, closed };
const mutable = tile(1, 0, 0, 16, 16, 'abc', true);
inPage.receive(mutable);
new Uint8Array(mutable).fill(0);
inPage.receive(tile(1, 16, 0, 16, 16, 'abc', true));
inPage.receive(tile(1, 32, 0, 16, 16, 'ab', true));
inPage.receive(tile(1, 48, 0, 16, 16, 'abc'));
await land();
check('the comparison key survives changes to the input bytes and ignores its unused tail',
    decoded === misses.decoded + 3 && closed === misses.closed + 3
    && at(0, 0) === 'abc' && at(16, 0) === 'abc' && at(32, 0) === 'ab' && at(48, 0) === 'abc');

const runs = { decoded, closed };
for (const x of [0, 16, 32, 48]) inPage.receive(tile(2, x, 0, 16, 16, 'a', x !== 48));
for (const x of [0, 16, 32]) inPage.receive(tile(3, x, 16, 16, 16, 'b', x !== 32));
inPage.receive(clear(4, [16, 0, 16, 16], [32, 16, 16, 16]));
await new Promise((resolve) => setTimeout(resolve, 0));
decodes.reverse();
await land();
check('overlapping refreshes release each shared bitmap once even when the last position clears',
    decoded === runs.decoded + 2 && closed === runs.closed + 2
    && at(0, 0) === 'a' && at(16, 0) === null && at(48, 0) === 'a' && at(16, 16) === 'b' && at(32, 16) === null);

const recovery = { decoded, closed };
inPage.receive(tile(5, 0, 0, 16, 16, 'retry', true));
inPage.receive(tile(5, 16, 0, 16, 16, 'retry'));
await new Promise((resolve) => setTimeout(resolve, 0));
decodes.shift()?.fail();
inPage.receive(tile(6, 32, 0, 16, 16, 'retry', true));
inPage.receive(tile(6, 48, 0, 16, 16, 'retry'));
await land();
check('a shared decode failure leaves earlier pixels alone and allows the next refresh to try again',
    decoded === recovery.decoded + 2 && closed === recovery.closed + 1
    && at(0, 0) === 'a' && at(16, 0) === null && at(32, 0) === 'retry' && at(48, 0) === 'retry');
const forgotten = { decoded, closed };
inPage.receive(tile(7, 0, 16, 16, 16, 'again', true));
await new Promise((resolve) => setTimeout(resolve, 0));
decodes.shift()?.fail();
await new Promise((resolve) => setTimeout(resolve, 0));
inPage.receive(tile(7, 16, 16, 16, 16, 'again', true));
inPage.receive(tile(7, 32, 16, 16, 16, 'again'));
await land();
check('a failed decode is forgotten at once: the identical tiles after it in the refresh share one of their own',
    decoded === forgotten.decoded + 2 && closed === forgotten.closed + 1 && at(16, 16) === 'again' && at(32, 16) === 'again');
inPage.reset();

refuseBlobImages = false;
const imagesOnly = createStillOverlay(() => [standIn<HTMLElement>(sink)], false);
const imageStart = urlSerial;
imagesOnly.receive(tile(1, 0, 0, 16, 16, 'image', true));
imagesOnly.receive(tile(1, 16, 0, 16, 16, 'image'));
await land();
check('the image path ignores bitmap reuse',
    urlSerial === imageStart + 2 && urls.size === 0 && at(0, 0) === 'image' && at(16, 0) === 'image');
imagesOnly.reset();

const max = 0xffffffff;
overlay.receive(message(2, max - 3, FRAME, []));
overlay.receive(tile(max - 2, 0, 0, 16, 16, 'old'));
await land();
const shown = at(0, 0);
overlay.receive(tile(max - 1, 16, 0, 32, 16, 'pending', true));
overlay.receive(clear(0, [0, 0, 32, 16]));
overlay.receive(end(max - 1));
await land();
check('frame zero clears both a tile on screen and the changed part of one still decoding',
    shown === 'old' && at(0, 0) === null && at(16, 0) === null && at(32, 0) === 'pending');
overlay.receive(tile(0, 0, 0, 16, 16, 'new', true));
overlay.receive(end(0));
await land();
check('a tile at the clear itself and its explicit end still count after wrap', at(0, 0) === 'new');

overlay.receive(message(2, 0, FRAME, []));
const afterReset = decoded;
for (const part of parts(tile(max, 0, 0, 16, 16, 'late'), 9)) overlay.receive(part);
overlay.receive(tile(1, 16, 0, 16, 16, 'current'));
await land();
overlay.receive(clear(max, [16, 0, 16, 16]));
check('a reset at zero keeps out an earlier tile and clear', decoded === afterReset + 1
    && at(0, 0) === null && at(16, 0) === 'current');

overlay.receive(message(2, 1, FRAME, []));
overlay.receive(clear(0x40000000, [0, 0, 16, 16]));
overlay.receive(clear(0x80000000, [0, 0, 16, 16]));
overlay.receive(tile(0x80000002, 0, 0, 32, 16, 'later'));
await land();
check('the reset and an untouched block can both be over half a turn old',
    at(0, 0) === 'later' && at(16, 0) === 'later');
overlay.receive(message(2, 1, FRAME, []));
overlay.receive(tile(2, 0, 0, 32, 16, 'held'));
await land();
const beforeTicks = decoded;
for (const stamp of [0x40000001, 0x80000001, 0xc0000001, 1]) overlay.receive(clear(stamp));
check('empty clears preserve the picture across a full turn without decoding',
    decoded === beforeTicks && at(0, 0) === 'held' && at(16, 0) === 'held');
overlay.receive(clear(3, [0, 0, 16, 16]));
overlay.receive(tile(2, 0, 0, 16, 16, 'stale'));
await land();
check('a late tile cannot cover the real clear following the empty ones',
    decoded === beforeTicks && at(0, 0) === null && at(16, 0) === 'held');
overlay.receive(tile(4, 0, 0, 16, 16, 'fresh'));
await land();
check('the new tile replaces only the changed block after a full turn',
    at(0, 0) === 'fresh' && at(16, 0) === 'held');

overlay.reset();
overlay.receive(tile(max, 0, 0, 16, 16, 'first'));
await land();
const first = at(0, 0);
overlay.receive(clear(0, [0, 0, 16, 16]));
overlay.receive(tile(max, 0, 0, 16, 16, 'stale'));
await land();
check('without a reset the first stamp can be high and the next clear can wrap',
    first === 'first' && at(0, 0) === null);

overlay.reset();
overlay.receive(tile(10, 0, 0, 16, 16, 'shown'));
await land();
overlay.receive(tile(11, 16, 0, 16, 16, 'decoding'));
lost = true;
owner = [];
events.dispatchEvent(new Event('contextlost', { cancelable: true }));
const before0 = told;
lost = false;
events.dispatchEvent(new Event('contextrestored'));
await land();
check('a canvas that got its context back holds no tile of before, is hidden, and has the server told',
    before0 === 0 && told === 1 && at(0, 0) === null && at(16, 0) === null && canvas.style.cssText.includes('display:none'), [before0, told, canvas.style.cssText]);
overlay.receive(message(2, 12, FRAME, []));
overlay.receive(tile(12, 0, 0, 16, 16, 'again'));
await land();
check('and shows those sent after', at(0, 0) === 'again' && canvas.style.cssText.includes('display:block'), at(0, 0));
overlay.receive(message(2, 13, FRAME, []));
events.dispatchEvent(new Event('contextrestored'));
check('one that held none says nothing', told === 1, told);

process.exit(failed ? 1 : 0);
