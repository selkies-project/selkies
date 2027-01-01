/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a touchpad's scroll puts on the wire, on a virtual clock. Where the
 * session takes one as it moves (Wayland, Windows), a wheel classified as a touchpad
 * sends its travel in stream pixels and an end once it pauses; a wheel's
 * notches, line deltas, and a session that does not take one keep the notch
 * pulses. A macOS wheel is told from a touchpad there by what each engine was
 * measured to report for one, since the system's acceleration leaves its
 * deltas no notch size, and a WebKitGTK wheel by the notches it reports
 * beside its pixels, since its notch shrinks with the view.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { type StandIn, type VirtualTimer, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [finger-scroll] ${label}  ${String(detail)}`);
}

// --- a virtual clock --------------------------------------------------------
let now = 1000;
let timers: VirtualTimer[] = [];
let timerSeq = 0;
Object.defineProperty(globalThis, 'performance', { value: { now: () => now }, configurable: true });
Object.assign(globalThis, {
    setTimeout: (fn: () => void, ms = 0) => {
        const id = ++timerSeq;
        timers.push({ id, at: now + Math.max(0, ms), fn });
        return id;
    },
    clearTimeout: (id: number) => { timers = timers.filter((t) => t.id !== id); },
    setInterval: () => 0,
    clearInterval: () => {},
});
Date.now = () => now;

/** Runs every timer due within `ms`, in order, and leaves the clock there. */
function advance(ms: number): void {
    const end = now + ms;
    for (;;) {
        timers.sort((a, b) => a.at - b.at || a.id - b.id);
        const next = timers[0];
        if (!next || next.at > end) break;
        timers.shift();
        now = next.at;
        next.fn();
    }
    now = end;
}

// --- a page whose stream fills a 1280x720 element, one stream pixel per CSS pixel
const element: StandIn<HTMLElement> = {
    style: { setProperty() {}, removeProperty: () => '' },
    classList: { contains: () => false },
    contains: (node) => node === element,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 1280, height: 720 }),
    offsetWidth: 1280,
    offsetHeight: 720,
    focus() {},
};
Object.assign(globalThis, {
    window: {
        devicePixelRatio: 1,
        requestAnimationFrame: () => 0,
        addEventListener() {},
        removeEventListener() {},
        location: { origin: 'http://localhost' },
    } satisfies StandIn<Window>,
});
/** A platform and the user agent of an engine on it. */
type Platform = [platform: string, userAgent: string];
/** Stands the page on a platform and engine; the wheel's reading depends on both. */
function setPlatform(platform: string, userAgent: string): void {
    Object.defineProperty(globalThis, 'navigator', {
        value: { platform, userAgent, maxTouchPoints: 0 } satisfies StandIn<Navigator>, configurable: true, writable: true });
}
const LINUX: Platform = ['Linux x86_64', 'Mozilla/5.0 (X11; Linux x86_64) Chrome/154'];
const MAC_BLINK: Platform = ['MacIntel', 'Mozilla/5.0 (Macintosh) Chrome/154 Safari/537.36'];
const MAC_WEBKIT: Platform = ['MacIntel', 'Mozilla/5.0 (Macintosh) Version/26.6 Safari/605.1.15'];
const MAC_GECKO: Platform = ['MacIntel', 'Mozilla/5.0 (Macintosh; rv:157.0) Gecko/20100101 Firefox/157.0'];
setPlatform(...LINUX);

Object.assign(globalThis, {
    document: {
        createElement: () => ({ style: {}, getContext: () => ({}) }) satisfies StandIn<HTMLCanvasElement>,
        body: { appendChild() {} },
        getElementById: () => null,
        pointerLockElement: null,
        activeElement: null,
    } satisfies StandIn<Document>,
});


/** A page recording what it sends, with the session taking a finger's scroll or not. */
function makeInput(finger: boolean): { input: Input; sent: string[] } {
    const sent: string[] = [];
    const input = new Input(standIn<HTMLElement>(element), (msg) => sent.push(msg));
    input.sendMotion = (msg) => sent.push(msg);
    input.inputAttached = true;
    input.setFingerScroll(finger);
    return { input, sent };
}

/** One wheel event through the page's own handler, `ms` after the previous. */
function wheel(input: Input, deltaY: number, { deltaX = 0, deltaMode = 0, ms = 16, shiftKey = false,
    wheelDeltaX = undefined, wheelDeltaY = undefined }: { deltaX?: number; deltaMode?: number; ms?: number;
        shiftKey?: boolean; wheelDeltaX?: number; wheelDeltaY?: number } = {}): void {
    advance(ms);
    input._mouseWheelWrapper(standIn<WheelEvent>({ type: 'wheel', deltaY, deltaX, deltaMode, ctrlKey: false, shiftKey,
                               wheelDeltaX, wheelDeltaY, preventDefault() {} }));
}

const pulses = (sent: string[]): string[] => sent.filter((m) => m.startsWith('m,') || m.startsWith('m2,'));
const fingers = (sent: string[]): string[] => sent.filter((m) => m.startsWith('sf,') || m === 'sfe');
/** Notches sent on the buttons of `mask`: each pulse raises its bit once, carrying its count. */
const notches = (sent: string[], mask: number): number => sent.map((m) => m.split(','))
    .filter((f) => f[0] === 'm2' && (Number(f[3]) & mask))
    .reduce((sum, f) => sum + Number(f[4]), 0);
const downs = (sent: string[]): number => notches(sent, 8);
const sideways = (sent: string[]): number => notches(sent, 192);

{
    const { input, sent } = makeInput(true);
    wheel(input, 3.5);
    input.releaseInput();
    check('losing focus ends an active finger scroll immediately', fingers(sent).at(-1) === 'sfe', JSON.stringify(sent));
    check('losing focus cancels the pending end timer', input._fingerScrollTimer === null);
    advance(500);
    check('the canceled end timer sends no second stop', sent.filter((m) => m === 'sfe').length === 1, JSON.stringify(sent));
}

{
    const { input, sent } = makeInput(true);
    wheel(input, 3.5);
    Object.assign(document, { visibilityState: 'hidden' });
    input._onVisibilityChange();
    Object.assign(document, { visibilityState: 'visible' });
    check('hiding the page ends an active finger scroll immediately', fingers(sent).at(-1) === 'sfe', JSON.stringify(sent));
    input.releaseInput();
    check('releasing input again sends no extra stop', sent.filter((m) => m === 'sfe').length === 1, JSON.stringify(sent));
}

{
    const { input } = makeInput(true);
    const oldSession: string[] = [];
    const newSession: string[] = [];
    let active = oldSession;
    input.send = (message): void => { active.push(message); };
    wheel(input, 3.5);
    input.releaseInput();
    active = newSession;
    advance(500);
    check('the old scroll ends before the transport changes', oldSession.at(-1) === 'sfe', JSON.stringify(oldSession));
    check('the old scroll timer sends nothing to a replacement transport', newSession.length === 0, JSON.stringify(newSession));
}

{
    const { input, sent } = makeInput(true);
    for (const d of [3.5, 6.25, 9, 4.75]) wheel(input, d);
    check('a touchpad stroke goes out as the finger travels, in stream pixels',
          JSON.stringify(fingers(sent)) === JSON.stringify(['sf,0.00,3.50', 'sf,0.00,6.25', 'sf,0.00,9.00', 'sf,0.00,4.75']),
          JSON.stringify(sent));
    check('with no notch pulses', pulses(sent).length === 0, JSON.stringify(pulses(sent)));
    advance(199);
    check('and no end while it may still be moving', !sent.includes('sfe'), JSON.stringify(sent));
    advance(2);
    check('an end once it pauses', sent.filter((m) => m === 'sfe').length === 1, JSON.stringify(sent));
    advance(500);
    check('and only one', sent.filter((m) => m === 'sfe').length === 1, JSON.stringify(sent));
}

{
    const { input, sent } = makeInput(true);
    wheel(input, 0, { deltaX: -12.5 });
    check('a sideways stroke goes out on its own axis', fingers(sent)[0] === 'sf,-12.50,0.00', JSON.stringify(sent));
}

{
    const { input, sent } = makeInput(true);
    input._streamDensity = 2;
    input._pointerScaleFrame = null;
    input._windowMath();
    wheel(input, 10);
    check('a stroke scales by the stream pixels per CSS pixel', fingers(sent)[0] === 'sf,0.00,20.00',
          JSON.stringify(sent));
}

{
    // Chrome's notch is 120 px on Linux and 100 on Windows; the detector has
    // its samples only at the fourth.
    const { input, sent } = makeInput(true);
    for (let i = 0; i < 6; i++) wheel(input, 120, { ms: 40 });
    advance(200);
    check('a wheel\'s notches stay notch pulses, its first ones too',
          pulses(sent).length >= 6 && fingers(sent).length === 0, JSON.stringify(sent));
    check('on Linux one each from the first', downs(sent) === 6, JSON.stringify(sent));
}

// Chromium 158 on Linux, a high-resolution wheel of eighth steps: a notch
// after a pause is 30 px and six of 15, the next eight of 15; a touchpad's
// pixels are 12 to its axis unit, fractions of a pixel, a flick's first ones
// past a notch's size.
const BLINK_HIRES_FIRST = [30, 15, 15, 15, 15, 15, 15];
const BLINK_HIRES_NEXT = [15, 15, 15, 15, 15, 15, 15, 15];
for (const finger of [true, false]) {
    const session = finger ? 'finger scroll' : 'no finger scroll';
    const { input, sent } = makeInput(finger);
    for (const d of [...BLINK_HIRES_FIRST, ...Array.from({ length: 4 }, () => BLINK_HIRES_NEXT).flat()]) wheel(input, d, { ms: 12 });
    advance(300);
    check(`Blink on Linux, ${session}: a high-resolution wheel's notches of whole steps are a notch each`,
          downs(sent) === 5 && fingers(sent).length === 0, JSON.stringify(sent));
}
{
    const { input, sent } = makeInput(true);
    const flick = [96.5625, 131.25, 88.125, 41.0625, 12.1875];
    for (const d of flick) wheel(input, d);
    advance(300);
    check('Blink on Linux: a flick whose first fractional pixels pass a notch\'s size is a finger\'s from the first',
          fingers(sent).filter((m) => m !== 'sfe').length === flick.length && pulses(sent).length === 0,
          JSON.stringify(sent));
}
// At a fractional scale (167 %) Chromium's whole steps come with a rounding error,
// 15.000000357627878 for 15, and one the other way falls under the whole number.
for (const [side, error] of [['over', 2.3841858e-8], ['under', -2.3841858e-8]] as const) {
    for (const finger of [true, false]) {
        const session = finger ? 'finger scroll' : 'no finger scroll';
        const { input, sent } = makeInput(finger);
        for (const d of [...BLINK_HIRES_FIRST, ...Array.from({ length: 4 }, () => BLINK_HIRES_NEXT).flat()]) wheel(input, d * (1 + error), { ms: 12 });
        advance(300);
        check(`Blink on Linux at 167 %, ${session}: a high-resolution wheel's steps just ${side} whole are a notch each`,
              downs(sent) === 5 && fingers(sent).length === 0, JSON.stringify(sent));
    }
}
{
    const { input, sent } = makeInput(true);
    const stroke = [0.001, 5.250000125169757, 10.546875, 15.796875, 10.546875, 5.250000125169757];
    for (const d of stroke) wheel(input, d);
    advance(300);
    check('Blink on Linux at 167 %: a touchpad\'s pixels stay a finger\'s',
          fingers(sent).filter((m) => m !== 'sfe').length === stroke.length && pulses(sent).length === 0,
          JSON.stringify(sent));
}
setPlatform(...MAC_BLINK);
{
    const { input, sent } = makeInput(true);
    for (const d of [30, 15, 15, 15]) wheel(input, d, { ms: 12 });
    check('Blink on macOS: whole pixels in steps of 15 stay a touchpad\'s',
          fingers(sent).filter((m) => m !== 'sfe').length === 4 && pulses(sent).length === 0, JSON.stringify(sent));
}
setPlatform(...LINUX);

