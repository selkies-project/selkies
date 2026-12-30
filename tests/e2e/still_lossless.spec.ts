/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

// A still screen shows its exact colors on a 4:2:0 stream.
//
// The server paints a pattern no 4:2:0 picture can carry, one-pixel stripes
// and lines of saturated colors, as X11 windows on the test display or as
// blocks of the Wayland observer's surface, and the page's screenshot is held
// to those colors pixel for pixel, with `video_lossless_still` on: within a
// second of the pattern going still, on the page reloaded, again after part
// of it changed, where the changed part shows the new picture as soon as the
// video does rather than the tiles laid over the old one, and on a second
// page joining. With the setting off the same screenshot never matches, which is
// what shows the check reads the overlay and not a video that happens to be
// exact. WebKit's WebRTC cells hold it to the 4:2:0 picture with no tiles,
// which its Linux ports do not ask for there. A Wayland session encodes in
// software, and with a -gpu suffix on the encode node, where the capture is
// zero-copy and the still frame is read back off the GPU, or skipped where the
// host has no such session; an X11 one on the encode node, and on the software
// encoder with a -cpu suffix, where the capture converts the shared framebuffer
// to planes and copies the pixels only for a refresh. A -dpr2 suffix shows the
// stream on a page of two device pixels to the CSS pixel, one stream pixel to
// each: X11's screen a page's scale leaves unscaled, and Wayland's output takes
// the scale, its client painting two pixels to each of its surface's. A -two
// suffix opens a second display beside the first, each with a picture of its
// own, and changes one of them: the other keeps its tiles. The tiles' canvas is
// held to the box of the element showing the video as well. A -toggled suffix leaves the server on its default (off)
// and turns the setting on from the page, as the dashboard's switch does: the
// display's capture restarts with the tiles; and off again at the end, where
// the tiles both pages show go at once rather than cover the video for good.
import type { Browser, BrowserContext, Page } from '@playwright/test';
import { test } from '@playwright/test';

import { firefoxPersistentContext, launchBrowser, type Engine } from '../lib/browsers.ts';
import { Checks } from '../lib/checks.ts';
import { sleep, suiteOf } from '../lib/env.ts';
import { type Held, Host } from '../lib/host.ts';
import { decodePng, rgbAt } from '../lib/png.ts';
import { closeBrowser, waitWrVideo, waitWsVideo, within } from '../lib/stream.ts';

const WL_SOCKET = 'wayland-1';
const FRAME = { width: 1280, height: 720 };
// The colors the stripes cycle through, and the Wayland surface's fill (X11's
// root is black).
const STRIPES = [0xff0000, 0x0000ff, 0x00ff00, 0xff00ff] as const;
const LINES = [0xffff00, 0x0000ff] as const;
const WL_FILL = 0xffffff;
// 64 vertical stripes and 32 horizontal lines, one pixel each, and the region
// the screenshot is held to around them.
const STRIPE_AT = [200, 200, 64, 48] as const;
const LINE_AT = [200, 280, 256, 32] as const;
const REGION = [184, 184, 288, 144] as const;
// What changes after the first match, painted over the stripes.
const CHANGE = [208, 208, 32, 24, 0x00ffff] as const;
// How soon the exact picture is due after the screen goes still, and how long
// a screenshot may take on a loaded host besides; and how soon a change shows,
// which is sooner than a refresh can come (300 ms of stillness), so it shows
// through the tiles' clearing and not a later tile.
const EXACT_S = 1;
const SLACK_S = 1.5;
const CHANGE_S = 0.2;

type Rect = readonly [number, number, number, number, number];

/** The pattern as rectangles of one color each, `change` painted last where given. */
function pattern(change: boolean): Rect[] {
    const rects: Rect[] = [];
    for (let i = 0; i < STRIPE_AT[2]; i++) rects.push([STRIPE_AT[0] + i, STRIPE_AT[1], 1, STRIPE_AT[3], STRIPES[i % STRIPES.length]]);
    for (let i = 0; i < LINE_AT[3]; i++) rects.push([LINE_AT[0], LINE_AT[1] + i, LINE_AT[2], 1, LINES[i % LINES.length]]);
    if (change) rects.push(CHANGE);
    return rects;
}

