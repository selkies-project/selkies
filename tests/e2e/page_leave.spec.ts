/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The session of a page that goes away (lib/page-leave.ts) while the browser
// keeps the page, as Safari does with a tab just closed. The events are
// dispatched by hand on a page that stays, so nothing but the client can end
// the session.
//
// In each cell (an engine, a transport) `beforeunload` alone, which a download
// or a refused navigation fires, leaves the session and its picture running;
// `pagehide` ends it at the server and nothing reconnects it; and a `pageshow`
// from the back/forward cache reloads the page into a new one.
//
// Tests: ws-chromium, ws-firefox, ws-webkit, wt-chromium, wr-chromium, wr-firefox,
// wr-webkit.
import type { Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { closeBrowser, waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

/** How long the server may take to see a session end, in ms. */
const END_MS = 5000;
/** How long a page that left is watched for a reconnect, past the longest first retries. */
const WATCH_MS = 8000;

/** The pages the server at `url` has connected. */
async function sessions(url: string): Promise<number> {
    const body: unknown = await (await fetch(`${url}/api/sessions`)).json();
    const listed: unknown = typeof body === 'object' && body !== null ? Reflect.get(body, 'sessions') : null;
    if (!Array.isArray(listed)) throw new Error(`no session list: ${JSON.stringify(body)}`);
    return listed.length;
}

/** Dispatches a page lifecycle event on the client's window. */
const dispatch = (page: Page, type: string, persisted: boolean): Promise<unknown> => within(page.evaluate(([t, p]) => {
    window.dispatchEvent(t === 'beforeunload' ? new Event(t, { cancelable: true }) : new PageTransitionEvent(String(t), { persisted: Boolean(p) }));
}, [type, persisted]));

for (const mode of ['websockets', 'webtransport', 'webrtc'] as const) for (const engine of ['chromium', 'firefox', 'webkit'] as const satisfies readonly Engine[]) {
    // One engine for WebTransport: how a page leaves is the core's, which WebSockets runs in all three.
    if (mode === 'webtransport' && engine !== 'chromium') continue;
    const name = `${{ websockets: 'ws', webtransport: 'wt', webrtc: 'wr' }[mode]}-${engine}`;
    test(name, async () => {
        const res = new Checks(`page-leave-${name}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            const server = await host.start({ label: name, mode });
            const browser = await launchBrowser(engine);
            try {
                const page = await (await browser.newContext({ viewport: { width: 1280, height: 720 } })).newPage();
                const video = (): Promise<unknown> => mode === 'webrtc' ? waitWrVideo(page) : waitWsVideo(page, 45);
                // The page is told its transport: one that has to find it out reloads into it, under the first question asked.
                await page.addInitScript((m) => { Reflect.set(window, '__SELKIES_STREAMING_MODE__', m); }, mode);
                await page.goto(server.url);
                res.check('the client streams', await video() !== null && await sessions(server.url) === 1);

                await dispatch(page, 'beforeunload', false);
                await sleep(2000);
                res.check('a beforeunload that ends no page leaves its session', await sessions(server.url) === 1);

                await dispatch(page, 'pagehide', true);
                const left = Date.now();
                while (await sessions(server.url) > 0 && Date.now() - left < END_MS) await sleep(50);
                const took = Date.now() - left;
                res.check('a page that goes away ends its session', took < END_MS, `${took} ms`);
                let most = 0;
                while (Date.now() - left < WATCH_MS) {
                    most = Math.max(most, await sessions(server.url));
                    await sleep(200);
                }
                res.check('and nothing brings it back', took < END_MS && most === 0, `${most} sessions`);

                const reloaded = page.waitForEvent('load', { timeout: 15_000 }).then(() => true, () => false);
                await dispatch(page, 'pageshow', true);
                res.check('a page that is shown again reloads', await reloaded);
                res.check('into a session that streams', await video() !== null && await sessions(server.url) === 1);
            } finally {
                await closeBrowser(browser);
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}