{
    const { input, sent } = makeInput(true);
    for (let i = 0; i < 4; i++) wheel(input, 0, { deltaX: 120, ms: 40 });
    advance(200);
    check('and so do a tilt wheel\'s sideways notches, which the detector never samples',
          pulses(sent).length >= 4 && fingers(sent).length === 0, JSON.stringify(sent));
}

{
    const { input, sent } = makeInput(true);
    const stroke = [3, 12, 40, 95, 130, 160, 120, 85, 40, 10];
    for (const d of stroke) wheel(input, d);
    advance(300);
    check('a stroke whose momentum passes a notch\'s size stays a finger\'s',
          fingers(sent).length === stroke.length + 1 && pulses(sent).length === 0, JSON.stringify(sent));
}

{
    const { input, sent } = makeInput(true);
    wheel(input, 3, { deltaMode: 1 });
    check('a line-mode wheel keeps its notches', pulses(sent).length >= 1 && fingers(sent).length === 0,
          JSON.stringify(sent));
}

{
    const { input, sent } = makeInput(false);
    for (const d of [30, 40, 50, 60]) wheel(input, d);
    check('a session that takes no finger scroll gets the touchpad as notch pulses',
          pulses(sent).length >= 1 && fingers(sent).length === 0, JSON.stringify(sent));
}

