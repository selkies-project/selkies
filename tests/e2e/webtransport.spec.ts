/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// The WebSockets session over WebTransport (the `webtransport` mode), in Chromium.
//
// session:  a page of a server that offers it streams over it: picture, sound
//           with no packet missing, the pointer; a #shared viewer beside it
//           does too and moves nothing; a dropped session comes back over it; a page whose
//           browser is killed, which no packet tells of, is let go in seconds.
// secure:   with a master token and no other credential, the offer takes a
//           session token and is refused to a request without one and to
//           another site's page; a controller's page drives the pointer from
//           its first move on, page after page, since the server speaks before
//           the page does there; a viewer's does not; a token taken away ends
//           its page's session for good.
// https:    over the server's own HTTPS, on a certificate nobody trusts, the
//           page pins WebTransport's own.
// early:    a page's session is begun while its core still loads, and taken as
//           the core comes; one the server let go of by then is asked for anew.
// fallback: a page whose QUIC goes nowhere streams over the WebSocket in a few
//           seconds and asks no second time; a page in WebKit, and one of a
//           server that offers none, ask nothing at all; one that did not know
//           the server's mode goes over as it learns it.
// silence:  a still screen's session is left alone; one whose packets stop
//           coming, which nothing else tells of, is opened anew in a few
//           seconds, over WebTransport while the network still carries it and
//           over the WebSocket once it does not.
// back:     a page that lost UDP runs over the WebSocket, and goes back to a
//           session by itself once UDP is back: the picture and the sound run on
//           through it, keys typed meanwhile arrive once and in order, a key held
//           stays held; a viewer goes back too, and the server ends up with those two pages.
// crowd:    a page that leaves a dead path as others of its address connect, whose
//           first sockets the server turns away for that, loses no key typed then.
// taken:    a page whose session another takes over while it tries the way back
//           stays ended, and leaves the other alone.
// switch:   the third streaming mode, on a server started without it: nothing
//           is bound on UDP until the dashboard chooses it, and nothing after it
//           is left; every page goes over in place, both ways, its document, the
//           capture, and the sound running on; to WebRTC and back a page loads
//           itself again; a port taken by another program is said to have
//           failed and leaves the mode as it was.
// held:     a key and a mouse button held as the mode changes, either way, stay
//           held, and are let go as the user lets go.
// hop:      a page away while the mode changed comes back over the transport it
//           knew and goes over at once: the sound its user switched off stays
//           off, and the microphone switched on is on.
// choice:   every layout offers it as experimental; a page that cannot have it
//           (Safari, no secure context) sees it disabled with the reason; where
//           the server runs it, Safari and a page whose network loses it say in a
//           line why they stream over the WebSocket; a server that forbids
//           changing the mode shows no choice and refuses the switch.
import { spawn } from 'node:child_process';
import { createSocket, type Socket } from 'node:dgram';

import type { BrowserContext, Page } from '@playwright/test';
import { chromium, test } from '@playwright/test';

