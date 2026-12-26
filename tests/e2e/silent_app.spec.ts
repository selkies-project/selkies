/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The session of a Home Screen app that stays hidden and silent
// (lib/page-leave.ts). iPadOS and iOS tell the page of such an app that it is
// hidden and nothing more, closed or not, so the app is played here by what its
// page is told: Safari's name and `navigator.standalone`, a touch screen, and
// `visibilitychange`. The page's wall clock is set forward by hand, which is
// also what a page sees that the system froze.
//
// websockets, webtransport, webrtc: sound holds a hidden app's session, also one
// that begins as the five minutes are up, and less than five minutes of silence
// leave it; five end it at the server, and neither time nor a sound brings it
// back before the app is shown. It then reloads into a new session under the
// tab id it had. One frozen for an hour does as it is shown, and one hidden for
// less goes on as it was. The microphone and a file on its way up hold a silent
// session until they are done; sound the page plays muted does not. In the
// webtransport mode the app streams over the WebSocket, as every page in WebKit
// does.
// others: a tab, an app in view, and an installed app of any other system stay.
import type { BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { fields } from '../../web/selkies-web-core/lib/narrow.ts';
import { launchBrowser } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { pulseSine, pulseUnload } from '../lib/desktop.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { launchMic, toggle, waitStatus } from '../lib/microphone.ts';
import { closeBrowser, waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const MINUTE = 60_000;
/** Time for two of the page's looks, one a second, after its clock was set forward. */
const LOOKS_MS = 2500;
/** How long the server may take to see a session end, in ms. */
const END_MS = 5000;
/** How long the page's thread is held while a sound begins, in ms. */
const HELD_MS = 3000;
/** How long an ended session is watched for a reconnect, past the longest first retries. */
const WATCH_MS = 8000;

type Mode = 'websockets' | 'webtransport' | 'webrtc';

/** Safari's name on an iPad, which is its name on a Mac. */
const SAFARI = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.2 Safari/605.1.15';

/** What a page is told of where it runs: Safari alone has `standalone`. */
interface Place {
    agent?: string;
    standalone?: boolean;
    touch: number;
    installed?: boolean;
}

const HOME_SCREEN: Place = { agent: SAFARI, standalone: true, touch: 5 };
const ELSEWHERE: Readonly<Record<string, Place>> = {
    'a Safari tab on an iPad': { agent: SAFARI, standalone: false, touch: 5 },
    'an installed app on Android': { touch: 5, installed: true },
    "a desktop's installed app": { touch: 0, installed: true },
    "a Safari app in a Mac's Dock": { agent: SAFARI, standalone: true, touch: 0, installed: true },
};

declare global {
    interface Window {
        __hide(hidden: boolean): void;
        __pass(ms: number): void;
    }
}

/** Has the pages of `context` run at `place`, hidden and their clock set forward at a call. */
async function put(context: BrowserContext, place: Place): Promise<void> {
    await context.addInitScript(({ agent, standalone, touch }: Place) => {
        const given = (on: object, name: string, value: () => unknown): void => { Object.defineProperty(on, name, { configurable: true, get: value }); };
        if (agent !== undefined) given(Navigator.prototype, 'userAgent', () => agent);
        if (standalone !== undefined) given(Navigator.prototype, 'standalone', () => standalone);
        given(Navigator.prototype, 'maxTouchPoints', () => touch);
        window.__hide = (hidden) => {
            given(document, 'hidden', () => hidden);
            given(document, 'visibilityState', () => (hidden ? 'hidden' : 'visible'));
            document.dispatchEvent(new Event('visibilitychange', { bubbles: true }));
        };
        const now = Date.now;
        let ahead = 0;
        Date.now = () => now() + ahead;
        window.__pass = (ms) => { ahead += ms; };
    }, place);
}

const hide = (page: Page, hidden = true): Promise<void> => within(page.evaluate((h) => { window.__hide(h); }, hidden));

/** Sets the page's clock `ms` forward and gives it time to look at it. */
async function pass(page: Page, ms: number): Promise<void> {
    await within(page.evaluate((t) => { window.__pass(t); }, ms));
    await sleep(LOOKS_MS);
}

/** Has the page play its sound to nobody: at no volume, or over WebRTC by a muted video element, as before a press where the browser wants one. */
const mute = (page: Page): Promise<void> => within(page.evaluate(() => {
    window.postMessage({ type: 'setMute', value: true }, window.location.origin);
    for (const video of document.querySelectorAll('video')) video.muted = true;
}));

const tabId = (page: Page): Promise<string | null> => within(page.evaluate(() => localStorage.getItem('selkies_tab_id')));

/** The transport of each page the server at `url` has connected. */
async function transports(url: string): Promise<unknown[]> {
    const listed = fields(await (await fetch(`${url}/api/sessions`)).json()).sessions;
    if (!Array.isArray(listed)) throw new Error('no session list');
    return listed.map((session) => fields(session).transport);
}

/** How many pages the server at `url` has connected. */
const sessions = async (url: string): Promise<number> => (await transports(url)).length;

/** The time in ms the server took to see its last session end, or null past END_MS. */
async function gone(url: string): Promise<number | null> {
    for (const from = Date.now(); Date.now() - from < END_MS; await sleep(50)) if (await sessions(url) === 0) return Date.now() - from;
    return null;
}

async function app(host: Host, res: Checks, mode: Mode): Promise<void> {
    const { url } = await host.start({ label: mode, mode });
    const over = mode === 'webtransport' ? 'websockets' : mode;
    const [browser, page, errors] = await launchMic(url, mode, true, (context) => put(context, HOME_SCREEN));
    let tone: string | null = null;
    try {
        /** Whether the page streams, over the transport it is to have and in the one session there is. */
        const streams = async (): Promise<boolean> => (mode === 'webrtc' ? await waitWrVideo(page) : await waitWsVideo(page, 45)) !== null && (await transports(url)).join() === over;
        /** Whether what `act` does has the page reload within 15 s. */
        const reloads = async (act: () => Promise<unknown>): Promise<boolean> => {
            const loaded = page.waitForEvent('load', { timeout: 15_000 }).then(() => true, () => false);
            await act();
            return loaded;
        };
        res.check(`the app streams over ${over}`, await streams(), await transports(url));
        const id = await tabId(page);

        await page.mouse.click(640, 360);
        tone = pulseSine();
        await sleep(3000);
        await hide(page);
        await pass(page, 4 * MINUTE);
        await pass(page, 4 * MINUTE);
        res.check('hidden for eight minutes with sound, it goes on', await sessions(url) === 1);
        pulseUnload(tone);
        tone = null;
        await sleep(2000);
        await pass(page, 4 * MINUTE);
        res.check('so it does through four minutes of silence', await sessions(url) === 1);
        // No look comes between the sound's begin and the end of the five minutes.
        const held = within(page.evaluate(([ms, t]) => {
            for (const from = performance.now(); performance.now() - from < Number(ms);) { /* hold the thread */ }
            window.__pass(Number(t));
        }, [HELD_MS, MINUTE]));
        await sleep(300);
        tone = pulseSine();
        await held;
        await sleep(LOOKS_MS);
        res.check('a sound that begins as the five minutes are up holds it', await sessions(url) === 1);
        pulseUnload(tone);
        tone = null;
        await sleep(2000);
        await pass(page, 4 * MINUTE);
        await pass(page, MINUTE);
        const took = await gone(url);
        res.check('five minutes of silence end its session', took !== null, `${took} ms`);
        tone = pulseSine();
        let most = 0;
        for (const from = Date.now(); Date.now() - from < WATCH_MS; await sleep(200)) most = Math.max(most, await sessions(url));
        res.check('and neither time nor a sound brings it back', took !== null && most === 0, `${most} sessions`);
        pulseUnload(tone);
        tone = null;

        res.check('shown again, the app reloads', await reloads(() => hide(page, false)));
        res.check('into a session that streams under its own id', await streams() && id !== null && await tabId(page) === id, id);

        await hide(page);
        res.check('frozen for an hour, it reloads as it is shown', await reloads(() => within(page.evaluate(() => {
            window.__pass(3_600_000);
            window.__hide(false);
        }))));
        res.check('into a session that streams', await streams());

        await hide(page);
        await pass(page, 4 * MINUTE);
        await within(page.evaluate(() => { document.title = 'the same page'; }));
        await hide(page, false);
        await sleep(LOOKS_MS);
        res.check('hidden for four minutes, it goes on as it was', await page.title() === 'the same page' && await streams());

        await mute(page);
        tone = pulseSine();
        await toggle(page, true);
        res.check('the microphone is on', await waitStatus(page, true));
        await hide(page);
        await pass(page, 4 * MINUTE);
        await pass(page, 4 * MINUTE);
        res.check('a muted app with its microphone on goes on', await sessions(url) === 1);
        let arrive = (): void => { throw new Error('no upload was begun'); };
        const arrived = new Promise<void>((resolve) => { arrive = resolve; });
        await page.route('**/api/upload', async (route) => {
            await arrived;
            await route.continue();
        });
        await page.setInputFiles('#globalFileInput', { name: 'silent-app.txt', mimeType: 'text/plain', buffer: Buffer.from('on its way') });
        await toggle(page, false);
        res.check('the microphone is off', await waitStatus(page, false));
        await pass(page, 4 * MINUTE);
        await pass(page, 4 * MINUTE);
        res.check('so does one with a file on its way up', await sessions(url) === 1);
        arrive();
        await sleep(LOOKS_MS);
        await pass(page, 4 * MINUTE);
        await pass(page, MINUTE);
        res.check('and ends its session once both are done, its muted sound playing on', await gone(url) !== null);
        res.check('no page errors', errors.length === 0, errors.join('; '));
    } finally {
        pulseUnload(tone);
        await closeBrowser(browser);
    }
}

async function others(host: Host, res: Checks): Promise<void> {
    const { url } = await host.start({ label: 'others' });
    const browser = await launchBrowser('chromium');
    try {
        const pages: [string, Page][] = [];
        for (const [name, place] of Object.entries({ ...ELSEWHERE, 'an app in view': HOME_SCREEN })) {
            const context = await browser.newContext({ viewport: { width: 1280, height: 720 } });
            await put(context, place);
            const page = await context.newPage();
            if (place.installed) {
                await (await context.newCDPSession(page)).send('Emulation.setEmulatedMedia', { features: [{ name: 'display-mode', value: 'standalone' }] });
            }
            await page.goto(url);
            res.check(`${name} streams`, await waitWsVideo(page, 45) !== null);
            pages.push([name, page]);
        }
        for (const [name, page] of pages) {
            if (name in ELSEWHERE) await hide(page);
            await within(page.evaluate((t) => { window.__pass(t); }, 60 * MINUTE));
        }
        await sleep(LOOKS_MS);
        for (const [name, page] of pages) {
            const state = await within(page.evaluate((): unknown => {
                const socket: unknown = Reflect.get(window, 'selkiesTransport');
                return socket instanceof Object ? Reflect.get(socket, 'readyState') : null;
            }));
            res.check(`${name} stays connected through an hour of silence`, state === 1, state);
        }
        res.check('and the server has them all', await sessions(url) === pages.length, await sessions(url));
    } finally {
        await closeBrowser(browser);
    }
}

const BLOCKS: Readonly<Record<string, (host: Host, res: Checks) => Promise<void>>> = {
    websockets: (host, res) => app(host, res, 'websockets'),
    webtransport: (host, res) => app(host, res, 'webtransport'),
    webrtc: (host, res) => app(host, res, 'webrtc'),
    others,
};

for (const [name, block] of Object.entries(BLOCKS)) {
    test(name, async () => {
        const res = new Checks(`silent-app-${name}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            await block(host, res);
        } finally {
            await host.close();
        }
        res.finish();
    });
}
