/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The session's screen is the size its page streams (Wayland).
//
// The primary's capture is a view over the session's screen (output 0), and a
// capture start sizes the view alone, so the screen has to be sized to it as
// well. A page whose size differs from the server's is resized into it; a
// page at the server's own size asks for no resize, and its capture still has
// to find the screen sized, or applications lay out for the compositor's
// first size while the stream shows the rest of the view empty. A fullscreen
// Wayland client (the crate's wl-observer) reads the screen's size. A page at
// devicePixelRatio 2 then rescales a screen clients mapped on at scale 1,
// and every fractional scale object they bound has to hear the new scale: a
// subsurface's, as Firefox binds one, and a popup's over a window and over a
// layer surface (the crate's wl-popup-client). A subsurface a window adds
// once it shows on a second display, at scale 1 beside the primary's 2, hears
// that display's scale. Chromium, both transports.
import type { Browser, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host, type Observer } from '../lib/host.ts';
import { waitWrVideo, waitWsVideo } from '../lib/stream.ts';

// The server's own size first, then one the page has to resize it to.
const SIZES = [[1920, 1080], [1280, 720]] as const;

async function streamSize(page: Page, mode: string): Promise<[number, number] | null> {
    const video = mode === 'webrtc' ? await waitWrVideo(page, 45) : await waitWsVideo(page, 45);
    return video ? [video.w, video.h] : null;
}

const same = (a: readonly number[] | null, b: readonly number[]): boolean => a !== null && a[0] === b[0] && a[1] === b[1];

async function run(host: Host, res: Checks, browser: Browser, mode: string, size: readonly [number, number]): Promise<void> {
    const [w, h] = size;
    const { url } = await host.start({ label: `${mode}-${w}x${h}`, mode, wayland: true });
    let obs: Observer | null = null;
    try {
        const ctx = await browser.newContext({ viewport: { width: w, height: h }, deviceScaleFactor: 1 });
        await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
        const page = await ctx.newPage();
        await page.goto(url, { waitUntil: 'load' });
        let shown = await streamSize(page, mode);
        for (const until = Date.now() + 30_000; !same(shown, size) && Date.now() < until;) {
            await sleep(500);
            shown = await streamSize(page, mode);
        }
        res.check(`${mode} ${w}x${h}: the page streams at its size`, same(shown, size), shown ? `(${shown[0]}, ${shown[1]})` : 'None');
        await sleep(2000);
        obs = await host.observe(await host.captureSocket());
        const mapped = await obs.wait('mapped', 15);
        const screen = mapped !== null && mapped.configured === true ? [Number(mapped.w), Number(mapped.h)] : null;
        res.check(`${mode} ${w}x${h}: a fullscreen client fills the screen the page streams`, same(screen, size), screen ? `(${screen[0]}, ${screen[1]})` : 'None');
        await ctx.close();
    } finally {
        await obs?.release();
        await host.stop();
    }
}

/** The preferred scale, in 120ths, the client's `surface` last heard. */
async function preferred(obs: Observer, surface: string): Promise<number | null> {
    const heard = (await obs.lines()).filter((e) => e.kind === 'preferred_scale' && e.surface === surface).at(-1);
    return heard ? Number(heard.scale) : null;
}

async function rescale(host: Host, res: Checks, browser: Browser, mode: string): Promise<void> {
    const { url } = await host.start({ label: `${mode}-rescale`, mode, wayland: true });
    let obs: Observer | null = null;
    let late: Observer | null = null;
    const popups: Observer[] = [];
    try {
        const socket = await host.captureSocket();
        obs = await host.observe(socket, { WLOBS_FRACTIONAL: '1' });
        await obs.wait('mapped', 15);
        for (const kind of ['window', 'layer']) {
            const client = await host.observe(socket, { POPUP_MODE: kind, POPUP_FRACTIONAL: '1', POPUP_DURATION: '120' }, 'wl-popup-client');
            popups.push(client);
            await client.wait('mapped', 15, { surface: 'popup' });
        }
        const heard = async (): Promise<(number | null)[]> =>
            Promise.all(popups.flatMap((client) => [preferred(client, 'parent'), preferred(client, 'popup')]));
        const before = [await preferred(obs, 'toplevel'), await preferred(obs, 'subsurface')];
        const popupsBefore = await heard();
        const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 2 });
        await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
        const page = await ctx.newPage();
        await page.goto(url, { waitUntil: 'load' });
        await streamSize(page, mode);
        let after = before;
        for (const until = Date.now() + 30_000; !(after[0] === 240 && after[1] === 240) && Date.now() < until;) {
            await sleep(500);
            after = [await preferred(obs, 'toplevel'), await preferred(obs, 'subsurface')];
        }
        res.check(`${mode}: a client mapped at scale 1 hears scale 2 on its window and its subsurface`,
            before[0] === 120 && before[1] === 120 && after[0] === 240 && after[1] === 240,
            `before ${JSON.stringify(before)}, after ${JSON.stringify(after)}`);
        const popupsAfter = await heard();
        res.check(`${mode}: popups over a window and over a layer surface hear it with their parents`,
            popupsBefore.every((s) => s === 120) && popupsAfter.every((s) => s === 240),
            `before ${JSON.stringify(popupsBefore)}, after ${JSON.stringify(popupsAfter)}`);

        const second = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1 });
        await second.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
        const secondary = await second.newPage();
        await secondary.goto(`${url}/#display2-right`, { waitUntil: 'load' });
        await host.saw(mode === 'webrtc' ? "Secondary display 'display2' pipeline started" : "Capture started for 'display2'", 45);
        await streamSize(secondary, mode);
        late = await host.observe(socket, { WLOBS_FRACTIONAL: 'late', WLOBS_OUTPUT: '1' });
        await late.wait('mapped', 15);
        let pair: (number | null)[] = [null, null];
        for (const until = Date.now() + 15_000; (pair[0] === null || pair[1] === null) && Date.now() < until;) {
            await sleep(250);
            pair = [await preferred(late, 'toplevel'), await preferred(late, 'subsurface')];
        }
        res.check(`${mode}: a subsurface added on the second display hears its scale, not the primary's`,
            pair[0] === 120 && pair[1] === 120, `window ${pair[0]}, subsurface ${pair[1]}, primary 240`);
        await second.close();
        await ctx.close();
    } finally {
        await late?.release();
        for (const client of popups) await client.release();
        await obs?.release();
        await host.stop();
    }
}

for (const mode of ['websockets', 'webrtc']) {
    test(mode, async () => {
        const res = new Checks(`wl-screen-size-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            const browser = await launchChromium();
            try {
                for (const size of SIZES) await run(host, res, browser, mode, size);
                await rescale(host, res, browser, mode);
            } finally {
                await browser.close();
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}