import { BROWSER_ARGS, launchBrowser } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { CutRelay, cutState, HOOKS, keycodes, longestSilence, longestStall, pageNow, post } from '../lib/cut.ts';
import { choices, control, openVideoSettings } from '../lib/dashboard.ts';
import { pulseSine, pulseUnload } from '../lib/desktop.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host, suitesBin, type InputWatch } from '../lib/host.ts';
import { closeBrowser, waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';
import { fields } from '../../web/selkies-web-core/lib/narrow.ts';

const MASTER = 'e2e-master-token';
const RELAY_PORT = Number(process.env.E2E_CUT_PORT ?? '18214');
/** The dashboard's page, which has the server's mode before it connects, in place of the bare client's. */
/** The line under the choice of the transport, where one is there. */
const modeNote = (page: Page): Promise<string[]> => page.locator('#streamModeNote, [data-id="transport:note"]').allTextContents();

const DASHBOARD = { SELKIES_WEB_ROOT: DASHBOARD_DIST };
const ON = { mode: 'webtransport', env: DASHBOARD };
const OPENED = '[websockets] Connected over WebTransport.';
const BLOCKED = '[websockets] No WebTransport session (blocked).';
const NONE = '[websockets] No WebTransport session (none).';
const REJECTED = 'Server rejected connection: Invalid token. Disabling reconnect.';
const SHIFT_L = 0xffe1;
/** The samples of one 10 ms audio packet: a busy host's scheduling costs a few, a lost packet all. */
const PACKET = 480;
/** A viewport under the still screen's own size, so every page's first frame is a whole one. */
const VIEWPORT = { width: 1280, height: 720 };
/** Longer than a socket gone over from lives on. */
const GONE_OVER_MS = 3500;
const LETTERS = 'abcdefgh';
const SAFARI = 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.4 Safari/605.1.15';

declare global {
    interface Window {
        __pipelines?: { audio?: boolean; microphone?: boolean };
        currentAudioBufferDuration?: number;
        currentAudioUnderrunSamples?: number;
        selkiesTransport?: { close: (code?: number, reason?: string) => void } | null;
    }
}

/** Cuts the page's session as a lost connection would. */
const drop = (page: Page): Promise<void> => within(page.evaluate(() => { window.selkiesTransport?.close(3001, 'dropped'); }));

/** Waits for `met`, up to `ms`. */
async function until(met: () => Promise<boolean>, ms = 5000): Promise<boolean> {
    for (const end = Date.now() + ms; Date.now() < end; await sleep(50)) if (await met()) return true;
    return false;
}

/** A relay in front of the server's UDP port, which can lose the flows it has, or every one. */
class Relay {
    port = 0;
    _front: Socket = createSocket('udp4');
    _flows = new Map<number, { up: Socket; dead: boolean }>();
    _closed = false;

    async start(server: number): Promise<void> {
        this._front.on('message', (data, from) => {
            if (this._closed) return;
            let flow = this._flows.get(from.port);
            if (!flow) {
                const up = createSocket('udp4');
                const fresh = { up, dead: false };
                up.on('message', (back) => { if (!fresh.dead && !this._closed) this._front.send(back, from.port, from.address); });
                this._flows.set(from.port, fresh);
                flow = fresh;
            }
            if (!flow.dead) flow.up.send(data, server, '127.0.0.1');
        });
        await new Promise<void>((resolve) => { this._front.bind(0, '127.0.0.1', resolve); });
        this.port = this._front.address().port;
    }

    /** Loses every flow there is; a new one goes through. */
    strand(): void { for (const flow of this._flows.values()) flow.dead = true; }

    /** Lets nothing through any more. */
    shut(): void { this._closed = true; }

    /** Lets everything through again. */
    open(): void { this._closed = false; }

    close(): void {
        this._front.close();
        for (const { up } of this._flows.values()) up.close();
    }
}

/** Points the page's session at `port`, whatever the server's offer names. */
const pointAt = (context: BrowserContext, port: number, asked: string[] = []): Promise<unknown> => context.route(/\/api\/webtransport(\?|$)/, async (route) => {
    asked.push(route.request().url());
    const answer = await route.fetch();
    await route.fulfill({ response: answer, body: (await answer.text()).replace(/"port":(\d+|null)/, `"port":${port}`) });
});

/** A page with what its console said of the transport. */
interface Watched {
    page: Page;
    said: string[];
    asked: string[];
}

test.describe('webtransport', () => {
    let host: Host;
    let browser: Awaited<ReturnType<typeof launchBrowser>>;
    test.beforeEach(async () => { host = new Host(suiteOf(import.meta.filename)); browser = await launchBrowser('chromium'); });
    test.afterEach(async () => { await closeBrowser(browser); await host.close(); });

    /** Opens `url` in a context of its own. */
    async function open(url: string, userAgent?: string): Promise<Watched> {
        const context = await browser.newContext({ viewport: VIEWPORT, ignoreHTTPSErrors: true, userAgent });
        const page = await context.newPage();
        const watched: Watched = { page, said: [], asked: [] };
        page.on('console', (m) => { if ([OPENED, BLOCKED, NONE, REJECTED].includes(m.text())) watched.said.push(m.text()); });
        // The socket worker asks, whose requests a page's own events leave out.
        await context.route(/\/api\/webtransport(\?|$)/, async (route) => { watched.asked.push(route.request().url()); await route.continue(); });
        await page.goto(url);
        return watched;
    }

    /** Whether the X pointer comes to (x, y) after the page's mouse moved there. */
    async function moves(page: Page, x: number, y: number, ms = 3000): Promise<boolean> {
        await page.mouse.move(x, y);
        return until(async () => (await host.pointer())?.join() === `${x},${y}`, ms);
    }

    /** Sets the server's session tokens. */
    async function provision(url: string, tokens: Record<string, { role: string }>): Promise<boolean> {
        const headers = { Authorization: `Bearer ${MASTER}`, 'Content-Type': 'application/json' };
        return (await fetch(`${url}/api/tokens`, { method: 'POST', headers, body: JSON.stringify(tokens) })).ok;
    }

    test('session', async () => {
        const res = new Checks('webtransport-session');
        const { url } = await host.start({ label: 'session', ...ON });
        const tone = pulseSine();
        try {
            const { page, said } = await open(url);
            res.check('a page streams over it', await waitWsVideo(page, 30) !== null && said.join() === OPENED, said);
            const underrun = (): Promise<number | null> => within(page.evaluate(() => window.currentAudioUnderrunSamples ?? null));
            await until(async () => await within(page.evaluate(() => window.currentAudioBufferDuration ?? 0)) !== 0);
            await sleep(2000);
            const before = await underrun();
            await sleep(3000);
            const after = await underrun();
            res.check('sound plays with no packet missing', before !== null && after !== null && after - before < PACKET, [before, after]);
            res.check('the pointer follows', await moves(page, 321, 234));

            const viewer = await open(`${url}/#shared`);
            res.check('a viewer beside it streams over it too', await waitWsVideo(viewer.page, 30) !== null && viewer.said.join() === OPENED, viewer.said);
            res.check('and moves nothing', !await moves(viewer.page, 60, 70, 700));
            await viewer.page.context().close();

            await drop(page);
            res.check('a dropped session comes back over it', await until(() => Promise.resolve(said.length === 2), 10_000) && said[1] === OPENED, said);
            res.check('with its input', await moves(page, 432, 123, 8000));

            const gone = "Client for 'primary' disconnected";
            const leaves = await host.mark();
            await page.context().close();
            res.check('a closed page is let go', await host.saw(gone, 15, leaves));
            const doomed = await chromium.launchServer({ headless: true, args: [...BROWSER_ARGS], executablePath: process.env.E2E_CHROME || undefined });
            const last = await (await (await chromium.connect(doomed.wsEndpoint())).newContext({ viewport: VIEWPORT })).newPage();
            await last.goto(url);
            res.check('a page in a browser of its own streams', await waitWsVideo(last, 30) !== null);
            const killed = await host.mark();
            await doomed.kill();
            res.check('and is let go in seconds once that is killed', await host.saw(gone, 15, killed));
        } finally {
            pulseUnload(tone);
        }
        res.finish();
    });

    test('secure', async () => {
        const res = new Checks('webtransport-secure');
        const { url } = await host.start({ label: 'secure', ...ON, env: { ...DASHBOARD, SELKIES_MASTER_TOKEN: MASTER } });
        res.check('tokens are provisioned', await provision(url, { ctl: { role: 'controller' }, eye: { role: 'viewer' } }));
        const status = async (headers: Record<string, string>): Promise<number> => (await fetch(`${url}/api/webtransport`, { method: 'POST', headers })).status;
        res.check('nobody is offered a session without a token', await status({}) === 401);
        res.check("nor another site's page with one", await status({ Authorization: 'Bearer ctl', Origin: 'https://elsewhere.example' }) === 403);

        const dead: number[] = [];
        for (let i = 0; i < 6; i++) {
            const { page, said } = await open(`${url}/#token=ctl`);
            if (await waitWsVideo(page, 30) === null || said.join() !== OPENED || !await moves(page, 200 + 10 * i, 111)) dead.push(i);
            if (i < 5) await page.context().close();
        }
        res.check("a controller's page drives the pointer, one page after the other", dead.length === 0, dead);
        const eye = await open(`${url}/#token=eye`);
        res.check("a viewer's page streams", await waitWsVideo(eye.page, 30) !== null && eye.said.join() === OPENED, eye.said);
        res.check('and moves nothing', !await moves(eye.page, 60, 70, 700));
        res.check('its token never entered a URL', !eye.asked.some((asked) => asked.includes('eye')) && eye.asked.length === 1, eye.asked);
        res.check('a token taken away', await provision(url, { ctl: { role: 'controller' } }));
        await sleep(4000);
        res.check('ends its session for good', eye.said.slice(1).join() === [NONE, REJECTED].join(), eye.said);
        res.finish();
    });

    test('https', async () => {
        const res = new Checks('webtransport-https');
        const server = await host.start({ label: 'https', ...ON, env: { ...DASHBOARD, SELKIES_HTTPS_PORT: '18926' } });
        const { page, said } = await open('https://127.0.0.1:18926/');
        res.check('a page on an untrusted certificate streams over it', await waitWsVideo(page, 30) !== null && said.join() === OPENED, [server.port, said]);
        res.finish();
    });

    test('early', async () => {
        const res = new Checks('webtransport-early');
        const { url } = await host.start({ label: 'early', ...ON });
        for (const [late, asks] of [[1500, 1], [7000, 2]] as const) {
            const context = await browser.newContext({ viewport: VIEWPORT });
            const asked: number[] = [];
            let served = 0;
            await context.route(/\/api\/webtransport(\?|$)/, async (route) => { asked.push(Date.now()); await route.continue(); });
            await context.route('**/selkies-core.js', async (route) => { await sleep(late); served = Date.now(); await route.continue(); });
            const page = await context.newPage();
            const said: string[] = [];
            page.on('console', (m) => { if ([OPENED, BLOCKED, NONE].includes(m.text())) said.push(m.text()); });
            await page.goto(url);
            res.check(`a page whose core comes after ${late} ms streams over it`, await waitWsVideo(page, 30) !== null && said.join() === OPENED, said);
            res.check('having asked before that, and as often as it had to', asked.length === asks && asked[0] < served, [asked.length, served - asked[0]]);
            res.check('with its input', await moves(page, 321, 234));
            await context.close();
        }
        res.finish();
    });

    test('fallback', async () => {
        const res = new Checks('webtransport-fallback');
        // The page is reached through the harness's port, and pointed at a UDP port of a listener it cannot reach.
        const lost = await host.start({ label: 'fallback', ...ON, env: { ...DASHBOARD, SELKIES_WEBTRANSPORT_PORT: '18927' } });
        const context = await browser.newContext({ viewport: VIEWPORT });
        const page = await context.newPage();
        const said: string[] = [];
        const asked: string[] = [];
        page.on('console', (m) => { if (m.text() === OPENED || m.text() === BLOCKED) said.push(m.text()); });
        await pointAt(context, 18928, asked);
        await page.goto(lost.url);
        const from = Date.now();
        const video = await waitWsVideo(page, 30);
        res.check('a page whose QUIC goes nowhere streams over the WebSocket', video !== null && said.join() === BLOCKED, [said, `${Date.now() - from} ms`]);
        await drop(page);
        await sleep(3000);
        res.check('and asks no second time', asked.length === 1 && await moves(page, 432, 123, 8000), asked);
        await context.close();

        const webkit = await host.start({ label: 'webkit', ...ON });
        const safari = await open(webkit.url, SAFARI);
        res.check('a page in WebKit, which stops a session after 16 MiB on its streams, keeps the WebSocket', await waitWsVideo(safari.page, 30) !== null && safari.asked.length === 0 && safari.said.length === 0, [safari.asked, safari.said]);

        // The bare client's page asks for no status and starts on the WebSocket, where the server names the mode.
        const bare = await host.start({ label: 'bare', mode: 'webtransport' });
        const late = await open(bare.url);
        res.check('a page that did not know the mode goes over to it at once', await until(() => Promise.resolve(late.said.length > 0), 3000) && await waitWsVideo(late.page, 30) !== null && late.said.join() === OPENED && await moves(late.page, 345, 123), late.said);

        const none = await host.start({ label: 'off', env: DASHBOARD });
        const plain = await open(none.url);
        res.check('a server that offers none is not asked', await waitWsVideo(plain.page, 30) !== null && plain.asked.length === 0 && plain.said.length === 0, plain.asked);
        res.finish();
    });

    test('silence', async () => {
        const res = new Checks('webtransport-silence');
        const { url, port } = await host.start({ label: 'silence', ...ON });
        const relay = new Relay();
        await relay.start(port);
        try {
            const context = await browser.newContext({ viewport: VIEWPORT });
            await pointAt(context, relay.port);
            const page = await context.newPage();
            const said: string[] = [];
            page.on('console', (m) => { if ([OPENED, BLOCKED, NONE].includes(m.text())) said.push(m.text()); });
            await page.goto(url);
            res.check('a page streams through the relay', await waitWsVideo(page, 30) !== null && said.join() === OPENED, said);
            await sleep(5000);
            res.check("a still screen's session is left alone", said.length === 1 && await moves(page, 210, 120), said);

            relay.strand();
            const from = Date.now();
            res.check('a session gone silent is opened anew', await until(() => Promise.resolve(said.length > 1), 8000) && said[1] === OPENED, [said, `${Date.now() - from} ms`]);
            res.check('with its input', await moves(page, 432, 123, 8000));

            // One cut sooner would be the second in a row, after which the page asks for none.
            await sleep(10_500);
            relay.shut();
            const cut = Date.now();
            res.check('and over the WebSocket where UDP ended', await until(() => Promise.resolve(said.length > 2), 12_000) && said[2] === BLOCKED, [said, `${Date.now() - cut} ms`]);
            res.check('with its input too', await moves(page, 320, 240, 8000));
            await context.close();
        } finally {
            relay.close();
        }
        res.finish();
    });

    test('back', async () => {
        const res = new Checks('webtransport-back');
        const { url, port } = await host.start({ label: 'back', ...ON });
        const relay = new Relay();
        await relay.start(port);
        const painter = spawn(suitesBin('motion-scene'), [process.env.E2E_DISPLAY ?? '', String(VIEWPORT.width), String(VIEWPORT.height), '60'], { stdio: 'ignore' });
        const tone = pulseSine();
        let watch: InputWatch | null = null;
        try {
            const context = await browser.newContext({ viewport: VIEWPORT });
            await context.addInitScript({ content: HOOKS });
            await pointAt(context, relay.port);
            const page = await context.newPage();
            const said: [string, number][] = [];
            page.on('console', (m) => { if (m.text().startsWith('[websockets] ')) said.push([m.text(), Date.now()]); });
            const over = (to: string): boolean => said.some(([text]) => text === `[websockets] Going over to ${to}.`);
            await page.goto(url);
            res.check('a page streams through the relay', await waitWsVideo(page, 30) !== null && said.some(([text]) => text === OPENED));
            // In a window of its own: a tab behind another is let run slowly.
            const beside = await browser.newContext({ viewport: VIEWPORT });
            await pointAt(beside, relay.port);
            const eye = await beside.newPage();
            const seen: string[] = [];
            eye.on('console', (m) => { if (m.text().startsWith('[websockets] ')) seen.push(m.text()); });
            await eye.goto(`${url}/#shared`);
            res.check('and a viewer beside it', await waitWsVideo(eye, 30) !== null);
            await until(async () => await within(page.evaluate(() => window.currentAudioBufferDuration ?? 0)) !== 0);
            // In the middle of the display, over the scene.
            watch = await host.watchInput();
            await page.mouse.move(VIEWPORT.width / 2, VIEWPORT.height / 2);
            await page.mouse.click(VIEWPORT.width / 2, VIEWPORT.height / 2);
            relay.shut();
            const cut = Date.now();
            const fell = await until(() => Promise.resolve(over('the WebSocket')), 12_000);
            res.check('without UDP it goes over to the WebSocket within six seconds', fell && Date.now() - cut < 6000, `${Date.now() - cut} ms`);
            await sleep(1000);
            relay.open();
            await page.keyboard.down('Shift');
            let moved = 0;
            const typed: string[] = [];
            // Up to two waits and the trial itself; letters all the while.
            for (const end = Date.now() + 45_000; Date.now() < end && (!moved || Date.now() - moved < 3000); await sleep(100)) {
                const key = LETTERS[typed.length % LETTERS.length];
                await page.keyboard.press(`Key${key.toUpperCase()}`);
                typed.push(key);
                if (!moved && over('WebTransport')) moved = Date.now();
            }
            res.check('with UDP back it goes over to a session by itself', moved > 0, said.map(([text]) => text).slice(-6));
            const now = await pageNow(page);
            const at = now - (Date.now() - moved);
            const state = await cutState(page);
            const [stall, silence] = [longestStall(state.frames, at - 500), longestSilence(state.levels, at - 500)];
            res.check('the picture runs on', stall < 250, `${Math.round(stall)} ms`);
            res.check('and the sound', silence < 100, `${Math.round(silence)} ms`);
            res.check('no notice shows', !state.overlay.some(([t, shown]) => shown && t > at - 500), state.overlay.slice(-2));
            const codes = await keycodes(host, LETTERS);
            const presses = (await watch.events()).filter((e) => e.kind === 'KeyPress' && codes.has(e.detail)).map((e) => codes.get(e.detail));
            res.check('every key arrives, once and in order', presses.join('') === typed.join(''), [typed.length, presses.length, typed.findIndex((key, i) => key !== presses[i])]);
            res.check('a key held through it is held still', await host.keyHeld(0xffe1) === true);
            await page.keyboard.up('Shift');
            res.check('until it is let go', await until(async () => await host.keyHeld(0xffe1) === false));
            const back = await until(() => Promise.resolve(seen.includes('[websockets] Going over to WebTransport.')), 30_000);
            const count = await within(eye.evaluate(() => window.videoChunksReceived ?? 0));
            res.check('the viewer goes back too, and its picture goes on', back && await until(async () => await within(eye.evaluate(() => window.videoChunksReceived ?? 0)) > count + 30), seen);
            await sleep(GONE_OVER_MS);
            const { sessions } = fields(await (await fetch(`${url}/api/sessions`)).json());
            const there = Array.isArray(sessions) ? sessions.map((s) => String(fields(s).transport)).join() : '';
            res.check('and the server has those two pages', there === 'webtransport,webtransport', there);
            await beside.close();
            await context.close();
        } finally {
            await watch?.release();
            painter.kill();
            pulseUnload(tone);
            relay.close();
        }
        res.finish();
    });

    test('crowd', async () => {
        const res = new Checks('webtransport-crowd');
        const { url, port } = await host.start({ label: 'crowd', ...ON });
        const relay = new Relay();
        await relay.start(port);
        let watch: InputWatch | null = null;
        const others: WebSocket[] = [];
        try {
            const context = await browser.newContext({ viewport: VIEWPORT });
            await pointAt(context, relay.port);
            const page = await context.newPage();
            const said: string[] = [];
            page.on('console', (m) => { if (m.text().startsWith('[websockets] ')) said.push(m.text()); });
            await page.goto(url);
            res.check('a page streams through the relay', await waitWsVideo(page, 30) !== null && said.includes(OPENED), said.length);
            watch = await host.watchInput();
            await page.mouse.move(VIEWPORT.width / 2, VIEWPORT.height / 2);
            await page.mouse.click(VIEWPORT.width / 2, VIEWPORT.height / 2);
            const mark = await host.mark();
            relay.shut();
            // The server takes one socket of an address in half a second, and these stand in line before the page's.
            const over = '[websockets] Going over to the WebSocket.';
            for (const end = Date.now() + 12_000; Date.now() < end && !said.includes(over); await sleep(40)) others.push(new WebSocket(`${url.replace('http', 'ws')}/api/websockets?role=viewer`));
            const typed: string[] = [];
            for (let i = 0; i < 30; i++) {
                await sleep(100);
                const key = LETTERS[typed.length % LETTERS.length];
                await page.keyboard.press(`Key${key.toUpperCase()}`);
                typed.push(key);
            }
            const again = said.slice(said.indexOf(over)).filter((text) => text.includes('Reconnecting in place')).length;
            res.check('the server turns it away at first', again > 0 && await host.saw('reconnecting too quickly', 5, mark), again);
            const codes = await keycodes(host, LETTERS);
            const pressed = async (): Promise<string> => ((await watch?.events()) ?? []).filter((e) => e.kind === 'KeyPress' && codes.has(e.detail)).map((e) => codes.get(e.detail)).join('');
            await until(async () => await pressed() === typed.join(''), 5000);
            res.check('and every key arrives, once and in order', await pressed() === typed.join(''), [typed.join(''), await pressed()]);
            await context.close();
        } finally {
            for (const other of others) other.close();
            await watch?.release();
            relay.close();
        }
        res.finish();
    });

    test('taken', async () => {
        const res = new Checks('webtransport-taken');
        const { url, port } = await host.start({ label: 'taken', ...ON, env: { ...DASHBOARD, SELKIES_ENABLE_SHARING: 'false' } });
        const relay = new Relay();
        await relay.start(port);
        try {
            const context = await browser.newContext({ viewport: VIEWPORT });
            const asked: string[] = [];
            await pointAt(context, relay.port, asked);
            relay.shut();
            const page = await context.newPage();
            const said: string[] = [];
            page.on('console', (m) => { if (m.text().startsWith('[websockets] ')) said.push(m.text()); });
            await page.goto(url);
            res.check('a page without UDP streams over the WebSocket', await waitWsVideo(page, 30) !== null && said.includes(BLOCKED));
            relay.open();
            res.check('and tries a session', await until(() => Promise.resolve(asked.length === 2), 20_000), asked.length);
            const other = await open(url);
            res.check('another page takes the session from it meanwhile', await waitWsVideo(other.page, 30) !== null);
            await sleep(5000);
            res.check('which it does not take back', !said.some((text) => text.includes('Going over')) && await moves(other.page, 222, 111), said.slice(-3));
            await context.close();
        } finally {
            relay.close();
        }
        res.finish();
    });

    test('switch', async () => {
        const res = new Checks('webtransport-switch');
        const { url, port } = await host.start({ label: 'switch', env: DASHBOARD });
        const tone = pulseSine();
        const holders: Socket[] = [];
        /** Whether anything holds the server's UDP port. */
        const bound = async (): Promise<boolean> => {
            const probe = createSocket('udp4');
            const taken = await new Promise<boolean>((resolve) => {
                probe.once('error', () => { resolve(true); });
                probe.bind({ port, exclusive: true }, () => { resolve(false); });
            });
            if (!taken) await new Promise<void>((resolve) => { probe.close(() => { resolve(); }); });
            return taken;
        };
        const mode = async (): Promise<unknown> => fields(await (await fetch(`${url}/api/status`)).json()).current_mode;
        const transports = async (): Promise<string> => {
            const { sessions } = fields(await (await fetch(`${url}/api/sessions`)).json());
            return Array.isArray(sessions) ? sessions.map((s) => String(fields(s).transport)).sort().join() : String(sessions);
        };
        try {
            const { page, said } = await open(url);
            const viewer = await open(`${url}/#shared`);
            const pages = [page, viewer.page];
            res.check('a server nobody asked for it streams over the WebSocket', await waitWsVideo(page, 30) !== null && await waitWsVideo(viewer.page, 30) !== null && said.length === 0 && await mode() === 'websockets', said);
            res.check('and holds no UDP port', !await bound());
            await until(async () => await within(page.evaluate(() => window.currentAudioBufferDuration ?? 0)) !== 0);
            for (const p of pages) await p.evaluate(() => { document.documentElement.dataset.stayed = 'yes'; });
            await openVideoSettings(page, 'default');
            const select = await control(page, '#streamModeSelect');
            const began = await host.mark();
            for (const to of ['webtransport', 'websockets', 'webtransport']) {
                const [over, count] = [to === 'webtransport', said.length + 1];
                const underrun = await within(page.evaluate(() => window.currentAudioUnderrunSamples ?? 0));
                const seen = await Promise.all(pages.map((p) => within(p.evaluate(() => window.videoChunksReceived ?? 0))));
                const from = Date.now();
                await select.selectOption(to);
                res.check(`the dashboard switches to ${to}`, await until(async () => await mode() === to));
                const want = over ? 'webtransport,webtransport' : 'websockets,websockets';
                res.check('both pages go over to it', await until(async () => await transports() === want, 10_000), [await transports(), `${Date.now() - from} ms`]);
                if (over) res.check('as they say', await until(() => Promise.resolve(said.length === count)) && said.at(-1) === OPENED && viewer.said.at(-1) === OPENED, [said, viewer.said]);
                res.check(over ? 'on the UDP port' : 'and the UDP port is given up', await until(async () => await bound() === over));
                res.check('their stream goes on', await until(async () => (await Promise.all(pages.map((p, i) => within(p.evaluate((n) => (window.videoChunksReceived ?? 0) > n, seen[i]))))).every(Boolean), 8000));
                res.check('its input too', await moves(page, over ? 400 : 500, 300, 8000));
                await sleep(2000);
                const lost = await within(page.evaluate(() => window.currentAudioUnderrunSamples ?? 0)) - underrun;
                res.check('with less than a second of sound missing', lost < 48_000, `${lost / 48} ms`);
                res.check('the choice shows', await select.inputValue() === to && (await modeNote(page)).length === 0);
            }
            const stayed = await Promise.all(pages.map((p) => within(p.evaluate(() => document.documentElement.dataset.stayed === 'yes'))));
            res.check('no page was loaded again', stayed.every(Boolean), stayed);
            const log = await host.log(began);
            const restarts = log.split('\n').filter((line) => /service: |capture (started|stopped)|(started|starting|stopped|stopping) .*capture/i.test(line));
            res.check('the service and its capture ran on', restarts.length === 0, restarts);
            await page.reload();
            res.check('a page loaded now takes it', await waitWsVideo(page, 30) !== null && await until(async () => (await transports()).startsWith('webtransport,webtransport')), await transports());

            // By way of WebRTC, whose core the page loads itself anew for. The page it leaves shows a <video> too.
            await openVideoSettings(page, 'default');
            const anew = page.waitForEvent('load', { timeout: 45_000 }).then(() => true, () => false);
            await select.selectOption('webrtc');
            res.check('from it to WebRTC, the UDP port given up', await anew && await waitWrVideo(page, 45) !== null && await mode() === 'webrtc' && !await bound());
            await openVideoSettings(page, 'default');
            await select.selectOption('webtransport');
            res.check('and back', await until(async () => await mode() === 'webtransport' && (await transports()).startsWith('webtransport,webtransport'), 20_000) && await waitWsVideo(page, 30) !== null, await transports());

            await openVideoSettings(page, 'default');
            await select.selectOption('websockets');
            res.check('the port is free again', await until(async () => !await bound()));
            const holder = createSocket('udp4');
            holders.push(holder);
            await new Promise<void>((resolve) => { holder.bind({ port, exclusive: true }, resolve); });
            await select.selectOption('webtransport');
            const failed = page.getByText('The streaming mode could not be switched.');
            res.check('a port another program holds is a failure said', await until(async () => await failed.count() > 0, 8000));
            res.check('that leaves the mode as it was', await mode() === 'websockets' && await select.inputValue() === 'websockets' && await moves(page, 600, 333), [await mode(), await select.inputValue()]);
        } finally {
            pulseUnload(tone);
            for (const holder of holders) holder.close();
        }
        res.finish();
    });

    test('held', async () => {
        const res = new Checks('webtransport-held');
        const { url } = await host.start({ label: 'held', env: DASHBOARD });
        const { page } = await open(url);
        res.check('a page streams', await waitWsVideo(page, 30) !== null);
        await page.mouse.move(400, 300);
        await page.keyboard.down('Shift');
        await page.mouse.down();
        const held = async (): Promise<[boolean | null, string]> => [await host.keyHeld(SHIFT_L), (await host.buttonsHeld()).join()];
        res.check('a key and a button are held', await until(async () => (await held()).join() === 'true,1'), await held());
        for (const mode of ['webtransport', 'websockets']) {
            await fetch(`${url}/api/switch`, { method: 'POST', body: JSON.stringify({ mode }) });
            const over = async (): Promise<boolean> => {
                const { sessions } = fields(await (await fetch(`${url}/api/sessions`)).json());
                return Array.isArray(sessions) && sessions.length === 1 && fields(sessions[0]).transport === mode;
            };
            res.check(`the page goes over to ${mode}`, await until(over, 10_000));
            // Past the time a display waits for its page.
            await sleep(4000);
            res.check('both are held on', (await held()).join() === 'true,1', await held());
        }
        await page.mouse.up();
        await page.keyboard.up('Shift');
        res.check('until the user lets go', await until(async () => (await held()).join() === 'false,'), await held());
        res.finish();
    });

    test('hop', async () => {
        const res = new Checks('webtransport-hop');
        const { url, port } = await host.start({ label: 'hop', env: DASHBOARD });
        const relay = await CutRelay.start(RELAY_PORT, port);
        const engine = await chromium.launch({ headless: true, args: [...BROWSER_ARGS, '--use-fake-device-for-media-stream'], ...(process.env.E2E_CHROME ? { executablePath: process.env.E2E_CHROME } : { channel: 'chromium' }) });
        try {
            const context = await engine.newContext({ viewport: VIEWPORT, permissions: ['microphone'] });
            // The relay carries TCP alone.
            await pointAt(context, port);
            await context.addInitScript(() => {
                const now: NonNullable<Window['__pipelines']> = window.__pipelines = {};
                window.addEventListener('message', ({ data }: MessageEvent<{ type?: string; audio?: boolean; microphone?: boolean } | null>) => {
                    if (data?.type === 'pipelineStatusUpdate' && data.audio !== undefined) now.audio = data.audio;
                    if (data?.type === 'sidebarButtonStatusUpdate' && data.microphone !== undefined) now.microphone = data.microphone;
                });
            });
            const page = await context.newPage();
            const said: string[] = [];
            page.on('console', (m) => { if (m.text() === OPENED) said.push(m.text()); });
            await page.goto(`http://127.0.0.1:${RELAY_PORT}/`);
            res.check('a page streams through the relay', await waitWsVideo(page, 30) !== null && said.length === 0, said);
            const pipelines = (): Promise<Window['__pipelines']> => within(page.evaluate(() => window.__pipelines));
            const are = async (audio: boolean, microphone: boolean): Promise<boolean> => { const now = await pipelines(); return now?.audio === audio && now.microphone === microphone; };
            await post(page, "{type: 'pipelineControl', pipeline: 'audio', enabled: false}");
            await post(page, "{type: 'pipelineControl', pipeline: 'microphone', enabled: true}");
            res.check('its sound is switched off and its microphone on', await until(() => are(false, true), 10_000), await pipelines());
            relay.cut({ refuseS: 2 });
            const switched = await fetch(`${url}/api/switch`, { method: 'POST', body: JSON.stringify({ mode: 'webtransport' }) });
            res.check('it comes back, and goes over to the mode switched to meanwhile', switched.ok && await until(() => Promise.resolve(said.length === 1), 15_000), said);
            await until(() => are(false, true), 8000);
            await sleep(1500);
            res.check('the sound is off still, and the microphone on', await are(false, true), await pipelines());
        } finally {
            await engine.close();
            await relay.stop();
        }
        res.finish();
    });

    test('choice', async () => {
        const res = new Checks('webtransport-choice');
        /** What the option says and whether it can be chosen, and the line under it. */
        const shown = async (page: Page, layout = 'default'): Promise<[string, boolean, string]> => {
            await openVideoSettings(page, layout, '#streamModeSelect');
            const entry = (await choices(page, '#streamModeSelect')).find((one) => one.value === 'webtransport');
            return [entry?.text ?? '', entry?.disabled ?? false, (await modeNote(page)).join()];
        };
        for (const layout of ['default', 'wish', 'edge']) {
            const { url } = await host.start({ label: `choice-${layout}`, env: { ...DASHBOARD, SELKIES_UI_LAYOUT: layout } });
            const { page } = await open(url);
            await waitWsVideo(page, 30);
            const said = await shown(page, layout);
            res.check(`${layout}: offered as experimental`, said.join('|') === 'WebTransport (experimental)|false|', said);
            const values = (await choices(page, '#streamModeSelect')).map((one) => one.value);
            res.check(`${layout}: beside the other two`, values.join() === 'websockets,webtransport,webrtc', values);
            await page.context().close();
            if (layout !== 'default') continue;
            const safari = await open(url, SAFARI);
            await waitWsVideo(safari.page, 30);
            const there = await shown(safari.page);
            res.check('disabled in Safari', there.join('|') === 'WebTransport (experimental, not in this browser)|true|', there);
            await safari.page.context().close();
            // Of the three, WebRTC alone streams to such a page.
            await fetch(`${url}/api/switch`, { method: 'POST', body: JSON.stringify({ mode: 'webrtc' }) });
            const context = await browser.newContext({ viewport: VIEWPORT });
            await context.addInitScript({ content: "Object.defineProperty(window, 'isSecureContext', { value: false });" });
            const http = await context.newPage();
            await http.goto(url);
            const plain = await waitWrVideo(http, 45) !== null ? await shown(http) : 'no stream';
            res.check('and without a secure context', String(plain) === 'WebTransport (experimental, needs HTTPS),true,', plain);
            await context.close();
        }
        const { url } = await host.start({ label: 'choice-on', mode: 'webtransport', env: DASHBOARD });
        const fallen = async (userAgent?: string): Promise<[string, boolean, string]> => {
            const context = await browser.newContext({ viewport: VIEWPORT, userAgent });
            if (!userAgent) await pointAt(context, 18928);
            const page = await context.newPage();
            await page.goto(url);
            const streams = await waitWsVideo(page, 30) !== null;
            await until(async () => { await openVideoSettings(page, 'default'); return (await modeNote(page)).length > 0; });
            const said = await shown(page);
            await context.close();
            return streams ? said : ['no stream', false, ''];
        };
        const safari = await fallen(SAFARI);
        res.check('in Safari a line says why it streams over the WebSocket', safari.join('|') === 'WebTransport (experimental, not in this browser)|true|This page runs over the WebSocket: this browser cannot carry WebTransport.', safari);
        const lost = await fallen();
        res.check('and where the network loses it', lost.join('|') === 'WebTransport (experimental)|false|This page runs over the WebSocket: the network lets no WebTransport (UDP) through.', lost);

        const fixed = await host.start({ label: 'choice-fixed', mode: 'webtransport', env: { ...DASHBOARD, SELKIES_ENABLE_DUAL_MODE: 'false' } });
        const { page } = await open(fixed.url, SAFARI);
        await waitWsVideo(page, 30);
        await openVideoSettings(page, 'default');
        res.check('a server that forbids changing the mode shows no choice', await (await control(page, '#encoderSelect')).count() === 1 && await (await control(page, '#streamModeSelect')).count() === 0);
        res.check('and says still why a page does without it', (await modeNote(page)).length === 1);
        const refused = await fetch(`${fixed.url}/api/switch`, { method: 'POST', body: JSON.stringify({ mode: 'websockets' }), headers: { 'Content-Type': 'application/json' } });
        res.check('and refuses the switch', refused.status === 403, refused.status);
        res.finish();
    });
});
