/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A page riding over a cut of its session socket, end to end.
//
// The page reaches the server through a relay that can cut every connection
// at once, with no close frame either way: what an ingress does when it
// retires the process holding them (NRP's HAProxy cuts each socket at its
// hard-stop-after, ten minutes after a reload). The page reconnects in place
// at once, and a quick reconnect is one nobody notices: the picture stalls for
// no longer than the new socket takes, no notice covers it, playback keeps its
// context and runs on, the server restarts nothing of its audio capture, and
// keys typed in the gap reach the desktop in order. Keys and a button held
// across the cut stay held, the microphone stays on, and video and audio the
// user switched off stay off. Sound plays on through a cut while the video is
// paused (switched off, or a hidden tab's), though no frame comes to say the
// reconnect landed, and a shown tab gets its picture back. A socket back
// before its first frame (the relay holds the video) keeps the sound playing
// and shows the notice until the picture comes. A cut the server does not see
// (the page's side alone, a half-open connection) is ridden over the same way.
// A reconnect that cannot be quick (the relay refuses connections for a
// while) shows the notice once it has waited, and the stream comes back after.
// So it does where the first new socket's worker never says a word, as one that
// did not start: that attempt ends in time and the next one lands. A tab shown
// while no socket is open gets its picture on the next one, a viewer's as a
// session owner's. A reconnect that takes long gives the screen's wake lock back
// and takes it again, and sound an embedder muted stays muted through it. The AudioContexts of the
// sessions and the microphone captures before are let go of. A microphone the
// user chose in the browser's own prompt is the one the reconnect opens, and a
// gamepad's button held through a cut stays down. A microphone on by the
// session's demand stays on over one only while it is still read.
//
// firefox runs the typing cut and the paused, hidden and late ones alone:
// Gecko routes the worker socket through the page's thread.
// demand-firefox is the microphone on by demand there.
import { spawn, spawnSync } from 'node:child_process';

import type { Browser, BrowserContext, Page } from '@playwright/test';
import { chromium, test } from '@playwright/test';

