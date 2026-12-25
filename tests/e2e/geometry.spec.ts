/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Where a press lands in the session against the pixel it was made on.
//
// A mouse event names whole CSS pixels, which on a dense or zoomed page are
// several of the stream's: a click and the end of a drag have to land on the
// very pixel the pointer was on, as the motion before them does. Read back
// from the X server, over both transports.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host, type InputEvent, type InputWatch } from '../lib/host.ts';
import { waitWrVideo, waitWsVideo } from '../lib/stream.ts';

/** The buttons a watch received from its `from`th event on, each with where the pointer was. */
const buttons = async (watch: InputWatch, from: number): Promise<string[]> => (await watch.events()).slice(from)
    .filter((e: InputEvent) => e.kind.startsWith('Button')).map((e) => `${e.kind.slice(6)} ${e.rootX},${e.rootY}`);

/** Clicks and a drag at single device pixels, at a display's scale and at a browser zoom's. */
async function press(res: Checks, tag: string, page: Page, watch: InputWatch, dpr: number): Promise<void> {
    for (const [x, y, x2, y2] of [[401, 303, 443, 337], [517, 211, 600, 300]]) {
        const from = (await watch.events()).length;
        await page.mouse.move(x / dpr, y / dpr);
        await sleep(150);
        await page.mouse.down();
        await sleep(150);
        await page.mouse.move(x2 / dpr, y2 / dpr);
        await sleep(150);
        await page.mouse.up();
        await sleep(300);
        const got = await buttons(watch, from);
        res.check(`${tag}: a drag from ${x},${y} to ${x2},${y2} is pressed and released on those pixels`,
            got.join(' ') === `Press ${x},${y} Release ${x2},${y2}`, got);
    }
}

const WIDTH = 640;
const HEIGHT = 400;
/** Each case's display scale. */
const CASES: Record<string, { dpr: number }> = {
    'press-2': { dpr: 2 }, 'press-1.25': { dpr: 1.25 },
};

for (const mode of ['websockets', 'webrtc']) {
    for (const [name, { dpr }] of Object.entries(CASES)) {
        test(`${mode} ${name}`, async () => {
            const res = new Checks(`geometry-${mode}-${name}`);
            const host = new Host(suiteOf(import.meta.filename));
            try {
                const { url } = await host.start({ label: `${mode}-${name}`, mode });
                const watch = await host.watchInput(true);
                const browser = await launchChromium();
                try {
                    const ctx = await browser.newContext({ viewport: { width: WIDTH, height: HEIGHT }, deviceScaleFactor: dpr });
                    await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
                    const page = await ctx.newPage();
                    await page.goto(url, { waitUntil: 'load' });
                    const video = (p: Page): Promise<unknown> => (mode === 'webrtc' ? waitWrVideo(p) : waitWsVideo(p, 30, HEIGHT));
                    const shown = await video(page);
                    res.check(`${mode}: the page streams`, shown !== null, shown);
                    await sleep(1500);
                    await press(res, `${mode} at ${dpr}`, page, watch, dpr);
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
