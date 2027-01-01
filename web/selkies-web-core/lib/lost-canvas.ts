/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A canvas whose drawing context the browser took back. It does so to every
 * accelerated canvas at once as its GPU process ends or the graphics driver
 * starts over, which a tab in the back sleeps through. Chromium then paints
 * such a canvas white with a sad face in its corner, over whatever lies under
 * it, until its context is back: a 2D canvas of a hidden tab is told of the
 * loss, and its context asked for again, only once the tab shows, half a
 * second apart and five times in all; a WebGL one is asked for every second,
 * and never again once its site lost two within two minutes.
 *
 * So a lost canvas is not shown, and what it held is drawn again as its
 * context returns. One whose context stays away is given up for a new one,
 * since no browser tries for ever.
 * @module
 */

/**
 * Watches one canvas of the page or of a worker, 2D or WebGL. Nothing runs
 * but on the browser's own events: a loss, a return, and the tab showing,
 * which comes ahead of the first picture of it and of a 2D canvas' loss.
 *
 * Self-contained by design: the workers embed it by `toString()`.
 * @param canvas The canvas.
 * @param lost Whether its context is lost now.
 * @param redraw Draws again what it showed, its context back and empty.
 * @param replace Puts a new canvas in its place; this one is no longer watched.
 * @returns Ends the watch.
 */
export function mendLostCanvas(
  canvas: HTMLCanvasElement | OffscreenCanvas, lost: () => boolean, redraw: () => void, replace: () => void,
): () => void {
  /** How long a context may stay away from a page that shows: past the browser's own attempts. */
  const PATIENCE_MS = 3000;
  const MARK = 'data-context-lost';
  const page = typeof document === 'undefined' ? null : document;
  const element = page && 'setAttribute' in canvas ? canvas : null;
  let since: number | null = null;
  let timer: ReturnType<typeof setTimeout> | null = null;
  const wait = (): void => {
    if (timer !== null) clearTimeout(timer);
    timer = null;
    if (since === null || page?.hidden) return;
    timer = setTimeout((): void => {
      stop();
      replace();
    }, Math.max(0, PATIENCE_MS - (performance.now() - since)));
  };
  const gone = (): void => {
    if (since !== null) return;
    since = performance.now();
    if (page && element) {
      // A rule of its own outlasts whoever writes the canvas' style meanwhile. Safari before 16.4
      // has no place for one; its canvas is replaced all the same.
      if ('adoptedStyleSheets' in page && !page.documentElement.hasAttribute(MARK)) {
        page.documentElement.setAttribute(MARK, '');
        const sheet = new CSSStyleSheet();
        sheet.replaceSync(`canvas[${MARK}] { visibility: hidden !important; }`);
        page.adoptedStyleSheets = [...page.adoptedStyleSheets, sheet];
      }
      element.setAttribute(MARK, '');
    }
    wait();
  };
  const onLost = (event: Event): void => {
    // A WebGL context returns only to a page that asks for it so, a 2D one only to a page that does not.
    if (event.type === 'webglcontextlost') event.preventDefault();
    gone();
  };
  const back = (): void => {
    if (lost()) return;
    since = null;
    wait();
    element?.removeAttribute(MARK);
    redraw();
  };
  const onShown = (): void => {
    if (!page?.hidden && lost()) gone();
    wait();
  };
  const stop = (): void => {
    since = null;
    wait();
    element?.removeAttribute(MARK);
    for (const name of ['contextlost', 'webglcontextlost']) canvas.removeEventListener(name, onLost);
    for (const name of ['contextrestored', 'webglcontextrestored']) canvas.removeEventListener(name, back);
    page?.removeEventListener('visibilitychange', onShown);
  };
  for (const name of ['contextlost', 'webglcontextlost']) canvas.addEventListener(name, onLost);
  for (const name of ['contextrestored', 'webglcontextrestored']) canvas.addEventListener(name, back);
  page?.addEventListener('visibilitychange', onShown);
  if (lost()) gone();
  return stop;
}

/**
 * Whether a 2D context is lost, which an engine that never takes one does not say.
 * @param ctx The context.
 */
export function isLost2d(ctx: CanvasRenderingContext2D | OffscreenCanvasRenderingContext2D | null): boolean {
  return ctx?.isContextLost?.() ?? false;
}

/**
 * A new canvas of the same size, attributes, and style as one given up, for its place in the page.
 * @param old The canvas given up.
 */
export function anewCanvas(old: HTMLCanvasElement): HTMLCanvasElement {
  const canvas = document.createElement('canvas');
  // A page's policy may refuse a style set as an attribute.
  for (const { name, value } of old.attributes) if (name !== 'style') canvas.setAttribute(name, value);
  canvas.style.cssText = old.style.cssText;
  return canvas;
}