{
    const { input, sent } = makeInput(true);
    wheel(input, 8);
    input.setFingerScroll(false);
    check('turning finger scroll off mid-stroke ends the stroke', sent[sent.length - 1] === 'sfe',
          JSON.stringify(sent));
    const second = makeInput(true);
    wheel(second.input, 8);
    second.input.detach_context();
    check('and so does detaching the page', second.sent.includes('sfe'), JSON.stringify(second.sent));
}

// macOS, as measured from a wheel's HID reports through the system's own
// acceleration: a detent after a pause is 0.1 of a line, later ones whatever
// the spin's speed made them.
const MAC_SLOW = [4.000244140625, 4.000244140625, 4.000244140625];
const MAC_SPIN = [4.000244140625, 21.70654296875, 67.843017578125, 132.9052734375, 211.6064453125, 361.2994384765625];

const MAC_ENGINES: Array<[engine: string, platform: Platform]> = [['Blink', MAC_BLINK], ['WebKit', MAC_WEBKIT]];
for (const [engine, platform] of MAC_ENGINES) {
    for (const finger of [true, false]) {
        const session = finger ? 'a session taking finger scroll' : 'a session taking notches';
        setPlatform(...platform);
        {
            const { input, sent } = makeInput(finger);
            for (const d of MAC_SLOW) wheel(input, d, { ms: 400 });
            advance(300);
            check(`macOS ${engine}, ${session}: a wheel's slow detents are a notch each`,
                  downs(sent) === MAC_SLOW.length && fingers(sent).length === 0, JSON.stringify(sent));
        }
        {
            const { input, sent } = makeInput(finger);
            for (const d of MAC_SPIN) wheel(input, d);
            advance(300);
            check(`macOS ${engine}, ${session}: a spin's accelerated detents are still a notch each`,
                  downs(sent) === MAC_SPIN.length && fingers(sent).length === 0, JSON.stringify(sent));
        }
        {
            const { input, sent } = makeInput(finger);
            for (let i = 0; i < 3; i++) wheel(input, 0, { deltaX: 4.000244140625, ms: 300 });
            check(`macOS ${engine}, ${session}: a sideways detent is a sideways notch`,
                  sideways(sent) === 3 && fingers(sent).length === 0, JSON.stringify(sent));
        }
    }
    {
        // Under Shift the system turns the wheel sideways, in whole lines of 40 px.
        const { input, sent } = makeInput(true);
        const turned = [-40, -40, -120, -320];
        for (const d of turned) wheel(input, 0, { deltaX: d, shiftKey: true, ms: 30 });
        check(`macOS ${engine}: a wheel turned under Shift is a sideways notch a detent`,
              sideways(sent) === turned.length && fingers(sent).length === 0, JSON.stringify(sent));
    }
    {
        const { input, sent } = makeInput(true);
        for (const d of [7, 40, 80]) wheel(input, d, { shiftKey: true });
        check(`macOS ${engine}: a touchpad's stroke under Shift stays a finger's`,
              fingers(sent).length === 3 && pulses(sent).length === 0, JSON.stringify(sent));
    }
    {
        const { input, sent } = makeInput(true);
        const stroke = [1, 3, 7, 11, 25, 13, 5];
        for (const d of stroke) wheel(input, d);
        check(`macOS ${engine}: a touchpad's whole pixels stay a finger's`,
              fingers(sent).length === stroke.length && pulses(sent).length === 0, JSON.stringify(sent));
    }
}

