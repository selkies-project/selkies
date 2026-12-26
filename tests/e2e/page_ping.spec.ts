/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A page's ping (lib/page-ping.ts), from a page that embeds the client in an
// iframe of the same origin and posts `pagePing` to it.
//
// In each cell (an engine, a transport, a display server) a ping is answered
// on a still screen; one asked while the server is stopped (SIGSTOP) gets no
// reply until it runs again, and then its round trip, over WebRTC after the
// peer connection read `disconnected` and healed; and one outstanding when the
// client's page goes away is answered `closed`.
//
// The reconnect blocks ask with the server stopped and have the connection
// drop, the session socket cut over WebSockets, the peer connection given up
// over WebRTC: the ping is answered `closed`, and one asked once the client is
// back is answered with its round trip.
//
// Tests: ws-x11-chromium, ws-x11-firefox, ws-x11-webkit, wr-x11-chromium,
// wr-x11-firefox, wr-x11-webkit, wt-x11-chromium, ws-wl-chromium, reconnect-ws,
// reconnect-wr.
import type { Frame, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { CutRelay, HEIGHT, WIDTH } from '../lib/cut.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host, type Started } from '../lib/host.ts';
import { PC_TAP_JS } from '../lib/page.ts';
import { closeBrowser, within } from '../lib/stream.ts';

const CUT_PORT = Number(process.env.E2E_PAGE_PING_CUT_PORT ?? '18216');
/** How long the server is stopped over WebSockets, in ms. */
const STOP_MS = 3000;
const HOST_PAGE = '/__page_ping_host.html';
const HOST_HTML = `<!doctype html><body style="margin:0">
<iframe src="/" allow="autoplay" style="width:${WIDTH}px;height:${HEIGHT}px;border:0"></iframe>
<script>
window.__pongs = {};
addEventListener('message', (e) => { if (e.data && e.data.type === 'pagePong') __pongs[e.data.id] = e.data; });
</script>`;

type Mode = 'websockets' | 'webtransport' | 'webrtc';

/** What a ping was answered. */
interface Pong {
    rtt_ms?: number;
    error?: string;
}

declare global {
    interface Window {
        __pongs?: Record<string, Pong>;
        __pcs?: RTCPeerConnection[];
    }
}

/** The embedding page, the client's frame in it, and the server it streams from. */
interface Embedded {
    res: Checks;
    server: Started;
    /** The path the session socket takes, where the block cuts it. */
    relay: CutRelay | null;
    page: Page;
    frame: Frame;
}

/**
 * Waits for a reading that is not null.
 * @returns The reading, or null when none came within `boundMs`.
 */
async function until<T>(boundMs: number, read: () => Promise<T | null>): Promise<T | null> {
    for (const end = Date.now() + boundMs; Date.now() < end; await sleep(100)) {
        const got = await read();
        if (got !== null) return got;
    }
    return null;
}

/** Whether the client in `frame` shows video. */
const streaming = (frame: Frame): Promise<true | null> => within(frame.evaluate(() =>
    Number(Reflect.get(window, 'videoChunksReceived')) > 0 || (document.querySelector('video')?.videoWidth ?? 0) > 0 || null)).catch(() => null);

let asked = 0;

/** Posts a ping from the embedding page and returns its id. */
async function ask(page: Page): Promise<string> {
    const id = `p${++asked}`;
    await within(page.evaluate((i) => {
        document.querySelector('iframe')?.contentWindow?.postMessage({ type: 'pagePing', id: i }, location.origin);
    }, id));
    return id;
}

/** The reply to `id`, or null when none came within `boundMs`. */
const reply = (page: Page, id: string, boundMs: number): Promise<Pong | null> =>
    until(boundMs, () => within(page.evaluate((i) => window.__pongs?.[i] ?? null, id)));

/** Asks until a ping is answered with a round trip, for up to a minute. */
const back = (page: Page): Promise<Pong | null> => until(60_000, async () => {
    const pong = await reply(page, await ask(page), 2000);
    return pong?.rtt_ms === undefined ? null : pong;
});

/** Runs `body` with the server stopped, and lets it go on after. */
async function stopped<T>(server: Started, body: () => Promise<T>): Promise<T> {
    process.kill(server.pid, 'SIGSTOP');
    try {
        return await body();
    } finally {
        process.kill(server.pid, 'SIGCONT');
    }
}

/** Streams from a fresh server into the embedding page, reached through `port` where one is given, and runs `body` over it. */
async function embedded(name: string, engine: Engine, mode: Mode, wayland: boolean, body: (e: Embedded) => Promise<void>, port?: number): Promise<void> {
    const res = new Checks(`page-ping-${name}`);
    const host = new Host(suiteOf(import.meta.filename));
    try {
        const server = await host.start({ label: name, mode, wayland });
        const relay = port === undefined ? null : await CutRelay.start(port, server.port);
        const browser = await launchBrowser(engine);
        try {
            const context = await browser.newContext({ viewport: { width: WIDTH, height: HEIGHT } });
            await context.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';${PC_TAP_JS}` });
            // Unrouted once served: while a route is set, WebKit fails the client's blob: workers.
            const hostPage = (u: URL): boolean => u.pathname === HOST_PAGE;
            await context.route(hostPage, async (route) => {
                await route.fulfill({ contentType: 'text/html', body: HOST_HTML });
                await context.unroute(hostPage);
            });
            const page = await context.newPage();
            await page.goto(`${relay ? `http://127.0.0.1:${port}` : server.url}${HOST_PAGE}`);
            const frame = await until(60_000, async () => {
                const inner = page.frames().find((f) => f.parentFrame() !== null);
                return inner && await streaming(inner) ? inner : null;
            });
            res.check('the embedded client streams', frame !== null);
            if (frame) await body({ res, server, relay, page, frame });
        } finally {
            await closeBrowser(browser);
            await relay?.stop();
        }
    } finally {
        await host.close();
    }
    res.finish();
}

/** One cell: an engine streaming over a transport from a display server. */
const cell = (engine: Engine, mode: Mode, wayland: boolean): void => {
    const name = `${{ websockets: 'ws', webtransport: 'wt', webrtc: 'wr' }[mode]}-${wayland ? 'wl' : 'x11'}-${engine}`;
    test(name, () => embedded(name, engine, mode, wayland, async ({ res, server, page, frame }) => {
        const first = await reply(page, await ask(page), 5000);
        res.check('a ping is answered with its round trip', first?.rtt_ms !== undefined, first);

        const id = await stopped(server, async () => {
            const held = await ask(page);
            await sleep(STOP_MS);
            const down = mode !== 'webrtc' || await until(20_000, () =>
                within(frame.evaluate(() => window.__pcs?.at(-1)?.connectionState === 'disconnected' || null)));
            res.check('with the server stopped, a ping gets no reply', down && await reply(page, held, 200) === null, { down });
            return held;
        });
        const late = await reply(page, id, 20_000);
        res.check('and its round trip once the server runs again', (late?.rtt_ms ?? 0) >= STOP_MS, late);

        const gone = await stopped(server, async () => {
            const held = await ask(page);
            await sleep(500);
            await page.evaluate(() => { document.querySelector('iframe')?.setAttribute('src', 'about:blank'); });
            return reply(page, held, 5000);
        });
        res.check('a ping outstanding when the client\'s page goes away is answered closed', gone?.error === 'closed', gone);
    }));
};

for (const engine of ['chromium', 'firefox', 'webkit'] as const) {
    cell(engine, 'websockets', false);
    cell(engine, 'webrtc', false);
}
cell('chromium', 'webtransport', false);
cell('chromium', 'websockets', true);

test('reconnect-ws', () => embedded('reconnect-ws', 'chromium', 'websockets', false, async ({ res, server, relay, page }) => {
    const dropped = await stopped(server, async () => {
        const held = await ask(page);
        await sleep(500);
        relay?.cut();
        return reply(page, held, 5000);
    });
    res.check('a ping outstanding when the socket is cut is answered closed', dropped?.error === 'closed', dropped);
    const again = await back(page);
    res.check('and one asked once the client is back is answered with its round trip', again !== null, again);
}, CUT_PORT));

test('reconnect-wr', () => embedded('reconnect-wr', 'chromium', 'webrtc', false, async ({ res, server, page }) => {
    const dropped = await stopped(server, async () => reply(page, await ask(page), 40_000));
    res.check('a ping outstanding when the connection does not heal is answered closed', dropped?.error === 'closed', dropped);
    const again = await back(page);
    res.check('and one asked once the client is back is answered with its round trip', again !== null, again);
}));
