/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Where a press lands in the session against the pixel it was made on.
//
// A mouse event names whole CSS pixels, which on a dense or zoomed page are
// several of the stream's: a click and the end of a drag have to land on the
// very pixel the pointer was on, as the motion before them does, also where a
// pinch zooms the page and leaves its pixel ratio alone. A finger's
// drag in direct touch is told from a tap only once the finger has moved, and
// still has to take hold where the finger landed, or it grasps nothing as
// narrow as a window's border. With a second display beside the first, a
// pointer in the margin or over the bars around the first's picture has to
// stay on that display's edge while it drags nothing, and so has a click made
// there, where the neighbor's first column is the very next pixel. A manual
// resolution shown exactly has to start on a whole pixel, or the browser draws
// it one further than the pointer is mapped from. Firefox's picture-in-picture
// button over a WebRTC stream has to stay away, since it takes the clicks made
// on it. All are read back from the X server, over both transports.
import type { BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchBrowser, launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host, type InputEvent, type InputWatch } from '../lib/host.ts';
import { waitWrVideo, waitWsVideo } from '../lib/stream.ts';
import { Fingers } from '../lib/touch.ts';

/** The buttons a watch received from its `from`th event on, each with where the pointer was. */
const buttons = async (watch: InputWatch, from: number): Promise<string[]> => (await watch.events()).slice(from)
    .filter((e: InputEvent) => e.kind.startsWith('Button')).map((e) => `${e.kind.slice(6)} ${e.rootX},${e.rootY}`);

/** Motion, clicks and a drag at single device pixels, `dpr` of them to a CSS pixel, at a display's scale and at a zoom's; `drawn` is the device pixels a side of a stream pixel. */
async function press(res: Checks, tag: string, page: Page, host: Host, watch: InputWatch, dpr: number, drawn = 1): Promise<void> {
    const want = (x: number, y: number): string => `${Math.floor(x / drawn)},${Math.floor(y / drawn)}`;
    for (const [x, y, x2, y2] of [[401, 303, 443, 337], [517, 211, 600, 300]]) {
        const from = (await watch.events()).length;
        await page.mouse.move(x / dpr, y / dpr);
        await sleep(150);
        const at = await host.pointer();
        await page.mouse.down();
        await sleep(150);
        await page.mouse.move(x2 / dpr, y2 / dpr);
        await sleep(150);
        await page.mouse.up();
        await sleep(300);
        const got = await buttons(watch, from);
        res.check(`${tag}: the pointer at ${x},${y} is on ${drawn === 1 ? 'that pixel' : 'the pixel shown there'}`, at?.join() === want(x, y), at);
        res.check(`${tag}: a drag from ${x},${y} to ${x2},${y2} is pressed and released on ${drawn === 1 ? 'those pixels' : 'the pixels shown there'}`,
            got.join(' ') === `Press ${want(x, y)} Release ${want(x2, y2)}`, got);
    }
}

/** A finger's drag, its first reports short of what tells it from a tap. */
async function touch(res: Checks, tag: string, page: Page, ctx: BrowserContext, watch: InputWatch, dpr: number): Promise<void> {
    const f = await Fingers.on(page, ctx, 'chromium');
    const from = (await watch.events()).length;
    await f.down([1, 200, 200]);
    for (let i = 1; i <= 10; i++) {
        await sleep(20);
        await f.move([1, 200 + 6 * i, 200 + 3 * i]);
    }
    await sleep(50);
    await f.up(1);
    await sleep(400);
    const got = await buttons(watch, from);
    res.check(`${tag}: a finger's drag holds the button from where it landed to where it lifted`,
        got.join(' ') === `Press ${200 * dpr},${200 * dpr} Release ${260 * dpr},${230 * dpr}`, got);
}