import { BROWSER_ARGS, launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { CutRelay, cutState, HEIGHT, HOOKS, keycodes, longestSilence, longestStall, pageNow, post, waitUntil, WIDTH } from '../lib/cut.ts';
import { pulseSine, pulseUnload } from '../lib/desktop.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host, suitesBin, type InputWatch } from '../lib/host.ts';
import { demandOverReconnects, FIREFOX_FAKE_DEVICES, MIC_JS } from '../lib/microphone.ts';
import { closeBrowser, waitWsVideo, within } from '../lib/stream.ts';
import { BTN_A, decode, EV_KEY, padInitScript, shimEnv } from '../lib/uinput.ts';

const RELAY_PORT = Number(process.env.E2E_CUT_PORT ?? '18214');
// A drop counts as a reconnect in place only for a socket that held this long
// (the client's RECONNECT_STABLE_MS), so cuts are spaced past it.
const STABLE_S = 11;
// The longest the picture may stall and playback stay silent through a quick
// reconnect, by engine: Gecko holds a socket to a host whose last one failed
// for 200 to 400 ms first (network.websocket.delay-failed-reconnects).
const QUICK_MS: Record<string, [number, number]> = { chromium: [250, 120], firefox: [550, 400] };
const CUT_REPORT = /The connection to wss?:\/\/\S+ was interrupted while the page was loading\.$/;
const SHIFT_L = 0xffe1;

/** pcmflux's playback streams on the sound server (the microphone's), by index. */
function micPlaybacks(): string[] {
    const listing = spawnSync('pactl', ['list', 'sink-inputs'], { encoding: 'utf8', timeout: 10_000 }).stdout ?? '';
    return listing.split('Sink Input #').slice(1).filter((b) => b.includes('application.name = "pcmflux"')).map((b) => b.split('\n', 1)[0].trim());
}

interface Session {
    res: Checks;
    host: Host;
    page: Page;
    relay: CutRelay;
    watches: InputWatch[];
}

/**
 * Type through a cut: two keys before it, four in its first 0.7 s, two after
 * the stream is back; every one arrives, in order.
 */
async function typingCut(s: Session, label: string, engine: Engine, serverSide = true): Promise<void> {
    const { res, host, page, relay } = s;
    const watch = await host.watchInput();
    s.watches.push(watch);
    await page.mouse.move(WIDTH / 2, HEIGHT / 2);
    await page.mouse.click(WIDTH / 2, HEIGHT / 2);
    await sleep(1000);
    const codes = await keycodes(host, 'abcdefgh');
    await page.keyboard.press('a');
    await page.keyboard.press('b');
    await sleep(500);
    const offset = await host.mark();
    const contexts = (await cutState(page)).acs;
    const cutAt = await pageNow(page);
    res.check(`${label}: the relay cut the page's connections`, relay.cut({ serverSide }) > 0);
    for (const [delay, ch] of [[50, 'c'], [200, 'd'], [450, 'e'], [700, 'f']] as const) {
        await waitUntil(page, cutAt + delay);
        await page.keyboard.press(ch);
    }
    await sleep(4000);
    await page.keyboard.press('g');
    await page.keyboard.press('h');
    await sleep(1000);
    const events = await watch.events();
    const state = await cutState(page);
    const log = await host.log(offset);
    const arrived = events.filter((e) => e.kind === 'KeyPress' && codes.has(e.detail)).map((e) => codes.get(e.detail)).join('');
    res.check(`${label}: every key typed before, through, and after the cut reaches the desktop in order`, arrived === 'abcdefgh', arrived);
    const [stallMs, silenceMs] = QUICK_MS[engine];
    const stall = longestStall(state.frames, cutAt);
    res.check(`${label}: the picture stalls no longer than the new socket takes`, stall < stallMs, `${stall.toFixed(0)} ms`);
    const shown = state.overlay.filter((o) => o[0] > cutAt && o[1]);
    res.check(`${label}: no notice covers a quick reconnect`, shown.length === 0, shown.slice(0, 2));
    res.check(`${label}: playback keeps its context`, state.acs === contexts, [contexts, state.acs]);
    const silence = longestSilence(state.levels, cutAt);
    res.check(`${label}: playback runs on through the cut`, silence < silenceMs, `${silence.toFixed(0)} ms silent`);
    res.check(`${label}: the server restarts nothing of its audio capture`, !log.includes('Audio coding changed') && !log.includes('Stopping pcmflux'),
        log.split('\n').filter((l) => l.includes('Audio coding changed') || l.includes('Stopping pcmflux')).slice(0, 2));
    if (serverSide) {
        res.check(`${label}: the server sees a cut, and the page reclaims its display in the grace`,
            log.includes('code 1006') && log.includes('claimed by a new connection'), '');
    }
}

/** A key and a mouse button held across the cut stay held, and let go when the user lets go. */
async function heldCut(s: Session): Promise<void> {
    const { res, host, page, relay } = s;
    const read = async (): Promise<[boolean | null, number[]]> => [await host.keyHeld(SHIFT_L), await host.buttonsHeld()];
    const is = (r: [boolean | null, number[]], key: boolean, buttons: number[]): boolean => r[0] === key && JSON.stringify(r[1]) === JSON.stringify(buttons);
    await page.mouse.move(WIDTH / 2, HEIGHT / 2);
    await page.keyboard.down('Shift');
    await page.mouse.down();
    await sleep(600);
    const before = await read();
    relay.cut();
    await sleep(1500);
    const during = await read();
    await page.mouse.up();
    await page.keyboard.up('Shift');
    await sleep(600);
    const after = await read();
    res.check('held: a key and a button held before the cut', is(before, true, [1]), before);
    res.check('held: both are still held once the page is back', is(during, true, [1]), during);
    res.check('held: both let go when the user lets go', is(after, false, []), after);
}

/**
 * Sound plays on through a cut while the video is paused, as a hidden tab
 * pauses it: no frame comes to say the reconnect landed, and none has to.
 */
async function pausedCut(s: Session): Promise<void> {
    const { res, page, relay } = s;
    await post(page, "{type: 'pipelineControl', pipeline: 'video', enabled: false}");
    await sleep(2000);
    const cutAt = await pageNow(page);
    relay.cut();
    await sleep(6000);
    const state = await cutState(page);
    const loud = state.levels.filter(([t, lv]) => t > cutAt + 3000 && lv >= 0.01);
    res.check("paused: sound plays on past the notice's wait", loud.length > 10, loud.length);
    const shown = state.overlay.filter((o) => o[0] > cutAt && o[1]);
    res.check('paused: no notice covers the reconnect', shown.length === 0, shown.slice(0, 2));
    await post(page, "{type: 'pipelineControl', pipeline: 'video', enabled: true}");
    await sleep(3000);
}

/** Hide or show the page's tab, as the browser tells it. */
async function hide(page: Page, hidden: boolean): Promise<void> {
    await within(page.evaluate((h) => {
        Object.defineProperty(document, 'hidden', { configurable: true, get: () => h });
        Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => (h ? 'hidden' : 'visible') });
        document.dispatchEvent(new Event('visibilitychange'));
    }, hidden));
}

