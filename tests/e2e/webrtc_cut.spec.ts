/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A WebRTC page riding over a cut of its signaling socket, end to end.
//
// The page reaches the server through a relay that can cut every connection
// at once, with no close frame either way, as an ingress retiring its
// connections does; the media path (ICE, straight to the server) never passes
// it. The session carries on: the picture and sound run on through the cut,
// the page keeps its peer connection and the server its media session (no
// session ends, none starts), no notice shows, and keys typed in the gap reach
// the desktop in order; with the video switched off the sound plays on. A cut
// the server does not see (the page's side alone, a half-open connection)
// resumes the same way. A relay refusing the page past the server's hold ends
// the session, and the page starts a new one. A server that stalls until the
// peer connection reads `disconnected` and then runs on takes keys again once
// the connection is back, whether it healed in place or was replaced. The
// microphone and the webcam that were on go out over a session started in place,
// one on by the session's demand only while it is still read,
// and the video and sound the user switched off stay off over it. A cut told
// with a TCP reset, which reaches WebKit's page as an error and a close, is
// answered with one new signaling socket. A session that starts in a hidden tab sends it
// no video until it is shown. The microphone and the webcam, on by hand and by
// demand, go over a new session in Firefox too (`-firefox`), whose own fake
// devices they are.
import { spawn } from 'node:child_process';

