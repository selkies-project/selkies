/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Lays the exact pixels of a still screen over a video stream whose chroma is
 * subsampled. The server sends them once the screen holds still, as lossless
 * PNG tiles, and says where the picture changed since; the page keeps each
 * tile on a canvas above the video until a change reaches it, so colored
 * text and thin lines show as captured while nothing moves, and the video
 * shows through wherever something did. A page asks for them with `_still,1`
 * on either transport.
 *
 * Each update is a `0x08` message: the kind (0 a tile that ends its refresh,
 * 3 one that more of its refresh follow, 1 a clear, 2 a reset), the `u32`
 * frame it is stamped with, the frame's `u16` width and height, then a tile's
 * `u16` x, y, width and height and its PNG, or a clear's rectangles as as many
 * such quadruples, big-endian. The stamp makes the order the updates arrive in
 * irrelevant: the page notes for each `BLOCK`-pixel block the latest clear
 * that reached it, and a tile drawn after a later clear, or decoded across
 * one, is cleared again where that clear reached. A reset drops everything,
 * whatever arrives after it with an earlier stamp included. Every capture
 * opens with one, so the tiles of a capture replaced by one that sends none,
 * as when the setting is turned off, go with it.
 *
 * A page that says `_stillparts,1` first is sent a tile's message in parts,
 * so little of it stands in a slow path ahead of a frame: kind 4, a byte of
 * flags (1 the message's first part, which drops an unfinished one, 2 its
 * last), then the part. Kind 5 and a `u32` stamp end that frame's refresh
 * where the server dropped its last tile, stale before it went.
 *
 * A refresh's tiles are drawn together, in one task once the tile that ends
 * it and every one before it decoded, so a still screen's exact pixels
 * replace the video at once rather than tile by tile down the screen as the
 * server paces them onto the path. A tile of another refresh ends the one
 * whose end never came.
 *
 * The canvas sits in the container of whichever sink shows the stream, at that
 * sink's box, `object-fit` and `image-rendering`, with the stream's size as its
 * own, so the browser places and scales it as it does the video. It is above
 * the sink and below the input layer, and takes no pointer events, so the
 * cursor stays above it. It is hidden while it holds no tile, so a moving
 * screen composites no empty canvas over the video, and the first tile sizes
 * it, puts it in the page and gives it its context, so a page that is sent
 * none carries no canvas.
 *
 * The canvas is not touched while a `<video>` sink has presented no frame of
 * its stream: in WebKit's Linux ports on a software GL, a canvas surface
 * allocated or drawn while the video's player waits for its first frame can
 * leave the player presenting nothing more while the stream keeps decoding.
 * Tiles that come before that frame are drawn once it is presented; a sink
 * that is not a `<video>` is presenting already.
 *
 * A tile is decoded off the page's thread before it is drawn, so a refresh's
 * tiles never hold back the clear of a change behind them. Chromium decodes
 * an `ImageBitmap` of a PNG at once, off the thread. WebKit decodes one only
 * when it is drawn, on the thread (about 11 ms a tile in its Linux ports on a
 * software GL), so elsewhere a tile is an `<img>` whose `decode()` has
 * settled, which Firefox also decodes sooner; Chromium settles `decode()`
 * only about a frame later. A page whose policy refuses `blob:` images still
 * draws the bitmap.
 *
 * With `?still_worker=true`, Chromium also moves Blob creation and bitmap
 * requests to a worker. Consecutive small identical tiles can share the
 * result within one refresh. Each position still observes its own clears
 * before drawing, even when it shares a bitmap with a visible position.
 * @module
 */
import { workersBlocked } from './worker-block.ts';

/** Side of the square blocks the server counts tiles and clears in, in frame pixels. */
const BLOCK = 16;

/** Bytes ahead of a tile's or a clear's rectangles: opcode, kind, stamp, width, height. */
const HEADER = 10;

/** Covers even a 1,049-byte solid RGB strip at 4K. Bound both the comparison and its private copy. */
const MAX_SHARED_PNG = 2048;

/** What a core does with the still screen's updates. */
export interface StillOverlay {
  /** One `0x08` message, as either transport carries it. */
  receive(data: ArrayBuffer): void;
  /** Drops everything shown, as when the stream it was laid over ends. */
  reset(): void;
}

