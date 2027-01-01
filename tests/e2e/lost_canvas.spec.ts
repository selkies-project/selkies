/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// What a page shows when the browser takes its canvases' contexts back, as it
// does with the GPU process or the graphics driver: Chromium paints each of
// them white with a sad face until the context is back, so none of them may be
// on show meanwhile, and each has to come back with what it held. The GPU
// process is ended by the browser's own command, which takes the contexts on a
// machine without a GPU too. `websockets` and `webrtc` have the still screen's
// tiles and a cursor drawn by the page, `jpeg` the stream on a canvas, and
// `interface-` the Rust interface on WebGL, whose context goes for good
// (not in Firefox, which has no WebGL without a display).
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { DASHBOARD_DIST, REPO, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { near, sampleAt } from '../lib/picture.ts';
import { rustIsOpen, rustOpen } from '../lib/rust-interface.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const ev = <T>(page: Page, script: string): Promise<T> => within(page.evaluate<T>(script));

/**
 * Keeps the page's canvases with their contexts, and notes each frame that is painted with a lost one on
 * show, from when the page is told of the loss: on a page in front that can be a frame after it.
 */
const WATCH_JS = `(() => {
  const held = window.__held = [], told = new Set();
  window.__faces = []; window.__losses = [];
  const get = HTMLCanvasElement.prototype.getContext;
  HTMLCanvasElement.prototype.getContext = function (kind, ...rest) {
    const ctx = get.call(this, kind, ...rest);
    if (ctx && !held.some(([canvas]) => canvas === this)) {
      held.push([this, ctx]);
      for (const name of ['contextlost', 'webglcontextlost']) this.addEventListener(name, () => { told.add(this); window.__losses.push(this.id || 'cursor'); });
    }
    return ctx;
  };
  const look = () => {
    for (const [canvas, ctx] of held) {
      if (!ctx.isContextLost()) told.delete(canvas);
      if (!told.has(canvas) || !canvas.isConnected || canvas.getBoundingClientRect().width === 0) continue;
      if (getComputedStyle(canvas).visibility !== 'hidden') window.__faces.push(canvas.id || 'cursor');
    }
    requestAnimationFrame(look);
  };
  requestAnimationFrame(look);
})()`;

/** A browser without a GPU draws WebGL too slowly for the interface to take it: says it has a card. */
const CARD_JS = `(() => {
  const get = HTMLCanvasElement.prototype.getContext;
  HTMLCanvasElement.prototype.getContext = function (kind, options) {
    return get.call(this, kind, options && { ...options, failIfMajorPerformanceCaveat: false });
  };
  const read = WebGL2RenderingContext.prototype.getParameter;
  WebGL2RenderingContext.prototype.getParameter = function (name) {
    return name === 0x9246 || name === this.RENDERER ? 'A card' : read.call(this, name);
  };
})()`;

/** How many pixels of a canvas are drawn on, by a selector. */
const inked = (page: Page, selector: string): Promise<number> => ev(page, `(() => {
  const canvas = [...document.querySelectorAll('canvas')].find((c) => c.matches(${JSON.stringify(selector)}) && c.width > 0);
  if (!canvas) return 0;
  const copy = Object.assign(document.createElement('canvas'), { width: canvas.width, height: canvas.height }).getContext('2d', { willReadFrequently: true });
  copy.drawImage(canvas, 0, 0);
  return copy.getImageData(0, 0, canvas.width, canvas.height).data.reduce((n, v, i) => n + (i % 4 === 3 && v > 0 ? 1 : 0), 0);
})()`);

/** Whether something holds within some seconds. */
async function until(ask: () => Promise<boolean>, seconds = 10): Promise<boolean> {
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(150)) if (await ask()) return true;
    return false;
}

/** The page's own cursor, which has no id and lies on the body. */
const CURSOR = 'body > canvas';
const TILES = '#stillOverlay';
const RED = [255, 0, 0] as const;

