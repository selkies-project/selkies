/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The letters of the Rust interface, drawn by the browser.
 *
 * The module asks for text piece by piece (`page_type.rs`), and this draws each
 * on a canvas with the browser's own shaping and the dashboard's typeface, which
 * falls back to the system's fonts, so every language the browser shows is
 * shown and no font is in the module. Its marks come from two small fonts of
 * the interface's own.
 * @module
 */

import marks from '../../../../crates/selkies-ui/assets/fonts/Phosphor.ttf?url';
import prompts from '../../../../crates/selkies-ui/assets/fonts/PromptFont.ttf?url';

const TEXT = '"Inter Variable", system-ui, "Noto Sans", sans-serif';
const FIGURES = 'ui-monospace, "Cascadia Mono", "Noto Sans Mono", Menlo, Consolas, monospace';

/** The faces by the number the module knows each by (`page_type.rs`). */
const FACES: readonly (readonly [number, string])[] = [
  [400, TEXT], [700, TEXT], [400, FIGURES], [700, FIGURES], [400, 'selkies-ui-marks'], [400, 'selkies-ui-prompts'],
];

/** The interface's own fonts, by the family each is known by. */
const OWN: readonly (readonly [string, string])[] = [['selkies-ui-marks', marks], ['selkies-ui-prompts', prompts]];

/** The longest the interface waits for the letters its language is written in, past which they come as they come. */
const LETTERS_MS = 1500;

/** The room kept around a piece, for letters that reach past the box the browser says they have. */
const ROOM = 1;

/** Draws text for the module. */
export class PageType {
  private readonly context: CanvasRenderingContext2D;
  private readonly decoder = new TextDecoder();
  private memory: WebAssembly.Memory | null = null;
  private drawn: ImageData | null = null;

  /**
   * Makes the canvas pieces are drawn on.
   * @throws {Error} Where the browser gives no 2D canvas.
   */
  constructor() {
    const context = document.createElement('canvas').getContext('2d', { willReadFrequently: true });
    if (!context) throw new Error('The browser gives no 2D canvas to draw text on');
    this.context = context;
  }

  /** What the module imports. */
  readonly imports: WebAssembly.ModuleImports = {
    metrics: (face: number, size: number, out: number) => {
      this.set(face, size, false);
      const box = this.context.measureText('H');
      this.write(out, [box.fontBoundingBoxAscent, box.fontBoundingBoxDescent, box.actualBoundingBoxAscent]);
    },
    advance: (face: number, size: number, text: number, length: number, fromRight: number) => {
      this.set(face, size, fromRight !== 0);
      return this.context.measureText(this.read(text, length)).width;
    },
    raster: (face: number, size: number, text: number, length: number, fromRight: number, out: number) => {
      this.raster(face, size, this.read(text, length), fromRight !== 0, out);
    },
    take: (out: number, length: number) => {
      if (!this.memory || !this.drawn) return;
      const to = new Uint8Array(this.memory.buffer, out, length);
      const { data } = this.drawn;
      for (let at = 0; at < length; at += 1) to[at] = data[at * 4 + 3] ?? 0;
      this.drawn = null;
    },
  };

  /**
   * Takes the memory the module's texts are read from and its pictures written to.
   * @param memory The module's.
   */
  attach(memory: WebAssembly.Memory): void {
    this.memory = memory;
  }

  /**
   * Loads the interface's own fonts, without which its buttons have no marks,
   * and the dashboard's typeface for what the interface says, which would change
   * its sizes if it came after the first picture. One that fails leaves its
   * marks blank, and the interface usable.
   * @param words What it says.
   */
  async load(words: string): Promise<void> {
    const letters = [...new Set(words)].join('');
    const typeface = Promise.all(['400', '700'].map((weight) => document.fonts.load(`${weight} 14px "Inter Variable"`, letters)));
    const enough = Promise.race([typeface.catch(() => []), new Promise((resolve) => { setTimeout(resolve, LETTERS_MS); })]);
    const faces = OWN.map(([family, url]) => new FontFace(family, `url(${url})`));
    const loaded = await Promise.allSettled(faces.map((face) => face.load()));
    loaded.forEach((one) => {
      if (one.status === 'fulfilled') document.fonts.add(one.value);
      else console.error('A font of the interface did not load:', one.reason);
    });
    await enough;
  }

  /**
   * Loads the dashboard's typeface, and says whenever more of it has arrived:
   * the browser fetches the part for a script when text in it is first drawn.
   * @param arrived Called with every arrival.
   * @returns Stops saying so.
   */
  follow(arrived: () => void): () => void {
    document.fonts.addEventListener('loadingdone', arrived);
    void Promise.all(['400', '700'].map((weight) => document.fonts.load(`${weight} 14px "Inter Variable"`)));
    return () => { document.fonts.removeEventListener('loadingdone', arrived); };
  }

  /** Sets the face, the size, and the direction text is measured and drawn in. */
  private set(face: number, size: number, fromRight: boolean): void {
    const [weight, family] = FACES[face] ?? FACES[0];
    this.context.font = `${weight} ${size}px ${family}`;
    this.context.direction = fromRight ? 'rtl' : 'ltr';
    this.context.textAlign = 'left';
    this.context.textBaseline = 'alphabetic';
  }

  private read(at: number, length: number): string {
    return this.memory ? this.decoder.decode(new Uint8Array(this.memory.buffer, at, length)) : '';
  }

  private write(at: number, numbers: readonly number[]): void {
    if (this.memory) new Float32Array(this.memory.buffer, at, numbers.length).set(numbers);
  }

  private raster(face: number, size: number, text: string, fromRight: boolean, out: number): void {
    const { context } = this;
    this.set(face, size, fromRight);
    const box = context.measureText(text);
    const left = Math.floor(-box.actualBoundingBoxLeft) - ROOM;
    const top = Math.ceil(box.actualBoundingBoxAscent) + ROOM;
    const width = Math.ceil(box.actualBoundingBoxRight) + ROOM - left;
    const height = Math.ceil(box.actualBoundingBoxDescent) + ROOM + top;
    if (!text.trim() || width <= 2 * ROOM || height <= 2 * ROOM) {
      this.write(out, [0, 0, 0, 0, box.width]);
      return;
    }
    const { canvas } = context;
    if (canvas.width < width || canvas.height < height) {
      canvas.width = Math.max(canvas.width, width);
      canvas.height = Math.max(canvas.height, height);
      // A canvas that changes its size forgets how it draws.
      this.set(face, size, fromRight);
    }
    context.clearRect(0, 0, width, height);
    context.fillStyle = '#fff';
    context.fillText(text, -left, top);
    this.drawn = context.getImageData(0, 0, width, height);
    this.write(out, [width, height, left, top, box.width]);
  }
}