setPlatform(...MAC_GECKO);
{
    // Gecko reports the wheel in lines, the count being the system's acceleration.
    const { input, sent } = makeInput(true);
    const spin = [1, 1, 2, 6, 10, 10];
    for (const d of spin) wheel(input, d, { deltaMode: 1 });
    check('macOS Gecko: a wheel\'s accelerated line counts are a notch each',
          downs(sent) === spin.length && fingers(sent).length === 0, JSON.stringify(sent));
}
{
    // At a page zoom of 110% Gecko divides a touchpad's pixels by it.
    const { input, sent } = makeInput(true);
    const stroke = [0.9, 2.7, 6.3, 9.9, 22.5];
    for (const d of stroke) wheel(input, d);
    check('macOS Gecko: a zoomed page\'s fractional touchpad pixels stay a finger\'s',
          fingers(sent).length === stroke.length && pulses(sent).length === 0, JSON.stringify(sent));
}

setPlatform(...LINUX);
{
    const { input, sent } = makeInput(true);
    for (const d of MAC_SLOW) wheel(input, d, { ms: 400 });
    check('off macOS a fractional pixel delta is still a touchpad\'s',
          fingers(sent).filter((m) => m !== 'sfe').length === MAC_SLOW.length && pulses(sent).length === 0,
          JSON.stringify(sent));
}

