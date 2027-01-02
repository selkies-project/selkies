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
 * Tile draws and explicit refresh ends wait for that first frame and run
 * in arrival order so an end cannot overtake its tiles. A reset discards
 * both. Other sinks accept draws and refresh ends immediately. Firefox counts
 * none of a WebRTC stream's frames, so its element says by its `readyState`
 * that it has one: a page that joins a still screen is sent no other to wait
 * for.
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
 * Tiles drawn on a canvas whose context the browser took back are gone, and
 * the page says `_still,lost`, upon which the server sends a reset and all of
 * them again; the video under them shows alone until then.
 *
 * Where tiles decode as bitmaps, consecutive small identical ones of a refresh
 * share one, which closes after its last draw; each position honors its own
 * clears.
 * @module
 */

import { anewCanvas, isLost2d, mendLostCanvas } from './lost-canvas.ts';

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

/** One decode, shared only by a run of consecutive equal tiles. */
type TileDecode = Promise<ImageBitmap | HTMLImageElement>;

/** Compare every byte, including the PNG metadata, against the saved prefix of the same length. */
function samePNG(saved: Uint8Array, png: Uint8Array): boolean {
  for (let i = 0; i < png.length; i++) if (saved[i] !== png[i]) return false;
  return true;
}

/**
 * Creates the overlay over whichever of `sinks` is shown first: the elements a
 * core may present the stream on, topmost first.
 * @param sinks The sinks, read again at every placement.
 * @param bitmaps Whether tiles decode as `ImageBitmap`s, which Chromium decodes at once; elsewhere as `<img>`s.
 * @param tell Tells the server that the tiles are lost (`_still,lost`).
 * @returns The overlay.
 */