/**
 * Decodes a tile's PNG for drawing.
 * @param png Its bytes.
 * @param bitmap Whether to decode it as an `ImageBitmap` rather than an `<img>`.
 * @returns The decoded image, which the drawing closes if it is a bitmap.
 */
function decodeTile(png: Uint8Array<ArrayBuffer>, bitmap: boolean): Promise<ImageBitmap | HTMLImageElement> {
  const blob = new Blob([png], { type: 'image/png' });
  if (bitmap) return createImageBitmap(blob);
  const img = new Image();
  const url = URL.createObjectURL(blob);
  img.src = url;
  return img.decode().then((): HTMLImageElement => img, (): Promise<ImageBitmap> => createImageBitmap(blob))
    .finally((): void => URL.revokeObjectURL(url));
}

/** Experimental Chromium path. Only the bitmap crosses back, with ownership. */
const PNG_WORKER_SRC = `
self.onmessage = async ({ data: { id, png } }) => {
  let bitmap;
  try {
    bitmap = await createImageBitmap(new Blob([png], { type: 'image/png' }));
    self.postMessage({ id, bitmap }, [bitmap]);
  } catch {
    bitmap?.close();
    self.postMessage({ id });
  }
};
`;

/** A decoder lives as long as its overlay. A reset cancels outstanding worker requests. */
interface TileDecoder {
  decode(png: Uint8Array<ArrayBuffer>): Promise<ImageBitmap | HTMLImageElement>;
  reset(): void;
}

/** Leave room for a 4K refresh of 135 strips. Overflow takes the page path without queuing. */
function createTileDecoder(): TileDecoder {
  const maxPending = 160;
  const deadlineMs = 2000;
  let worker: Worker | null = null;
  let scriptURL: string | null = null;
  let disabled = false;
  let nextId = 0;
  const pending = new Map<number, (bitmap?: ImageBitmap, cancel?: boolean) => void>();

  /** The worker fetches its script asynchronously. Keep the URL until its first reply or shutdown. */
  const releaseScript = (): void => {
    if (scriptURL === null) return;
    URL.revokeObjectURL(scriptURL);
    scriptURL = null;
  };
  /** Cancel on reset or retry locally on failure. Ignore late events from a replaced worker. */
  const stop = (current: Worker, cancel: boolean): void => {
    if (worker !== current) return;
    worker = null;
    if (!cancel) disabled = true;
    current.terminate();
    releaseScript();
    for (const finish of pending.values()) finish(undefined, cancel);
    pending.clear();
  };
  /** Start only on the first tile. Ownership of a late bitmap still passes to the page. */
  const start = (): Worker => {
    scriptURL = URL.createObjectURL(new Blob([PNG_WORKER_SRC], { type: 'text/javascript' }));
    const current = new Worker(scriptURL);
    current.onmessage = ({ data }: MessageEvent<{ id: number; bitmap?: ImageBitmap }>): void => {
      if (worker !== current) { data.bitmap?.close(); return; }
      releaseScript();
      const finish = pending.get(data.id);
      if (!finish) { data.bitmap?.close(); return; }
      pending.delete(data.id);
      finish(data.bitmap);
    };
    current.onerror = current.onmessageerror = (): void => stop(current, false);
    return current;
  };
  /** Keep the bytes available for a single page retry if a worker fails or stops responding. */
  const decode = (png: Uint8Array<ArrayBuffer>): Promise<ImageBitmap | HTMLImageElement> => {
    if (disabled || pending.size >= maxPending || (!worker && (workersBlocked() || typeof Worker === 'undefined'))) {
      return decodeTile(png, true);
    }
    let current: Worker;
    try { current = worker ??= start(); }
    catch { releaseScript(); disabled = true; return decodeTile(png, true); }
    return new Promise((resolve, reject) => {
      const id = nextId++;
      const timer = setTimeout((): void => stop(current, false), deadlineMs);
      pending.set(id, (bitmap, cancel): void => {
        clearTimeout(timer);
        if (cancel) reject(new DOMException('Overlay reset', 'AbortError'));
        else if (bitmap) resolve(bitmap);
        else resolve(decodeTile(png, true));
      });
      // Clone the view instead of detaching the caller's buffer: fallback needs its bytes.
      try { current.postMessage({ id, png }); }
      catch { stop(current, false); }
    });
  };
  return { decode, reset(): void { if (worker) stop(worker, true); } };
}