// WebKitGTK, as measured with XTEST wheel clicks into Playwright's WebKitGTK:
// a notch is the view's size to the 2/3 power in whole pixels (54 in a 400 px
// tall view, 71 in 600, 99 in 1000; sideways the width's, under Shift the
// height's), with a legacy wheelDelta of 120 against it. Its synthetic precise
// deltas are 40 px per 120, and its touchpads report 2.5 (GTK 4) or 40 (GTK 3).
const LINUX_WEBKIT: Platform = ['Linux x86_64',
    'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/26.0 Safari/605.1.15'];
/** Sizes the window's view. */
function view(width: number, height: number): void {
    window.innerWidth = width;
    window.innerHeight = height;
}
setPlatform(...LINUX_WEBKIT);
for (const finger of [true, false]) {
    const session = finger ? 'finger scroll' : 'no finger scroll';
    view(800, 600);
    {
        const { input, sent } = makeInput(finger);
        for (let i = 0; i < 3; i++) wheel(input, 71, { wheelDeltaY: -120, ms: 250 });
        check(`WebKitGTK, ${session}: a 600 px view's 71 px notches are a notch each`,
              downs(sent) === 3 && notches(sent, 16) === 0 && fingers(sent).length === 0, JSON.stringify(sent));
    }
    {
        const { input, sent } = makeInput(finger);
        for (let i = 0; i < 3; i++) wheel(input, 0, { deltaX: 86, wheelDeltaX: -120, wheelDeltaY: 0, ms: 250 });
        check(`WebKitGTK, ${session}: a sideways notch at the width's step is a sideways notch`,
              notches(sent, 128) === 3 && fingers(sent).length === 0, JSON.stringify(sent));
    }
    {
        const { input, sent } = makeInput(finger);
        for (let i = 0; i < 4; i++) wheel(input, 17.75, { wheelDeltaY: -30, ms: 40 });
        check(`WebKitGTK, ${session}: four quarter notches of a high-resolution wheel are one`,
              downs(sent) === 1 && fingers(sent).length === 0, JSON.stringify(sent));
    }
}
{
    const { input, sent } = makeInput(true);
    for (let i = 0; i < 7; i++) wheel(input, 8.875, { wheelDeltaY: -15, ms: 40 });
    wheel(input, 8.875, { wheelDeltaY: -15, ms: 1500 });
    check('WebKitGTK: a notch of eighth steps paused before its last still scrolls',
          downs(sent) === 1 && fingers(sent).length === 0, JSON.stringify(sent));
}
view(640, 400);
{
    const { input, sent } = makeInput(true);
    for (let i = 0; i < 2; i++) wheel(input, -54, { wheelDeltaY: 120, ms: 250 });
    for (let i = 0; i < 2; i++) wheel(input, 0, { deltaX: 54, wheelDeltaX: -120, wheelDeltaY: 0, shiftKey: true, ms: 250 });
    check('WebKitGTK: a 400 px view\'s notches up, and turned sideways under Shift, are notches',
          notches(sent, 16) === 2 && notches(sent, 128) === 2 && fingers(sent).length === 0, JSON.stringify(sent));
}
view(800, 600);
{
    const { input, sent } = makeInput(true);
    for (const g of [1.3, 2.1, 3.4, 2.2]) wheel(input, 2.5 * g, { wheelDeltaY: -120 * g });
    check('WebKitGTK: a GTK 4 touchpad\'s stroke stays a finger\'s',
          fingers(sent).filter((m) => m !== 'sfe').length === 4 && pulses(sent).length === 0, JSON.stringify(sent));
}
{
    const { input, sent } = makeInput(true);
    for (const t of [0.13, 0.2, 0.31]) wheel(input, 40 * t, { wheelDeltaY: -120 * t });
    for (const px of [40, 120]) wheel(input, px, { wheelDeltaY: -3 * px });
    check('WebKitGTK: a GTK 3 touchpad\'s and a synthetic precise stroke are no notches',
          fingers(sent).filter((m) => m !== 'sfe').length === 5 && pulses(sent).length === 0, JSON.stringify(sent));
}
setPlatform(...LINUX);
{
    const { input, sent } = makeInput(true);
    for (let i = 0; i < 3; i++) wheel(input, 71, { wheelDeltaY: -120, ms: 250 });
    check('the same deltas from Chromium go by the classifier, as before',
          fingers(sent).length > 0, JSON.stringify(sent));
}