/** The color the pattern has at `(x, y)`. */
function expected(rects: readonly Rect[], background: number, x: number, y: number): number {
    let color = background;
    for (const [rx, ry, w, h, c] of rects) if (x >= rx && x < rx + w && y >= ry && y < ry + h) color = c;
    return color;
}

/** Where a pattern is painted: on X11 at the display's place on the root window. */
interface Target {
    wayland: boolean;
    /** The X display, where it is not the test display. */
    display?: string;
    /** The Wayland output's index, and the pixels it has to each of a surface's. */
    output?: number;
    scale?: number;
    /** The X11 display's left edge on the root window. */
    left?: number;
}

/** Paints the pattern on the server, until released. */
async function paint(host: Host, target: Target, rects: readonly Rect[]): Promise<Held> {
    if (target.wayland) {
        const hex = (c: number): string => `ff${c.toString(16).padStart(6, '0')}`;
        const obs = await host.observe(WL_SOCKET, {
            WLOBS_DURATION: '300', WLOBS_FILL: hex(WL_FILL),
            WLOBS_OUTPUT: String(target.output ?? 0), WLOBS_SCALE: String(target.scale ?? 1),
            WLOBS_BLOCK: rects.map(([x, y, w, h, c]) => `${x},${y},${w},${h},${hex(c)}`).join(';'),
        });
        await obs.ready(20);
        return obs;
    }
    return host.paint(rects.map(([x, y, w, h, c]) => [x + (target.left ?? 0), y, w, h, c]), undefined, target.display);
}

interface Box { left: number; top: number; width: number; height: number }

/** Where the shown sink sits on the page, the stream's size, and where the tiles' canvas sits. */
interface Placement extends Box { frameW: number; frameH: number; overlay: Box | null }

function placement(page: Page): Promise<Placement | null> {
    return within(page.evaluate((): Placement | null => {
        const sink = [...document.querySelectorAll<HTMLVideoElement | HTMLCanvasElement>('video, canvas')].find((el) =>
            el.id !== 'stillOverlay' && getComputedStyle(el).display !== 'none'
            && (el instanceof HTMLVideoElement ? el.videoWidth > 0 : el.width >= 640));
        if (!sink) return null;
        const box = (el: Element): Box => {
            const r = el.getBoundingClientRect();
            return { left: r.left, top: r.top, width: r.width, height: r.height };
        };
        const overlay = document.getElementById('stillOverlay');
        const [frameW, frameH] = sink instanceof HTMLVideoElement ? [sink.videoWidth, sink.videoHeight] : [sink.width, sink.height];
        return { ...box(sink), frameW, frameH, overlay: overlay && getComputedStyle(overlay).display !== 'none' ? box(overlay) : null };
    }));
}

/** The placement once the stream shows one pixel to each device pixel, or the last one read after 20 s. */
async function fitted(page: Page, dpr: number): Promise<Placement | null> {
    const fits = (p: Placement | null): boolean => p !== null && p.frameW === FRAME.width && p.frameH === FRAME.height
        && p.width * dpr === p.frameW && p.height * dpr === p.frameH;
    let place: Placement | null = null;
    for (const until = Date.now() + 20_000; Date.now() < until && !fits(place); await sleep(250)) place = await placement(page);
    return place;
}

/** Whether `place` shows the stream one pixel to each device pixel, on whole device pixels. */
function oneToOne(place: Placement | null, dpr: number): place is Placement {
    return place !== null && place.frameW === FRAME.width && place.frameH === FRAME.height
        && place.width * dpr === place.frameW && place.height * dpr === place.frameH
        && Number.isInteger(place.left * dpr) && Number.isInteger(place.top * dpr);
}

/** How a screenshot of the region compares with the pattern: pixels off, the largest channel error. */
interface Compared { off: number; worst: number; at: string }