/**
 * A hidden tab's paused video brings no frame through a cut: the sound plays
 * on, no notice waits for it, and the picture comes back when the tab is shown.
 */
async function hiddenCut(s: Session): Promise<void> {
    const { res, page, relay } = s;
    await hide(page, true);
    await sleep(2000);
    const cutAt = await pageNow(page);
    relay.cut();
    await sleep(6000);
    let state = await cutState(page);
    const loud = state.levels.filter(([t, lv]) => t > cutAt + 3000 && lv >= 0.01);
    res.check("hidden: sound plays on past the notice's wait", loud.length > 10, loud.length);
    const shown = state.overlay.filter((o) => o[0] > cutAt && o[1]);
    res.check('hidden: no notice waits for the paused video', shown.length === 0, shown.slice(0, 2));
    const shownAt = await pageNow(page);
    await hide(page, false);
    await sleep(4000);
    state = await cutState(page);
    const moving = state.frames.filter((f) => f[0] > shownAt + 1000);
    res.check('hidden: the picture comes back when the tab is shown', moving.length > 30, moving.length);
}

/**
 * A socket back before its first frame: the notice shows once it has waited,
 * the sound plays on, and both settle when the picture comes.
 */
async function lateCut(s: Session): Promise<void> {
    const { res, page, relay } = s;
    const cutAt = await pageNow(page);
    relay.cut({ holdVideoS: 3 });
    await sleep(7000);
    const state = await cutState(page);
    const shown = state.overlay.filter((o) => o[0] > cutAt && o[1]).map((o) => o[0] - cutAt);
    res.check('late: the notice shows once the first frame is late', shown.length > 0 && shown[0] >= 1400, shown.slice(0, 2).map(Math.round));
    const hidden = state.overlay.filter((o) => o[0] > cutAt && !o[1]).map((o) => o[0] - cutAt);
    res.check('late: and goes with the first frame', shown.length > 0 && hidden.length > 0 && hidden[hidden.length - 1] > shown[0], hidden.slice(-2).map(Math.round));
    const loud = state.levels.filter(([t, lv]) => t > cutAt + 2000 && lv >= 0.01);
    res.check("late: sound plays on past the notice's wait", loud.length > 10, loud.length);
    const moving = state.frames.filter((f) => f[0] > cutAt + 4000);
    res.check('late: the picture moves again', moving.length > 30, moving.length);
}