// Gecko on GTK doubles a wheel's three lines (its system scroll override), so
// a notch is six, as an XTEST click into Firefox 161 reads, and a
// high-resolution wheel reports it in fractions: an eighth (0.75 lines) a
// step, as Blink's 15 px of 120, the notch's first two steps together (1.5).
const GECKO_HIRES_NOTCH = [1.5, 0.75, 0.75, 0.75, 0.75, 0.75, 0.75];
const GECKO_LINUX: Platform = ['Linux x86_64', 'Mozilla/5.0 (X11; Linux x86_64; rv:161.0) Gecko/20100101 Firefox/161.0'];
const GECKO_WINDOWS: Platform = ['Win32', 'Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:161.0) Gecko/20100101 Firefox/161.0'];
for (const [os, platform] of [['GTK', GECKO_LINUX], ['Windows', GECKO_WINDOWS]] as const) {
    setPlatform(...platform);
    for (const finger of [true, false]) {
        const session = finger ? 'finger scroll' : 'no finger scroll';
        {
            const { input, sent } = makeInput(finger);
            for (let i = 0; i < 4; i++) {
                GECKO_HIRES_NOTCH.forEach((d, j) => wheel(input, d, { deltaMode: 1, ms: i && !j ? 300 : 16 }));
            }
            check(`Gecko on ${os}, ${session}: a high-resolution wheel's notches of fractional lines are a notch each`,
                  downs(sent) === 4 && fingers(sent).length === 0, JSON.stringify(sent));
        }
        {
            const { input, sent } = makeInput(finger);
            for (const d of [1.5, 0.75, 6]) wheel(input, d, { deltaMode: 1, ms: 300 });
            check(`Gecko on ${os}, ${session}: a fraction of a line counts, and does not shrink the notch`,
                  downs(sent) === 1, JSON.stringify(sent));
        }
        {
            const { input, sent } = makeInput(finger);
            for (const d of [6, 0.75, 0.75, 0.75, 0.75, 0.75, 0.75, 0.75, 0.75, 6]) wheel(input, d, { deltaMode: 1, ms: 100 });
            check(`Gecko on ${os}, ${session}: fractions go against a whole-line notch already learned`,
                  downs(sent) === 3, JSON.stringify(sent));
        }
    }
}
setPlatform(...LINUX);

