/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// How many may control a session and how many may watch it (`max_controllers`,
// `max_viewers`), on every transport.
//
// websockets / webrtc / webtransport: two pages that open at once under a limit
// of one: one drives, the other watches, is told so, and moves nothing with
// input it sends all the same. The one who drives has a second display beside
// it, and a stranger who asks for one has none. A reload, or a connection that
// the server ends, gives each page what it had. A page over the limit of
// viewers is refused in words. Once the controller left, who watches goes on
// watching, and has the place by a reload. A page that was away for longer than
// its place is kept comes back to watch beside the one that took it.
// secure-websockets / secure-webrtc: with a token table, a limit turns no
// viewer's token into a controller's, and of two pages over it that carry the
// token which has the keyboard, one types.
// switch: the server goes from one transport to the next, and each page has on
// the new one what it had.
// dashboard: the notice the page shows, and a reload of a page whose entry page
// opens the session ahead of the core, as it does over WebTransport.
import type { Browser, BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { isRecord } from '../../web/selkies-web-core/lib/narrow.ts';
import { Checks } from '../lib/checks.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host } from '../lib/host.ts';
import { launchClient, newPage } from '../lib/page.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const MASTER = 'e2e-master-token';
/** Longer than the server keeps the place of a page that left. */
const HOLD_MS = 17_000;

declare global {
    interface Window {
        /** The roles the page's core announced, in order. */
        __roles?: { role: string; limited: boolean }[];
    }
}

/** Keeps what the page announces of its role and the sockets it opens itself, which over WebRTC is its signaling. */
const PAGE_JS = `window.__roles = []; window.addEventListener('message', (e) => {
  if (e.data?.type === 'clientRoleUpdate') window.__roles.push({ role: e.data.role, limited: e.data.limited === true });
});
window.__sockets = []; window.__away = false; window.WebSocket = new Proxy(window.WebSocket, { construct: (real, args) => {
  const socket = window.__away ? new real('ws://127.0.0.1:9/') : new real(...args);
  window.__sockets.push(socket);
  return socket;
} });`;

interface Opened { browser: Browser; context: BrowserContext; page: Page }

/** A page in a browser of its own, with what its core announces of its role kept. */
async function open(url: string, mode: string | undefined, hash?: string): Promise<Opened> {
    return launchClient(url, { mode, hash, prepare: async (context) => { await context.addInitScript({ content: PAGE_JS }); } });
}

/** Whether `ask` comes true within `ms`. */
async function until(ask: () => Promise<boolean>, ms = 15_000): Promise<boolean> {
    for (const end = Date.now() + ms; Date.now() < end; await sleep(200)) if (await ask()) return true;
    return false;
}

const video = (page: Page, mode: string): Promise<unknown> => mode === 'webrtc' ? waitWrVideo(page, 40) : waitWsVideo(page, 40);

/** The last role the page was told of. */
const told = (page: Page): Promise<{ role: string; limited: boolean } | null> =>
    within(page.evaluate(() => window.__roles?.at(-1) ?? null));

/** The words the page shows its user. */
const words = (page: Page): Promise<string> => within(page.evaluate(() => document.body.innerText || ''));

/** The pages connected, each with its id and role. */
async function connected(url: string, headers: Record<string, string> = {}): Promise<{ id: string; role: string }[]> {
    const answer: unknown = await fetch(`${url}/api/sessions`, { headers }).then((r) => r.json()).catch(() => null);
    const sessions: unknown[] = isRecord(answer) && Array.isArray(answer.sessions) ? answer.sessions : Array.isArray(answer) ? answer : [];
    return sessions.filter(isRecord).map((one) => ({ id: String(one.id), role: String(one.role) }));
}

/** How many of them control the session, and how many watch. */
async function roles(url: string, headers: Record<string, string> = {}): Promise<{ controllers: number; viewers: number }> {
    const pages = await connected(url, headers);
    return { controllers: pages.filter((one) => one.role === 'controller').length, viewers: pages.filter((one) => one.role === 'viewer').length };
}

/** End the connection of a page, which comes back by itself. */
const end = (url: string, id: string): Promise<unknown> => fetch(`${url}/api/sessions/${id}`, { method: 'DELETE' });

/** Wait until the session's pointer rests, so that what moves it next is not another page's last move on its way. */
async function atRest(host: Host): Promise<void> {
    let last = '';
    for (let still = 0, tries = 0; still < 4 && tries < 40; tries++) {
        const at = JSON.stringify(await host.pointer());
        still = at === last ? still + 1 : 0;
        last = at;
        await sleep(250);
    }
}

/** Whether the mouse over the page moves the session's pointer. */
async function drives(host: Host, page: Page): Promise<boolean> {
    await page.bringToFront();
    await atRest(host);
    for (const [x, y] of [[300, 200], [700, 500], [420, 330]] as const) {
        const before = await host.pointer();
        await page.mouse.move(x, y, { steps: 3 });
        await sleep(600);
        const after = await host.pointer();
        if (before && after && Math.hypot(after[0] - before[0], after[1] - before[1]) > 20) return true;
    }
    return false;
}

/** Whether input the page's core would not send moves the pointer when it is sent all the same. */
async function forces(host: Host, page: Page): Promise<boolean> {
    await atRest(host);
    const before = await host.pointer();
    await within(page.evaluate<void>(`(() => {
        for (const at of ['150,150', '640,100']) window.webrtcInput?.send('m,' + at + ',0,0');
        window.selkiesTransport?.send('m,111,222,0,0');
    })()`));
    await sleep(800);
    const after = await host.pointer();
    return JSON.stringify(before) !== JSON.stringify(after);
}

/** Take the page's network from it, but for a connection its worker holds, or give it back. */
async function away(opened: Opened, gone: boolean): Promise<void> {
    if (gone) await opened.context.route('**/api/**', (route) => route.abort());
    else await opened.context.unroute('**/api/**');
    await within(opened.page.evaluate<void>(`(() => {
        window.__away = ${gone};
        if (${gone}) for (const socket of window.__sockets) socket.close();
    })()`));
}

for (const mode of ['websockets', 'webrtc', 'webtransport']) {
    test(mode, async () => {
        const res = new Checks(`controller-limit-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        const browsers: Browser[] = [];
        const another = async (hash?: string): Promise<Opened> => {
            const opened = await open(url, mode, hash);
            browsers.push(opened.browser);
            return opened;
        };
        let url = '';
        try {
            ({ url } = await host.start({ label: mode, mode, env: { SELKIES_MAX_CONTROLLERS: '1', SELKIES_MAX_VIEWERS: '2' } }));
            const pair = await Promise.all([another(), another()]);
            res.check('two pages that open at once both stream', (await Promise.all(pair.map(({ page }) => video(page, mode)))).every(Boolean));
            const now = await roles(url);
            res.check('one of them controls the session and one watches', now.controllers === 1 && now.viewers === 1, now);
            const first = await told(pair[0].page);
            const [driver, watcher] = first?.limited ? [pair[1], pair[0]] : pair;
            const verdict = await told(watcher.page);
            res.check('the one that watches is told why', verdict?.role === 'viewer' && verdict.limited, verdict);
            res.check('the other drives', await drives(host, driver.page), await told(driver.page));
            res.check('the one that watches does not', !await drives(host, watcher.page));
            res.check('nor with input it sends all the same', !await forces(host, watcher.page));

            const second = await newPage(driver.context, url, { mode, hash: '#display2-right' });
            res.check('a second display of the one who drives streams', Boolean(await video(second, mode)));
            res.check('and takes no place of another', (await roles(url)).controllers === 2, await roles(url));
            const stranger = await another('#display3-right');
            res.check("a stranger's page for a display of its own streams", Boolean(await video(stranger.page, mode)));
            const all = await roles(url);
            res.check('and watches', all.controllers === 2 && all.viewers === 2, all);

            for (const [hash, text] of [['', 'This session already has all the people it takes'], ['#shared', 'This session already has all the viewers it takes']] as const) {
                const late = await another(hash);
                res.check(`one more page (${hash || 'no fragment'}) is refused in words`,
                    await until(async () => (await words(late.page)).includes(text)), (await words(late.page)).slice(0, 200));
                await sleep(3000);
                res.check('and stays away', (await roles(url)).viewers === 2, await roles(url));
                await late.browser.close();
            }

            await watcher.page.reload({ waitUntil: 'load' });
            res.check('a reload of the one that watches streams', Boolean(await video(watcher.page, mode)));
            res.check('and leaves it watching', !await drives(host, watcher.page), await told(watcher.page));
            await driver.page.reload({ waitUntil: 'load' });
            res.check('a reload of the one who drives streams', Boolean(await video(driver.page, mode)));
            res.check('and has its place back', await until(() => drives(host, driver.page)), await told(driver.page));

            for (const { id } of await connected(url)) await end(url, id);
            const back = { controllers: 2, viewers: 2 };
            res.check('pages whose connections the server ended come back as what they were',
                await until(async () => JSON.stringify(await roles(url)) === JSON.stringify(back), 30_000), await roles(url));
            res.check('the one who drives drives', await until(() => drives(host, driver.page), 20_000), await told(driver.page));
            res.check('the one that watches watches', !await drives(host, watcher.page), await told(watcher.page));

            await driver.browser.close();
            // A WebTransport session that ends without a word is missed only a while later.
            await until(async () => (await roles(url)).controllers === 0, 30_000);
            await sleep(HOLD_MS);
            const left = await roles(url);
            res.check('once the controller left, who watches goes on watching', left.controllers === 0 && left.viewers === 2, left);
            res.check('and streams', Boolean(await video(watcher.page, mode)));
            res.check('without the keyboard in hand unasked', !await drives(host, watcher.page));
            await watcher.page.reload({ waitUntil: 'load' });
            await video(watcher.page, mode);
            res.check('a reload gives it the place', await until(() => drives(host, watcher.page), 20_000), await told(watcher.page));

            await away(watcher, true);
            for (const { id, role } of await connected(url)) if (role === 'controller') await end(url, id);
            await until(async () => (await roles(url)).controllers === 0, 30_000);
            await sleep(HOLD_MS);
            const next = await another();
            await video(next.page, mode);
            res.check('a page that is away for longer loses it to the next', await until(() => drives(host, next.page)), await told(next.page));
            await away(watcher, false);
            const after = { controllers: 1, viewers: 2 };
            res.check('and comes back to watch', await until(async () => JSON.stringify(await roles(url)) === JSON.stringify(after), 60_000), await roles(url));
            // Over a WebSocket it loads again for that, and is not to be asked anything meanwhile.
            const learns = async (): Promise<boolean> => (await told(watcher.page).catch(() => null))?.limited === true;
            res.check('told so', await until(learns, 30_000));
            res.check('with a picture', Boolean(await video(watcher.page, mode)));
            res.check('and without the keyboard', !await drives(host, watcher.page) && await drives(host, next.page));
        } finally {
            for (const browser of browsers) await browser.close().catch(() => undefined);
            await host.close();
        }
        res.finish();
    });
}

for (const mode of ['websockets', 'webrtc']) {
    test(`secure-${mode}`, async () => {
        const res = new Checks(`controller-limit-secure-${mode}`);
        const host = new Host(suiteOf(import.meta.filename));
        const browsers: Browser[] = [];
        const auth = { Authorization: `Bearer ${MASTER}` };
        try {
            const { url } = await host.start({ label: `secure-${mode}`, mode, env: { SELKIES_MASTER_TOKEN: MASTER, SELKIES_MAX_CONTROLLERS: '1' } });
            const provision = async (tokens: Record<string, unknown>): Promise<boolean> => (await fetch(`${url}/api/tokens`, {
                method: 'POST', body: JSON.stringify(tokens), headers: { ...auth, 'Content-Type': 'application/json' } })).ok;
            const enter = async (token: string): Promise<Page> => {
                const opened = await open(url, mode, `#token=${token}`);
                browsers.push(opened.browser);
                await video(opened.page, mode);
                return opened.page;
            };
            const eye = { role: 'viewer' };
            res.check('tokens are provisioned', await provision({ one: { role: 'controller' }, two: { role: 'controller' }, eye }));
            const viewer = await enter('eye');
            res.check("a viewer's token watches with every place free", !await drives(host, viewer) && !(await told(viewer))?.limited, await told(viewer));
            const one = await enter('one');
            res.check("a controller's token drives", await drives(host, one), await told(one));
            const two = await enter('two');
            const verdict = await told(two);
            res.check('one more watches', verdict?.limited === true && !await drives(host, two), verdict);
            const beside = await enter('two');
            res.check('and a second page of it', !await drives(host, beside), await told(beside));

            res.check('the table hands the keyboard to the token over the limit',
                await provision({ one: { role: 'controller' }, two: { role: 'controller', mk_control: true }, eye }));
            res.check('which has it at once', await until(() => drives(host, two)), await told(two));
            res.check('on one page alone', !await drives(host, beside) && !await forces(host, beside));
            res.check('and the one that drove has it no more', !await drives(host, one));
            const now = await roles(url, auth);
            res.check('nobody was disconnected or made a controller', now.controllers === 1 && now.viewers === 3, now);
        } finally {
            for (const browser of browsers) await browser.close().catch(() => undefined);
            await host.close();
        }
        res.finish();
    });
}