/** Only consecutive small PNGs within the same refresh may share a decode. */
interface TileRun {
  decoded: Promise<ImageBitmap | HTMLImageElement>;
  users: number;
}

/** Compare every byte, including the PNG metadata, before reusing a decode. */
function samePNG(a: Uint8Array, b: Uint8Array): boolean {
  if (a.length !== b.length) return false;
  for (let i = 0; i < a.length; i++) if (a[i] !== b[i]) return false;
  return true;
}

/**
 * Creates the overlay over whichever of `sinks` is shown first: the elements a
 * core may present the stream on, topmost first.
 * @param sinks The sinks, read again at every placement.
 * @param bitmaps Whether tiles decode as `ImageBitmap`s, which Chromium decodes at once; elsewhere as `<img>`s.
 * @param experimental Enable the bitmap experiment. Only an explicit URL opt-in enables it by default.
 * @returns The overlay.
 */
export function createStillOverlay(
  sinks: () => readonly (HTMLElement | null)[],
  bitmaps: boolean,
  experimental = typeof location !== 'undefined' && new URLSearchParams(location.search).get('still_worker') === 'true',
): StillOverlay {
  const decoder = bitmaps && experimental ? createTileDecoder() : null;
  // Draws retain just the shared result and its count, never the comparison key.
  let last: { png: Uint8Array<ArrayBuffer>; width: number; height: number; run: TileRun } | null = null;
  /** Remember at most one small tile and forget it when the run or refresh ends. */
  const share = (png: Uint8Array<ArrayBuffer>, width: number, height: number): TileRun | null => {
    if (!decoder || png.length > MAX_SHARED_PNG) {
      last = null;
      return null;
    }
    if (!last || last.width !== width || last.height !== height || !samePNG(last.png, png)) {
      // One private, immutable copy for comparison and for retry on worker failure.
      const bytes = png.slice();
      last = { png: bytes, width, height, run: { decoded: decoder.decode(bytes), users: 0 } };
    }
    last.run.users++;
    return last.run;
  };
  const canvas = document.createElement('canvas');
  canvas.id = 'stillOverlay';
  canvas.width = 0;
  canvas.height = 0;
  canvas.style.display = 'none';
  let ctx: CanvasRenderingContext2D | null = null;
  /** The frame's size, which the canvas takes once a tile is drawn. */
  let frameWidth = 0;
  let frameHeight = 0;
  let cols = 0;
  let clearedAt = new Uint32Array(0);
  /** The stamp of the last reset: what was read from an earlier frame is stale, at any size. */
  let resetAt = 0;
  /** Which blocks hold a tile's pixels, and how many. */
  let held = new Uint8Array(0);
  let heldCount = 0;
  /** Bumped by every resize, so a tile decoded across one is dropped. */
  let generation = 0;
  let container: HTMLElement | null = null;
  /** Whether the shown sink presents: it is not a `<video>`, or one that presented a frame of its stream. */
  let presented = false;
  /** The draws of the tiles that came before that frame. */
  let waiting: (() => void)[] = [];
  /** The refresh whose tiles are decoding, and their draws, which its last tile runs together. */
  let refresh = -1;
  let decoding: Promise<(() => void) | null>[] = [];
  /** Settled once the refresh last flushed is drawn. */
  let drawn: Promise<void> = Promise.resolve();
  /** The parts of the message being joined. */
  let parts: Uint8Array<ArrayBuffer>[] = [];

  /** The first of the sinks that is shown, or null. */
  const shownSink = (): HTMLElement | null => sinks().find((el): el is HTMLElement =>
    el !== null && el.isConnected && getComputedStyle(el).display !== 'none') ?? null;

  /** Puts the canvas at the shown sink's box, or hides it where no sink is shown. */
  const place = (): void => {
    const sink = shownSink();
    const parent = sink?.parentElement ?? null;
    if (!sink || !parent || canvas.width === 0) {
      if (canvas.style.display !== 'none') canvas.style.display = 'none';
      return;
    }
    if (canvas.parentElement !== parent) parent.appendChild(canvas);
    if (container !== parent) {
      container = parent;
      resizes.disconnect();
      resizes.observe(parent);
      mutations.disconnect();
      mutations.observe(parent, { attributes: true, attributeFilter: ['style', 'class'], subtree: true, childList: true });
    }
    const box = sink.getBoundingClientRect();
    const frame = parent.getBoundingClientRect();
    const style = getComputedStyle(sink);
    const css = [
      'position:absolute', `display:${heldCount > 0 ? 'block' : 'none'}`, 'margin:0', 'padding:0', 'border:0',
      'max-width:none', 'max-height:none', 'pointer-events:none', 'z-index:2',
      `left:${box.left - frame.left - parent.clientLeft}px`, `top:${box.top - frame.top - parent.clientTop}px`,
      `width:${box.width}px`, `height:${box.height}px`,
      `object-fit:${style.objectFit}`, `image-rendering:${style.imageRendering}`,
    ].join(';');
    if (canvas.style.cssText !== css) canvas.style.cssText = css;
  };
  const resizes = new ResizeObserver(place);
  const mutations = new MutationObserver((records: MutationRecord[]): void => {
    if (records.some((r: MutationRecord): boolean => r.target !== canvas)) place();
  });

  /** Starts over for a `width` x `height` frame, the canvas empty, every block cleared at `stamp`. */
  const resize = (width: number, height: number, stamp: number): void => {
    generation++;
    decoder?.reset();
    frameWidth = width;
    frameHeight = height;
    if (canvas.width !== 0) {
      canvas.width = 0;
      canvas.height = 0;
    }
    cols = Math.ceil(width / BLOCK);
    clearedAt = new Uint32Array(cols * Math.ceil(height / BLOCK)).fill(stamp);
    held = new Uint8Array(clearedAt.length);
    heldCount = 0;
    flush();
    place();
    awaitFrame();
  };

  /** Holds the canvas's draws, where the shown sink is a `<video>` that presented no frame yet, until it does. */
  const awaitFrame = (): void => {
    waiting = [];
    const sink = shownSink();
    presented = !(sink instanceof HTMLVideoElement) || sink.getVideoPlaybackQuality().totalVideoFrames > 0;
    if (presented || !(sink instanceof HTMLVideoElement)) return;
    const gen = generation;
    sink.requestVideoFrameCallback((): void => {
      if (gen !== generation) return;
      presented = true;
      for (const run of waiting.splice(0)) run();
    });
  };

  /** Marks block `i` as holding a tile's pixels or not, showing or hiding the canvas as that changes. */
  const hold = (i: number, on: boolean): void => {
    if (held[i] === (on ? 1 : 0)) return;
    held[i] = on ? 1 : 0;
    heldCount += on ? 1 : -1;
    if (heldCount === (on ? 1 : 0)) place();
  };

  /** The indices of the blocks a rectangle reaches. */
  const blocks = (x: number, y: number, w: number, h: number): number[] => {
    const out: number[] = [];
    for (let by = Math.floor(y / BLOCK); by < Math.ceil((y + h) / BLOCK); by++) {
      for (let bx = Math.floor(x / BLOCK); bx < Math.min(cols, Math.ceil((x + w) / BLOCK)); bx++) {
        const i = by * cols + bx;
        if (i < clearedAt.length) out.push(i);
      }
    }
    return out;
  };

  /** A clear can invalidate an entire tile while it waits on the rest of its refresh. */
  const needed = (x: number, y: number, w: number, h: number, stamp: number): boolean => {
    const right = Math.min(cols, Math.ceil((x + w) / BLOCK));
    const bottom = Math.min(frameHeight, y + h);
    for (let row = Math.floor(y / BLOCK); row * BLOCK < bottom; row++) {
      for (let col = Math.floor(x / BLOCK); col < right; col++) {
        if (clearedAt[row * cols + col] <= stamp) return true;
      }
    }
    return false;
  };

  /** Marks the blocks of a tile drawn, clearing again those a clear later than its `stamp` reached. */
  const settle = (x: number, y: number, w: number, h: number, stamp: number): void => {
    for (const i of blocks(x, y, w, h)) {
      if (clearedAt[i] > stamp) ctx?.clearRect((i % cols) * BLOCK, Math.floor(i / cols) * BLOCK, BLOCK, BLOCK);
      else hold(i, true);
    }
  };

  /** The canvas at the frame's size, and its context. */
  const surface = (): CanvasRenderingContext2D | null => {
    if (canvas.width !== frameWidth || canvas.height !== frameHeight) {
      canvas.width = frameWidth;
      canvas.height = frameHeight;
    }
    ctx ??= canvas.getContext('2d');
    return ctx;
  };

  /**
   * Runs the draws of the refresh decoding together, once every one of them
   * decoded and the refresh before it is drawn: its older pixels would
   * otherwise land over this one's.
   */
  const flush = (): void => {
    last = null;
    const tiles = Promise.all(decoding.splice(0));
    drawn = drawn.then((): Promise<((() => void) | null)[]> => tiles).then((draws: ((() => void) | null)[]): void => {
      for (const run of draws) run?.();
    });
  };

  /**
   * Decodes a tile's PNG, `png` its bytes, for its refresh's draws, which run
   * once the tile that ends it, `more` false, decoded; a tile decoded across a
   * resize is dropped.
   */
  const draw = (x: number, y: number, w: number, h: number, stamp: number, png: Uint8Array<ArrayBuffer>, more: boolean): void => {
    if (!presented) {
      waiting.push((): void => draw(x, y, w, h, stamp, png, more));
      return;
    }
    if (stamp !== refresh) flush();
    refresh = stamp;
    if (!blocks(x, y, w, h).every((i: number): boolean => clearedAt[i] > stamp)) {
      const gen = generation;
      const run = decoder ? share(png, w, h) : null;
      const decoded = run?.decoded ?? decoder?.decode(png) ?? decodeTile(png, bitmaps);
      decoding.push(decoded.then((image: ImageBitmap | HTMLImageElement): () => void => (): void => {
        if (gen === generation && (!decoder || needed(x, y, w, h, stamp))) {
          surface()?.drawImage(image, x, y);
          settle(x, y, w, h, stamp);
        }
        if ('close' in image && (!run || --run.users === 0)) image.close();
      }, (): null => null));
    } else last = null;
    if (!more) flush();
  };

  /** Adds a part to the message being joined, and receives it once whole. */
  const join = (flags: number, part: Uint8Array<ArrayBuffer>): void => {
    if (flags & 1) parts = [];
    parts.push(part);
    if (!(flags & 2)) return;
    const whole = new Uint8Array(parts.reduce((n: number, p: Uint8Array): number => n + p.length, 0));
    let at = 0;
    for (const p of parts) {
      whole.set(p, at);
      at += p.length;
    }
    parts = [];
    overlay.receive(whole.buffer);
  };

  const overlay: StillOverlay = {
    receive(data: ArrayBuffer): void {
      const v = new DataView(data);
      const kind = data.byteLength > 3 ? v.getUint8(1) : -1;
      if (kind === 4) {
        join(v.getUint8(2), new Uint8Array(data, 3));
        return;
      }
      if (kind === 5 && data.byteLength >= 6) {
        if (v.getUint32(2) === refresh) flush();
        return;
      }
      if (data.byteLength < HEADER) return;
      const stamp = v.getUint32(2);
      const width = v.getUint16(6);
      const height = v.getUint16(8);
      if (kind === 2) {
        resetAt = stamp;
        resize(width, height, stamp);
        return;
      }
      if (stamp < resetAt) return;
      if (width !== frameWidth || height !== frameHeight) resize(width, height, 0);
      if ((kind === 0 || kind === 3) && data.byteLength > HEADER + 8) {
        const [x, y, w, h] = [0, 2, 4, 6].map((o: number): number => v.getUint16(HEADER + o));
        draw(x, y, w, h, stamp, new Uint8Array(data, HEADER + 8), kind === 3);
        return;
      }
      for (let o = HEADER; kind === 1 && o + 8 <= data.byteLength; o += 8) {
        const [x, y, w, h] = [0, 2, 4, 6].map((d: number): number => v.getUint16(o + d));
        ctx?.clearRect(x, y, w, h);
        for (const i of blocks(x, y, w, h)) {
          clearedAt[i] = Math.max(clearedAt[i], stamp);
          hold(i, false);
        }
      }
    },
    reset(): void {
      parts = [];
      resetAt = 0;
      resize(0, 0, 0);
    },
  };
  return overlay;
}