async function stream(host: Host, mode: string, jpeg: boolean): Promise<Checks> {
    const label = jpeg ? 'jpeg' : mode;
    const res = new Checks(`lost-canvas-${label}`);
    const { url } = await host.start({ label, mode, env: {
        SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_RUST: 'false', SELKIES_USE_BROWSER_CURSORS: 'false',
        ...(jpeg ? { SELKIES_ENCODER: 'jpeg' } : { SELKIES_VIDEO_LOSSLESS_STILL: 'true' }),
    } });
    const painted = await host.paint([[100, 100, 300, 200, 0xff0000]]);
    const browser = await launchBrowser('chromium');
    try {
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1 });
        await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}'; ${WATCH_JS}` });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await (mode === 'webrtc' ? waitWrVideo(page, 60) : waitWsVideo(page, 45))));
        await page.mouse.move(700, 400);
        await page.mouse.move(720, 420);
        res.check('the page draws the cursor', await until(async () => await inked(page, CURSOR) > 0));
        const red = async (): Promise<boolean> => near((await sampleAt(page, [200, 150, 200, 150, 200, 150]))?.inside, RED);
        res.check('the picture is there', await until(red));
        if (!jpeg) res.check('the still screen\'s tiles are there', await until(async () => await inked(page, TILES) > 100_000));
        const cdp = await browser.newBrowserCDPSession();
        for (const round of ['', ', a second time']) {
            await ev(page, 'void (window.__losses = [])');
            await cdp.send('Browser.crashGpuProcess').catch(() => undefined);
            res.check(`the contexts are lost${round}`, await until(async () => (await ev<string[]>(page, 'window.__losses')).includes('cursor')));
            await until(() => ev<boolean>(page, 'window.__held.every(([c, x]) => !c.isConnected || !x.isContextLost())'));
            res.check(`the cursor is drawn again${round}`, await until(async () => await inked(page, CURSOR) > 0));
            if (!jpeg) res.check(`the tiles are sent again${round}`, await until(async () => await inked(page, TILES) > 100_000));
            res.check(`the picture is there again${round}`, await until(red));
        }
        const faces = await ev<string[]>(page, 'window.__faces');
        res.check('no lost canvas was on show', faces.length === 0, [...new Set(faces)]);
        await ctx.close();
    } finally {
        await browser.close();
        await painted.release();
    }
    return res;
}

async function rust(host: Host, engine: Engine): Promise<Checks> {
    const res = new Checks(`lost-canvas-interface-${engine}`);
    const { url } = await host.start({ label: `interface-${engine}`, mode: 'websockets', env: { SELKIES_WEB_ROOT: `${REPO}/dist/web`, SELKIES_UI_RUST: 'true' } });
    const browser = await launchBrowser(engine);
    try {
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1, locale: 'en-US' });
        await ctx.addInitScript({ content: `${WATCH_JS}; ${CARD_JS}` });
        const page = await ctx.newPage();
        const drawers: string[] = [];
        page.on('console', (m) => { const said = /renderer: (\w+)/.exec(m.text()); if (said) drawers.push(said[1]); });
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check('video flowing', Boolean(await waitWsVideo(page, 45)));
        res.check('the interface is drawn with WebGL', await until(() => Promise.resolve(drawers.join() === 'webgl2')), drawers);
        await rustOpen(page);
        const lose = (): Promise<unknown> => ev(page, `void document.getElementById('selkies-rust-ui-canvas').getContext('webgl2').getExtension('WEBGL_lose_context').loseContext()`);
        await lose();
        res.check('a canvas whose context stays away is replaced', await until(() => Promise.resolve(drawers.length === 2)), drawers);
        // The next card is none the page takes, as where a browser keeps a site from WebGL after its losses.
        await ev(page, `void (WebGL2RenderingContext.prototype.getParameter = () => 'SwiftShader')`);
        await lose();
        res.check('and where WebGL is gone the processor draws', await until(() => Promise.resolve(drawers.at(-1) === 'canvas2d')), drawers);
        res.check('there is one canvas', await page.locator('#selkies-rust-ui-canvas').count() === 1);
        res.check('with the open interface on it', await until(async () => await inked(page, '#selkies-rust-ui-canvas') > 50_000));
        res.check('which is open still', await rustIsOpen(page));
        const faces = await ev<string[]>(page, 'window.__faces');
        res.check('no lost canvas was on show', faces.length === 0, [...new Set(faces)]);
        await ctx.close();
    } finally {
        await browser.close();
    }
    return res;
}

const CASES: Record<string, (host: Host) => Promise<Checks>> = {
    websockets: (host) => stream(host, 'websockets', false),
    webrtc: (host) => stream(host, 'webrtc', false),
    jpeg: (host) => stream(host, 'websockets', true),
    'interface-chromium': (host) => rust(host, 'chromium'),
    'interface-webkit': (host) => rust(host, 'webkit'),
};
for (const [name, run] of Object.entries(CASES)) {
    test(name, async () => {
        const host = new Host(suiteOf(import.meta.filename));
        try {
            (await run(host)).finish();
        } finally {
            await host.close();
        }
    });
}