/** The microphone the user switched on stays on, and video and audio the user switched off stay off. */
async function togglesCut(s: Session): Promise<void> {
    const { res, page, relay } = s;
    await post(page, "{type: 'pipelineControl', pipeline: 'microphone', enabled: true}");
    for (const until = Date.now() + 15_000; Date.now() < until && !micPlaybacks().length;) await sleep(250);
    const first = micPlaybacks();
    res.check('toggles: the microphone reaches the server', first.length > 0, first);
    await post(page, "{type: 'pipelineControl', pipeline: 'video', enabled: false}");
    await post(page, "{type: 'pipelineControl', pipeline: 'audio', enabled: false}");
    await sleep(STABLE_S * 1000);
    const cutAt = await pageNow(page);
    relay.cut();
    const fresh = (): string[] => micPlaybacks().filter((m) => !first.includes(m));
    for (const until = Date.now() + 15_000; Date.now() < until && !fresh().length;) await sleep(250);
    res.check('toggles: the microphone is on again on the new socket', fresh().length > 0, [first, micPlaybacks()]);
    const mic = (await cutState(page)).mic;
    res.check('toggles: and the page shows it on', mic.length > 0 && mic[mic.length - 1], mic.slice(-3));
    await sleep(3000);
    const state = await cutState(page);
    const moved = state.frames.filter((f) => f[0] > cutAt + 1000);
    res.check('toggles: video the user stopped stays stopped', moved.length === 0, `${moved.length} picture changes`);
    const loud = state.levels.filter(([t, lv]) => t > cutAt + 1000 && lv >= 0.01);
    res.check('toggles: audio the user stopped stays stopped', loud.length === 0, `${loud.length} audible samples`);
    await post(page, "{type: 'pipelineControl', pipeline: 'microphone', enabled: false}");
    await post(page, "{type: 'pipelineControl', pipeline: 'video', enabled: true}");
    await post(page, "{type: 'pipelineControl', pipeline: 'audio', enabled: true}");
    await sleep(3000);
    const now = await pageNow(page);
    const moving = (await cutState(page)).frames.filter((f) => f[0] > now - 2000);
    res.check('toggles: video comes back when the user starts it', moving.length > 30, moving.length);
}

/** A reconnect that cannot be quick shows the notice once it has waited, and the stream comes back. */
async function slowCut(s: Session): Promise<void> {
    const { res, page, relay } = s;
    const cutAt = await pageNow(page);
    relay.cut({ refuseS: 3 });
    await sleep(8000);
    const state = await cutState(page);
    const shown = state.overlay.filter((o) => o[0] > cutAt && o[1]).map((o) => o[0] - cutAt);
    res.check('slow: the notice shows once the reconnect has waited', shown.length > 0 && shown[0] >= 1400, shown.slice(0, 2).map(Math.round));
    const hidden = state.overlay.filter((o) => o[0] > cutAt && !o[1]).map((o) => o[0] - cutAt);
    res.check('slow: and goes once the stream is back', shown.length > 0 && hidden.length > 0 && hidden[hidden.length - 1] > shown[0], hidden.slice(-2).map(Math.round));
    const moving = state.frames.filter((f) => f[0] > cutAt + 4000);
    res.check('slow: the picture moves again', moving.length > 30, moving.length);
    const loud = state.levels.filter(([t, lv]) => t > cutAt + 6000 && lv >= 0.01);
    res.check('slow: and sound plays again', loud.length > 10, loud.length);
}

/** The first new socket's worker stays silent: the attempt is given up and the stream comes back on the next. */
async function muteWorkerCut(s: Session): Promise<void> {
    const { res, page, relay } = s;
    await page.evaluate(() => {
        const Real = window.Worker;
        window.Worker = class extends Real {
            constructor(url: string | URL, options?: WorkerOptions) {
                super(URL.createObjectURL(new Blob(['close();'], { type: 'text/javascript' })), options);
                void url;
                Object.assign(window, { muteWorkers: 1 });
                window.Worker = Real;
            }
        };
    });
    const cutAt = await pageNow(page);
    relay.cut();
    await sleep(15_000);
    res.check('mute: a worker of the new socket never spoke', (await page.evaluate((): unknown => Reflect.get(window, 'muteWorkers'))) === 1);
    const moving = (await cutState(page)).frames.filter((f) => f[0] > cutAt + 11_000);
    res.check('mute: the picture moves again', moving.length > 30, moving.length);
}