/** The pointer past the first page's picture, a second display's page beside it. */
async function beside(res: Checks, tag: string, page: Page, ctx: BrowserContext, host: Host, watch: InputWatch, video: (page: Page) => Promise<unknown>): Promise<void> {
    const second = await ctx.newPage();
    await second.goto(`${page.url()}#display2-right`, { waitUntil: 'load' });
    res.check(`${tag}: the second display streams`, await video(second) !== null, '');
    await page.bringToFront();
    /** Waits until the page's own display is `width` wide with the other beside it. */
    const laid = (width: number): Promise<boolean> => page.waitForFunction((w) => {
        const input: unknown = Reflect.get(window, 'webrtcInput');
        const layout: unknown = typeof input === 'object' && input !== null ? Reflect.get(input, '_layout') : null;
        return typeof layout === 'object' && layout !== null && Reflect.get(layout, 'ownW') === w;
    }, width, { timeout: 20_000 }).then(() => true, () => false);
    // A stream is of even size: the window's last column is a margin of one pixel.
    res.check(`${tag}: the displays are laid out side by side`, await laid(WIDTH), '');
    await sleep(1000);
    await page.mouse.move(WIDTH, 100);
    await sleep(300);
    const edge = await host.pointer();
    res.check(`${tag}: at the window's edge the pointer stays on its last column`, edge?.[0] === WIDTH - 1, edge);
    await page.evaluate((side) => {
        window.postMessage({ type: 'setScaleLocally', value: true }, window.location.origin);
        window.postMessage({ type: 'setManualResolution', width: side, height: side }, window.location.origin);
    }, HEIGHT);
    res.check(`${tag}: a square resolution is laid out in its place`, await laid(HEIGHT), '');
    await sleep(1000);
    await page.mouse.move(WIDTH / 2, 100);
    await sleep(300);
    await page.mouse.move(WIDTH - 20, 100);
    await sleep(300);
    const bar = await host.pointer();
    res.check(`${tag}: over the bar beside the picture it stays on the display`, bar !== null && bar[0] < HEIGHT, bar);
    const from = (await watch.events()).length;
    await page.mouse.down();
    await sleep(100);
    await page.mouse.up();
    await sleep(300);
    const click = await buttons(watch, from);
    // Over WebSockets the page listens over a fitted picture alone, so the click reaches nothing.
    const want = tag === 'webrtc' ? `Press ${HEIGHT - 1},100 Release ${HEIGHT - 1},100` : '';
    res.check(`${tag}: a click there ${want ? "is pressed and released on the display's last column" : 'presses nothing'}`, click.join(' ') === want, click);
}

/** An exact manual resolution in a window that leaves an odd margin around it. */
async function manual(res: Checks, tag: string, page: Page, host: Host, mode: string): Promise<void> {
    await page.evaluate(() => {
        window.postMessage({ type: 'setScaleLocally', value: false }, window.location.origin);
        window.postMessage({ type: 'setManualResolution', width: 320, height: 200 }, window.location.origin);
    });
    const sinks = mode === 'webrtc' ? ['stream'] : ['videoStream', 'videoWorkerCanvas', 'videoCanvas'];
    const box = (): Promise<number[] | null> => page.evaluate((ids) => {
        const shown = ids.map((id) => document.getElementById(id)?.getBoundingClientRect()).find((b) => b !== undefined && b.width > 0);
        return shown ? [shown.left, shown.top, shown.width, shown.height] : null;
    }, sinks);
    /** The box once it is `want`, or what it is after the wait. */
    const laid = async (want: string): Promise<number[] | null> => {
        for (let i = 0; i < 50 && (await box())?.join() !== want; i++) await sleep(100);
        return box();
    };
    const at = await laid('160,100,320,200');
    res.check(`${tag}: a picture with an odd margin starts on a whole pixel, the one it is drawn from`, at?.join() === '160,100,320,200', at);
    await sleep(500);
    await page.mouse.move(161, 101);
    await sleep(300);
    const pointer = await host.pointer();
    res.check(`${tag}: the pointer on its second pixel is on that pixel`, pointer?.join() === '1,1', pointer);
    // The same screen at twice the density: the window's size in CSS pixels stays, and no resize tells of it.
    await (await page.context().newCDPSession(page)).send('Emulation.setDeviceMetricsOverride', { width: WIDTH + 1, height: HEIGHT + 1, screenWidth: WIDTH + 1, screenHeight: HEIGHT + 1, deviceScaleFactor: 2, mobile: false });
    const dense = await laid('240.5,150.5,160,100');
    res.check(`${tag}: at a pixel ratio of 2 it is laid out again, a stream pixel to a device pixel`, dense?.join() === '240.5,150.5,160,100', dense);
}