async function compare(page: Page, place: Placement, dpr: number, rects: readonly Rect[], background: number): Promise<Compared> {
    const [x0, y0, w, h] = REGION;
    const shot = decodePng(await page.screenshot({ clip: { x: place.left + x0 / dpr, y: place.top + y0 / dpr, width: w / dpr, height: h / dpr } }));
    if (shot.width !== w || shot.height !== h) return { off: w * h, worst: 255, at: `a ${shot.width}x${shot.height} screenshot` };
    let off = 0, worst = 0, at = '';
    for (let y = 0; y < h; y++) {
        for (let x = 0; x < w; x++) {
            const want = expected(rects, background, x0 + x, y0 + y);
            const got = rgbAt(shot, x, y);
            const err = Math.max(Math.abs(got[0] - (want >> 16)), Math.abs(got[1] - ((want >> 8) & 0xff)), Math.abs(got[2] - (want & 0xff)));
            if (err > 0) {
                off++;
                if (err > worst) { worst = err; at = `${x0 + x},${y0 + y}: ${got.join(',')} for ${want.toString(16).padStart(6, '0')}`; }
            }
        }
    }
    return { off, worst, at };
}

/** Screenshots until the region matches exactly or `timeoutS` passed: the seconds it took, and the last comparison. */
async function waitExact(page: Page, place: Placement, dpr: number, rects: readonly Rect[], background: number, timeoutS: number): Promise<[number | null, Compared]> {
    const start = Date.now();
    let last: Compared = { off: -1, worst: 0, at: '' };
    while (Date.now() - start < timeoutS * 1000) {
        last = await compare(page, place, dpr, rects, background);
        if (last.off === 0) return [(Date.now() - start) / 1000, last];
        await sleep(50);
    }
    return [null, last];
}

/** The color at a point of the stream on the page's screenshot. */
async function colorAt(page: Page, place: Placement, dpr: number, x: number, y: number): Promise<number[]> {
    const shot = decodePng(await page.screenshot({ clip: { x: place.left + x / dpr, y: place.top + y / dpr, width: 1, height: 1 } }));
    return rgbAt(shot, 0, 0);
}

/** Lose the opening pair silently, then refuse just one offer when the server speaks. */
const lostStillInit = (refuse: '_still,1' | '_stillparts,1'): string => `
window.__lostStill = [];
window.__refusedStill = false;
window.__sawStillPart = false;
window.RTCPeerConnection = class extends RTCPeerConnection {
    constructor(...args) {
        super(...args);
        this.addEventListener('datachannel', ({ channel }) => {
            if (channel.label !== 'input') return;
            let heard = false;
            channel.addEventListener('message', ({ data }) => {
                heard = true;
                if (!window.__sawStillPart && data instanceof ArrayBuffer) {
                    const bytes = new Uint8Array(data);
                    if (bytes[0] === 0x08 && bytes[1] === 4) window.__sawStillPart = true;
                }
            });
            const send = channel.send;
            channel.send = function (data) {
                if (!heard && (data === '_stillparts,1' || data === '_still,1')) {
                    window.__lostStill.push(data);
                    return;
                }
                if (heard && data === '${refuse}' && !window.__refusedStill) {
                    window.__refusedStill = true;
                    throw new DOMException('Refused ' + data, 'OperationError');
                }
                return send.call(this, data);
            };
        });
    }
};
`;

/** Turns the setting on or off from the page, as the dashboard's switch does. */
async function setLossless(page: Page, on: boolean): Promise<void> {
    await within(page.evaluate((video_lossless_still: boolean) =>
        window.postMessage({ type: 'settings', settings: { video_lossless_still } }, window.location.origin), on));
}

/** Whether the capture is rendered and encoded on one GPU, a skip where the host has none to do so. */
async function zeroCopy(res: Checks, host: Host, tag: string): Promise<boolean> {
    const ran = await host.saw('[Wayland] Zero-copy capture', 5);
    if (!ran) res.skip(`[${tag}] a zero-copy session's still screen shows its exact colors`, 'the capture is not zero-copy here: no GPU to render and encode on');
    return ran;
}