async function launch(engine: Engine): Promise<[Browser, BrowserContext]> {
    let browser: Browser;
    let ctx: BrowserContext;
    if (engine === 'chromium') {
        // The fake device plays a tone into getUserMedia; the headless shell has no media capture.
        const executablePath = process.env.E2E_CHROME || undefined;
        browser = await chromium.launch({ headless: true, args: [...BROWSER_ARGS, '--use-fake-device-for-media-stream'], ...(executablePath ? { executablePath } : { channel: 'chromium' }) });
        ctx = await browser.newContext({ viewport: { width: WIDTH, height: HEIGHT }, permissions: ['microphone'] });
    } else {
        browser = await launchBrowser(engine, FIREFOX_FAKE_DEVICES);
        ctx = await browser.newContext({ viewport: { width: WIDTH, height: HEIGHT } });
    }
    await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'websockets';" });
    await ctx.addInitScript({ content: HOOKS });
    return [browser, ctx];
}

async function session(engine: Engine): Promise<void> {
    const res = new Checks(`ws-cut-${engine}`);
    const host = new Host(suiteOf(import.meta.filename));
    let tone: string | null = null;
    let relay: CutRelay | null = null;
    const watches: InputWatch[] = [];
    try {
        const { port } = await host.start({ label: engine, mode: 'websockets', env: { SELKIES_WEB_ROOT: DASHBOARD_DIST } });
        relay = await CutRelay.start(RELAY_PORT, port);
        const painter = spawn(suitesBin('motion-scene'), [process.env.E2E_DISPLAY ?? '', String(WIDTH), String(HEIGHT), '60'], { stdio: 'ignore' });
        try {
            tone = pulseSine();
            const [browser, ctx] = await launch(engine);
            const page = await ctx.newPage();
            const errors: string[] = [];
            // Gecko now and then reports a socket the cut drops as an error of its
            // own, "interrupted while the page was loading" (1 run in 16 on 4
            // CPUs); the check is for the page's.
            page.on('pageerror', (e) => { if (!CUT_REPORT.test(String(e))) errors.push(String(e)); });
            await page.goto(`http://127.0.0.1:${RELAY_PORT}`, { waitUntil: 'load', timeout: 90_000 });
            res.check('the page streams through the relay', (await waitWsVideo(page, 60)) !== null);
            await page.mouse.click(WIDTH / 2, HEIGHT / 2);
            await sleep(STABLE_S * 1000);
            const s: Session = { res, host, page, relay, watches };
            await typingCut(s, 'cut', engine);
            if (engine === 'chromium') {
                await sleep(STABLE_S * 1000);
                await typingCut(s, 'half-open', engine, false);
                await sleep(STABLE_S * 1000);
                await heldCut(s);
            }
            await sleep(STABLE_S * 1000);
            await pausedCut(s);
            await sleep(STABLE_S * 1000);
            await hiddenCut(s);
            await sleep(STABLE_S * 1000);
            await lateCut(s);
            if (engine === 'chromium') {
                await sleep(STABLE_S * 1000);
                await togglesCut(s);
                await sleep(STABLE_S * 1000);
                await slowCut(s);
                await sleep(STABLE_S * 1000);
                await muteWorkerCut(s);
            }
            res.check('no page errors', errors.length === 0, errors.join('; ').slice(0, 300));
            await closeBrowser(browser);
        } finally {
            painter.kill('SIGKILL');
        }
    } finally {
        for (const w of watches) await w.release();
        pulseUnload(tone);
        await host.stop();
        await relay?.stop();
        await host.close();
    }
    res.finish();
}