import type { Browser, BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { FF_E2E_PROFILE, firefoxPersistentContext, launchBrowser, openh264Version, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { CutRelay, cutState, HEIGHT, HOOKS, keycodes, longestStall, pageNow, post, waitUntil, WIDTH } from '../lib/cut.ts';
import { pulseSine, pulseUnload } from '../lib/desktop.ts';
import { DASHBOARD_DIST, sleep, suiteOf } from '../lib/env.ts';
import { Host, suitesBin, type InputWatch } from '../lib/host.ts';
import { demandOverReconnects, launchMic } from '../lib/microphone.ts';
import { PC_TAP_JS } from '../lib/page.ts';
import { closeBrowser, waitWrVideo, within } from '../lib/stream.ts';

// How long the signaling registry holds a vanished peer's session (selkies-rtc's SESSION_HOLD).
const SESSION_HOLD_S = 3;
const RELAY_PORT = Number(process.env.E2E_CUT_PORT ?? '18215');
// Cuts are spaced so each meets a settled session.
const SETTLE_S = 5;
// The longest the picture may stand still through a resumed cut: the scene paints at 60 fps.
const STALL_MS = 200;
// What Firefox reports as an error of the page for each socket the relay refuses (`refuseS`).
const REFUSED_REPORT = /Firefox can.t establish a connection to the server at wss?:\/\/\S+\.$/;

interface Heard {
    packets: number;
    samples: number;
    concealed: number;
}

/** The sound the page's live peer connections received. */
function audio(page: Page): Promise<Heard> {
    return within(page.evaluate<Heard>(`(async () => {
  const out = {packets: 0, samples: 0, concealed: 0};
  for (const pc of window.__pcs || []) {
    if (pc.connectionState === 'closed') continue;
    (await pc.getStats()).forEach((r) => {
      if (r.type !== 'inbound-rtp' || r.kind !== 'audio') return;
      out.packets += r.packetsReceived || 0;
      out.samples += r.totalSamplesReceived || 0;
      out.concealed += r.concealedSamples || 0;
    });
  }
  return out;
})()`));
}

/** The connection state of each peer connection the page made. */
function pcs(page: Page): Promise<string[]> {
    return within(page.evaluate<string[]>('(window.__pcs || []).map((pc) => pc.connectionState)'));
}

function sessionLines(log: string): string[] {
    return log.split('\n').filter((l) => l.includes('resumed its session') || l.includes('Session started for peer') || l.includes('session ended') || l.includes('is held'));
}

interface Session {
    res: Checks;
    host: Host;
    pid: number;
    page: Page;
    relay: CutRelay;
    watches: InputWatch[];
}

/**
 * Type through a cut: two keys before it, four in its first 0.7 s, two after;
 * every one arrives, in order, and the stream runs on.
 */
async function typingCut(s: Session, label: string, serverSide = true): Promise<void> {
    const { res, host, page, relay } = s;
    const watch = await host.watchInput();
    s.watches.push(watch);
    await page.mouse.click(WIDTH / 2, HEIGHT / 2);
    await sleep(1000);
    const codes = await keycodes(host, 'abcdefgh');
    await page.keyboard.press('a');
    await page.keyboard.press('b');
    await sleep(500);
    const offset = await host.mark();
    const before = await pcs(page);
    const heard0 = await audio(page);
    const cutAt = await pageNow(page);
    res.check(`${label}: the relay cut the page's signaling socket`, relay.cut({ serverSide }) > 0);
    for (const [delay, ch] of [[50, 'c'], [200, 'd'], [450, 'e'], [700, 'f']] as const) {
        await waitUntil(page, cutAt + delay);
        await page.keyboard.press(ch);
    }
    await sleep(3500);
    const heard1 = await audio(page);
    const heard = { packets: heard1.packets - heard0.packets, samples: heard1.samples - heard0.samples, concealed: heard1.concealed - heard0.concealed };
    await page.keyboard.press('g');
    await page.keyboard.press('h');
    await sleep(1000);
    const events = await watch.events();
    const state = await cutState(page);
    const log = await host.log(offset);
    const arrived = events.filter((e) => e.kind === 'KeyPress' && codes.has(e.detail)).map((e) => codes.get(e.detail)).join('');
    res.check(`${label}: every key typed before, through, and after the cut reaches the desktop in order`, arrived === 'abcdefgh', arrived);
    const stall = longestStall(state.frames, cutAt);
    res.check(`${label}: the picture runs on through the cut`, stall < STALL_MS, `${stall.toFixed(0)} ms`);
    const shown = state.overlay.filter((o) => o[0] > cutAt && o[1]);
    res.check(`${label}: no notice shows`, shown.length === 0, shown.slice(0, 2));
    res.check(`${label}: sound plays on through the cut`, heard.packets > 100 && heard.concealed < 0.05 * Math.max(heard.samples, 1), heard);
    const now = await pcs(page);
    const kept = JSON.stringify(now) === JSON.stringify(before) && JSON.stringify(before) === JSON.stringify([...before.slice(0, -1), 'connected']);
    res.check(`${label}: the page keeps its peer connection`, kept, [before, now]);
    const lines = sessionLines(log);
    res.check(`${label}: the server resumes the session: none ends, none starts`,
        lines.some((l) => l.includes('resumed its session')) && !lines.some((l) => l.includes('Session started') || l.includes('session ended')), lines.slice(0, 4));
    if (serverSide) res.check(`${label}: the server saw the cut and held the session for it`, lines.some((l) => l.includes('is held')), lines.slice(0, 4));
}

/** Sound plays on through a cut while the video is switched off, and no notice waits for a frame. */
async function pausedCut(s: Session): Promise<void> {
    const { res, page, relay } = s;
    await post(page, "{type: 'pipelineControl', pipeline: 'video', enabled: false}");
    await sleep(2000);
    const before = await audio(page);
    const cutAt = await pageNow(page);
    relay.cut();
    await sleep(6000);
    const after = await audio(page);
    res.check('paused: sound plays on through the cut', after.packets - before.packets > 200, [before, after]);
    const shown = (await cutState(page)).overlay.filter((o) => o[0] > cutAt && o[1]);
    res.check('paused: no notice covers the reconnect', shown.length === 0, shown.slice(0, 2));
    await post(page, "{type: 'pipelineControl', pipeline: 'video', enabled: true}");
    await sleep(3000);
}

/** A cut the page cannot come back from within the hold ends the session, and the page starts a new one. */
async function slowCut(s: Session): Promise<void> {
    const { res, host, page, relay } = s;
    const count = (await pcs(page)).length;
    const offset = await host.mark();
    const cutAt = await pageNow(page);
    relay.cut({ refuseS: SESSION_HOLD_S + 2 });
    await sleep((SESSION_HOLD_S + 10) * 1000);
    const state = await cutState(page);
    const lines = sessionLines(await host.log(offset));
    res.check('slow: a session nobody resumes within the hold ends',
        lines.some((l) => l.includes('session ended')) && !lines.some((l) => l.includes('resumed')), lines.slice(0, 4));
    const now = await pcs(page);
    res.check('slow: the page starts a new one', lines.some((l) => l.includes('Session started')) && now.length === count + 1, [lines.slice(-2), now]);
    const moving = state.frames.filter((f) => f[0] > cutAt + (SESSION_HOLD_S + 6) * 1000);
    res.check('slow: the picture moves again', moving.length > 30, moving.length);
}

/**
 * Stop the server until the page's peer connection reads `disconnected`, let
 * it run on, and type once the connection is back: every key arrives.
 */
async function stalledServer(s: Session): Promise<void> {
    const { res, host, pid, page } = s;
    const watch = await host.watchInput();
    s.watches.push(watch);
    const codes = await keycodes(host, 'ijkl');
    process.kill(pid, 'SIGSTOP');
    let went: string[] = [];
    try {
        for (const bound = Date.now() + 30_000; Date.now() < bound; await sleep(200)) {
            went = await pcs(page);
            if (went.at(-1) !== 'connected') break;
        }
    } finally {
        process.kill(pid, 'SIGCONT');
    }
    res.check('stalled: the peer connection reads the stalled server', went.at(-1) === 'disconnected' || went.at(-1) === 'failed', went);
    let back: string[] = [];
    for (const bound = Date.now() + 30_000; Date.now() < bound; await sleep(200)) {
        back = await pcs(page);
        if (back.at(-1) === 'connected') break;
    }
    res.check('stalled: the connection comes back', back.at(-1) === 'connected', back);
    await sleep(2000);
    await page.mouse.click(WIDTH / 2, HEIGHT / 2);
    for (const ch of 'ijkl') await page.keyboard.press(ch);
    await sleep(1500);
    const arrived = (await watch.events()).filter((e) => e.kind === 'KeyPress' && codes.has(e.detail)).map((e) => codes.get(e.detail)).join('');
    res.check('stalled: keys typed once it is back reach the desktop', arrived === 'ijkl', [arrived, back]);
}

async function session(engine: Engine): Promise<void> {
    const res = new Checks(`webrtc-cut-${engine}`);
    if (engine === 'firefox' && !openh264Version()) {
        res.skip(`no OpenH264 GMP plugin in ${FF_E2E_PROFILE}`, 'run tests/tools/fetch-openh264.sh to cover H.264 in Firefox');
        res.finish();
        return;
    }
    const host = new Host(suiteOf(import.meta.filename));
    let tone: string | null = null;
    let relay: CutRelay | null = null;
    const watches: InputWatch[] = [];
    try {
        const { port, pid } = await host.start({ label: engine, mode: 'webrtc', env: { SELKIES_WEB_ROOT: DASHBOARD_DIST, SELKIES_STUN_HOST: '', SELKIES_TURN_REST_URI: '' } });
        relay = await CutRelay.start(RELAY_PORT, port);
        const painter = spawn(suitesBin('motion-scene'), [process.env.E2E_DISPLAY ?? '', String(WIDTH), String(HEIGHT), '60'], { stdio: 'ignore' });
        try {
            tone = pulseSine();
            const viewport = { width: WIDTH, height: HEIGHT };
            let owner: Browser | BrowserContext;
            let ctx: BrowserContext;
            if (engine === 'firefox') {
                ctx = await firefoxPersistentContext({ viewport, deviceScaleFactor: 1 });
                owner = ctx;
            } else {
                const browser = await launchBrowser('chromium');
                owner = browser;
                ctx = await browser.newContext({ viewport, deviceScaleFactor: 1 });
            }
            await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'webrtc';" });
            await ctx.addInitScript({ content: PC_TAP_JS });
            await ctx.addInitScript({ content: HOOKS });
            const page = await ctx.newPage();
            const errors: string[] = [];
            page.on('pageerror', (e) => errors.push(String(e)));
            await page.goto(`http://127.0.0.1:${RELAY_PORT}`, { waitUntil: 'load', timeout: 90_000 });
            res.check('the page streams with its signaling through the relay', Boolean(await waitWrVideo(page, 60)));
            await page.mouse.click(WIDTH / 2, HEIGHT / 2);
            await sleep(SETTLE_S * 1000);
            const s: Session = { res, host, pid, page, relay, watches };
            await typingCut(s, 'cut');
            await sleep(SETTLE_S * 1000);
            await typingCut(s, 'again');
            if (engine === 'chromium') {
                await sleep(SETTLE_S * 1000);
                await typingCut(s, 'half-open', false);
                await sleep(SETTLE_S * 1000);
                await pausedCut(s);
                await sleep(SETTLE_S * 1000);
                await slowCut(s);
            }
            await sleep(SETTLE_S * 1000);
            await stalledServer(s);
            res.check('no page errors', errors.length === 0, errors.join('; ').slice(0, 300));
            await closeBrowser(owner);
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

interface Uplinks {
    /** The packets each device's sender has sent over the page's last connection. */
    audio: number;
    video: number;
    /** The page's peer connections, and the state of the last. */
    count: number;
    state: string;
}

/**
 * What the page's last peer connection sends of the microphone and the webcam, nothing for one
 * replaced while it was asked: Firefox never answers `getStats` there.
 */
function uplinks(page: Page): Promise<Uplinks> {
    return within(page.evaluate<Uplinks>(`(async () => {
  const pc = window.__pcs.at(-1);
  const out = {audio: 0, video: 0, count: window.__pcs.length, state: pc.connectionState};
  if (pc.connectionState !== 'closed') (await Promise.race([pc.getStats(), new Promise((done) => setTimeout(done, 2000, []))])).forEach((r) => { if (r.type === 'outbound-rtp') out[r.kind] += r.packetsSent || 0; });
  return out;
})()`));
}

/** Cut the page off for longer than the server holds its session, and wait for the one it starts. */
async function startAgain(page: Page, relay: CutRelay): Promise<Uplinks> {
    const { count } = await uplinks(page);
    relay.cut({ refuseS: SESSION_HOLD_S + 2 });
    let now = await uplinks(page);
    for (const until = Date.now() + 30_000; Date.now() < until && !(now.count > count && now.state === 'connected'); now = await uplinks(page)) await sleep(250);
    return now;
}

/** A page with a fake microphone and camera, its signaling through a relay. */
async function devices(label: string, run: (res: Checks, page: Page, relay: CutRelay, host: Host) => Promise<void>, env: Record<string, string> = {}, engine: 'chromium' | 'firefox' = 'chromium'): Promise<void> {
    const res = new Checks(`webrtc-cut-${label}`);
    if (engine === 'firefox' && !openh264Version()) {
        res.skip(`no OpenH264 GMP plugin in ${FF_E2E_PROFILE}`, 'run tests/tools/fetch-openh264.sh to cover H.264 in Firefox');
        res.finish();
        return;
    }
    const host = new Host(suiteOf(import.meta.filename));
    let relay: CutRelay | null = null;
    try {
        const { port } = await host.start({ label, mode: 'webrtc', env: { SELKIES_STUN_HOST: '', SELKIES_TURN_REST_URI: '', ...env } });
        relay = await CutRelay.start(RELAY_PORT, port);
        const [browser, page, errors] = await launchMic(`http://127.0.0.1:${RELAY_PORT}`, 'webrtc', true, undefined, engine);
        try {
            if (engine === 'chromium') await page.context().grantPermissions(['microphone', 'camera']);
            await page.addInitScript({ content: PC_TAP_JS });
            await page.reload({ waitUntil: 'load' });
            res.check('stream up', Boolean(await waitWrVideo(page)));
            await run(res, page, relay, host);
            const unexpected = errors.filter((e) => !REFUSED_REPORT.test(e));
            res.check('no page errors', unexpected.length === 0, unexpected.join('; ').slice(0, 300));
        } finally {
            await browser.close();
        }
    } finally {
        await host.stop();
        await relay?.stop();
        await host.close();
    }
    res.finish();
}

for (const [suffix, engine] of [['', 'chromium'], ['-firefox', 'firefox']] as const) {
    test(`uplinks${suffix}`, () => devices(`uplinks${suffix}`, async (res, page, relay) => {
        for (const pipeline of ['microphone', 'webcam']) await post(page, `{type: 'pipelineControl', pipeline: '${pipeline}', enabled: true}`);
        await sleep(3000);
        const before = await uplinks(page);
        res.check('the microphone and the webcam go out', before.audio > 20 && before.video > 20, before);
        const again = await startAgain(page, relay);
        res.check('the page starts a new session', again.count > before.count && again.state === 'connected', again);
        await sleep(3000);
        const after = await uplinks(page);
        res.check('both go out over it too', after.audio > 20 && after.video > 20, after);
    }, {}, engine));

    test(`demand${suffix}`, () => devices(`demand${suffix}`, (res, page, relay) => demandOverReconnects(res, page, async () => {
        const { count } = await uplinks(page);
        const again = await startAgain(page, relay);
        return again.count > count && again.state === 'connected';
    }), { SELKIES_MICROPHONE_ON_START: 'demand' }, engine));
}

/** The media packets the page's last peer connection takes in two seconds, and whether its element is muted. */
function taken(page: Page): Promise<{ audio: number; video: number; muted: boolean }> {
    return within(page.evaluate<{ audio: number; video: number; muted: boolean }>(`(async () => {
  const read = async () => {
    const out = {audio: 0, video: 0};
    (await window.__pcs.at(-1).getStats()).forEach((r) => { if (r.type === 'inbound-rtp') out[r.kind] += r.packetsReceived || 0; });
    return out;
  };
  const from = await read();
  await new Promise((done) => setTimeout(done, 2000));
  const to = await read();
  return {audio: to.audio - from.audio, video: to.video - from.video, muted: document.querySelector('video').muted};
})()`));
}

test('toggles', () => devices('toggles', async (res, page, relay, host) => {
    const churn = await host.churn(600, 400, process.env.E2E_DISPLAY ?? '');
    const tone = pulseSine();
    const set = async (enabled: boolean): Promise<void> => {
        for (const pipeline of ['audio', 'video']) await post(page, `{type: 'pipelineControl', pipeline: '${pipeline}', enabled: ${enabled}}`);
        await sleep(1500);
    };
    try {
        await sleep(2000);
        const on = await taken(page);
        res.check('picture and sound come in', on.audio > 20 && on.video > 20 && !on.muted, on);
        await set(false);
        const off = await taken(page);
        res.check('switched off, neither does', off.audio === 0 && off.video === 0 && off.muted, off);
        const { count } = await uplinks(page);
        const again = await startAgain(page, relay);
        res.check('the page starts a new session', again.count > count && again.state === 'connected', again);
        await sleep(2000);
        const still = await taken(page);
        res.check('both stay off over it', still.audio === 0 && still.video === 0 && still.muted, still);
        await set(true);
        const back = await taken(page);
        res.check('and come back when switched on', back.audio > 20 && back.video > 20 && !back.muted, back);
    } finally {
        pulseUnload(tone);
        await churn.release();
    }
}));

test('hidden', () => devices('hidden', async (res, page, relay, host) => {
    const churn = await host.churn(600, 400, process.env.E2E_DISPLAY ?? '');
    const hide = (hidden: boolean): Promise<void> => within(page.evaluate((h) => {
        Object.defineProperty(document, 'hidden', { configurable: true, get: () => h });
        Object.defineProperty(document, 'visibilityState', { configurable: true, get: () => (h ? 'hidden' : 'visible') });
        document.dispatchEvent(new Event('visibilitychange'));
    }, hidden));
    try {
        await hide(true);
        await sleep(1500);
        const paused = await taken(page);
        res.check('the hidden tab takes no video', paused.video === 0, paused);
        const { count } = await uplinks(page);
        const again = await startAgain(page, relay);
        res.check('the page starts a new session', again.count > count && again.state === 'connected', again);
        await sleep(2000);
        const still = await taken(page);
        res.check('nor does it over that one', still.video === 0, still);
        await hide(false);
        await sleep(1500);
        const back = await taken(page);
        res.check('shown, it does', back.video > 20, back);
    } finally {
        await churn.release();
    }
}));

/** Counts the sockets the page opens and the errors they report. */
const SOCKETS_JS = `(() => {
  window.__sockets = { opened: 0, errors: 0 };
  window.WebSocket = new Proxy(window.WebSocket, { construct(target, args) {
    const socket = Reflect.construct(target, args);
    window.__sockets.opened++;
    socket.addEventListener('error', () => { window.__sockets.errors++; });
    return socket;
  } });
})();`;

// Chromium tells such a reset with the close alone; Firefox and WebKit report the error too.
test('reset', async () => {
    const res = new Checks('webrtc-cut-reset');
    const host = new Host(suiteOf(import.meta.filename));
    let relay: CutRelay | null = null;
    try {
        const { port } = await host.start({ label: 'reset', mode: 'webrtc', env: { SELKIES_STUN_HOST: '', SELKIES_TURN_REST_URI: '' } });
        relay = await CutRelay.start(RELAY_PORT, port);
        const browser = await launchBrowser('webkit');
        try {
            const ctx = await browser.newContext({ viewport: { width: WIDTH, height: HEIGHT } });
            await ctx.addInitScript({ content: "window.__SELKIES_STREAMING_MODE__ = 'webrtc';" });
            await ctx.addInitScript({ content: SOCKETS_JS });
            const page = await ctx.newPage();
            await page.goto(`http://127.0.0.1:${RELAY_PORT}`, { waitUntil: 'load' });
            res.check('stream up', Boolean(await waitWrVideo(page)));
            await sleep(2000);
            const sockets = (): Promise<{ opened: number; errors: number }> => within(page.evaluate<{ opened: number; errors: number }>('({...window.__sockets})'));
            const before = await sockets();
            relay.cut({ reset: true });
            await sleep(5000);
            const after = await sockets();
            res.check('the reset reaches the page as an error', after.errors === before.errors + 1, [before, after]);
            res.check('one new socket resumes the session', after.opened === before.opened + 1, [before, after]);
        } finally {
            await browser.close();
        }
    } finally {
        await host.stop();
        await relay?.stop();
        await host.close();
    }
    res.finish();
});

for (const engine of ['chromium', 'firefox'] as const) {
    test(engine, async () => { await session(engine); });
}