/** The server's line once the switch restarts the display's capture. */
const restarts = (mode: string, on: boolean): string => mode === 'webrtc'
    ? `video_lossless_still -> ${on}; restarting screen capture` : 'Restarting its capture stream';

async function drive(res: Checks, host: Host, url: string, tag: string, engine: Engine, mode: string, wayland: boolean, on: boolean, dpr: number, toggle: boolean, gpu: boolean): Promise<void> {
    const background = wayland ? WL_FILL : 0;
    const target: Target = { wayland, scale: dpr };
    // Firefox answers an H.264 m-line only from the profile carrying the OpenH264 plugin.
    const persistent = engine === 'firefox' && mode === 'webrtc';
    // A Firefox screenshot snapshots the worker's OffscreenCanvas from the page thread, and on the
    // shared buffer provider page and worker can stall until the 10 s snapshot timeout.
    const browser: Browser | null = persistent ? null
        : await launchBrowser(engine, { 'gfx.offscreencanvas.shared-provider': false });
    const held: Held[] = [];
    let ctx: BrowserContext | null = null;
    const viewport = { width: FRAME.width / dpr, height: FRAME.height / dpr };
    try {
        ctx = browser ? await browser.newContext({ viewport, deviceScaleFactor: dpr })
            : await firefoxPersistentContext({ viewport, deviceScaleFactor: dpr });
        await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
        const page = await ctx.newPage();
        await page.goto(`${url}/`, { waitUntil: 'load' });
        const plays = (): Promise<unknown> => mode === 'webrtc' ? waitWrVideo(page, 45) : waitWsVideo(page, 45);
        const video = await plays();
        res.check(`[${tag}] the stream plays`, Boolean(video), video);
        if (!video) return;
        if (gpu && !await zeroCopy(res, host, tag)) return;
        // The stream at the page's own size, one pixel to each device pixel.
        let place = await fitted(page, dpr);
        res.check(`[${tag}] the stream shows one pixel to each device pixel`, oneToOne(place, dpr), place);
        if (!oneToOne(place, dpr)) return;
        if (toggle) {
            const from = await host.mark();
            await setLossless(page, true);
            res.check(`[${tag}] the page's switch restarts the display's capture`, await host.saw(restarts(mode, true), 10, from), restarts(mode, true));
            await sleep(2000);
        }

        const first = pattern(false);
        held.push(await paint(host, target, first));
        if (!on || (engine === 'webkit' && mode === 'webrtc')) {
            await sleep(3000);
            const seen = await compare(page, place, dpr, first, background);
            if (on) {
                // WebKit's Linux ports ask for no tiles over WebRTC: a refresh's draws held a change's clear back.
                const canvas = await within(page.evaluate(() => document.getElementById('stillOverlay') !== null));
                res.check(`[${tag}] WebKit is sent no tiles: no tile canvas, and the 4:2:0 picture misses the exact colors`, !canvas && seen.off > 0, { canvas, ...seen });
            } else {
                res.check(`[${tag}] without the setting the 4:2:0 picture misses the exact colors`, seen.off > 0, seen);
            }
            return;
        }
        const [took, seen] = await waitExact(page, place, dpr, first, background, EXACT_S + SLACK_S + 5);
        res.check(`[${tag}] the still pattern shows its exact colors within ${EXACT_S + SLACK_S} s`, took !== null && took <= EXACT_S + SLACK_S, { took, ...seen });
        const laid = await placement(page);
        const same = (a: Box, b: Box): boolean => (['left', 'top', 'width', 'height'] as const).every((k) => Math.abs(a[k] - b[k]) < 0.01);
        res.check(`[${tag}] the tiles' canvas lies at the box of the element showing the video`, laid?.overlay != null && same(laid.overlay, laid), laid);

        // A page loaded onto the still screen is sent its exact pixels too.
        const refuse = tag === 'x11-wr-chromium-cpu' ? '_still,1' : tag === 'x11-wr-chromium' ? '_stillparts,1' : null;
        if (refuse) await page.addInitScript({ content: lostStillInit(refuse) });
        await page.reload({ waitUntil: 'load' });
        const back = await plays();
        place = await fitted(page, dpr);
        if (!back || !oneToOne(place, dpr)) {
            res.check(`[${tag}] the stream plays again after a reload, one pixel to each device pixel`, false, { back, place });
            return;
        }
        const [reloaded, seenAgain] = await waitExact(page, place, dpr, first, background, EXACT_S + SLACK_S + 5);
        if (refuse) {
            const lost = await within(page.evaluate('window.__lostStill'));
            // Blink can report open twice for a single incoming channel.
            res.check(`[${tag}] the opening still subscription was lost`,
                Array.isArray(lost) && lost.includes('_stillparts,1') && lost.includes('_still,1'), lost);
            res.check(`[${tag}] the channel refused ${refuse} after the greeting`,
                await within(page.evaluate('window.__refusedStill')) === true);
        }
        res.check(`[${tag}] a page loaded onto the still screen shows its exact colors within ${EXACT_S + SLACK_S} s`,
            reloaded !== null && reloaded <= EXACT_S + SLACK_S, { reloaded, ...seenAgain });

        // A change reaches the page as video at once, the tiles beneath it gone,
        // and is exact again once still.
        const changed = pattern(true);
        // X11 paints the change over the windows standing; Wayland's surface is replaced whole.
        held.push(await paint(host, target, wayland ? changed : [CHANGE]));
        if (wayland) await held.shift()?.release();
        const [cx, cy, cw, ch, cc] = CHANGE;
        const want = [cc >> 16, (cc >> 8) & 0xff, cc & 0xff];
        let shown: number[] = [];
        let showsAfter: number | null = null;
        const since = Date.now();
        // Timed from the start of the screenshot that shows it, which a loaded host takes long over.
        while (Date.now() - since < 3000) {
            const at = Date.now();
            shown = await colorAt(page, place, dpr, cx + (cw >> 1), cy + (ch >> 1));
            if (shown.every((v, i) => Math.abs(v - want[i]) <= 40)) { showsAfter = (at - since) / 1000; break; }
        }
        res.check(`[${tag}] the changed part shows the new picture within ${CHANGE_S} s, not the tiles laid over the old one`,
            showsAfter !== null && showsAfter <= CHANGE_S, { showsAfter, shown });
        const [again, after] = await waitExact(page, place, dpr, changed, background, EXACT_S + SLACK_S + 5);
        res.check(`[${tag}] the changed pattern shows its exact colors again within ${EXACT_S + SLACK_S} s of going still`,
            again !== null && again <= EXACT_S + SLACK_S + (showsAfter ?? 0), { again, ...after });
        // A tile already on its way when the retry arrives can still come whole.
        if (refuse) res.check(`[${tag}] the server sends tile parts after the refusal`,
            await within(page.evaluate('window.__sawStillPart')) === true);

        // A second page joining the stream is sent the whole picture too, which the first holds already
        // and keeps through the key frame the second is given.
        const firstPlace = place;
        let joining = true;
        const kept = (async (): Promise<Compared & { looks: number }> => {
            let looks = 0;
            for (;;) {
                const was = await compare(page, firstPlace, dpr, changed, background);
                looks++;
                if (was.off > 0 || !joining) return { ...was, looks };
                await sleep(30);
            }
        })();
        const second = await ctx.newPage();
        await second.goto(`${url}/`, { waitUntil: 'load' });
        const joined = mode === 'webrtc' ? await waitWrVideo(second, 45) : await waitWsVideo(second, 45);
        const there = joined ? await fitted(second, dpr) : null;
        const [joinedExact, seenJoined] = oneToOne(there, dpr)
            ? await waitExact(second, there, dpr, changed, background, EXACT_S + SLACK_S + 5) : [null, null];
        joining = false;
        const stood = await kept;
        if (!oneToOne(there, dpr)) {
            res.check(`[${tag}] a second page plays the stream, one pixel to each device pixel`, false, { joined, there });
            return;
        }
        res.check(`[${tag}] the first page keeps its exact colors as a second one joins`, stood.off === 0, stood);
        res.check(`[${tag}] a second page joining shows the exact colors within ${EXACT_S + SLACK_S} s`,
            joinedExact !== null && joinedExact <= EXACT_S + SLACK_S, { joinedExact, ...seenJoined });
        if (!toggle) return;

        // Off again: the capture restarts without the tiles, and the pages show its video alone.
        const from = await host.mark();
        await setLossless(page, false);
        res.check(`[${tag}] the page's switch off restarts the display's capture`, await host.saw(restarts(mode, false), 10, from), restarts(mode, false));
        await sleep(2000);
        // The pattern's first picture again, over the change the tiles hold.
        held.push(await paint(host, target, first));
        await sleep(2000);
        for (const [name, shownOn, at] of [['the page', page, place], ['the second page', second, there]] as const) {
            const overlay = (await placement(shownOn))?.overlay ?? null;
            const [cx2, cy2, cw2, ch2] = CHANGE;
            const got = await colorAt(shownOn, at, dpr, cx2 + (cw2 >> 1), cy2 + (ch2 >> 1));
            const stale = got.every((v, i) => Math.abs(v - want[i]) <= 40);
            res.check(`[${tag}] with the setting off again ${name} shows the video, no tile left over it`, overlay === null && !stale, { overlay, got });
        }
    } finally {
        for (const h of held) await h.release();
        const closer = browser ?? ctx;
        if (closer) await closeBrowser(closer);
    }
}