/** The page's video chunks, wherever they are decoded. */
const chunks = (page: Page): Promise<number> => within(page.evaluate<number>('window.videoChunksReceived || 0'));

/** Whether `done` holds within `seconds`. */
async function until(done: () => Promise<boolean>, seconds: number): Promise<boolean> {
    for (const end = Date.now() + seconds * 1000; Date.now() < end; await sleep(250)) if (await done()) return true;
    return done();
}

/** One page through the relay, on a screen that keeps moving; `hash` makes it a viewer beside an owner, `script` runs in it first, and `env` is the server's. */
async function relayed(label: string, hash: string, script: string, run: (res: Checks, page: Page, relay: CutRelay, host: Host) => Promise<void>, env: Record<string, string> = {}, engine: Engine = 'chromium'): Promise<void> {
    const res = new Checks(`ws-cut-${label}`);
    const host = new Host(suiteOf(import.meta.filename));
    let relay: CutRelay | null = null;
    try {
        const { port, url } = await host.start({ label, mode: 'websockets', env });
        const through = relay = await CutRelay.start(RELAY_PORT, port);
        const churn = await host.churn(600, 400, process.env.E2E_DISPLAY ?? '');
        const [browser, ctx] = await launch(engine);
        try {
            if (hash) {
                const owner = await ctx.newPage();
                await owner.goto(url, { waitUntil: 'load' });
                res.check('the owner streams', (await waitWsVideo(owner, 30)) !== null);
            }
            const page = await ctx.newPage();
            if (script) await page.addInitScript({ content: script });
            await page.goto(`http://127.0.0.1:${RELAY_PORT}/${hash}`, { waitUntil: 'load' });
            res.check('the page streams through the relay', (await waitWsVideo(page, 30)) !== null);
            await sleep(1000);
            await run(res, page, through, host);
        } finally {
            await browser.close();
            await churn.release();
        }
    } finally {
        await host.stop();
        await relay?.stop();
        await host.close();
    }
    res.finish();
}

/** Hide the tab, cut its socket and show it while the relay refuses the next one, and see it stream again. */
function shownInGap(label: string, hash: string, run: (res: Checks, page: Page, back: () => Promise<boolean>) => Promise<void>): Promise<void> {
    return relayed(label, hash, '', (res, page, relay) => run(res, page, async () => {
        await hide(page, true);
        await sleep(1000);
        relay.cut({ refuseS: 4 });
        await sleep(1500);
        const from = await chunks(page);
        await hide(page, false);
        return until(async () => (await chunks(page)) > from + 20, 20);
    }));
}

test('viewer shown in the gap', () => shownInGap('viewer-gap', '#shared', async (res, page, back) => {
    res.check('the picture comes back', await back(), await chunks(page));
    const fresh = await until(() => within(page.evaluate<boolean>('window.videoStale === false')), 4);
    res.check('and is known for a fresh one', fresh);
    await hide(page, true);
    await sleep(2500);
    const from = await chunks(page);
    await sleep(2500);
    const after = await chunks(page);
    res.check('the next hide pauses it again', after === from, [from, after]);
}));

test('owner shown in the gap', () => shownInGap('owner-gap', '', async (res, page, back) => {
    // Off and on again, so the video is the user's own choice from here on.
    for (const enabled of [false, true]) {
        await post(page, `{type: 'pipelineControl', pipeline: 'video', enabled: ${enabled}}`);
        await sleep(1500);
    }
    res.check('the picture comes back', await back(), await chunks(page));
}));

/** Counts the screen wake locks the page holds. */
const AWAKE_JS = `(() => {
  window.__awake = 0;
  Object.defineProperty(navigator, 'wakeLock', { configurable: true, value: { request: async () => {
    window.__awake++;
    const lock = new EventTarget();
    lock.release = async () => { window.__awake--; lock.dispatchEvent(new Event('release')); };
    return lock;
  } } });
})();`;

