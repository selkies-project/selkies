/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Hide when unfocused: with the Screen settings' switch on, the dashboard
// covers the page with the deployment's image on black while its window lacks
// focus, and a tab whose video paused while hidden stays covered on its return
// until the core reports the resumed stream's first frame on the screen, or
// for two seconds where none comes. The window's focus and the tab's
// visibility are played in the page (`document.hasFocus`, `document.hidden`
// and their events): a headless browser's page never loses either.
import { join } from 'node:path';

import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { ENGINES, launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { control, openScreenSettings, sidebarClose } from '../lib/dashboard.ts';
import { DASHBOARD_DIST, REPO, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { decodePng, rgbAt } from '../lib/png.ts';
import { layoutEnv, RUST } from '../lib/rust-interface.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** How long the overlay waits for a resumed stream's first frame. */
const FRESH_FRAME_WAIT_MS = 2000;

const PLAY_JS = `(() => {
  window.__focused = true;
  window.__hidden = false;
  document.hasFocus = () => window.__focused;
  Object.defineProperty(document, 'hidden', { configurable: true, get: () => window.__hidden });
  Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => (window.__hidden ? 'hidden' : 'visible') });
  window.__fresh = [];
  window.addEventListener('message', (e) => { if (e.data && e.data.type === 'videoFresh') window.__fresh.push(performance.now()); });
  window.__overlay = () => { const o = document.getElementById('hide-on-blur'); return o ? o.style.display : null; };
})();`;

/** The window loses focus; the overlay's display right after. */
const LEAVE_JS = `(() => { window.__focused = false; window.dispatchEvent(new Event('blur')); return window.__overlay(); })()`;
/** The window gets focus back; the overlay's display right after. */
const RETURN_JS = `(() => { window.__focused = true; window.dispatchEvent(new Event('focus')); return window.__overlay(); })()`;
/** The tab is hidden, as a switch to another tab hides it. */
const HIDE_JS = `(() => { window.__focused = false; window.__hidden = true;
  document.dispatchEvent(new Event('visibilitychange')); window.dispatchEvent(new Event('blur')); })()`;
/**
 * The tab shows again and its window takes focus; the overlay's display right
 * after, while a frame callback notes when it uncovers.
 */
const SHOW_JS = `(() => {
  window.__shownAt = performance.now();
  window.__uncoveredAt = null;
  window.__hidden = false; window.__focused = true;
  document.dispatchEvent(new Event('visibilitychange'));
  window.dispatchEvent(new Event('focus'));
  const watch = () => {
    if (window.__overlay() === 'none') { window.__uncoveredAt = performance.now(); return; }
    requestAnimationFrame(watch);
  };
  requestAnimationFrame(watch);
  return window.__overlay();
})()`;
/**
 * Every START_VIDEO the page sends is dropped, so a resumed tab gets no frame:
 * on a socket of the page's own, a data channel, or the socket worker's.
 */
const BLOCK_START_JS = `(() => {
  for (const proto of [WebSocket.prototype, window.RTCDataChannel && RTCDataChannel.prototype]) {
    if (!proto) continue;
    const send = proto.send;
    proto.send = function (data) { if (data === 'START_VIDEO') return undefined; return send.call(this, data); };
  }
  const post = Worker.prototype.postMessage;
  Worker.prototype.postMessage = function (message, ...rest) {
    if (message && message.type === 'send' && message.data === 'START_VIDEO') return undefined;
    return post.call(this, message, ...rest);
  };
})()`;

interface Resume { covered: unknown; fresh: number | null; uncovered: number | null }

const ev = <T>(page: Page, script: string): Promise<T> => within(page.evaluate<T>(script));

const waitVideo = (page: Page, mode: string): ReturnType<typeof waitWsVideo> =>
    (mode === 'webrtc' ? waitWrVideo(page, 60) : waitWsVideo(page, 45));

/** Waits for `script` to hold in the page, for `timeoutS` at most. */
async function until(page: Page, script: string, timeoutS: number): Promise<boolean> {
    for (const end = Date.now() + timeoutS * 1000; Date.now() < end; await sleep(100)) {
        if (await ev<boolean>(page, script)) return true;
    }
    return false;
}

/** Hides the tab until its video pauses, then shows it: what the overlay did, timed from the show. */
async function resume(page: Page): Promise<Resume & { paused: boolean }> {
    await ev(page, HIDE_JS);
    const paused = await until(page, 'window.videoStale === true', 5);
    await sleep(500);
    const covered = await ev(page, SHOW_JS);
    await until(page, 'window.__uncoveredAt !== null', 4);
    const r = await ev<{ fresh: number | null; uncovered: number | null }>(page, `(() => {
      const fresh = window.__fresh.find((t) => t >= window.__shownAt);
      return {
        fresh: fresh === undefined ? null : fresh - window.__shownAt,
        uncovered: window.__uncoveredAt === null ? null : window.__uncoveredAt - window.__shownAt,
      };
    })()`);
    return { paused, covered, ...r };
}

/** The dashboard's Screen settings switch, turned on. */
async function turnOn(page: Page): Promise<boolean> {
    if (!(await openScreenSettings(page, 'default', '#hideOnBlurToggle'))) return false;
    const toggle = await control(page, '#hideOnBlurToggle');
    if (!(await toggle.count())) return false;
    await toggle.scrollIntoViewIfNeeded();
    if ((await toggle.getAttribute('aria-checked')) !== 'true') await toggle.click();
    await sleep(300);
    const on = (await toggle.getAttribute('aria-checked')) === 'true';
    await sidebarClose(page);
    return on;
}

/** The screenshot's pixel at a fraction of its width and height. */
function pixel(png: Buffer, fx: number, fy: number): [number, number, number] {
    const image = decodePng(png);
    return rgbAt(image, Math.floor(image.width * fx), Math.floor(image.height * fy));
}

const black = ([r, g, b]: [number, number, number]): boolean => r + g + b < 24;

/** Whether some pixel along the middle of the image's row, the upper 2:1 part, has the logo's colour. */
function logoShows(png: Buffer): boolean {
    const image = decodePng(png);
    const y = Math.floor(Math.min(image.height, image.width / 2) / 2);
    for (let x = 0; x < image.width; x += 2) {
        const [r, , b] = rgbAt(image, x, y);
        if (r > 120 || b > 120) return true;
    }
    return false;
}

async function cell(host: Host, engine: Engine, mode: string, wayland: boolean, layout = 'default'): Promise<Checks> {
    const tag = `${engine}-${mode}${wayland ? '-wl' : ''}${layout === 'default' ? '' : `-${layout}`}`;
    const res = new Checks(`hide-on-blur-${tag}`);
    const { url } = await host.start({ label: tag, mode, wayland, env: layoutEnv(layout) });
    const browser = await launchBrowser(engine);
    try {
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
        await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
        await ctx.addInitScript({ content: PLAY_JS });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        res.check(`${tag}: video flowing`, Boolean(await waitVideo(page, mode)));

        res.check(`${tag}: off, the page stays as it is when its window loses focus`, (await ev(page, LEAVE_JS)) === null);
        await ev(page, RETURN_JS);
        res.check(`${tag}: the Screen settings switch turns hiding on`, await turnOn(page));
        res.check(`${tag}: a focused page shows`, (await ev(page, 'window.__overlay()')) === 'none');

        const left = await ev(page, LEAVE_JS);
        res.check(`${tag}: the image covers the page as its window loses focus, in the blur itself`, left === 'grid', left);
        const through = await ev<boolean>(page, "!document.elementFromPoint(innerWidth / 2, innerHeight * 0.75)?.closest('#hide-on-blur')");
        res.check(`${tag}: clicks pass through the cover to the stream`, through);
        await until(page, "document.querySelector('#hide-on-blur img')?.complete === true", 5);
        await sleep(300);
        const shot = await page.screenshot();
        res.check(`${tag}: the cover is black with the logo in its upper 2:1 part`,
            black(pixel(shot, 0.5, 0.95)) && logoShows(shot), [pixel(shot, 0.5, 0.95)]);
        const back = await ev(page, RETURN_JS);
        res.check(`${tag}: focus uncovers at once while the video never paused`, back === 'none', back);

        const r = await resume(page);
        res.check(`${tag}: a hidden tab's video pauses and its sink is marked stale`, r.paused);
        res.check(`${tag}: on return the page stays covered for the resumed stream`, r.covered === 'grid', r.covered);
        res.check(`${tag}: the core reports the resumed stream's first frame on the screen`, r.fresh !== null && r.fresh < FRESH_FRAME_WAIT_MS, r);
        res.check(`${tag}: the cover lifts with that report, not before it`,
            r.fresh !== null && r.uncovered !== null && r.uncovered >= r.fresh, r);

        await ev(page, BLOCK_START_JS);
        const lost = await resume(page);
        res.check(`${tag}: a stream that does not resume reports no fresh frame, and uncovers the page after ${FRESH_FRAME_WAIT_MS} ms`,
            lost.fresh === null && lost.uncovered !== null && lost.uncovered >= FRESH_FRAME_WAIT_MS - 50 && lost.uncovered < FRESH_FRAME_WAIT_MS + 800, lost);

        await page.reload({ waitUntil: 'load' });
        res.check(`${tag}: the pick is kept across a reload`, await until(page, "window.__overlay() === 'none'", 15));
        await ctx.close();
    } finally {
        await browser.close();
        await host.stop();
    }
    return res;
}

/** The server's `ui_unfocused_image`: an image file covers with that image, `none` with black alone. */
async function images(host: Host): Promise<Checks> {
    const res = new Checks('hide-on-blur-images');
    const file = join(REPO, 'docs/assets/logo/icon-192x192.png');
    const browser = await launchBrowser('chromium');
    try {
        for (const [setting, width] of [[file, 192], ['none', 1]] as const) {
            const { url } = await host.start({ label: `image-${width}`, mode: 'websockets', env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_UI_UNFOCUSED_IMAGE: setting } });
            const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
            await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'websockets';" });
            await ctx.addInitScript({ content: PLAY_JS });
            const page = await ctx.newPage();
            await page.goto(`${url}/`, { waitUntil: 'load' });
            await waitVideo(page, 'websockets');
            await turnOn(page);
            await ev(page, LEAVE_JS);
            await until(page, "document.querySelector('#hide-on-blur img')?.complete === true", 5);
            const natural = await ev<number>(page, "document.querySelector('#hide-on-blur img')?.naturalWidth ?? 0");
            res.check(`${setting === 'none' ? "'none'" : 'an image file'} is the image the cover shows`, natural === width, natural);
            if (setting === 'none') {
                await sleep(300);
                const shot = await page.screenshot();
                res.check("'none' covers with black alone", black(pixel(shot, 0.5, 0.25)) && !logoShows(shot), pixel(shot, 0.5, 0.25));
            }
            await ctx.close();
            await host.stop();
        }
    } finally {
        await browser.close();
    }
    return res;
}

/** Counts the sockets the page opens and the START_VIDEOs it sends, its own or the socket worker's. */
const COUNT_JS = `(() => {
  window.__opened = 0; window.__starts = 0;
  const post = Worker.prototype.postMessage;
  Worker.prototype.postMessage = function (message, ...rest) {
    if (message && message.type === 'open') window.__opened++;
    if (message && message.type === 'send' && message.data === 'START_VIDEO') window.__starts++;
    return post.call(this, message, ...rest);
  };
})();`;

/** A shared viewer whose video the worker takes off the socket keeps its connection as its tab returns. */
async function viewer(host: Host): Promise<Checks> {
    const res = new Checks('hide-on-blur-viewer');
    const display = process.env.E2E_DISPLAY || (await host.xvfb()).display;
    // The screen moves throughout: a viewer asks a silent stream to start again on its own.
    const churn = await host.churn(600, 400, display);
    const browser = await launchBrowser('chromium');
    try {
        const { url } = await host.start({ label: 'viewer', mode: 'websockets', display, env: { SELKIES_ENCODER: 'jpeg' } });
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 800 } });
        await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'websockets';" });
        await ctx.addInitScript({ content: PLAY_JS });
        await ctx.addInitScript({ content: COUNT_JS });
        const owner = await ctx.newPage();
        await owner.goto(`${url}/`, { waitUntil: 'load' });
        await waitVideo(owner, 'websockets');
        const page = await ctx.newPage();
        await page.goto(`${url}/#shared`, { waitUntil: 'load' });
        await waitVideo(page, 'websockets');
        res.check('the worker takes the viewer\'s video off the socket', await until(page, 'window.videoDivertOn === true', 5));
        await ev(page, HIDE_JS);
        await sleep(1000);
        const before = await ev<{ opened: number; starts: number; chunks: number }>(page, '({ opened: __opened, starts: __starts, chunks: videoChunksReceived })');
        await ev(page, SHOW_JS);
        // The resend gives up on a silent stream 12 s after the return.
        await sleep(13_500);
        const after = await ev<{ opened: number; starts: number; chunks: number }>(page, '({ opened: __opened, starts: __starts, chunks: videoChunksReceived })');
        const seen = { before, after };
        res.check('the returning viewer is sent video', after.chunks > before.chunks, seen);
        res.check('one START_VIDEO resumes it', after.starts - before.starts === 1, seen);
        res.check('its connection stays', after.opened === before.opened, seen);
    } finally {
        await browser.close();
        await churn.release();
        await host.stop();
    }
    return res;
}

for (const engine of ENGINES) {
    for (const mode of ['websockets', 'webrtc']) {
        test(`${engine}-${mode}`, async () => {
            const host = new Host(suiteOf(import.meta.filename));
            try {
                (await cell(host, engine, mode, false)).finish();
            } finally {
                await host.close();
            }
        });
    }
}

test('chromium-websockets-wl', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await cell(host, 'chromium', 'websockets', true)).finish();
    } finally {
        await host.close();
    }
});

test('rust', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await cell(host, 'chromium', 'websockets', false, RUST)).finish();
    } finally {
        await host.close();
    }
});

test('images', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await images(host)).finish();
    } finally {
        await host.close();
    }
});

test('viewer', async () => {
    const host = new Host(suiteOf(import.meta.filename));
    try {
        (await viewer(host)).finish();
    } finally {
        await host.close();
    }
});