/** Two displays side by side, each still screen exact, and one's change leaving the other's tiles. */
async function driveTwo(res: Checks, host: Host, url: string, tag: string, mode: string, wayland: boolean, display: string | undefined, gpu: boolean): Promise<void> {
    const background = wayland ? WL_FILL : 0;
    const browser = await launchBrowser('chromium');
    const held: Held[] = [];
    try {
        const shown: { name: string; page: Page; place: Placement; target: Target }[] = [];
        for (const [i, [name, hash]] of ([['the first display', ''], ['the second display', '#display2-right']] as const).entries()) {
            const ctx = await browser.newContext({ viewport: FRAME });
            await ctx.addInitScript({ content: `window.__SELKIES_STREAMING_MODE__ = '${mode}';` });
            const page = await ctx.newPage();
            await page.goto(`${url}/${hash}`, { waitUntil: 'load' });
            const video = mode === 'webrtc' ? await waitWrVideo(page, 45) : await waitWsVideo(page, 45);
            const place = video ? await fitted(page, 1) : null;
            res.check(`[${tag}] ${name} plays, one pixel to each device pixel`, oneToOne(place, 1), { video, place });
            if (!oneToOne(place, 1)) return;
            shown.push({ name, page, place, target: { wayland, output: i, left: i * FRAME.width, ...(display ? { display } : {}) } });
        }
        if (gpu && !await zeroCopy(res, host, tag)) return;
        // The second display's picture is the other's with the change painted.
        const pictures = [pattern(false), pattern(true)];
        for (const [i, { target }] of shown.entries()) held.push(await paint(host, target, pictures[i]));
        for (const [i, { name, page, place }] of shown.entries()) {
            const [took, seen] = await waitExact(page, place, 1, pictures[i], background, EXACT_S + SLACK_S + 5);
            res.check(`[${tag}] ${name} shows the exact colors of its own picture within ${EXACT_S + SLACK_S} s`, took !== null && took <= EXACT_S + SLACK_S, { took, ...seen });
        }
        // The first display changes to the second's picture: it alone clears its tiles and is exact again.
        const [first, second] = shown;
        held.push(await paint(host, first.target, wayland ? pictures[1] : [CHANGE]));
        const kept = await compare(second.page, second.place, 1, pictures[1], background);
        res.check(`[${tag}] ${second.name} keeps its exact colors as the first one changes`, kept.off === 0, kept);
        const [again, after] = await waitExact(first.page, first.place, 1, pictures[1], background, EXACT_S + SLACK_S + 5);
        res.check(`[${tag}] ${first.name} shows its exact colors again within ${EXACT_S + SLACK_S} s of the change`, again !== null && again <= EXACT_S + SLACK_S, { again, ...after });
        const still = await compare(second.page, second.place, 1, pictures[1], background);
        res.check(`[${tag}] ${second.name} still shows them`, still.off === 0, still);
    } finally {
        for (const h of held) await h.release();
        await closeBrowser(browser);
    }
}