test('switch', async () => {
    const res = new Checks('controller-limit-switch');
    const host = new Host(suiteOf(import.meta.filename));
    const browsers: Browser[] = [];
    try {
        const { url } = await host.start({ label: 'switch', mode: 'websockets', env: { SELKIES_MAX_CONTROLLERS: '1', SELKIES_ENABLE_DUAL_MODE: 'true' } });
        const driver = await open(url, undefined);
        browsers.push(driver.browser);
        res.check('the first page streams', Boolean(await waitWsVideo(driver.page, 40)));
        const watcher = await open(url, undefined);
        browsers.push(watcher.browser);
        res.check('and the second', Boolean(await waitWsVideo(watcher.page, 40)));
        for (const mode of ['webtransport', 'webrtc', 'websockets', 'webrtc']) {
            const switched = await fetch(`${url}/api/switch`, { method: 'POST', body: JSON.stringify({ mode }), headers: { 'Content-Type': 'application/json' } });
            res.check(`${mode}: the server goes over`, switched.ok, switched.status);
            await sleep(2000);
            const both = { controllers: 1, viewers: 1 };
            res.check(`${mode}: both pages come along`, await until(async () => JSON.stringify(await roles(url)) === JSON.stringify(both), 40_000), await roles(url));
            await Promise.all([video(driver.page, mode), video(watcher.page, mode)]);
            res.check(`${mode}: the first still drives`, await until(() => drives(host, driver.page), 20_000), await told(driver.page));
            res.check(`${mode}: and the second still watches`, !await drives(host, watcher.page), await told(watcher.page));
        }
    } finally {
        for (const browser of browsers) await browser.close().catch(() => undefined);
        await host.close();
    }
    res.finish();
});

