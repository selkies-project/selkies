/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A browser's pen on the session's tablet: Chromium's DevTools input drives a
// pen with pressure, tilt and twist over the stream, and a Wayland client
// bound to the seat's tablet reports what its tool got. A client that bound
// no tablet gets the same pen as the pointer. Under the window manager,
// Xwayland turns the tablet into XInput2 devices whose valuators carry the
// pressure to X11 applications. An X11 session gives the pen to the devices the
// images' Xvfb has for it; on a server without them it does not ask the page
// for pens at all.
import { spawn, spawnSync } from 'node:child_process';

import type { CDPSession, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { launchChromium } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { Host, type Observer } from '../lib/host.ts';
import { waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const WL_SOCKET = 'wayland-1';
// The tablet-v2 tool types the observer reports.
const PEN = 0x140, ERASER = 0x141;
const PRESSURE_MAX = 65535;
// The devices the images' Xvfb has for a pen (addons/base/patches/xvfb-tablet.patch).
const X11_PEN = 'Xvfb pen stylus', X11_ERASER = 'Xvfb pen eraser';

/** An eraser's stroke over the stream, its events dispatched where the page listens. */
const ERASER_JS = `(() => {
    const el = document.getElementById('overlayInput');
    const at = (type, x, button, buttons) => el.dispatchEvent(new PointerEvent(type, {
        bubbles: true, cancelable: true, pointerType: 'pen', pointerId: 7, isPrimary: true, clientX: x, clientY: 360,
        button, buttons, pressure: buttons ? 0.5 : 0, tiltX: 10, tiltY: 10 }));
    at('pointermove', 620, -1, 0);
    at('pointerdown', 640, 5, 32);
    at('pointermove', 660, -1, 32);
    at('pointerup', 660, 5, 0);
})()`;

/** One pen event through Chromium's DevTools input. */
function pen(cdp: CDPSession, type: 'mouseMoved' | 'mousePressed' | 'mouseReleased', x: number, y: number, extra: Record<string, unknown> = {}): Promise<unknown> {
    return cdp.send('Input.dispatchMouseEvent', { type, x, y, pointerType: 'pen', button: 'none', buttons: 0, ...extra });
}

/** A stroke: hover in, the tip down with `force`, a move, the tip up, hover out of the page. */
async function stroke(cdp: CDPSession, force: number): Promise<void> {
    const held = { button: 'left', buttons: 1, force, tiltX: 30, tiltY: -20, twist: 45, clickCount: 1 };
    await pen(cdp, 'mouseMoved', 600, 340);
    await pen(cdp, 'mousePressed', 640, 360, held);
    await pen(cdp, 'mouseMoved', 700, 380, held);
    await pen(cdp, 'mouseReleased', 700, 380, { ...held, buttons: 0, force: 0 });
    await sleep(300);
}

async function openPage(url: string, mode: string): Promise<[Page, () => Promise<void>]> {
    const browser = await launchChromium();
    const ctx = await browser.newContext({ viewport: { width: 1280, height: 720 } });
    await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
    const page = await ctx.newPage();
    await page.goto(`${url}/`, { waitUntil: 'load' });
    return [page, () => browser.close()];
}

const waitVideo = (page: Page, mode: string): ReturnType<typeof waitWsVideo> =>
    mode === 'websockets' ? waitWsVideo(page, 30) : waitWrVideo(page);

const PEN_JS = 'window.webrtcInput ? window.webrtcInput.pen : null';

/** Whether the page sends pens as pens, once its display config came. */
async function pagePen(page: Page): Promise<boolean | null> {
    for (const until = Date.now() + 10_000; Date.now() < until;) {
        if (await within(page.evaluate<boolean | null>(PEN_JS))) return true;
        await sleep(250);
    }
    return within(page.evaluate<boolean | null>(PEN_JS));
}

const near = (a: unknown, b: number, slack: number): boolean => typeof a === 'number' && Math.abs(a - b) <= slack;

async function tabletStroke(res: Checks, obs: Observer, cdp: CDPSession, label: string): Promise<void> {
    const from = (await obs.lines()).length;
    await stroke(cdp, 0.6);
    const events = (await obs.lines(from)).filter((e) => typeof e.kind === 'string' && e.kind.startsWith('tool_'));
    const of = (kind: string): Record<string, unknown>[] => events.filter((e) => e.kind === kind);
    res.check(`${label}: the pen comes into proximity, touches and lifts`,
        ['tool_proximity_in', 'tool_down', 'tool_up'].every((k) => of(k).some((e) => e.tool === PEN)),
        events.map((e) => e.kind).join(' '));
    res.check(`${label}: its pressure reaches the tool`,
        of('tool_pressure').some((e) => near(e.pressure, 0.6 * PRESSURE_MAX, 2)), of('tool_pressure'));
    res.check(`${label}: and its tilt and twist`,
        of('tool_tilt').some((e) => near(e.x, 30, 0.01) && near(e.y, -20, 0.01)) &&
        of('tool_rotation').some((e) => near(e.degrees, 45, 0.01)),
        [...of('tool_tilt'), ...of('tool_rotation')]);
    res.check(`${label}: the stroke moves the tool`, of('tool_motion').length >= 2, of('tool_motion').length);

    // DevTools input has no eraser button: the page gets the eraser's events as an engine
    // reports them, button 5 and the eraser bit (32) held.
    const eraserFrom = (await obs.lines()).length;
    await cdp.send('Runtime.evaluate', { expression: ERASER_JS });
    await sleep(300);
    const erased = (await obs.lines(eraserFrom)).filter((e) => e.kind === 'tool_down');
    res.check(`${label}: the eraser end touches as the eraser tool`, erased.some((e) => e.tool === ERASER), erased);
}

async function runWayland(res: Checks, host: Host, mode: string): Promise<void> {
    const { url } = await host.start({ label: `wl-${mode}`, mode, wayland: true });
    let obs = await host.observe(WL_SOCKET, { WLOBS_DURATION: '300' });
    let [page, close] = await openPage(url, mode);
    try {
        res.check(`${mode}: wl observer mapped`, await obs.ready(20));
        res.check(`${mode}: video flowing`, Boolean(await waitVideo(page, mode)));
        res.check(`${mode}: the page sends pens as pens`, (await pagePen(page)) === true);
        await tabletStroke(res, obs, await page.context().newCDPSession(page), mode);

        const leftFrom = (await obs.lines()).length;
        await close();
        let removed: Record<string, unknown>[] = [];
        for (const until = Date.now() + 15_000; removed.length < 2 && Date.now() < until; await sleep(250)) {
            removed = (await obs.lines(leftFrom)).filter((e) => e.kind === 'tool_removed');
        }
        res.check(`${mode}: the page leaving removes its pen and eraser`,
            removed.some((e) => e.tool === PEN) && removed.some((e) => e.tool === ERASER), removed);
        [page, close] = await openPage(url, mode);
        res.check(`${mode}: video flowing again`, Boolean(await waitVideo(page, mode)));
        const cdp = await page.context().newCDPSession(page);

        await obs.release();
        obs = await host.observe(WL_SOCKET, { WLOBS_DURATION: '300', WLOBS_TABLET: '0' });
        res.check(`${mode}: a client without a tablet mapped`, await obs.ready(20));
        const from = (await obs.lines()).length;
        await stroke(cdp, 0.6);
        const lines = await obs.lines(from);
        const buttons = lines.filter((e) => e.kind === 'ptr_button');
        res.check(`${mode}: a client that bound no tablet gets the pen as the pointer's left button`,
            buttons.some((e) => e.button === 0x110 && e.state === 1) && buttons.some((e) => e.button === 0x110 && e.state === 0) &&
            !lines.some((e) => typeof e.kind === 'string' && e.kind.startsWith('tool_')),
            buttons);
    } finally {
        await close();
        await obs.release();
        await host.stop();
    }
}

async function runXwayland(res: Checks, host: Host): Promise<void> {
    const { url } = await host.start({ label: 'xwayland', mode: 'websockets', wayland: true, env: { SELKIES_WM: 'true' } });
    let display = '';
    for (const until = Date.now() + 30_000; !display && Date.now() < until; await sleep(250)) {
        display = /Xwayland on display (:\d+)/.exec(await host.log())?.[1] ?? '';
    }
    res.check('xwayland: Xwayland gave a display', display !== '');
    const probe = await host.managedProbe('selkies-pen-probe', display);
    const [page, close] = await openPage(url, 'websockets');
    const env = { ...process.env, DISPLAY: display };
    const xi2 = spawn('xinput', ['test-xi2', '--root'], { env, stdio: ['ignore', 'pipe', 'ignore'] });
    let events = '';
    xi2.stdout.on('data', (chunk: Buffer) => { events += chunk.toString(); });
    try {
        res.check('xwayland: video flowing', Boolean(await waitVideo(page, 'websockets')));
        let frame = await probe.frame();
        for (const until = Date.now() + 10_000; !frame && Date.now() < until; await sleep(250)) frame = await probe.frame();
        res.check('xwayland: the probe window is managed', frame !== null, frame);
        const [x, y, w, h] = frame ?? [0, 0, 1280, 720];
        const cdp = await page.context().newCDPSession(page);
        const held = { button: 'left', buttons: 1, force: 0.6, tiltX: 30, tiltY: -20, clickCount: 1 } as const;
        const cx = x + w / 2, cy = y + h / 2;
        await pen(cdp, 'mouseMoved', cx - 20, cy);
        await pen(cdp, 'mousePressed', cx, cy, held);
        await pen(cdp, 'mouseMoved', cx + 20, cy + 10, held);
        await pen(cdp, 'mouseReleased', cx + 20, cy + 10, { ...held, buttons: 0, force: 0 });
        await sleep(800);
        const devices = spawnSync('xinput', ['list', '--name-only'], { env, encoding: 'utf8' }).stdout ?? '';
        res.check('xwayland: the tablet is an XInput2 stylus and eraser',
            /xwayland-tablet stylus/.test(devices) && /xwayland-tablet eraser/.test(devices), devices.split('\n'));
        // Xwayland's tablet valuators: 0 x, 1 y, 2 pressure (0 to 65535), 3 and 4 tilt.
        const pressures = [...events.matchAll(/^\s*2: ([\d.]+)$/gm)].map((m) => Number(m[1]));
        res.check('xwayland: the stroke reaches X11 with its pressure', pressures.some((p) => near(p, 0.6 * PRESSURE_MAX, 2)),
            pressures.slice(0, 8));
    } finally {
        xi2.kill();
        await close();
        await probe.release();
        await host.stop();
    }
}

/** An XInput event of a pen device: its kind and its axes in order, x, y, pressure, tilt x and y, and wheel. */
interface PenDeviceEvent { kind: string; axes: number[] }

/** Follow a pen device's XInput events, proximity among them, which XInput2 does not report. */
function followPenDevice(name: string, env: NodeJS.ProcessEnv): { events: () => PenDeviceEvent[]; kill: () => void } {
    const child = spawn('xinput', ['test', '-proximity', name], { env, stdio: ['ignore', 'pipe', 'ignore'] });
    let out = '';
    child.stdout.on('data', (chunk: Buffer) => { out += chunk.toString(); });
    return {
        events: () => out.split('\n').filter((line) => line.includes('a[0]')).map((line) => ({
            kind: line.slice(0, line.indexOf('a[0]')).trim().replace(/\s+/g, ' '),
            axes: [...line.matchAll(/a\[\d\]=(-?\d+)/g)].map((m) => Number(m[1])),
        })),
        kill: () => { child.kill(); },
    };
}

/** The screen pixel a pen device's x and y axes name. */
async function screenPixel(host: Host, axes: readonly number[]): Promise<[number, number]> {
    const [width, height] = (await host.rootSize()) ?? [0, 0];
    return [Math.floor(((axes[0] ?? 0) * width) / 262144), Math.floor(((axes[1] ?? 0) * height) / 262144)];
}

async function runX11(res: Checks, host: Host, mode: string): Promise<void> {
    const label = `x11-${mode}`;
    const { url } = await host.start({ label, mode });
    const env = { ...process.env, DISPLAY: process.env.E2E_DISPLAY };
    const listing = spawnSync('xinput', ['list', '--name-only'], { env, encoding: 'utf8' }).stdout ?? '';
    const tablet = listing.includes(X11_PEN) && listing.includes(X11_ERASER);
    const [page, close] = await openPage(url, mode);
    let closed = false;
    const watched = tablet ? [X11_PEN, X11_ERASER].map((name) => followPenDevice(name, env)) : [];
    const [tip, eraser] = watched;
    try {
        res.check(`${label}: video flowing`, Boolean(await waitVideo(page, mode)));
        res.check(`${label}: the page sends pens as pens where the server has a tablet`, (await pagePen(page)) === tablet, listing.split('\n'));
        if (!tip || !eraser) {
            res.skip(`${label}: the pen's strokes`, `the X server has no ${X11_PEN}`);
            return;
        }
        const cdp = await page.context().newCDPSession(page);
        const core = await host.watchInput();
        await stroke(cdp, 0.6);
        const drawn = tip.events();
        const kinds = drawn.map((e) => e.kind);
        res.check(`${label}: the pen comes into proximity, touches and lifts`,
            kinds[0] === 'proximity in' && kinds.includes('button press 1') && kinds.includes('button release 1'), kinds);
        const down = drawn.find((e) => e.kind === 'button press 1')?.axes ?? [];
        res.check(`${label}: the tip touches with its pressure, tilt and twist`,
            near(down[2], 0.6 * PRESSURE_MAX, 2) && down[3] === 30 && down[4] === -20 && down[5] === (45 + 90) * 5, down);
        const pixel = await screenPixel(host, down);
        res.check(`${label}: where the page's pen is`, near(pixel[0], 640, 1) && near(pixel[1], 360, 1), pixel);
        const at = await host.pointer();
        res.check(`${label}: the pointer follows it`, near(at?.[0], 700, 1) && near(at?.[1], 380, 1), at);
        const buttons = (await core.events()).filter((e) => e.kind.startsWith('Button'));
        res.check(`${label}: a client that knows no tablet gets the left button`,
            buttons.map((e) => `${e.kind} ${e.detail}`).join() === 'ButtonPress 1,ButtonRelease 1', buttons);
        await core.release();

        await cdp.send('Runtime.evaluate', { expression: ERASER_JS });
        await sleep(300);
        res.check(`${label}: the eraser end touches as the eraser`,
            eraser.events().some((e) => e.kind === 'button press 1' && near(e.axes[2], 0.5 * PRESSURE_MAX, 2)), eraser.events());
        await pen(cdp, 'mouseMoved', 500, 300);
        await sleep(300);
        res.check(`${label}: and leaves proximity as the pen comes back`,
            eraser.events().at(-1)?.kind === 'proximity out' && tip.events().at(-1)?.kind === 'motion',
            [eraser.events().at(-1), tip.events().at(-1)]);

        const second = await page.context().newPage();
        await second.goto(`${url}/#display2-right`, { waitUntil: 'load' });
        res.check(`${label}: video flowing on a second display`, Boolean(await waitVideo(second, mode)) && (await pagePen(second)) === true);
        const from = tip.events().length;
        await stroke(await second.context().newCDPSession(second), 0.6);
        const there = tip.events().slice(from).find((e) => e.kind === 'button press 1')?.axes ?? [];
        const beside = await screenPixel(host, there);
        res.check(`${label}: a second display's pen touches on that display`, near(beside[0], 1280 + 640, 1) && near(beside[1], 360, 1), beside);

        closed = true;
        await close();
        for (const until = Date.now() + 15_000; tip.events().at(-1)?.kind !== 'proximity out' && Date.now() < until;) await sleep(250);
        res.check(`${label}: the page leaving takes its pen out of proximity`, tip.events().at(-1)?.kind === 'proximity out', tip.events().at(-1));
    } finally {
        for (const device of watched) device.kill();
        if (!closed) await close();
        await host.stop();
    }
}

for (const which of ['wl-websockets', 'wl-webrtc', 'xwayland', 'x11-websockets', 'x11-webrtc']) {
    test(which, async () => {
        const res = new Checks(`pen-${which}`);
        const host = new Host(suiteOf(import.meta.filename));
        try {
            if (which.startsWith('x11-')) await runX11(res, host, which.slice(4));
            else if (which === 'xwayland') await runXwayland(res, host);
            else await runWayland(res, host, which.slice(3));
        } finally {
            await host.close();
        }
        res.finish();
    });
}