// One backend, transport and engine per run, as the browser matrix is driven;
// an -off suffix drives the setting off, a -cpu one the software encoder, a
// -dpr2 one a page of two device pixels to the CSS pixel, a -gpu one Wayland's
// zero-copy session, a -two one two displays; -gpu goes with the others.
const SELECTORS = ['x11-ws-chromium', 'x11-ws-firefox', 'x11-ws-webkit', 'x11-wr-chromium', 'x11-wr-firefox', 'x11-wr-webkit',
    'wl-ws-chromium', 'wl-ws-firefox', 'wl-ws-webkit', 'wl-wr-chromium', 'wl-wr-firefox', 'wl-wr-webkit',
    'x11-ws-chromium-cpu', 'x11-wr-chromium-cpu', 'x11-ws-chromium-dpr2', 'x11-wr-firefox-dpr2', 'x11-ws-firefox-dpr2',
    'x11-ws-webkit-dpr2', 'x11-wr-chromium-dpr2', 'x11-ws-chromium-off', 'wl-wr-chromium-off',
    'x11-ws-chromium-toggled', 'x11-wr-chromium-toggled', 'wl-ws-chromium-toggled', 'wl-wr-chromium-toggled',
    'wl-ws-chromium-dpr2', 'wl-wr-chromium-dpr2', 'x11-ws-chromium-two', 'x11-wr-chromium-two', 'wl-ws-chromium-two', 'wl-wr-chromium-two',
    'wl-ws-chromium-gpu', 'wl-wr-chromium-gpu', 'wl-ws-chromium-gpu-toggled', 'wl-wr-chromium-gpu-toggled',
    'wl-ws-chromium-gpu-dpr2', 'wl-wr-chromium-gpu-dpr2', 'wl-ws-chromium-gpu-two', 'wl-wr-chromium-gpu-two'];

