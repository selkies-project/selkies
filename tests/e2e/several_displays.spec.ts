/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// Four displays of one session, each a page with a connection of its own, on
// every transport and both backends: each streams, stands in its place, and
// takes its input there. One leaves and comes back under the others, which
// close the gap and make room again; a viewer follows the third display; the
// clipboard is the session's from any of them; and a fifth page is told why it
// gets none. Under the server's window manager the windows stay with their
// display as another one goes, which takes three displays to tell. `two_displays.spec.ts` covers what a second display does to the
// window manager and the framebuffer, and the picture of each capture is
// proven without a browser by crates/selkies-suites/tests/two_display_pixels.rs.
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';

import type { BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { Checks } from '../lib/checks.ts';
import { onPath } from '../lib/desktop.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { launchClient, newPage, sendClipboardFromClient } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const MASTER = 'e2e-master-token';
/** What a page's console says once its session runs over WebTransport. */
const OVER_WEBTRANSPORT = '[websockets] Connected over WebTransport.';
/** Where each display goes, every page being 1280x720. */
const SIDES = { display2: 'right', display3: 'right', display4: 'down' } as const;
const [W, H] = [1280, 720] as const;
const PLACES: Readonly<Record<string, readonly [number, number]>> = {
    primary: [0, 0], display2: [W, 0], display3: [2 * W, 0], display4: [0, H],
};

/** Where a page was told its display stands, as `x,y,w,h`. */
const placeOf = (page: Page): Promise<string | null> => within(page.evaluate<string | null>(`(() => {
    const own = window.webrtcInput?._layout?.own;
    return own ? [own.x, own.y, own.w, own.h].join() : null;
})()`));

/** How many displays a page was told the session has, one where it has no other. */
const count = (page: Page): Promise<number> => within(page.evaluate<number>('window.webrtcInput?._layout?.rects.length ?? 1'));

/** Whether `ask` comes true within `ms`. */
async function until(ask: () => Promise<boolean>, ms = 15_000): Promise<boolean> {
    for (const end = Date.now() + ms; Date.now() < end; await sleep(150)) if (await ask()) return true;
    return false;
}

const BLOCKS: readonly [string, string, boolean][] = [
    ['websockets-x11', 'websockets', false],
    ['webrtc-x11', 'webrtc', false],
    ['webtransport-x11', 'webtransport', false],
    ['websockets-wl', 'websockets', true],
    ['webrtc-wl', 'webrtc', true],
    ['webtransport-wl', 'webtransport', true],
];

for (const [selector, mode, wayland] of BLOCKS) {
    test(selector, async () => {
        const res = new Checks(`several-displays-${selector}`);
        const host = new Host(suiteOf(import.meta.filename));
        const video = (page: Page, seconds = 40): Promise<unknown> => mode === 'webrtc' ? waitWrVideo(page, seconds) : waitWsVideo(page, seconds);
        const opened = (context: BrowserContext, url: string, hash: string): Promise<Page> => newPage(context, url, { mode, hash });
        try {
            const { url } = await host.start({ label: selector, mode, wayland });
            const overWebTransport: string[] = [];
            const { browser, context, page: primary } = await launchClient(url, { mode, prepare: (opening) => {
                opening.on('console', (m) => { if (m.text() === OVER_WEBTRANSPORT) overWebTransport.push(m.page()?.url() ?? ''); });
                return Promise.resolve();
            } });
            const pages: Record<string, Page> = { primary };
            /** Whether the page's mouse at (x, y) puts the desktop's pointer there on its display. */
            const drives = async (id: string, x: number, y: number): Promise<boolean> => {
                const [left, top] = PLACES[id];
                await pages[id].bringToFront();
                return until(async () => {
                    await pages[id].mouse.move(x + 1, y);
                    await pages[id].mouse.move(x, y);
                    await sleep(100);
                    return (await host.pointer())?.join() === `${left + x},${top + y}`;
                }, 6000);
            };
            const standing = async (ids: readonly string[]): Promise<string[]> => {
                const wrong: string[] = [];
                for (const id of ids) {
                    const want = `${PLACES[id].join()},${W},${H}`;
                    if (!await until(async () => await placeOf(pages[id]) === want)) wrong.push(`${id}: ${await placeOf(pages[id])}`);
                }
                return wrong;
            };
            try {
                res.check('the primary streams', await video(primary) !== null);
                for (const [id, side] of Object.entries(SIDES)) {
                    pages[id] = await opened(context, url, `#${id}-${side}`);
                    res.check(`${id} streams beside the others`, await video(pages[id]) !== null);
                }
                const all = Object.keys(PLACES);
                let wrong = await standing(all);
                res.check('each stands in its place', wrong.length === 0, wrong);
                if (!wayland) for (const [at, id] of all.entries()) res.check(`${id}'s input lands on it`, await drives(id, 200 + 10 * at, 111), await host.pointer());

                if (wayland) {
                    // A window on the third display's output alone, whose own coordinates are that display's.
                    const seen = await host.observe('wayland-1', { WLOBS_OUTPUT: '2', WLOBS_DURATION: '20' });
                    res.check('a window shows on the third display', await seen.ready(10));
                    await pages.display3.bringToFront();
                    await pages.display3.mouse.move(400, 300);
                    await pages.display3.mouse.move(345, 234);
                    const at = async (): Promise<string | undefined> => (await seen.lines()).filter((line) => line.kind === 'ptr_motion')
                        .map((line) => `${Math.round(Number(line.x))},${Math.round(Number(line.y))}`).at(-1);
                    res.check("its page's input lands on it", await until(async () => await at() === '345,234', 5000), (await seen.lines()).at(-1));
                    const from = (await seen.lines()).length;
                    await pages.display2.bringToFront();
                    await pages.display2.mouse.move(456, 123);
                    res.check("and the second display's does not", await until(async () => (await seen.lines(from)).some((line) => line.kind === 'ptr_leave'), 5000)
                        && !(await seen.lines(from)).some((line) => line.x === 456), await seen.lines(from));
                    await seen.release();
                }
                if (mode === 'webtransport') res.check('every page is connected over WebTransport', new Set(overWebTransport).size === all.length, overWebTransport);

                const mark = await host.mark();
                const fifth = await opened(context, url, '#display5-right');
                res.check('a fifth page is told of the limit', await host.saw('This server allows 4 displays.', 20, mark));
                await fifth.close();
                res.check('and the four go on', (await standing(all)).length === 0);

                const viewer = await opened(context, url, '#display3-shared');
                res.check("a viewer is shown the third display", await video(viewer) !== null
                    && await host.saw(mode === 'webrtc' ? "viewer, display 'display3'" : "joins the 'display3' stream", 10));
                await viewer.close();

                if (!wayland) {
                    await sendClipboardFromClient(pages.display3, `from the third ${selector}`);
                    res.check('its clipboard is the session\'s', await until(async () => await host.x11Clipboard(3) === `from the third ${selector}`));
                }

                // The second goes, and the third takes its place until it is back.
                const leaves = await host.mark();
                await pages.display2.close();
                res.check('the third closes the gap one that left leaves',
                    await until(async () => await placeOf(pages.display3) === `${W},0,${W},${H}`, 30_000), await placeOf(pages.display3));
                res.check('and still streams, as the others do', await video(pages.display3) !== null && await video(primary) !== null && await video(pages.display4) !== null);
                pages.display2 = await opened(context, url, '#display2-right');
                res.check('one that comes back streams', await video(pages.display2) !== null);
                wrong = await standing(all);
                res.check('in its old place', wrong.length === 0, wrong);
                if (wayland) {
                    const moves = (await host.log(leaves)).split('\n');
                    res.check('the third moved both times with its capture running', moves.filter((line) => line.includes('Output 3 repositioned to')).length === 2
                        && !moves.some((line) => line.includes('recreating') || line.includes("Capture started for 'display3'")),
                        moves.filter((line) => /Output 3|recreating|'display3'/.test(line)).slice(0, 6));
                }
                if (!wayland) res.check('with its input, and the third with its own', await drives('display2', 333, 222) && await drives('display3', 321, 123));
            } finally {
                await browser.close().catch(() => undefined);
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}

for (const mode of ['websockets', 'webrtc'] as const) {
    test(`secure-${mode}`, async () => {
        const res = new Checks(`several-displays-secure-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        const video = (page: Page, seconds: number): Promise<unknown> => mode === 'webrtc' ? waitWrVideo(page, seconds) : waitWsVideo(page, seconds);
        try {
            const { url } = await host.start({ label: `secure-${mode}`, mode, env: { SELKIES_MASTER_TOKEN: MASTER, SELKIES_MAX_DISPLAYS: '3' } });
            const tokens = { ctl: { role: 'controller' }, eye: { role: 'viewer' } };
            const put = await fetch(`${url}/api/tokens`, { method: 'POST', body: JSON.stringify(tokens),
                headers: { Authorization: `Bearer ${MASTER}`, 'Content-Type': 'application/json' } });
            res.check('tokens are provisioned', put.ok, put.status);
            const { browser, context, page } = await launchClient(url, { mode, hash: '#token=ctl' });
            try {
                res.check("the controller's page streams", await video(page, 40) !== null);
                const second = await newPage(context, url, { mode, hash: '#display2-right&token=ctl' });
                const third = await newPage(context, url, { mode, hash: '#display3-right&token=ctl' });
                res.check('its token opens a second and a third display', await video(second, 40) !== null && await video(third, 40) !== null);
                const place = `${2 * W},0,${W},${H}`;
                res.check('in their places', await until(async () => await placeOf(third) === place), await placeOf(third));
                await third.close();
                res.check('the third leaves', await until(async () => await count(page) === 2, 30_000));
                const eye = await newPage(context, url, { mode, hash: '#display3-right&token=eye' });
                res.check("a viewer's token streams", await video(eye, 40) !== null);
                res.check('and opens no display', await count(page) === 2);
            } finally {
                await browser.close().catch(() => undefined);
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}

test('windows', async () => {
    const res = new Checks('several-displays-windows');
    if (!onPath('xterm') || !onPath('wmctrl')) {
        res.skip('windows stay with their display', 'xterm or wmctrl is not installed');
        res.finish();
        return;
    }
    const env = { ...process.env, DISPLAY: process.env.E2E_DISPLAY };
    const wmctrl = (...args: string[]): string => spawnSync('wmctrl', args, { env, encoding: 'utf8' }).stdout;
    /** The place of the window called `title`, as [x, y, w, h], or null. */
    const frame = (title: string): number[] | null => {
        const line = wmctrl('-lG').split('\n').find((one) => one.endsWith(title));
        return line ? line.trim().split(/\s+/).slice(2, 6).map(Number) : null;
    };
    /** Whether the window called `title` comes to lie on the display that begins at `left`. */
    const on = (title: string, left: number): Promise<boolean> => until(() => {
        const [x, , w] = frame(title) ?? [-1, 0, 0];
        return Promise.resolve(x >= left && x + w <= left + W);
    }, 8000);
    const host = new Host(suiteOf(import.meta.filename));
    const windows: ChildProcess[] = [];
    try {
        const { url } = await host.start({ label: 'windows', mode: 'websockets', env: { SELKIES_WM: 'true' } });
        const { browser, context, page } = await launchClient(url, { mode: 'websockets' });
        try {
            const opened = async (hash: string): Promise<Page> => {
                const next = await newPage(context, url, { mode: 'websockets', hash });
                await waitWsVideo(next, 40);
                return next;
            };
            await waitWsVideo(page, 40);
            const second = await opened('#display2-right');
            const third = await opened('#display3-right');
            // Each opens under the pointer, and keeps its name: a shell's prompt may set the title of its terminal.
            for (const [at, title] of ['win-first', 'win-second', 'win-third'].entries()) {
                await host.warp(at * W + 300, 300);
                await sleep(300);
                windows.push(spawn('xterm', ['-T', title, '-geometry', '50x12', '-xrm', '*allowTitleOps: false'], { env, stdio: 'ignore' }));
                res.check(`${title} is on its display`, await on(title, at * W), frame(title));
                wmctrl('-r', title, '-b', 'remove,maximized_vert,maximized_horz');
            }
            wmctrl('-r', 'win-third', '-b', 'add,maximized_vert,maximized_horz');
            res.check('a maximized window fills its display alone', await until(() => Promise.resolve(frame('win-third')?.[2] === W)) && await on('win-third', 2 * W), frame('win-third'));
            await second.close();
            res.check('as the second goes the third keeps its window', await on('win-third', W), frame('win-third'));
            res.check("and the primary takes the second's", await on('win-second', 0), frame('win-second'));
            await opened('#display2-right');
            res.check('the third takes its window along as the second returns', await on('win-third', 2 * W), frame('win-third'));
            await third.close();
            res.check('and leaves it to the primary as it goes', await on('win-third', 0), frame('win-third'));
        } finally {
            await browser.close().catch(() => undefined);
        }
    } finally {
        for (const one of windows) one.kill();
        await host.close();
    }
    res.finish();
});