test('wake lock', () => relayed('wake-lock', '', AWAKE_JS, async (res, page, relay) => {
    const awake = (): Promise<number> => within(page.evaluate<number>('window.__awake'));
    await page.mouse.click(WIDTH / 2, HEIGHT / 2);
    res.check('a press keeps the screen awake', await until(async () => (await awake()) === 1, 5), await awake());
    relay.cut({ refuseS: 4 });
    await sleep(3000);
    res.check('a long cut gives the wake lock back', await awake() === 0, await awake());
    const from = await chunks(page);
    res.check('the picture comes back', await until(async () => (await chunks(page)) > from + 20, 20), await chunks(page));
    res.check('and the screen is kept awake again', await until(async () => (await awake()) === 1, 3), await awake());
}));

/** Keeps the last gain node a page makes: the playback's volume. */
const GAIN_JS = `(() => {
  const make = BaseAudioContext.prototype.createGain;
  BaseAudioContext.prototype.createGain = function () { window.__gains = (window.__gains || 0) + 1; return window.__gain = make.call(this); };
})();`;

test('muted', () => relayed('muted', '', GAIN_JS, async (res, page, relay) => {
    const gain = (): Promise<{ made: number; value: number | null }> => within(page.evaluate<{ made: number; value: number | null }>(
        '({ made: window.__gains || 0, value: window.__gain ? window.__gain.gain.value : null })'));
    await page.mouse.click(WIDTH / 2, HEIGHT / 2);
    res.check('playback runs at full volume', await until(async () => (await gain()).value === 1, 10), await gain());
    await post(page, "{type: 'setMute', value: true}");
    res.check('muted, it is silent', await until(async () => (await gain()).value === 0, 3), await gain());
    const { made } = await gain();
    relay.cut({ refuseS: 4 });
    res.check('the reconnect builds playback anew', await until(async () => (await gain()).made > made, 20), await gain());
    await sleep(500);
    res.check('muted still', (await gain()).value === 0, await gain());
    await post(page, "{type: 'setMute', value: false}");
    res.check('until it is unmuted', await until(async () => (await gain()).value === 1, 3), await gain());
}));

/** Holds every AudioContext the page makes weakly, so the ones still alive can be counted. */
const CONTEXTS_JS = `(() => {
  const made = [];
  window.AudioContext = new Proxy(window.AudioContext, { construct(target, args) {
    const context = new target(...args);
    made.push(new WeakRef(context));
    return context;
  } });
  window.__contexts = () => ({ made: made.length, alive: made.filter((ref) => ref.deref()).length });
})();`;

test('contexts let go', () => relayed('contexts', '', CONTEXTS_JS, async (res, page, relay) => {
    const cdp = await page.context().newCDPSession(page);
    const contexts = async (): Promise<{ made: number; alive: number }> => {
        await cdp.send('HeapProfiler.collectGarbage');
        return within(page.evaluate<{ made: number; alive: number }>('window.__contexts()'));
    };
    await page.mouse.click(WIDTH / 2, HEIGHT / 2);
    res.check('playback has its context', await until(async () => (await contexts()).made === 1, 10), await contexts());
    for (let i = 0; i < 2; i++) {
        const { made } = await contexts();
        relay.cut({ refuseS: 4 });
        res.check('a long cut builds playback anew', await until(async () => (await contexts()).made > made, 20), await contexts());
        await sleep(1500);
    }
    for (const enabled of [true, false, true, false]) {
        await post(page, `{type: 'pipelineControl', pipeline: 'microphone', enabled: ${enabled}}`);
        await sleep(1500);
    }
    const after = await contexts();
    res.check('the microphone made contexts of its own', after.made >= 5, after);
    res.check("playback's context alone is left", await until(async () => (await contexts()).alive === 1, 5), await contexts());
}));

/**
 * Answers a request that names no microphone with one that is not the default,
 * as a user choosing it in the browser's prompt does, until that one is gone,
 * and notes what each asked for and got.
 */