export function createStillOverlay(sinks: () => readonly (HTMLElement | null)[], bitmaps: boolean,
  tell: () => void = (): void => {}): StillOverlay {
  const isFirefox = navigator.userAgent.includes('Firefox/');
  let last: TileDecode | null = null;
  let key: Uint8Array | undefined;
  let length = 0;
  let keyWidth = 0;
  let keyHeight = 0;
  let remaining: WeakMap<TileDecode, number> | undefined;
  /**
   * Only a hit needs a count. Reuse one private comparison buffer across misses.
   * The Blob snapshots the input synchronously, so neither the caller's buffer
   * nor the comparison key needs to live with a draw. Failed decodes have no
   * draw to retire their count, so the count holds its key weakly.
   */
  const share = (png: Uint8Array<ArrayBuffer>, width: number, height: number, more: boolean): TileDecode => {
    if (last && key && length === png.length && keyWidth === width && keyHeight === height && samePNG(key, png)) {
      remaining ??= new WeakMap();
      remaining.set(last, (remaining.get(last) ?? 1) + 1);
      return last;
    }
    last = null;
    const decoded = decodeTile(png, true);
    if (more && png.length <= MAX_SHARED_PNG) {
      key ??= new Uint8Array(MAX_SHARED_PNG);
      key.set(png);
      length = png.length;
      keyWidth = width;
      keyHeight = height;
      last = decoded;
      // One that fails is forgotten at once: the identical tiles after it decode by themselves.
      decoded.catch((): void => { if (last === decoded) last = null; });
    }
    return decoded;
  };
  /** A shared bitmap stays open through its final draw, including positions invalidated by a clear. */
  const lastUse = (decoded: TileDecode): boolean => {
    const count = remaining?.get(decoded);
    if (count === undefined) return true;
    if (count === 2) remaining?.delete(decoded);
    else remaining?.set(decoded, count - 1);
    return false;
  };
  let canvas = document.createElement('canvas');
  canvas.id = 'stillOverlay';
  canvas.width = 0;
  canvas.height = 0;
  canvas.style.display = 'none';
  let ctx: CanvasRenderingContext2D | null = null;
  /** The frame's size, which the canvas takes once a tile is drawn. */
  let frameWidth = 0;
  let frameHeight = 0;
  let cols = 0;
  let clearedAt = new Float64Array(0);
  /** The stamp of the last reset: what was read from an earlier frame is stale, at any size. */
  let resetAt = -Infinity;
  let newest: number | undefined;
  /**
   * Extend a wire stamp to the frame nearest the newest update. The signed
   * difference assumes fewer than 2^31 frames between updates or in flight.
   * A reset or a block's last clear can be much older, so keep their full
   * frame numbers even as the wire counter wraps.
   */
  const extend = (stamp: number): number => {
    const base = newest ?? stamp;
    // Math.imul wraps its product to a signed 32-bit number, as the difference has to be
    return base + Math.imul(stamp - base, 1);
  };
  /** Which blocks hold a tile's pixels, and how many. */
  let held = new Uint8Array(0);
  let heldCount = 0;
  /** Bumped by every resize, so a tile decoded across one is dropped. */
  let generation = 0;
  let container: HTMLElement | null = null;
  /** Whether the shown sink presents: it is not a `<video>`, or one that presented a frame of its stream. */
  let presented = false;
  /** The draws and refresh ends that came before that frame, in arrival order. */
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
    frameWidth = width;
    frameHeight = height;
    if (canvas.width !== 0) {
      canvas.width = 0;
      canvas.height = 0;
    }
    cols = Math.ceil(width / BLOCK);
    clearedAt = new Float64Array(cols * Math.ceil(height / BLOCK)).fill(stamp);
    held = new Uint8Array(clearedAt.length);
    heldCount = 0;
    flush();
    place();
    awaitFrame();
  };

  /** Discards pending draws and refresh ends and waits for the video sink's first frame if needed. */
  const awaitFrame = (): void => {
    waiting = [];
    const sink = shownSink();
    presented = !(sink instanceof HTMLVideoElement) || sink.getVideoPlaybackQuality().totalVideoFrames > 0
      || (isFirefox && sink.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA);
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
    if (!ctx) {
      ctx = canvas.getContext('2d');
      mendLostCanvas(canvas, () => isLost2d(ctx), lose, (): void => {
        const fresh = anewCanvas(canvas);
        canvas.replaceWith(fresh);
        canvas = fresh;
        ctx = null;
        lose();
      });
    }
    return ctx;
  };

  /** Forgets every tile, those still decoding too, and has them sent again where there were any. */
  const lose = (): void => {
    if (heldCount === 0) return;
    generation++;
    held.fill(0);
    heldCount = 0;
    place();
    tell();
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
    if (needed(x, y, w, h, stamp)) {
      const gen = generation;
      const decoded = bitmaps ? share(png, w, h, more) : decodeTile(png, false);
      const candidate = last;
      decoding.push(decoded.then((image: ImageBitmap | HTMLImageElement): () => void => (): void => {
        if (gen === generation && needed(x, y, w, h, stamp)) {
          surface()?.drawImage(image, x, y);
          settle(x, y, w, h, stamp);
        }
        if ('close' in image && (!candidate || lastUse(candidate))) image.close();
      }, (): null => null));
    } else last = null;
    if (!more) flush();
  };

  /** An explicit refresh end waits behind its tiles until the video presents its first frame. */
  const finish = (stamp: number): void => {
    if (!presented) waiting.push((): void => finish(stamp));
    else if (stamp === refresh) flush();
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
        finish(extend(v.getUint32(2)));
        return;
      }
      if (data.byteLength < HEADER) return;
      const raw = v.getUint32(2);
      const width = v.getUint16(6);
      const height = v.getUint16(8);
      if (kind === 2) {
        newest = resetAt = raw;
        resize(width, height, raw);
        return;
      }
      const stamp = extend(raw);
      if (stamp < resetAt) return;
      newest = Math.max(newest ?? stamp, stamp);
      if (width !== frameWidth || height !== frameHeight) resize(width, height, resetAt);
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
      newest = undefined;
      resetAt = -Infinity;
      resize(0, 0, 0);
    },
  };
  return overlay;
}