const WIDTH = 640;
const HEIGHT = 400;
/** Each case's display scale; `enlarged` is a stream of a pixel for each CSS pixel, `pinch` the page's zoom by a pinch, `margin` a window a CSS pixel larger than its even stream, `exact` a manual resolution in it. */
const CASES: Record<string, { dpr: number; hasTouch?: boolean; enlarged?: boolean; pinch?: number; margin?: number; exact?: boolean }> = {
    'press-2': { dpr: 2 }, 'enlarged-2': { dpr: 2, enlarged: true }, 'pinched-1': { dpr: 1, pinch: 2 }, 'press-1.25': { dpr: 1.25 }, touch: { dpr: 3, hasTouch: true }, beside: { dpr: 1, margin: 1 }, manual: { dpr: 1, margin: 1, exact: true },
};

for (const mode of ['websockets', 'webrtc']) {
    for (const [name, { dpr, hasTouch, enlarged, pinch, margin = 0, exact }] of Object.entries(CASES)) {
        test(`${mode} ${name}`, async () => {
            const res = new Checks(`geometry-${mode}-${name}`);
            const host = new Host(suiteOf(import.meta.filename));
            try {
                const { url } = await host.start({ label: `${mode}-${name}`, mode });
                const watch = await host.watchInput(true);
                const browser = await launchChromium();
                try {
                    const ctx = await browser.newContext({ viewport: { width: WIDTH + margin, height: HEIGHT + (exact ? margin : 0) }, deviceScaleFactor: dpr, ...(hasTouch ? { hasTouch } : {}) });
                    await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
                    const page = await ctx.newPage();
                    await page.goto(url, { waitUntil: 'load' });
                    const video = (p: Page): Promise<unknown> => (mode === 'webrtc' ? waitWrVideo(p) : waitWsVideo(p, 30, HEIGHT));
                    const shown = await video(page);
                    res.check(`${mode}: the page streams`, shown !== null, shown);
                    await sleep(1500);
                    if (hasTouch) await touch(res, `${mode} at ${dpr}`, page, ctx, watch, dpr);
                    else if (exact) await manual(res, mode, page, host, mode);
                    else if (margin) await beside(res, mode, page, ctx, host, watch, video);
                    else if (enlarged) {
                        await page.evaluate(() => { window.postMessage({ type: 'setUseCssScaling', value: true }, window.location.origin); });
                        await sleep(2500);
                        await press(res, `${mode} at ${dpr}, enlarged`, page, host, watch, dpr, dpr);
                    } else if (pinch) {
                        await (await ctx.newCDPSession(page)).send('Emulation.setPageScaleFactor', { pageScaleFactor: pinch });
                        await sleep(500);
                        await press(res, `${mode} at ${dpr}, pinched to ${pinch}`, page, host, watch, dpr * pinch, pinch);
                    } else await press(res, `${mode} at ${dpr}`, page, host, watch, dpr);
                } finally {
                    await browser.close();
                }
            } finally {
                await host.close();
            }
            res.finish();
        });
    }
}

test('webrtc firefox-button', async () => {
    const res = new Checks('geometry-webrtc-firefox-button');
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const { url } = await host.start({ label: 'webrtc-firefox', mode: 'webrtc' });
        const watch = await host.watchInput(true);
        const browser = await launchBrowser('firefox');
        try {
            const page = await (await browser.newContext({ viewport: { width: WIDTH, height: HEIGHT } })).newPage();
            await page.goto(url, { waitUntil: 'load' });
            const shown = await waitWrVideo(page);
            res.check('the page streams', shown !== null, shown);
            await sleep(1500);
            // The button comes up at the right, some way down, once the pointer has rested on the video.
            const lost: string[] = [];
            for (const x of [WIDTH - 95, WIDTH - 60, WIDTH - 25]) {
                for (let y = HEIGHT * 0.3; y <= HEIGHT * 0.8; y += HEIGHT * 0.05) {
                    const from = (await watch.events()).length;
                    await page.mouse.move(x, y);
                    await sleep(120);
                    await page.mouse.down();
                    await page.mouse.up();
                    await sleep(120);
                    const got = await buttons(watch, from);
                    if (got.length !== 2) lost.push(`${x},${y}`);
                }
            }
            res.check('every click down the right side reaches the session', lost.length === 0, lost);
        } finally {
            await browser.close();
        }
    } finally {
        await host.close();
    }
    res.finish();
});