for (const selector of SELECTORS) {
    test(selector, async () => {
        const [backend, transport, engine, ...suffixes] = selector.split('-');
        const [off, gpu, two, toggled] = ['off', 'gpu', 'two', 'toggled'].map((s) => suffixes.includes(s));
        const dpr = suffixes.includes('dpr2') ? 2 : 1;
        const wayland = backend === 'wl';
        const mode = transport === 'wr' ? 'webrtc' : 'websockets';
        const res = new Checks(`still-lossless-${selector}`);
        const env: Record<string, string> = { SELKIES_ENCODER: 'h264enc' };
        if ((wayland && !gpu) || suffixes.includes('cpu')) env.SELKIES_USE_CPU = 'true';
        if (!toggled) env.SELKIES_VIDEO_LOSSLESS_STILL = off ? 'false' : 'true';
        const host = new Host(suiteOf(import.meta.filename));
        try {
            // Two X11 displays share one root window, which the test display may be too small for.
            const xvfb = two && !wayland ? await host.xvfb(4096, 2160) : null;
            const { url } = await host.start({ label: selector, mode, wayland, env, ...(xvfb ? { display: xvfb.display } : {}) });
            try {
                const name: Engine = engine === 'firefox' ? 'firefox' : engine === 'webkit' ? 'webkit' : 'chromium';
                if (two) await driveTwo(res, host, url, selector, mode, wayland, xvfb?.display, gpu);
                else await drive(res, host, url, selector, name, mode, wayland, !off, dpr, toggled, gpu);
            } finally {
                await host.stop();
            }
        } finally {
            await host.close();
        }
        res.finish();
    });
}