test('dashboard', async () => {
    const res = new Checks('controller-limit-dashboard');
    const host = new Host(suiteOf(import.meta.filename));
    const browsers: Browser[] = [];
    try {
        for (const [ui, mode] of [['false', 'websockets'], ['true', 'websockets'], ['false', 'webrtc'], ['false', 'webtransport']] as const) {
            const label = `${mode}${ui === 'true' ? '-rust' : ''}`;
            const { url } = await host.start({ label, mode, env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_MAX_CONTROLLERS: '1', SELKIES_UI_RUST: ui } });
            const notice = (page: Page): Promise<boolean> => until(async () => (await words(page)).includes('so you are watching'), 20_000);
            const first = await open(url, mode);
            browsers.push(first.browser);
            await video(first.page, mode);
            const second = await open(url, mode);
            browsers.push(second.browser);
            res.check(`${label}: a page without a place to control the session says so`, await notice(second.page), (await words(second.page)).slice(0, 300));
            res.check(`${label}: and the one that has it does not`, !(await words(first.page)).includes('so you are watching'));
            await first.page.reload({ waitUntil: 'load' });
            await video(first.page, mode);
            const now = await roles(url);
            res.check(`${label}: nor after a reload, which finds its place`, now.controllers === 1 && !await until(async () => (await words(first.page)).includes('so you are watching'), 3000), now);
            await first.browser.close();
            await second.browser.close();
            await host.stop();
        }
    } finally {
        for (const browser of browsers) await browser.close().catch(() => undefined);
        await host.close();
    }
    res.finish();
});