const PROMPT_JS = `(() => {
  const ask = navigator.mediaDevices.getUserMedia.bind(navigator.mediaDevices);
  window.__mics = [];
  window.__micGone = false;
  navigator.mediaDevices.getUserMedia = async (want) => {
    const seen = { asked: want.audio.deviceId?.exact ?? null, got: null };
    window.__mics.push(seen);
    let deviceId = want.audio.deviceId;
    if (window.__micGone) deviceId = deviceId && { exact: 'gone' };
    else if (!deviceId) deviceId = { exact: (await navigator.mediaDevices.enumerateDevices()).filter((d) => d.kind === 'audioinput').at(-1).deviceId };
    const stream = await ask({ ...want, audio: { ...want.audio, deviceId } });
    seen.got = stream.getAudioTracks()[0].getSettings().deviceId;
    return stream;
  };
})();`;

test('microphone kept', () => relayed('microphone-kept', '', PROMPT_JS, async (res, page, relay) => {
    interface Mic { asked: string | null; got: string | null }
    const mics = (): Promise<Mic[]> => within(page.evaluate<Mic[]>('window.__mics'));
    const opened = async (count: number): Promise<Mic[]> => {
        await until(async () => { const all = await mics(); return all.length === count && all.at(-1)?.got !== null; }, 15);
        await sleep(1000);
        return mics();
    };
    const turn = (on: boolean): Promise<unknown> => post(page, `{type: 'pipelineControl', pipeline: 'microphone', enabled: ${on}}`);
    await turn(true);
    const [chosen] = await opened(1);
    res.check('the prompt gives another microphone than the default', chosen?.asked === null && chosen.got !== null && chosen.got !== 'default', chosen);
    relay.cut({ refuseS: 1 });
    const again = (await opened(2)).at(1);
    res.check('the reconnect opens that one', again?.asked === chosen?.got && again?.got === chosen?.got, again);
    await within(page.evaluate('window.__micGone = true'));
    relay.cut({ refuseS: 1 });
    const gone = (await opened(4)).slice(2);
    res.check('and the default one where it is gone', gone.length === 2 && gone[0].got === null && gone[1].asked === null && gone[1].got === 'default', gone);
    await turn(false);
    await turn(true);
    res.check('the control asks for none', (await opened(5)).at(4)?.asked === null, (await mics()).at(4));
}));

for (const [name, engine] of [['demand', 'chromium'], ['demand-firefox', 'firefox']] as const) {
    test(name, () => relayed(name, '', MIC_JS, (res, page, relay) => demandOverReconnects(res, page, async () => {
        await sleep(500);
        const from = await chunks(page);
        relay.cut({ refuseS: 1 });
        return until(async () => (await chunks(page)) > from + 20, 20);
    }), { SELKIES_MICROPHONE_ON_START: 'demand' }, engine));
}

test('pad held', () => {
    const shim = shimEnv('ws-cut-pad');
    const button = (): number[] => decode(shim.stream).filter((e) => e[0] === EV_KEY && e[1] === BTN_A).map((e) => e[2]);
    return relayed('pad-held', '', padInitScript(), async (res, page, relay, host) => {
        await within(page.evaluate(() => { window.__padPress(0, 1); }));
        res.check("the pad's button is down", await until(() => Promise.resolve(button().at(-1) === 1), 5), button());
        const from = await host.mark();
        relay.cut();
        res.check('the cut lets the pad go', await host.saw('disassociated from persistent virtual gamepad slot 0', 10, from));
        res.check('the new socket has the pad again', await host.saw('is now associated with persistent virtual gamepad slot 0', 10, from));
        res.check('and its button, held throughout, is down again', await until(() => Promise.resolve(button().at(-1) === 1), 5), button());
        await within(page.evaluate(() => { window.__padPress(0, 0); }));
        res.check('until it is let go', await until(() => Promise.resolve(button().at(-1) === 0), 5), button());
    }, shim.env);
});

for (const engine of ['chromium', 'firefox'] as const) {
    test(engine, async () => { await session(engine); });
}
