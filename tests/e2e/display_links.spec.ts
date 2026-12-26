/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A view-only link to a second display, on every transport. Such a page opens
// no display: it is shown the one its link names while a controller streams
// that one, and the primary before and after. The displays are told apart by
// their sizes, which the frames themselves carry.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { launchClient, newPage } from '../lib/page.ts';
import { realConsole, waitWrVideo, waitWsVideo, type VideoSize } from '../lib/stream.ts';

/** The width of the second display's page; the primary's is 1280. */
const SECOND_WIDTH = 960;

/**
 * Wait until a page shows a picture of `width`, a mode's alignment short of it at most.
 * @param page The page.
 * @param mode The transport.
 * @param width The width of the display it should show.
 * @returns Whether it did, and the last size seen.
 */
async function shows(page: Page, mode: string, width: number): Promise<[boolean, VideoSize | null]> {
    let info: VideoSize | null = null;
    for (const until = Date.now() + 45_000; Date.now() < until;) {
        info = mode === 'webrtc' ? await waitWrVideo(page, 5) : await waitWsVideo(page, 5);
        if (info && info.w <= width && info.w > width - 16) return [true, info];
        await sleep(500);
    }
    return [false, info];
}

const BLOCKS: readonly [string, string, boolean][] = [
    ['websockets-x11', 'websockets', false],
    ['webrtc-x11', 'webrtc', false],
    ['websockets-wl', 'websockets', true],
    ['webrtc-wl', 'webrtc', true],
];

for (const [selector, mode, wayland] of BLOCKS) {
    test(selector, async () => {
        const res = new Checks(`display-links-${mode}-${wayland ? 'wl' : 'x11'}`);
        const host = new Host(suiteOf(import.meta.filename));
        // The block's steps, which end early once a check leaves nothing to check after it.
        const steps = async (): Promise<void> => {
            const server = await host.start({ label: selector, mode, wayland });
            const { browser, context, page, consoleErrors, notFound } = await launchClient(server.url, { mode });
            try {
                const primary = mode === 'webrtc' ? await waitWrVideo(page, 45) : await waitWsVideo(page, 20);
                res.check('primary video flows', primary !== null, primary);
                if (!primary) return;

                const viewer = await newPage(context, server.url, { mode, hash: '?display=2&view=1' });
                const [before, first] = await shows(viewer, mode, 1280);
                res.check('a link to a display nobody streams shows the primary', before, first);
                res.check('and opens none', !(await host.log()).includes("Capture started for 'display2'"), '');

                const second = await newPage(context, server.url, { mode, hash: '#display2-right' });
                await second.setViewportSize({ width: SECOND_WIDTH, height: 720 });
                const [up, size] = await shows(second, mode, SECOND_WIDTH);
                res.check('a controller streams the second display', up, size);
                if (!up) return;
                const [moved, after] = await shows(viewer, mode, SECOND_WIDTH);
                res.check('the waiting viewer goes on to it', moved, after);
                const late = await newPage(context, server.url, { mode, hash: '#display2-shared' });
                const [joined, seen] = await shows(late, mode, SECOND_WIDTH);
                res.check('a viewer that joins now is shown it', joined, seen);

                await second.close();
                for (const [name, link] of [['the first viewer', viewer], ['the second viewer', late]] as const) {
                    const [back, last] = await shows(link, mode, 1280);
                    res.check(`${name} is shown the primary once it is gone`, back, last);
                }

                const real = realConsole(consoleErrors, notFound);
                res.check('no console errors', real.errors.length === 0, real.errors.join('; ').slice(0, 200));
            } finally {
                await browser.close().catch(() => undefined);
            }
        };
        try {
            await steps();
        } finally {
            await host.close();
        }
        res.finish();
    });
}