// One touchpad axis unit, as engines on a Linux host scroll it: 12 px in
// Blink, which the session reads its strokes at, 4 in Gecko (Firefox 161: 5.25
// and 1.75 px for one 0.4375 unit), 2.5 in WebKitGTK on GTK 4 and 4 on GTK 3,
// whose pixels per 120 of legacy delta are 2.5 and 40.
setPlatform(...GECKO_LINUX);
{
    const { input, sent } = makeInput(true);
    for (const d of [3.52, 1.75, 1.75]) wheel(input, d);
    check('Gecko on GTK: a touchpad\'s stroke goes out at Blink\'s pixels, three times its own',
          JSON.stringify(fingers(sent)) === JSON.stringify(['sf,0.00,10.56', 'sf,0.00,5.25', 'sf,0.00,5.25']),
          JSON.stringify(sent));
}
setPlatform(...MAC_GECKO);
{
    const { input, sent } = makeInput(true);
    wheel(input, 1.75);
    check('Gecko on macOS, with no axis to give back: its pixels go as they are',
          fingers(sent)[0] === 'sf,0.00,1.75', JSON.stringify(sent));
}
setPlatform(...LINUX_WEBKIT);
view(800, 600);
{
    const { input, sent } = makeInput(true);
    wheel(input, 2.5 * 0.4375, { wheelDeltaY: -120 * 0.4375 });
    check('WebKitGTK on GTK 4: a touchpad\'s stroke goes out at Blink\'s pixels, 4.8 times its own',
          fingers(sent)[0] === 'sf,0.00,5.25', JSON.stringify(sent));
}
{
    const { input, sent } = makeInput(true);
    wheel(input, 40 * 0.04375, { wheelDeltaY: -120 * 0.04375 });
    check('WebKitGTK on GTK 3: three times its own',
          fingers(sent)[0] === 'sf,0.00,5.25', JSON.stringify(sent));
}
setPlatform(...LINUX);

// A flick: the finger lifts while moving, and the toolkits in the session add
// its momentum from the speed they last saw only if the stroke ends inside
// GTK's 150 ms and Chromium's 200 ms. On Linux the page is handed none of the
// host's momentum; macOS and Windows hand it theirs, which ends slow.
const sfeAt = (input: Input, sent: string[], stroke: number[], platform: Platform): number | null => {
    setPlatform(...platform);
    for (const d of stroke) wheel(input, d);
    for (let ms = 1; ms <= 300; ms++) {
        advance(1);
        if (sent.includes('sfe')) return ms;
    }
    return null;
};
{
    const { input, sent } = makeInput(true);
    const at = sfeAt(input, sent, [20.25, 48.75, 72.375], LINUX);
    check('Blink on Linux: a flick, stopping at 4.5 px/ms, ends 50 ms after its last event', at === 50, String(at));
}
{
    const { input, sent } = makeInput(true);
    const at = sfeAt(input, sent, [72.375, 30.5, 9.25, 3.125], LINUX);
    check('Blink on Linux: a stroke that slows to a stop ends 200 ms after its last event', at === 200, String(at));
}
{
    const { input, sent } = makeInput(true);
    const at = sfeAt(input, sent, [6.75, 16.25, 24.125], GECKO_LINUX);
    check('Gecko on GTK: a flick read at Blink\'s pixels ends as soon', at === 50, String(at));
}
{
    const { input, sent } = makeInput(true);
    const at = sfeAt(input, sent, [20, 48, 72], MAC_BLINK);
    check('Blink on macOS, whose host hands the page its momentum: a fast stop still ends at 200 ms', at === 200, String(at));
}
setPlatform(...LINUX);

process.exit(failed ? 1 : 0);
