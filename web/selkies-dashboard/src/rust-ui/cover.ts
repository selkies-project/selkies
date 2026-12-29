/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The pictures of the page's that the interface shows: the one of the track
 * that plays, loaded from the address the core gives with the player, and the
 * one the user put on the session's clipboard. Each is handed over in pixels.
 * @module
 */
import type { WasmUiBridge } from './wasm-bridge';

/** The most it is shown at in either direction, in CSS pixels. */
const LONGEST = 160;

/**
 * A picture's pixels, no more of them than it may be shown with, which bounds what the interface keeps.
 * @param image The picture, decoded.
 * @param width Its width.
 * @param height Its height.
 * @returns Its straight-alpha RGBA8 pixels.
 */
function pixelsOf(image: CanvasImageSource, width: number, height: number): ImageData {
  const scale = Math.min(1, LONGEST * window.devicePixelRatio / Math.max(width, height));
  const canvas = document.createElement('canvas');
  canvas.width = Math.max(1, Math.round(width * scale));
  canvas.height = Math.max(1, Math.round(height * scale));
  const ctx = canvas.getContext('2d', { willReadFrequently: true });
  if (!ctx) throw new Error('no canvas');
  ctx.imageSmoothingQuality = 'high';
  ctx.drawImage(image, 0, 0, canvas.width, canvas.height);
  return ctx.getImageData(0, 0, canvas.width, canvas.height);
}

/**
 * Hands the interface the picture the user put on the session's clipboard (`sent_picture` in
 * `crates/selkies-ui/src/state.rs`). One the browser cannot draw is not shown.
 * @param bridge The interface.
 * @param file The picture.
 */
export async function showSentPicture(bridge: WasmUiBridge, file: File): Promise<void> {
  try {
    const bitmap = await createImageBitmap(file);
    const { data, width, height } = pixelsOf(bitmap, bitmap.width, bitmap.height);
    bitmap.close();
    bridge.uploadIcon('\0picture', width, height, new Uint8Array(data.buffer));
  } catch {
    console.info('[selkies-ui] the picture cannot be shown');
  }
}

/** Keeps the interface's picture of the track current. */
export class CoverFeed {
  private readonly bridge: WasmUiBridge;
  private readonly changed: () => void;
  /** The address of the one there is to show, or empty. */
  private address = '';

  /**
   * Starts with none.
   * @param bridge The interface.
   * @param changed Called when it has something new to draw.
   */
  constructor(bridge: WasmUiBridge, changed: () => void) {
    this.bridge = bridge;
    this.changed = changed;
  }

  /**
   * Shows the picture at an address once it is loaded, the one before staying until then.
   * @param address The address, or empty for none.
   */
  show(address: string): void {
    if (address === this.address) return;
    this.address = address;
    if (address) void this.load(address);
    else this.clear();
  }

  /** Lets go of what is still being loaded. */
  dispose(): void {
    this.address = '';
  }

  private clear(): void {
    this.bridge.setCover(0, 0, new Uint8Array());
    this.changed();
  }

  /**
   * Loads a picture and hands it over. One that comes after another was asked
   * for is dropped, and one that does not load shows none.
   * @param address The address.
   */
  private async load(address: string): Promise<void> {
    const image = new Image();
    image.src = address;
    try {
      await image.decode();
      if (this.address !== address) return;
      const { data, width, height } = pixelsOf(image, image.naturalWidth, image.naturalHeight);
      this.bridge.setCover(width, height, new Uint8Array(data.buffer));
      this.changed();
    } catch {
      if (this.address === address) this.clear();
    }
  }
}
