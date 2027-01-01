/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the client puts on the wire for touch gestures, on a virtual clock.
 * Trackpad mode turns a touchscreen into a laptop touchpad: a tap has to click
 * as the finger lifts, since holding the press back until the double-tap window
 * closes is latency every click pays, and only the release may wait on what the
 * next touch turns out to be -- a drag, or the second click of a double click.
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
    console.log(`${ok ? 'PASS' : 'FAIL'}  [touch-gestures] ${label}  ${String(detail)}`);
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

/** Runs every timer due within `ms`, in order, then leaves the clock there. */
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

/** Holds the main thread for `ms`: the timers that fell due meanwhile run late, as it frees. */
function stall(ms: number): void {
    now += ms;
    const due = timers.filter((t) => t.at <= now).sort((a, b) => a.at - b.at || a.id - b.id);
    timers = timers.filter((t) => t.at > now);
    for (const t of due) t.fn();
}

// --- a page with nothing but an overlay element -----------------------------
const element: StandIn<HTMLElement> = {
    style: { setProperty() {} },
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
Object.assign(globalThis, {
    document: {
        createElement: () => ({ style: {}, getContext: () => ({}), addEventListener() {}, removeEventListener() {}, remove() {} }) satisfies StandIn<HTMLCanvasElement>,
        body: { appendChild() {} },
        getElementById: () => null,
        pointerLockElement: null,
        activeElement: null,
        fullscreenElement: null,
        addEventListener() {},
        removeEventListener() {},
    } satisfies StandIn<Document>,
});

/** What an input sent, with when on the audit's clock. */
type Sent = Array<[at: number, message: string]>;

/** One finger of a touch event. */
interface Finger {
    identifier: number;
    clientX: number;
    clientY: number;
    screenX: number;
    screenY: number;
    /** `stylus` where iPadOS reports a Pencil. */
    touchType?: string;
}

/** The directions a scroll notch goes, as `Notches` names them. */
const NOTCH_NAMES = ['down', 'up', 'left', 'right'] as const;

/** Scroll notches per direction. */
interface Notches {
    down: number;
    up: number;
    left: number;
    right: number;
}

/** A fresh Input in trackpad mode (or direct touch), recording what it sends. */
function makeInput(trackpad = true): { input: Input; sent: Sent } {
    const sent: Sent = [];
    const input = new Input(standIn<HTMLElement>(element), (msg) => sent.push([now, msg]));
    input.sendMotion = (msg) => sent.push([now, msg]);
    input.inputAttached = true;
    input.setTrackpadMode(trackpad);
    sent.length = 0;
    return { input, sent };
}

const touch = (id: number, x: number, y: number): Finger => ({ identifier: id, clientX: x, clientY: y, screenX: x, screenY: y });

/**
 * Dispatches one touch event of `type` whose changed touches are `changed` and whose live touches
 * are `live`, stamped with the clock or with `stamp`, when the finger moved before its handler ran.
 */
function fire(input: Input, type: string, changed: Finger[], live: Finger[], stamp = now): void {
    const event = {
        type, changedTouches: changed, touches: live, target: element, timeStamp: stamp,
        preventDefault() {}, stopPropagation() {},
    };
    input._handleTouchEvent(standIn<TouchEvent>(event));
}

/** The left-button transitions on the wire, as [time, 'down'|'up'], from the mask each message carries. */
function leftTransitions(sent: Sent, bit = 1): Array<[at: number, edge: string]> {
    const out: Array<[at: number, edge: string]> = [];
    let held = false;
    for (const [t, msg] of sent) {
        const p = msg.split(',');
        if (p[0] !== 'm' && p[0] !== 'm2') continue;
        const down = (Number(p[3]) & bit) !== 0;
        if (down !== held) {
            out.push([t, down ? 'down' : 'up']);
            held = down;
        }
    }
    return out;
}

// --- a tap clicks as the finger lifts -------------------------------------
{
    const { input, sent } = makeInput();
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    advance(80);
    const lift = now;
    fire(input, 'touchend', [t], []);
    const atLift = leftTransitions(sent);
    check('a trackpad tap presses the button as the finger lifts',
          atLift.length === 1 && atLift[0][1] === 'down' && atLift[0][0] === lift,
          JSON.stringify(atLift));
    advance(1000);
    const all = leftTransitions(sent);
    check('and releases it within the tap window',
          all.length === 2 && all[1][1] === 'up' && all[1][0] - lift <= 250,
          JSON.stringify(all.map(([ts, s]) => [ts - lift, s])));
}

// --- a quick double tap is a double click ---------------------------------
{
    const { input, sent } = makeInput();
    const a = touch(1, 400, 300);
    fire(input, 'touchstart', [a], [a]);
    advance(70);
    fire(input, 'touchend', [a], []);
    advance(90);
    const b = touch(2, 402, 301);
    fire(input, 'touchstart', [b], [b]);
    advance(70);
    fire(input, 'touchend', [b], []);
    advance(1000);
    const all = leftTransitions(sent).map(([, s]) => s);
    check('a double tap sends two clicks', all.join(',') === 'down,up,down,up', all.join(','));
}

// --- a tap then a touch that moves drags ----------------------------------
{
    const { input, sent } = makeInput();
    const a = touch(1, 400, 300);
    fire(input, 'touchstart', [a], [a]);
    advance(70);
    fire(input, 'touchend', [a], []);
    advance(100);
    let b = touch(2, 400, 300);
    fire(input, 'touchstart', [b], [b]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        b = touch(2, 400 + 6 * i, 300);
        fire(input, 'touchmove', [b], [b]);
    }
    fire(input, 'touchend', [b], []);
    advance(1000);
    const all = leftTransitions(sent).map(([, s]) => s);
    const draggedMoves = sent.filter(([, m]) => m.startsWith('m2,') && Number(m.split(',')[1]) > 0 &&
                                               (Number(m.split(',')[3]) & 1)).length;
    check('a tap then a touch that moves is one press held through the drag',
          all.join(',') === 'down,up' && draggedMoves >= 5, `${all.join(',')} moves=${draggedMoves}`);
}

// --- a second finger never scrolls with the button held -------------------
{
    const { input, sent } = makeInput();
    const a = touch(1, 400, 300);
    fire(input, 'touchstart', [a], [a]);
    advance(70);
    fire(input, 'touchend', [a], []);
    advance(60);
    const b = touch(2, 400, 300);
    fire(input, 'touchstart', [b], [b]);
    advance(30);
    const c = touch(3, 500, 300);
    fire(input, 'touchstart', [c], [b, c]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        fire(input, 'touchmove', [touch(2, 400, 300 - 10 * i), touch(3, 500, 300 - 10 * i)],
             [touch(2, 400, 300 - 10 * i), touch(3, 500, 300 - 10 * i)]);
    }
    fire(input, 'touchend', [touch(2, 400, 200), touch(3, 500, 200)], []);
    advance(1000);
    const held = sent.filter(([, m]) => m.startsWith('m2,') && Number(m.split(',')[4]) > 0 &&
                                        (Number(m.split(',')[3]) & 1));
    const all = leftTransitions(sent).map(([, s]) => s);
    check('a two-finger scroll after a tap scrolls with the button up, and leaves it up',
          held.length === 0 && all[all.length - 1] === 'up', `${all.join(',')} held-scrolls=${held.length}`);
}

// --- two-finger scroll follows finger travel -------------------------------

/** Scroll notches on the wire per direction, from each rising edge of a scroll bit times its magnitude. */
function notches(sent: Sent): Notches {
    const bits: Notches = { down: 8, up: 16, left: 64, right: 128 };
    const out: Notches = { down: 0, up: 0, left: 0, right: 0 };
    let prev = 0;
    for (const [, msg] of sent) {
        const p = msg.split(',');
        if (p[0] !== 'm' && p[0] !== 'm2') continue;
        const mask = Number(p[3]);
        for (const name of NOTCH_NAMES) {
            const bit = bits[name];
            if ((mask & bit) && !(prev & bit)) out[name] += Number(p[4]);
        }
        prev = mask;
    }
    return out;
}

/** Two fingers 100 px apart travel (dx, dy) in `steps` equal touchmoves. */
function swipe(input: Input, dx: number, dy: number, steps: number, x0 = 400, y0 = 500): void {
    const a = touch(1, x0, y0);
    const b = touch(2, x0 + 100, y0);
    fire(input, 'touchstart', [a], [a]);
    advance(5);
    fire(input, 'touchstart', [b], [a, b]);
    for (let i = 1; i <= steps; i++) {
        advance(8);
        const pa = touch(1, x0 + dx * i / steps, y0 + dy * i / steps);
        const pb = touch(2, x0 + 100 + dx * i / steps, y0 + dy * i / steps);
        fire(input, 'touchmove', [pa, pb], [pa, pb]);
    }
    advance(8);
    const ea = touch(1, x0 + dx, y0 + dy);
    const eb = touch(2, x0 + 100 + dx, y0 + dy);
    fire(input, 'touchend', [ea, eb], []);
    advance(500);
}

for (const trackpad of [true, false]) {
    const mode = trackpad ? 'trackpad' : 'direct touch';
    const counts: Array<[label: string, notches: Notches]> = [];
    const strokes: Array<[steps: number, label: string]> = [[10, '10 x 20 px'], [40, '40 x 5 px'], [100, '100 x 2 px'], [200, '200 x 1 px']];
    for (const [steps, label] of strokes) {
        const { input, sent } = makeInput(trackpad);
        swipe(input, 0, -200, steps);
        counts.push([label, notches(sent)]);
    }
    const downs = counts.map(([, n]) => n.down);
    check(`${mode}: a 200 px two-finger scroll is as long in any number of events`,
          Math.max(...downs) - Math.min(...downs) <= 1 && Math.min(...downs) >= 3,
          counts.map(([l, n]) => `${l}: ${n.down}`).join('; '));
    check(`${mode}: fingers moving up scroll down, and only down`,
          counts.every(([, n]) => n.up === 0 && n.left === 0 && n.right === 0),
          JSON.stringify(counts[0][1]));
    {
        const { input, sent } = makeInput(trackpad);
        swipe(input, 0, -60, 120);
        const n = notches(sent);
        check(`${mode}: a slow scroll, half a pixel per event, still scrolls`, n.down === 1, JSON.stringify(n));
    }
    {
        const { input, sent } = makeInput(trackpad);
        swipe(input, -200, 0, 40);
        const n = notches(sent);
        check(`${mode}: fingers moving left scroll right, as the content follows them`,
              n.right >= 3 && n.left === 0 && n.up === 0 && n.down === 0, JSON.stringify(n));
    }
    {
        const { input, sent } = makeInput(trackpad);
        swipe(input, 45, -300, 60);
        const n = notches(sent);
        check(`${mode}: the drift of a vertical scroll does not scroll sideways`,
              n.down >= 5 && n.left === 0 && n.right === 0, JSON.stringify(n));
    }
}

// --- the finger left over from a multi-finger gesture ----------------------

/** Net relative motion on the wire, in server pixels. */
function travel(sent: Sent): [x: number, y: number] {
    let x = 0;
    let y = 0;
    for (const [, msg] of sent) {
        const p = msg.split(',');
        if (p[0] === 'm2') { x += Number(p[1]); y += Number(p[2]); }
    }
    return [x, y];
}

/** Two fingers scroll 100 px up, then one lifts and the other stays down. */
function scrollThenLiftOne(input: Input): void {
    const a = touch(1, 400, 500);
    const b = touch(2, 500, 500);
    fire(input, 'touchstart', [a], [a]);
    advance(5);
    fire(input, 'touchstart', [b], [a, b]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        fire(input, 'touchmove', [touch(1, 400, 500 - 10 * i), touch(2, 500, 500 - 10 * i)],
             [touch(1, 400, 500 - 10 * i), touch(2, 500, 500 - 10 * i)]);
    }
    advance(16);
    fire(input, 'touchend', [touch(2, 500, 400)], [touch(1, 400, 400)]);
}
{
    const { input, sent } = makeInput();
    scrollThenLiftOne(input);
    advance(30);
    fire(input, 'touchmove', [touch(1, 404, 401)], [touch(1, 404, 401)]);
    const rolled = travel(sent);
    advance(300);
    const before = travel(sent);
    // Slowly, under the trackpad's acceleration, so the pointer travels as far as the finger
    for (let i = 1; i <= 10; i++) {
        advance(100);
        fire(input, 'touchmove', [touch(1, 404 + 10 * i, 401)], [touch(1, 404 + 10 * i, 401)]);
    }
    const moved = travel(sent);
    check('the finger left after a two-finger scroll moves the pointer again',
          moved[0] - before[0] === 100 && moved[1] === before[1], `${moved[0] - before[0]},${moved[1] - before[1]}`);
    check('but not while the other one is still leaving', rolled[0] === 0 && rolled[1] === 0, `${String(rolled)}`);
    fire(input, 'touchend', [touch(1, 504, 401)], []);
    advance(500);
    const clicks = leftTransitions(sent);
    check('and lifting it after moving it clicks nothing', clicks.length === 0, JSON.stringify(clicks));
}
{
    // A two-finger tap whose fingers lift one after the other: one right click,
    // and the last finger up is no left click.
    const { input, sent } = makeInput();
    const a = touch(1, 400, 500);
    const b = touch(2, 500, 500);
    fire(input, 'touchstart', [a], [a]);
    advance(5);
    fire(input, 'touchstart', [b], [a, b]);
    advance(60);
    fire(input, 'touchend', [b], [a]);
    advance(40);
    fire(input, 'touchend', [a], []);
    advance(500);
    check('a two-finger tap lifted one finger at a time is one right click',
          leftTransitions(sent, 4).map(([, x]) => x).join(',') === 'down,up' && leftTransitions(sent).length === 0,
          `right=${JSON.stringify(leftTransitions(sent, 4))} left=${JSON.stringify(leftTransitions(sent))}`);
}
{
    const { input, sent } = makeInput();
    const a = touch(1, 400, 500);
    const b = touch(2, 460, 500);
    const c = touch(3, 520, 500);
    fire(input, 'touchstart', [a], [a]);
    advance(5);
    fire(input, 'touchstart', [b], [a, b]);
    advance(5);
    fire(input, 'touchstart', [c], [a, b, c]);
    advance(60);
    fire(input, 'touchend', [a, b, c], []);
    advance(500);
    const middle = leftTransitions(sent, 2).map(([, x]) => x).join(',');
    check('a three-finger tap is a middle click, and nothing else',
          middle === 'down,up' && leftTransitions(sent).length === 0 && leftTransitions(sent, 4).length === 0,
          `middle=${middle} left=${leftTransitions(sent).length} right=${leftTransitions(sent, 4).length}`);
}

// --- trackpad motion goes out as the digitizer reports it -------------------
{
    // pointerrawupdate carries each sample as it arrives; the frame-aligned
    // touchmove that reports the same travel afterwards adds nothing.
    const { input, sent } = makeInput();
    let t = touch(1, 300, 300);
    fire(input, 'touchstart', [t], [t]);
    const immediate = [];
    for (let frame = 1; frame <= 5; frame++) {
        for (let i = 1; i <= 4; i++) {
            advance(4);
            const x = 300 + (frame - 1) * 20 + 5 * i;
            const before = sent.length;
            input._handleRawPointerUpdate(standIn<PointerEvent>({ type: 'pointerrawupdate', pointerType: 'touch', isPrimary: true,
                                            clientX: x, clientY: 300, target: element }));
            immediate.push(sent.length > before);
        }
        t = touch(1, 300 + frame * 20, 300);
        fire(input, 'touchmove', [t], [t]);
    }
    fire(input, 'touchend', [t], []);
    advance(500);
    const [x] = travel(sent);
    check('trackpad motion from raw pointer updates goes out as each arrives',
          immediate.every(Boolean), `${immediate.filter(Boolean).length}/${immediate.length}`);
    check('and the touchmoves reporting the same travel add none', x === 100, `${x} of 100`);
}

// --- a pinch is Ctrl+wheel ---------------------------------------------------

const CONTROL_L = 0xffe3;

/**
 * Zoom notches on the wire and whether every one went out under a Control
 * that went down just before it and up right after.
 */
function zooms(sent: Sent): { in: number; out: number; wrapped: boolean; bare: number } {
    let control = false;
    let wrapped = true;
    let prev = 0;
    const out = { in: 0, out: 0, wrapped: true, bare: 0 };
    for (const [, msg] of sent) {
        const p = msg.split(',');
        if (p[0] === 'kd' && Number(p[1]) === CONTROL_L) control = true;
        if (p[0] === 'ku' && Number(p[1]) === CONTROL_L) control = false;
        if (p[0] !== 'm' && p[0] !== 'm2') continue;
        const mask = Number(p[3]);
        const rise = (bit: number): boolean => (mask & bit) !== 0 && !(prev & bit);
        if (rise(16) || rise(8)) {
            if (!control) { wrapped = false; out.bare += Number(p[4]); }
            if (rise(16)) out.in += Number(p[4]); else out.out += Number(p[4]);
        }
        prev = mask;
    }
    out.wrapped = wrapped && !control;
    return out;
}

/** Two fingers, midpoint fixed, from `from` to `to` px apart in `steps` touchmoves. */
function pinch(input: Input, from: number, to: number, steps: number): void {
    const cx = 600;
    const cy = 400;
    const at = (d: number): Finger[] => [touch(1, cx - d / 2, cy), touch(2, cx + d / 2, cy)];
    const [a0, b0] = at(from);
    fire(input, 'touchstart', [a0], [a0]);
    advance(5);
    fire(input, 'touchstart', [b0], [a0, b0]);
    for (let i = 1; i <= steps; i++) {
        advance(16);
        const pts = at(from + (to - from) * i / steps);
        fire(input, 'touchmove', pts, pts);
    }
    advance(16);
    const end = at(to);
    fire(input, 'touchend', end, []);
    advance(300);
}

for (const trackpad of [true, false]) {
    const mode = trackpad ? 'trackpad' : 'direct touch';
    {
        const { input, sent } = makeInput(trackpad);
        pinch(input, 100, 200, 30);
        const z = zooms(sent);
        check(`${mode}: spreading two fingers to twice apart zooms in by about five Ctrl+wheel notches`,
              z.in >= 4 && z.in <= 5 && z.out === 0 && z.wrapped, JSON.stringify(z));
    }
    {
        const { input, sent } = makeInput(trackpad);
        pinch(input, 300, 150, 30);
        const z = zooms(sent);
        check(`${mode}: pinching them to half apart zooms out as far`,
              z.out >= 4 && z.out <= 5 && z.in === 0 && z.wrapped, JSON.stringify(z));
    }
    {
        const { input, sent } = makeInput(trackpad);
        swipe(input, 0, -200, 40);
        const keys = sent.filter(([, m]) => m.startsWith('kd,') || m.startsWith('ku,')).length;
        check(`${mode}: a two-finger scroll is no pinch`, keys === 0, `${keys} key messages`);
    }
}

/** Where a direct-touch drag from (200, 200) to (250, 200) was held and where its button was first released, once `join` lands more fingers. */
function dragJoined(join: (input: Input, a: Finger) => void): { heldAt: string; releasedAt: string } {
    const { input, sent } = makeInput(false);
    const a0 = touch(1, 200, 200);
    fire(input, 'touchstart', [a0], [a0]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        const a = touch(1, 200 + 5 * i, 200);
        fire(input, 'touchmove', [a], [a]);
    }
    advance(16);
    join(input, touch(1, 250, 200));
    advance(1000);
    let held = false, heldAt = '', releasedAt = '';
    for (const [, msg] of sent) {
        const p = msg.split(',');
        if (p[0] !== 'm' && p[0] !== 'm2') continue;
        const down = (Number(p[3]) & 1) === 1;
        const at = p[0] === 'm' ? `${p[1]},${p[2]}` : heldAt;
        if (held && !down) { releasedAt = at; break; }
        if (down) heldAt = at;
        held = down;
    }
    return { heldAt, releasedAt };
}

{
    // A second finger joins the drag, and the two then scroll: the pointer goes
    // between them, and the drag must not be carried there.
    const r = dragJoined((input, a) => {
        const b = touch(2, 450, 400);
        fire(input, 'touchstart', [b], [a, b]);
        for (let i = 1; i <= 10; i++) {
            advance(16);
            const a2 = touch(1, 250, 200 - 10 * i), b2 = touch(2, 450, 400 - 10 * i);
            fire(input, 'touchmove', [a2, b2], [a2, b2]);
        }
        advance(16);
        fire(input, 'touchend', [touch(1, 250, 100), touch(2, 450, 300)], []);
    });
    check('direct touch: a drag a second finger joins is released where the dragging finger is, not between the fingers',
          r.releasedAt !== '' && r.releasedAt === r.heldAt, `held at ${r.heldAt}, released at ${r.releasedAt || 'nowhere'}`);
}
{
    // A second finger lands on a drag and both lift without moving: no wheel
    // click ever comes, and the button must not stay down.
    const r = dragJoined((input, a) => {
        const b = touch(2, 450, 400);
        fire(input, 'touchstart', [b], [a, b]);
        advance(40);
        fire(input, 'touchend', [a, b], []);
    });
    check('direct touch: a drag a second finger joins is released though the fingers lift without moving',
          r.releasedAt !== '' && r.releasedAt === r.heldAt, `held at ${r.heldAt}, released at ${r.releasedAt || 'nowhere'}`);
}
{
    // A mouse holds the left button when two fingers land and scroll: no finger
    // holds it, and no wheel click may go out with it held.
    const { input, sent } = makeInput(false);
    input.buttonMask = 1;
    const a0 = touch(1, 400, 500), b0 = touch(2, 500, 500);
    fire(input, 'touchstart', [a0, b0], [a0, b0]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        const a = touch(1, 400, 500 - 10 * i), b = touch(2, 500, 500 - 10 * i);
        fire(input, 'touchmove', [a, b], [a, b]);
    }
    advance(16);
    fire(input, 'touchend', [touch(1, 400, 400), touch(2, 500, 400)], []);
    advance(1000);
    const wheels = sent.filter(([, m]) => { const p = m.split(','); return (p[0] === 'm' || p[0] === 'm2') && (Number(p[3]) & 0xd8) !== 0; });
    const held = wheels.filter(([, m]) => (Number(m.split(',')[3]) & 1) !== 0);
    check('direct touch: a scroll begun while a mouse holds the left button sends no wheel click with it held',
          wheels.length > 0 && held.length === 0, `${wheels.length} wheel clicks, ${held.length} with the left button`);
}
{
    // A finger brushes the glass mid-drag and lifts: the drag goes on, released
    // once, where its own finger lifts at last.
    const { input, sent } = makeInput(false);
    const a0 = touch(1, 200, 200);
    fire(input, 'touchstart', [a0], [a0]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        const a = touch(1, 200 + 5 * i, 200);
        fire(input, 'touchmove', [a], [a]);
    }
    advance(16);
    const b = touch(2, 450, 400);
    fire(input, 'touchstart', [b], [touch(1, 250, 200), b]);
    advance(30);
    fire(input, 'touchend', [b], [touch(1, 250, 200)]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        const a = touch(1, 250 + 5 * i, 200);
        fire(input, 'touchmove', [a], [a]);
    }
    advance(16);
    fire(input, 'touchend', [touch(1, 300, 200)], []);
    advance(1000);
    const releases: string[] = [];
    let held = false;
    for (const [, msg] of sent) {
        const p = msg.split(',');
        if (p[0] !== 'm' && p[0] !== 'm2') continue;
        const down = (Number(p[3]) & 1) === 1;
        if (held && !down) releases.push(p[0] === 'm' ? `${p[1]},${p[2]}` : 'relative');
        held = down;
    }
    const end = desktopAt(300, 200);
    check('direct touch: a finger brushing the glass mid-drag leaves the drag going, released where its finger lifts',
          releases.length === 1 && releases[0] === end, `released at ${releases.join(' ') || 'nowhere'}, lift at ${end}`);
}
{
    // Two more fingers land in one event: the drag ends, and not under them.
    const r = dragJoined((input, a) => {
        const b = touch(2, 450, 400), c = touch(3, 500, 450);
        fire(input, 'touchstart', [b, c], [a, b, c]);
        advance(40);
        fire(input, 'touchend', [a, b, c], []);
    });
    check('direct touch: a drag two fingers join at once is released where the dragging finger is',
          r.releasedAt !== '' && r.releasedAt === r.heldAt, `held at ${r.heldAt}, released at ${r.releasedAt || 'nowhere'}`);
}

/** A wheel event as the page receives it. */
const wheel = (deltaY: number, ctrlKey: boolean, deltaMode = 0): WheelEvent => standIn<WheelEvent>({
    type: 'wheel', deltaY, deltaX: 0, deltaMode, ctrlKey, target: element, preventDefault() {},
});
{
    // Chromium's touchpad pinch: Ctrl+wheel steps of -100 ln(scale).
    const { input, sent } = makeInput(false);
    for (let i = 0; i < 20; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    }
    advance(300);
    const z = zooms(sent);
    check('a touchpad pinch to twice the scale zooms in by about five Ctrl+wheel notches',
          z.in >= 4 && z.in <= 5 && z.out === 0 && z.wrapped, JSON.stringify(z));
}
{
    // A wheel turned under a Control the page never saw go down.
    const { input, sent } = makeInput(false);
    advance(2000);
    input._mouseWheelWrapper(wheel(100, true));
    advance(300);
    const z = zooms(sent);
    check('a wheel notch under an unseen Control is one Ctrl+wheel notch',
          z.out === 1 && z.in === 0 && z.wrapped, JSON.stringify(z));
}
{
    // Control held through the page: the wheel is the user's own Ctrl+wheel.
    const { input, sent } = makeInput(false);
    input._keyDownList.ControlLeft = CONTROL_L;
    advance(2000);
    input._mouseWheelWrapper(wheel(100, true));
    advance(300);
    const keys = sent.filter(([, m]) => m.startsWith('kd,') || m.startsWith('ku,')).length;
    const n = notches(sent);
    check('a wheel under a Control the page holds adds no Control of its own',
          keys === 0 && n.down >= 1, `keys=${keys} ${JSON.stringify(n)}`);
}

// --- a pinch holds Control for the whole gesture ------------------------------
// Mutter tells a Wayland client which modifiers are down from a snapshot taken
// when it gets around to each key, not from the key itself, so a Control
// released a millisecond after the wheel it was pressed for is often gone from
// the snapshot already: the client saw the key go down, yet scrolled the wheel
// without it. One press before the first notch and one release after the last
// leave the snapshot nothing to miss.

/** The Control presses and releases a run sent, and where the last notch fell among them. */
function controlRun(sent: Sent): { down: number; up: number; lastUpAfterLastNotch: boolean } {
    let down = 0, up = 0, lastNotch = -1, lastUp = -1, prev = 0;
    sent.forEach(([, msg], i) => {
        const p = msg.split(',');
        if (p[0] === 'kd' && Number(p[1]) === CONTROL_L) down++;
        if (p[0] === 'ku' && Number(p[1]) === CONTROL_L) { up++; lastUp = i; }
        if (p[0] !== 'm' && p[0] !== 'm2') return;
        const mask = Number(p[3]);
        if ((mask & 24) && !(prev & 24)) lastNotch = i;
        prev = mask;
    });
    return { down, up, lastUpAfterLastNotch: lastUp > lastNotch };
}

for (const trackpad of [true, false]) {
    const mode = trackpad ? 'trackpad' : 'direct touch';
    const { input, sent } = makeInput(trackpad);
    pinch(input, 100, 300, 30);
    const c = controlRun(sent);
    check(`${mode}: a pinch presses Control once and releases it once, after its last notch`,
          c.down === 1 && c.up === 1 && c.lastUpAfterLastNotch && zooms(sent).in >= 5, JSON.stringify(c));
}
{
    const { input, sent } = makeInput(false);
    for (let i = 0; i < 20; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    }
    advance(1000);
    const c = controlRun(sent);
    check('a touchpad pinch presses Control once and releases it once its steps stop',
          c.down === 1 && c.up === 1 && c.lastUpAfterLastNotch, JSON.stringify(c));
}
{
    // A touchpad pinch has no end the page can see, so its Control is still held
    // when a tap comes straight after it: the tap must not be a Ctrl+click.
    const { input, sent } = makeInput(false);
    for (let i = 0; i < 20; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    }
    advance(16);
    const a = touch(1, 300, 300);
    fire(input, 'touchstart', [a], [a]);
    advance(40);
    fire(input, 'touchend', [a], []);
    advance(1000);
    let control = false, clickUnderControl = false, prev = 0;
    for (const [, msg] of sent) {
        const p = msg.split(',');
        if (p[0] === 'kd' && Number(p[1]) === CONTROL_L) control = true;
        if (p[0] === 'ku' && Number(p[1]) === CONTROL_L) control = false;
        if (p[0] !== 'm' && p[0] !== 'm2') continue;
        const mask = Number(p[3]);
        if ((mask & 1) && !(prev & 1) && control) clickUnderControl = true;
        prev = mask;
    }
    const edges = leftTransitions(sent).map(([, e]) => e).join(',');
    check('a tap right after a touchpad pinch is a plain click, not Ctrl+click',
          edges === 'down,up' && !clickUnderControl && controlRun(sent).up === 1,
          `left ${edges || 'none'}, ${JSON.stringify(controlRun(sent))}`);
}

{
    // The user presses Control while a touchpad pinch still holds its own: the
    // pinch's release must not take the user's Control away from the desktop.
    const { input, sent } = makeInput(false);
    for (let i = 0; i < 20; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    }
    advance(16);
    input._handleKeyDown(standIn<KeyboardEvent>({
        type: 'keydown', code: 'ControlLeft', key: 'Control', keyCode: 17, ctrlKey: true, isTrusted: true,
        getModifierState: () => false, preventDefault() {}, stopPropagation() {},
    }));
    advance(1000);
    const c = sent.filter(([, m]) => m === `kd,${CONTROL_L}` || m === `ku,${CONTROL_L}`).map(([, m]) => m.slice(0, 2));
    check('a Control the user presses during a touchpad pinch stays down after the pinch lets go of its own',
          c.at(-1) === 'kd', c.join(' '));
}

{
    // A soft keyboard's key straight after a touchpad pinch: synthetic input
    // skips the desync release, and the key must still go out without Control.
    const { input, sent } = makeInput(false);
    input.setSynth(true);
    for (let i = 0; i < 20; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    }
    advance(50);
    const from = sent.length;
    const key = (type: string): KeyboardEvent => standIn<KeyboardEvent>({
        type, code: 'KeyC', key: 'c', keyCode: 67, ctrlKey: false, isTrusted: false,
        getModifierState: () => false, preventDefault() {}, stopPropagation() {},
    });
    input._handleKeyDown(key('keydown'));
    input._handleKeyUp(key('keyup'));
    let control = false, underControl = false;
    sent.forEach(([, msg], i) => {
        if (msg === `ku,${CONTROL_L}`) control = false;
        if (msg === `kd,${CONTROL_L}`) control = true;
        if (i >= from && msg.startsWith('kd,') && msg !== `kd,${CONTROL_L}` && control) underControl = true;
    });
    const after = sent.slice(from).map(([, m]) => m);
    check('a soft key straight after a touchpad pinch goes out without Control',
          after.includes('kd,99') && after.includes('ku,99') && !underControl, after.join(' '));
}

{
    // One finger of a touchscreen pinch lifts and the other goes on: what one
    // finger does is no pinch, so the pinch's Control goes as the first lifts.
    const { input, sent } = makeInput(false);
    const at = (d: number): Finger[] => [touch(1, 600 - d / 2, 400), touch(2, 600 + d / 2, 400)];
    const [a0, b0] = at(100);
    fire(input, 'touchstart', [a0], [a0]);
    advance(5);
    fire(input, 'touchstart', [b0], [a0, b0]);
    for (let i = 1; i <= 30; i++) {
        advance(16);
        const pts = at(100 + 100 * i / 30);
        fire(input, 'touchmove', pts, pts);
    }
    advance(16);
    const [a, b] = at(200);
    fire(input, 'touchend', [b], [a]);
    const atLift = sent.length;
    const held = 'ZoomControl' in input._keyDownList;
    advance(50);
    check('direct touch: a pinch lets go of its Control as the first of its two fingers lifts',
          controlRun(sent).down === 1 && controlRun(sent).up === 1 && !held,
          `${JSON.stringify(controlRun(sent))}, held after the lift ${held}, ${sent.slice(atLift - 2).map(([, m]) => m).join(' ')}`);
}

{
    // Text an input method or a soft keyboard commits straight after a
    // touchpad pinch comes with no keydown: it must still go out without Control.
    const { input, sent } = makeInput(false);
    for (let i = 0; i < 20; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    }
    advance(50);
    const from = sent.length;
    input._handleTextInput(standIn<InputEvent>({ data: 'c' }));
    let control = sent.slice(0, from).filter(([, m]) => m === `kd,${CONTROL_L}`).length
        > sent.slice(0, from).filter(([, m]) => m === `ku,${CONTROL_L}`).length;
    let underControl = false;
    const after = sent.slice(from).map(([, m]) => m);
    for (const msg of after) {
        if (msg === `ku,${CONTROL_L}`) control = false;
        if (msg === `kd,${CONTROL_L}`) control = true;
        if (msg === 'kd,99' && control) underControl = true;
    }
    check('text committed straight after a touchpad pinch goes out without Control',
          after.includes('kd,99') && !underControl, after.join(' '));
}

{
    // Two held keys share a keysym (a main-row and a keypad 1 with NumLock on):
    // the server holds a set, so only the last of the two lets it go.
    const { input, sent } = makeInput(false);
    input._sendKeyEvent(0x31, 'Digit1', true);
    input._sendKeyEvent(0x31, 'Numpad1', true);
    input._sendKeyEvent(0x31, 'Numpad1', false);
    const afterFirst = sent.filter(([, m]) => m === 'ku,49').length;
    input._sendKeyEvent(0x31, 'Digit1', false);
    const afterBoth = sent.filter(([, m]) => m === 'ku,49').length;
    check('a keysym two held keys share is released once, as the last of them lifts',
          afterFirst === 0 && afterBoth === 1, `releases after the first ${afterFirst}, after both ${afterBoth}`);
}

{
    // The user taps Control while a touchpad pinch holds its own, and the pinch
    // goes on: the user's release must not take the pinch's Control away. The
    // server holds a set of keysyms, so it is modeled as one here.
    const { input, sent } = makeInput(false);
    const ctrl = (type: string): KeyboardEvent => standIn<KeyboardEvent>({
        type, code: 'ControlLeft', key: 'Control', keyCode: 17, ctrlKey: type === 'keydown', isTrusted: true,
        getModifierState: () => false, preventDefault() {}, stopPropagation() {},
    });
    const step = (): void => {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    };
    for (let i = 0; i < 20; i++) step();
    input._handleKeyDown(ctrl('keydown'));
    advance(16);
    input._handleKeyUp(ctrl('keyup'));
    const from = sent.length;
    for (let i = 0; i < 20; i++) step();
    advance(1000);
    let held = false, prev = 0, under = 0, bare = 0;
    sent.forEach(([, msg], i) => {
        const p = msg.split(',');
        if (p[0] === 'kd' && Number(p[1]) === CONTROL_L) held = true;
        if (p[0] === 'ku' && Number(p[1]) === CONTROL_L) held = false;
        if (p[0] !== 'm' && p[0] !== 'm2') return;
        const mask = Number(p[3]);
        if (i >= from && (mask & 24) && !(prev & 24)) { if (held) under++; else bare++; }
        prev = mask;
    });
    check('a Control the user taps during a touchpad pinch leaves the rest of the pinch zooming',
          under > 0 && bare === 0 && !held,
          `${under} under Control, ${bare} without, Control ${held ? 'still held' : 'released'}`);
}

{
    // A plain scroll straight after a touchpad pinch, while the pinch still
    // holds its Control: the scroll must reach the desktop without it.
    const { input, sent } = makeInput(false);
    for (let i = 0; i < 20; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(-100 * Math.log(1.035), true));
    }
    advance(50);
    const from = sent.length;
    for (let i = 0; i < 3; i++) {
        advance(16);
        input._mouseWheelWrapper(wheel(100, false, 1));
    }
    advance(1000);
    let control = false, prev = 0, underControl = 0, plain = 0;
    sent.forEach(([, msg], i) => {
        const p = msg.split(',');
        if (p[0] === 'kd' && Number(p[1]) === CONTROL_L) control = true;
        if (p[0] === 'ku' && Number(p[1]) === CONTROL_L) control = false;
        if (p[0] !== 'm' && p[0] !== 'm2') return;
        const mask = Number(p[3]);
        if (i >= from && (mask & 24) && !(prev & 24)) { if (control) underControl++; else plain++; }
        prev = mask;
    });
    check('a scroll right after a touchpad pinch is a plain scroll, not a zoom',
          underControl === 0 && plain >= 3, `${plain} plain, ${underControl} under Control`);
}

// --- trackpad acceleration --------------------------------------------------
// A finger's travel goes out as it is while it moves slowly, for aiming, and
// grows with its speed, which is taken from the reports' own timestamps: the
// same swipe goes as far whether the digitizer reports it in 10 events or 50.

/** One finger's swipe of `px` along x in `n` reports `dt` ms apart, stamped; the x travel sent. */
function accelSwipe(px: number, n: number, dt: number, speed?: number): number {
    const { input, sent } = makeInput();
    if (speed !== undefined) {
        if (typeof input.setTrackpadSpeed !== 'function') return NaN;
        input.setTrackpadSpeed(speed);
    }
    advance(1000);
    const stamped = (type: string, t: Finger): TouchEvent => standIn<TouchEvent>({ type, changedTouches: [t], touches: type === 'touchend' ? [] : [t],
        target: element, timeStamp: now, preventDefault() {}, stopPropagation() {} });
    let t = touch(1, 100, 300);
    input._handleTouchEvent(stamped('touchstart', t));
    for (let i = 1; i <= n; i++) {
        advance(dt);
        t = touch(1, 100 + (px * i) / n, 300);
        input._handleTouchEvent(stamped('touchmove', t));
    }
    input._handleTouchEvent(stamped('touchend', t));
    advance(500);
    return travel(sent)[0];
}
{
    const slow = accelSwipe(100, 50, 20);
    check('a slow finger (0.1 px/ms) moves the pointer as far as it travels', slow === 100, `${slow} of 100`);
    const speeds = [0.1, 0.2, 0.4, 0.8, 1.6, 3.2];
    const far = speeds.map((v) => accelSwipe(100, 20, 100 / 20 / v));
    check('faster fingers move it further, up to three times', far.every((d, i) => i === 0 || d >= far[i - 1])
          && far[0] === 100 && far[far.length - 1] >= 290 && far[far.length - 1] <= 300,
          speeds.map((v, i) => `${v} px/ms: ${far[i]}`).join(', '));
    const ten = accelSwipe(200, 10, 20);
    const fifty = accelSwipe(200, 50, 4);
    check('the same swipe goes as far in 10 reports as in 50', Math.abs(ten - fifty) <= 1, `${ten} and ${fifty}`);
    const creep = accelSwipe(90, 300, 3);
    check('the fraction of a pixel each slow report leaves is carried', creep === 90, `${creep} of 90`);
    const doubled = accelSwipe(100, 50, 20, 2);
    check('the trackpad speed setting scales the travel', doubled === 200, `${doubled} of 200`);
}

// --- a stylus is handled once ------------------------------------------------
// iPadOS delivers an Apple Pencil both as pen pointer events and as touch
// events whose `touchType` is `stylus`. The pen pointer path presses at
// contact, so the touch path has to leave the stylus alone in direct mode;
// in trackpad mode the pen pointer path sends nothing and the stylus is a
// finger on the trackpad.

/** A pen pointer event of `type` at (x, y), the tip down for a press and a move. */
const pen = (type: string, x: number, y: number): PointerEvent => standIn<PointerEvent>({
    type, pointerType: 'pen', isPrimary: true, button: type === 'pointerup' ? 0 : (type === 'pointerdown' ? 0 : -1),
    buttons: type === 'pointerup' ? 0 : 1, clientX: x, clientY: y, screenX: x, screenY: y,
    ctrlKey: false, shiftKey: false, target: element, timeStamp: now, preventDefault() {},
});
const stylus = (id: number, x: number, y: number): Finger => ({ ...touch(id, x, y), touchType: 'stylus' });

/** One Pencil tap at (x, y) as iPadOS reports it: the pen pointer events around the touch events. */
function pencilTap(input: Input, x: number, y: number): void {
    const t = stylus(1, x, y);
    input._handlePointerDown(pen('pointerdown', x, y));
    fire(input, 'touchstart', [t], [t]);
    advance(80);
    input._handlePointerUp(pen('pointerup', x, y));
    fire(input, 'touchend', [t], []);
    advance(1000);
}
{
    const { input, sent } = makeInput(false);
    pencilTap(input, 400, 300);
    const all = leftTransitions(sent).map(([, s]) => s).join(',');
    check('direct touch: a stylus tap is one click', all === 'down,up', all);
}
{
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    advance(80);
    fire(input, 'touchend', [t], []);
    advance(1000);
    const all = leftTransitions(sent).map(([, s]) => s).join(',');
    check('direct touch: a finger tap still clicks', all === 'down,up', all);
}
{
    // The lift's handler runs late, the page's main thread busy: the tap is as long as the
    // finger stayed down
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    const lifted = now + 80;
    advance(600);
    fire(input, 'touchend', [t], [], lifted);
    advance(1000);
    const all = leftTransitions(sent).map(([, s]) => s).join(',');
    check('direct touch: a tap whose lift is handled late still clicks', all === 'down,up', all);
}
{
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    advance(500);
    fire(input, 'touchend', [t], []);
    advance(1000);
    const all = leftTransitions(sent).map(([, s]) => s).join(',');
    check('direct touch: a finger rested half a second and lifted clicks', all === 'down,up', all);
}
{
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    advance(900);
    fire(input, 'touchend', [t], []);
    advance(1000);
    const left = leftTransitions(sent).map(([, s]) => s).join(',');
    const right = leftTransitions(sent, 4).map(([, s]) => s).join(',');
    check('direct touch: one rested past the long press is a right click, and no left one',
        right === 'down,up' && left === '', `right ${right}, left ${left}`);
}
{
    // The main thread is busy past the long press, and its timer runs before the handler of a
    // lift that came long before it
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    const lifted = now + 100;
    stall(900);
    fire(input, 'touchend', [t], [], lifted);
    advance(1000);
    const left = leftTransitions(sent).map(([, s]) => s).join(',');
    const right = leftTransitions(sent, 4).map(([, s]) => s).join(',');
    check('direct touch: a tap lifted while the page is busy past the long press clicks, and no right one',
        left === 'down,up' && right === '', `left ${left}, right ${right}`);
}
{
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    const lifted = now + 900;
    stall(2000);
    fire(input, 'touchend', [t], [], lifted);
    advance(1000);
    const left = leftTransitions(sent).map(([, s]) => s).join(',');
    const right = leftTransitions(sent, 4).map(([, s]) => s).join(',');
    check('direct touch: a long press lifted while the page is busy is a right click, and no left one',
        right === 'down,up' && left === '', `right ${right}, left ${left}`);
}
/** The left and the right clicks a direct touch sent, as 'down,up' each, and when the right one went down. */
function clicks(sent: Sent): { left: string; right: string; rightAt: number | undefined } {
    const right = leftTransitions(sent, 4);
    return {
        left: leftTransitions(sent).map(([, s]) => s).join(','),
        right: right.map(([, s]) => s).join(','),
        rightAt: right[0]?.[0],
    };
}
for (const busy of [760, 790, 800, 2500]) {
    // A quick tap, the main thread busy from the touch until just past the long press or long
    // after it: its timer runs before the lift's handler, a little late or very late
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    const lifted = now + 90;
    stall(busy);
    fire(input, 'touchend', [t], [], lifted);
    advance(1000);
    const { left, right } = clicks(sent);
    check(`direct touch: a tap lifted at 90 ms, the page busy to ${busy} ms, clicks, and no right one`,
        left === 'down,up' && right === '', `left ${left}, right ${right}`);
}
{
    // The thread frees just short of the long press and is busy again through it: the wait for
    // a lift still on its way runs late too
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    const lifted = now + 90;
    stall(720);
    stall(130);
    fire(input, 'touchend', [t], [], lifted);
    advance(1000);
    const { left, right } = clicks(sent);
    check('direct touch: a tap whose lift waits out two busy spells clicks, and no right one',
        left === 'down,up' && right === '', `left ${left}, right ${right}`);
}
{
    // The touch's own handler ran a second after the finger came down, and the lift's soon
    // after it, before the long press's timer: the finger rested past the long press
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t], now - 1000);
    advance(100);
    fire(input, 'touchend', [t], []);
    advance(1000);
    const { left, right } = clicks(sent);
    check('direct touch: a press whose touch is handled late, lifted past the long press, right-clicks once, and no left one',
        right === 'down,up' && left === '', `right ${right}, left ${left}`);
}
{
    // The finger stays down through a busy spell past the long press, and lifts once the page is
    // free again
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    const touched = now;
    fire(input, 'touchstart', [t], [t]);
    stall(800);
    advance(400);
    fire(input, 'touchend', [t], []);
    advance(1000);
    const { left, right, rightAt } = clicks(sent);
    check('direct touch: a press held through a busy spell right-clicks once as the page frees, and no left one',
        right === 'down,up' && left === '' && rightAt !== undefined && rightAt - touched <= 900,
        `right ${right} at ${rightAt === undefined ? '-' : rightAt - touched} ms, left ${left}`);
}
{
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    const touched = now;
    fire(input, 'touchstart', [t], [t]);
    advance(1000);
    fire(input, 'touchend', [t], []);
    advance(1000);
    const { left, right, rightAt } = clicks(sent);
    check('direct touch: a long press on a free page right-clicks once at the long press, and no left one',
        right === 'down,up' && left === '' && rightAt === touched + 750,
        `right ${right} at ${rightAt === undefined ? '-' : rightAt - touched} ms, left ${left}`);
}
{
    // A pinch anchored on a still finger, the moving one lifting first: the finger left behind
    // lifts where it touched, short of a long press
    const { input, sent } = makeInput(false);
    const a = touch(1, 400, 300);
    fire(input, 'touchstart', [a], [a]);
    advance(5);
    fire(input, 'touchstart', [touch(2, 500, 300)], [a, touch(2, 500, 300)]);
    for (let i = 1; i <= 10; i++) {
        advance(16);
        const b = touch(2, 500 + 20 * i, 300);
        fire(input, 'touchmove', [b], [a, b]);
    }
    advance(60);
    fire(input, 'touchend', [touch(2, 700, 300)], [a]);
    advance(200);
    fire(input, 'touchend', [a], []);
    advance(1000);
    const all = leftTransitions(sent).map(([, s]) => s).join(',');
    check('direct touch: the still finger of a pinch, lifted after the other, clicks nothing', all === '', all);
}
{
    const { input, sent } = makeInput(true);
    pencilTap(input, 400, 300);
    const all = leftTransitions(sent).map(([, s]) => s).join(',');
    check('trackpad: a stylus tap is one click', all === 'down,up', all);
}

// --- one-finger scroll in direct touch --------------------------------------

/** A direct-touch Input with one-finger scrolling on, recording what it sends. */
function scrollInput(): { input: Input; sent: Sent } {
    const made = makeInput(false);
    made.input.setTouchScrollMode(true);
    made.sent.length = 0;
    return made;
}

/** One finger from (x0, y0) through each of `path`'s points, 16 ms apart, then lifted. */
function drag(input: Input, x0: number, y0: number, path: Array<[number, number]>): void {
    fire(input, 'touchstart', [touch(1, x0, y0)], [touch(1, x0, y0)]);
    let last: [number, number] = [x0, y0];
    for (const point of path) {
        advance(16);
        last = point;
        fire(input, 'touchmove', [touch(1, ...point)], [touch(1, ...point)]);
    }
    advance(16);
    fire(input, 'touchend', [touch(1, ...last)], []);
    advance(1000);
}

/** `steps` equal steps from (x0, y0) by (dx, dy). */
const line = (x0: number, y0: number, dx: number, dy: number, steps: number): Array<[number, number]> =>
    Array.from({ length: steps }, (_, i): [number, number] => [x0 + dx * (i + 1) / steps, y0 + dy * (i + 1) / steps]);

/** The absolute pointer positions on the wire, as `x,y`. */
const placements = (sent: Sent): string[] => sent.filter(([, m]) => m.startsWith('m,')).map(([, m]) => m.split(',').slice(1, 3).join(','));

{
    const { input, sent } = scrollInput();
    drag(input, 400, 500, line(400, 500, 0, -250, 25));
    const n = notches(sent);
    check('one-finger scroll: a 250 px drag up is five notches down, and only down',
          n.down === 5 && n.up === 0 && n.left === 0 && n.right === 0, JSON.stringify(n));
    check('one-finger scroll: and presses no button', leftTransitions(sent).length === 0 && leftTransitions(sent, 4).length === 0,
          JSON.stringify(leftTransitions(sent)));
    const placed = placements(sent);
    const firstScroll = sent.findIndex(([, m]) => m.startsWith('m2,') && Number(m.split(',')[4]) > 0);
    const firstPlace = sent.findIndex(([, m]) => m.startsWith('m,'));
    check('one-finger scroll: the pointer goes once to where the finger landed, before the first notch',
          placed.join(' ') === '400,500' && firstPlace >= 0 && firstPlace < firstScroll, `${placed.join(' ')} at ${firstPlace}, first notch at ${firstScroll}`);
}
{
    const { input, sent } = scrollInput();
    drag(input, 600, 400, line(600, 400, -250, 20, 50));
    const n = notches(sent);
    check('one-finger scroll: a 250 px drag left is five notches right, its drift no vertical scroll',
          n.right === 5 && n.left === 0 && n.up === 0 && n.down === 0, JSON.stringify(n));
}
{
    const { input, sent } = scrollInput();
    drag(input, 400, 300, line(400, 300, 0, 120, 12).concat(line(400, 420, 0, -120, 60)));
    const n = notches(sent);
    const clicks = leftTransitions(sent).length + leftTransitions(sent, 4).length;
    check('one-finger scroll: a scroll back to where it started, past a long press, clicks nothing',
          clicks === 0 && n.up === 2 && n.down === 2, `${clicks} clicks, ${JSON.stringify(n)}`);
}
{
    const { input, sent } = scrollInput();
    fire(input, 'touchstart', [touch(1, 400, 300)], [touch(1, 400, 300)]);
    advance(80);
    fire(input, 'touchend', [touch(1, 402, 301)], []);
    advance(500);
    const tap = leftTransitions(sent).map(([, s]) => s).join(',');
    check('one-finger scroll: a tap still clicks', tap === 'down,up', tap);
    sent.length = 0;
    fire(input, 'touchstart', [touch(1, 400, 300)], [touch(1, 400, 300)]);
    advance(900);
    fire(input, 'touchend', [touch(1, 403, 302)], []);
    advance(500);
    const right = leftTransitions(sent, 4).map(([, s]) => s).join(',');
    check('one-finger scroll: a long press still right-clicks', right === 'down,up' && leftTransitions(sent).length === 0, right);
}
{
    const { input, sent } = scrollInput();
    swipe(input, 0, -200, 40);
    const n = notches(sent);
    check('one-finger scroll: two fingers still scroll', n.down === 4 && n.up === 0, JSON.stringify(n));
    sent.length = 0;
    const [cx, cy] = [640, 400];
    fire(input, 'touchstart', [touch(1, cx - 50, cy)], [touch(1, cx - 50, cy)]);
    advance(5);
    fire(input, 'touchstart', [touch(2, cx + 50, cy)], [touch(1, cx - 50, cy), touch(2, cx + 50, cy)]);
    for (let i = 1; i <= 20; i++) {
        advance(16);
        const d = 100 + 5 * i;
        const pts = [touch(1, cx - d / 2, cy), touch(2, cx + d / 2, cy)];
        fire(input, 'touchmove', pts, pts);
    }
    advance(16);
    fire(input, 'touchend', [touch(1, cx - 100, cy), touch(2, cx + 100, cy)], []);
    advance(500);
    const zoom = notches(sent);
    const control = sent.some(([, m]) => m.startsWith('kd,'));
    check('one-finger scroll: and two fingers still pinch, as Ctrl+wheel', zoom.up === 5 && zoom.down === 0 && control, `${JSON.stringify(zoom)} control ${control}`);
}
{
    // One finger scrolls, a second lands and the two pinch; nothing holds a button.
    const { input, sent } = scrollInput();
    fire(input, 'touchstart', [touch(1, 600, 400)], [touch(1, 600, 400)]);
    for (let i = 1; i <= 5; i++) {
        advance(16);
        fire(input, 'touchmove', [touch(1, 600, 400 + 20 * i)], [touch(1, 600, 400 + 20 * i)]);
    }
    const scrolled = notches(sent).up;
    advance(16);
    fire(input, 'touchstart', [touch(2, 700, 500)], [touch(1, 600, 500), touch(2, 700, 500)]);
    for (let i = 1; i <= 20; i++) {
        advance(16);
        const pts = [touch(1, 600 - 5 * i, 500), touch(2, 700 + 5 * i, 500)];
        fire(input, 'touchmove', pts, pts);
    }
    advance(16);
    fire(input, 'touchend', [touch(1, 500, 500), touch(2, 800, 500)], []);
    advance(500);
    const zoom = sent.filter(([, m]) => m.startsWith('kd,')).length;
    check('one-finger scroll: a second finger landing mid-scroll takes over as a pinch',
          scrolled === 2 && zoom > 0 && leftTransitions(sent).length === 0, `scrolled ${scrolled}, ${zoom} Control presses, left ${JSON.stringify(leftTransitions(sent))}`);
}
{
    // The finger a two-finger scroll leaves scrolls on from where it is: the 100 px it
    // travelled with the other finger is not sent again.
    const { input, sent } = scrollInput();
    scrollThenLiftOne(input);
    const before = notches(sent).down;
    for (let i = 1; i <= 11; i++) {
        advance(16);
        fire(input, 'touchmove', [touch(1, 400, 400 - 10 * i)], [touch(1, 400, 400 - 10 * i)]);
    }
    advance(16);
    fire(input, 'touchend', [touch(1, 400, 290)], []);
    advance(500);
    const after = notches(sent).down;
    check('one-finger scroll: the finger a two-finger scroll left scrolls on from where it is',
          before === 2 && after === 4 && leftTransitions(sent).length === 0, `${before} then ${after} notches down`);
}
{
    const { input, sent } = makeInput(false);
    drag(input, 400, 500, line(400, 500, 0, -250, 25));
    const n = notches(sent);
    const left = leftTransitions(sent).map(([, s]) => s).join(',');
    check('one-finger scroll off: a drag holds the left button and scrolls nothing',
          left === 'down,up' && n.down + n.up + n.left + n.right === 0, `${left} ${JSON.stringify(n)}`);
    const held = sent.filter(([, m]) => m.startsWith('m,') && m.split(',')[3] === '1').map(([, m]) => m.split(',').slice(1, 3).join(','));
    check('one-finger scroll off: the drag takes hold where the finger landed, and goes on where the finger is',
          held[0] === '400,500' && held[1] === '400,490' && held.at(-1) === '400,250', held.slice(0, 3).join(' '));
}
{
    const { input, sent } = makeInput(true);
    input.setTouchScrollMode(true);
    sent.length = 0;
    drag(input, 400, 500, line(400, 500, 0, -250, 25));
    const n = notches(sent);
    const moved = travel(sent);
    check('one-finger scroll: trackpad mode keeps moving the pointer',
          n.down + n.up + n.left + n.right === 0 && moved[1] < 0, `${JSON.stringify(n)} moved ${String(moved)}`);
}

// --- a two-finger gesture acts where the fingers are ---------------------------

/** Where a direct-touch tap at client (x, y) puts the desktop's pointer, as `x,y`. */
function desktopAt(x: number, y: number): string {
    const { input, sent } = makeInput(false);
    fire(input, 'touchstart', [touch(1, x, y)], [touch(1, x, y)]);
    advance(40);
    fire(input, 'touchend', [touch(1, x, y)], []);
    advance(300);
    return sent.find(([, m]) => m.startsWith('m,'))?.[1].split(',').slice(1, 3).join(',') ?? 'none';
}

/** Where the last absolute pointer message before the first wheel click put the pointer, as `x,y`. */
function pointerAtFirstClick(sent: Sent): string {
    let at = 'nowhere';
    let prev = 0;
    for (const [, msg] of sent) {
        const p = msg.split(',');
        if (p[0] === 'm') at = `${p[1]},${p[2]}`;
        if (p[0] !== 'm' && p[0] !== 'm2') continue;
        const mask = Number(p[3]);
        if ((mask & 24) !== 0 && (prev & 24) === 0) return at;
        prev = mask;
    }
    return 'no click';
}

{
    // Where the desktop takes a tap at the gestures' midpoint (600, 400), the pinch's center.
    const center = desktopAt(600, 400);
    const away = (input: Input): void => {
        fire(input, 'touchstart', [touch(9, 100, 100)], [touch(9, 100, 100)]);
        advance(40);
        fire(input, 'touchend', [touch(9, 100, 100)], []);
        advance(1000);
    };
    {
        const { input, sent } = makeInput(false);
        away(input);
        sent.length = 0;
        pinch(input, 100, 200, 30);
        const at = pointerAtFirstClick(sent);
        check('direct touch: a pinch zooms with the pointer between the fingers, not where the last tap left it',
              at === center, `${at}, center ${center}`);
    }
    {
        // The fingers go up 5 px a step from (550, 400) and (650, 400); the scroll
        // starts once they have moved TWO_FINGER_SLOP_PX, between 395 and 385.
        const { input, sent } = makeInput(false);
        away(input);
        sent.length = 0;
        swipe(input, 0, -200, 40, 550, 400);
        const [x, y] = pointerAtFirstClick(sent).split(',').map(Number);
        const [, top] = desktopAt(600, 385).split(',').map(Number);
        const [, bottom] = desktopAt(600, 395).split(',').map(Number);
        check('direct touch: a two-finger scroll scrolls with the pointer between the fingers',
              x === Number(center.split(',')[0]) && y >= top && y <= bottom, `${x},${y}, center x ${center}, y ${top}..${bottom}`);
    }
    for (const gesture of ['pinch', 'scroll']) {
        // A touchpad's gesture acts at its pointer: nothing places it first.
        const { input, sent } = makeInput(true);
        if (gesture === 'pinch') pinch(input, 100, 200, 30); else swipe(input, 0, -200, 40, 550, 400);
        check(`trackpad: a two-finger ${gesture} acts where the pointer is, without moving it`,
              pointerAtFirstClick(sent) === 'nowhere', pointerAtFirstClick(sent));
    }
}

// --- through the listeners attach registers ----------------------------------
// Chromium on a laptop whose touchpad is the primary pointer exposes no `ontouchstart` on `window`, yet
// delivers the touchscreen's touches: what the page does with them is what the listeners it attached do.

/** The listeners an Input attached to its overlay, by type, and the overlay, which their touches land on. */
type Listeners = Map<string, (e: unknown) => void> & { target?: StandIn<HTMLElement> };

/** A page whose overlay records the listeners an Input attaches and the style it sets. */
function attachedInput(): { input: Input; sent: Sent; on: Listeners; style: Map<string, string> } {
    const on: Listeners = new Map();
    const style = new Map<string, string>();
    const page: StandIn<HTMLElement> = {
        ...element,
        style: { setProperty(name: string, value: string) { style.set(name, value); }, getPropertyValue: () => '', getPropertyPriority: () => '' },
        nodeType: 1,
        contains: (node) => node === page,
        addEventListener(type: string, fn: (e: unknown) => void) { on.set(type, fn); },
    };
    on.target = page;
    const sent: Sent = [];
    const input = new Input(standIn<HTMLElement>(page), (msg) => sent.push([now, msg]));
    input.sendMotion = (msg) => sent.push([now, msg]);
    input.attach_context();
    sent.length = 0;
    return { input, sent, on, style };
}

/** Dispatches a touch event to the listener attached for its type; true where it was canceled. */
function dispatch(on: Listeners, type: string, changed: Finger[], live: Finger[]): boolean {
    let canceled = false;
    on.get(type)?.({
        type, changedTouches: changed, touches: live, target: on.target, timeStamp: now, cancelable: true,
        preventDefault() { canceled = true; }, stopPropagation() {},
    });
    return canceled;
}

check('the window of these pages has no ontouchstart', !('ontouchstart' in globalThis.window));
{
    const { sent, on } = attachedInput();
    const t = touch(1, 400, 300);
    const canceled = dispatch(on, 'touchstart', [t], [t]);
    advance(900);
    dispatch(on, 'touchend', [t], []);
    advance(1000);
    const right = leftTransitions(sent, 4).map(([, s]) => s).join(',');
    check('a long press on the touchscreen is a right click, and its touch is the page\'s, not the browser\'s',
          right === 'down,up' && canceled, `right ${right || 'none'}, touchstart canceled ${canceled}`);
}
{
    const { sent, on } = attachedInput();
    const at = (d: number): Finger[] => [touch(1, 600 - d / 2, 400), touch(2, 600 + d / 2, 400)];
    const [a0, b0] = at(100);
    dispatch(on, 'touchstart', [a0], [a0]);
    advance(5);
    dispatch(on, 'touchstart', [b0], [a0, b0]);
    let canceled = 0;
    for (let i = 1; i <= 30; i++) {
        advance(16);
        const pts = at(100 + 100 * i / 30);
        if (dispatch(on, 'touchmove', pts, pts)) canceled++;
    }
    advance(16);
    dispatch(on, 'touchend', at(200), []);
    advance(300);
    const z = zooms(sent);
    check('a pinch on the touchscreen zooms the desktop by Ctrl+wheel, and not the browser\'s page',
          z.in >= 4 && z.wrapped && canceled === 30, `${JSON.stringify(z)}, ${canceled} of 30 moves canceled`);
}
{
    const { style } = attachedInput();
    check('the stream tells the browser it takes every touch gesture itself',
          style.get('touch-action') === 'none', `touch-action ${style.get('touch-action') ?? 'unset'}`);
}

/** An overlay whose inline style keeps a value and a priority per property, as a browser's does, starting from `own`. */
function styledOverlay(own: Record<string, [value: string, priority: string]> = {}): { page: StandIn<HTMLElement>; inline: (name: string) => string } {
    const props = new Map<string, [string, string]>(Object.entries(own));
    const page: StandIn<HTMLElement> = {
        ...element,
        style: {
            setProperty(name: string, value: string | null, priority = '') { props.set(name, [value ?? '', priority]); },
            getPropertyValue: (name: string) => props.get(name)?.[0] ?? '',
            getPropertyPriority: (name: string) => props.get(name)?.[1] ?? '',
            removeProperty(name: string) { const v = props.get(name)?.[0] ?? ''; props.delete(name); return v; },
        },
        addEventListener() {},
        removeEventListener() {},
        toggleAttribute: () => false,
    };
    page.contains = (node) => node === page;
    const inline = (name: string): string => { const p = props.get(name); return p ? `${p[0]}${p[1] ? ' !' + p[1] : ''}` : 'unset'; };
    return { page, inline };
}
{
    const { page, inline } = styledOverlay({ 'touch-action': ['pan-y', 'important'] });
    const input = new Input(standIn<HTMLElement>(page), () => {});
    input.attach_context();
    const attached = inline('touch-action');
    input.detach_context();
    check('an overlay with a touch policy of its own takes none while attached and gets its own back',
          attached === 'none' && inline('touch-action') === 'pan-y !important', `attached ${attached}, after ${inline('touch-action')}`);
}
{
    const { page, inline } = styledOverlay({ 'touch-action': ['pan-y', ''] });
    new Input(standIn<HTMLElement>(page), () => {}).detach_context();
    check('a detach with no attach leaves the overlay its own touch policy', inline('touch-action') === 'pan-y', inline('touch-action'));
}
{
    const { page, inline } = styledOverlay();
    const input = new Input(standIn<HTMLElement>(page), () => {});
    input.setSharedMode(true);
    input.attach();
    const attached = inline('touch-action');
    input.detach();
    check('a shared page tells the browser it takes every touch gesture itself, and lets go on detach',
          attached === 'none' && inline('touch-action') === 'unset', `attached ${attached}, after ${inline('touch-action')}`);
}

// --- a gesture that ever had two fingers never presses the left button -------
// Chromium on ChromeOS and Android ends a multi-finger touch with one touchend per finger, even
// when the fingers lift in the same millisecond; the finger still down after the first is the
// gesture's, not a new one-finger touch, however far it has moved from where it landed.

/** Two fingers that spread from 200 to 400 px apart, then lift one at a time, `gap` ms apart. */
function pinchLiftedApart(input: Input, gap: number, drift = 0): void {
    const at = (d: number): Finger[] => [touch(1, 600 - d / 2, 400), touch(2, 600 + d / 2, 400)];
    fire(input, 'touchstart', [at(200)[0]], [at(200)[0]]);
    advance(20);
    fire(input, 'touchstart', [at(200)[1]], at(200));
    for (let i = 1; i <= 20; i++) {
        advance(12);
        fire(input, 'touchmove', at(200 + 10 * i), at(200 + 10 * i));
    }
    const [a, b] = at(400);
    advance(12);
    fire(input, 'touchend', [b], [a]);
    advance(gap);
    const left = touch(1, a.clientX - drift, a.clientY);
    if (drift) fire(input, 'touchmove', [left], [left]);
    fire(input, 'touchend', [left], []);
    advance(1000);
}
for (const [gap, drift] of [[0, 0], [30, 0], [30, 40]]) {
    const { input, sent } = makeInput(false);
    pinchLiftedApart(input, gap, drift);
    const z = zooms(sent);
    const c = clicks(sent);
    check(`direct touch: a pinch whose fingers lift ${gap} ms apart${drift ? `, the last moving ${drift} px` : ''} zooms and clicks nothing`,
          z.in >= 4 && c.left === '' && c.right === '', `${JSON.stringify(z)} left ${c.left} right ${c.right}`);
}
{
    // Pinch, then rest the finger left behind past a long press
    const { input, sent } = makeInput(false);
    const at = (d: number): Finger[] => [touch(1, 600 - d / 2, 400), touch(2, 600 + d / 2, 400)];
    fire(input, 'touchstart', [at(200)[0]], [at(200)[0]]);
    advance(20);
    fire(input, 'touchstart', [at(200)[1]], at(200));
    for (let i = 1; i <= 10; i++) {
        advance(12);
        fire(input, 'touchmove', at(200 - 10 * i), at(200 - 10 * i));
    }
    const [a, b] = at(100);
    advance(12);
    fire(input, 'touchend', [b], [a]);
    advance(1500);
    fire(input, 'touchend', [a], []);
    advance(500);
    const c = clicks(sent);
    check('direct touch: the finger a pinch leaves, rested past a long press, is no right click',
          c.left === '' && c.right === '', `left ${c.left} right ${c.right}`);
}
{
    // A finger that rested 300 ms, then a second lands and the two pinch, the first lifting first
    const { input, sent } = makeInput(false);
    const a0 = touch(1, 500, 400);
    fire(input, 'touchstart', [a0], [a0]);
    advance(300);
    const at = (d: number): Finger[] => [touch(1, 500, 400), touch(2, 500 + d, 400)];
    fire(input, 'touchstart', [at(150)[1]], at(150));
    for (let i = 1; i <= 15; i++) {
        advance(12);
        fire(input, 'touchmove', at(150 + 10 * i), at(150 + 10 * i));
    }
    advance(12);
    fire(input, 'touchend', [touch(1, 500, 400)], [touch(2, 800, 400)]);
    advance(10);
    fire(input, 'touchend', [touch(2, 800, 400)], []);
    advance(1000);
    const c = clicks(sent);
    check('direct touch: a pinch begun on a finger that rested first clicks nothing',
          zooms(sent).in > 0 && c.left === '' && c.right === '', `left ${c.left} right ${c.right}`);
}
for (const fingers of [2, 3]) {
    // A tap with two or three fingers, lifted one at a time
    const { input, sent } = makeInput(false);
    const down: Finger[] = [];
    for (let i = 0; i < fingers; i++) {
        down.push(touch(i + 1, 400 + 60 * i, 500));
        fire(input, 'touchstart', [down[i]], [...down]);
        advance(5);
    }
    advance(60);
    while (down.length) {
        const f = down.pop()!;
        fire(input, 'touchend', [f], [...down]);
        advance(15);
    }
    advance(1000);
    check(`direct touch: a ${fingers}-finger tap lifted one finger at a time is no left click`,
          clicks(sent).left === '', `left ${clicks(sent).left} right ${clicks(sent).right}`);
}
{
    // Touch-scroll mode: a two-finger tap lifted one finger at a time
    const { input, sent } = scrollInput();
    const a = touch(1, 400, 500);
    const b = touch(2, 460, 500);
    fire(input, 'touchstart', [a], [a]);
    advance(5);
    fire(input, 'touchstart', [b], [a, b]);
    advance(60);
    fire(input, 'touchend', [b], [a]);
    advance(15);
    fire(input, 'touchend', [a], []);
    advance(1000);
    check('one-finger scroll: the finger a two-finger tap leaves taps nothing as it lifts',
          clicks(sent).left === '' && clicks(sent).right === '', `left ${clicks(sent).left}`);
}

// --- a canceled touch clicks nothing, and ends only its own finger -----------
// The browser cancels a touch it takes for itself (an edge swipe, a palm, a scroll that began
// before the page could refuse it); the finger did not lift where the page last saw it.
{
    const { input, sent } = makeInput(false);
    const t = touch(1, 400, 300);
    fire(input, 'touchstart', [t], [t]);
    advance(80);
    fire(input, 'touchcancel', [t], []);
    advance(1000);
    check('direct touch: a touch canceled before it moved is no click', clicks(sent).left === '' && clicks(sent).right === '',
          `left ${clicks(sent).left} right ${clicks(sent).right}`);
}
{
    const { input, sent } = makeInput(false);
    drag(input, 400, 300, []);
    sent.length = 0;
    fire(input, 'touchstart', [touch(1, 400, 300)], [touch(1, 400, 300)]);
    const path = line(400, 300, 100, 0, 10);
    for (const [x, y] of path) {
        advance(16);
        fire(input, 'touchmove', [touch(1, x, y)], [touch(1, x, y)]);
    }
    advance(16);
    fire(input, 'touchcancel', [touch(1, 3, 300)], []);
    advance(1000);
    const moves = sent.filter(([, m]) => m.startsWith('m,')).map(([, m]) => m.split(','));
    const up = moves.findIndex((p, i) => i > 0 && (Number(moves[i - 1][3]) & 1) && !(Number(p[3]) & 1));
    const where = up > 0 ? `${moves[up - 1].slice(1, 3).join(',')} then ${moves[up].slice(1, 3).join(',')}` : 'no release';
    check('direct touch: a drag whose touch is canceled lets go where the finger last was',
          clicks(sent).left === 'down,up' && up > 0 && moves[up][1] === moves[up - 1][1] && moves[up][2] === moves[up - 1][2],
          `left ${clicks(sent).left}, ${where}`);
}
{
    // A palm the system rejects arrives as a start and a cancel beside a tap
    const { input, sent } = makeInput(false);
    const a = touch(1, 400, 300);
    const palm = touch(2, 700, 600);
    fire(input, 'touchstart', [a], [a]);
    advance(20);
    fire(input, 'touchstart', [palm], [a, palm]);
    advance(40);
    fire(input, 'touchcancel', [palm], [a]);
    advance(40);
    fire(input, 'touchend', [a], []);
    advance(1000);
    check('direct touch: a tap beside a palm the system canceled still clicks', clicks(sent).left === 'down,up',
          `left ${clicks(sent).left} right ${clicks(sent).right}`);
}
{
    // And a long press beside one is still a right click, timed from its own landing
    const { input, sent } = makeInput(false);
    const a = touch(1, 400, 300);
    const palm = touch(2, 700, 600);
    const landed = now;
    fire(input, 'touchstart', [a], [a]);
    advance(20);
    fire(input, 'touchstart', [palm], [a, palm]);
    advance(40);
    fire(input, 'touchcancel', [palm], [a]);
    advance(1200);
    const c = clicks(sent);
    fire(input, 'touchend', [a], []);
    advance(500);
    check('direct touch: a long press beside a palm the system canceled is a right click at 750 ms',
          c.right === 'down,up' && c.left === '' && c.rightAt === landed + 750, `right ${c.right} at ${c.rightAt === undefined ? '-' : c.rightAt - landed} ms, left ${c.left}`);
}

{
    // A drag that comes back near where it began, joined by a second finger, then its own finger canceled
    const { input, sent } = makeInput(false);
    const path: Array<[number, number]> = [...line(400, 300, 100, 0, 10), ...line(500, 300, -97, 0, 10)];
    fire(input, 'touchstart', [touch(1, 400, 300)], [touch(1, 400, 300)]);
    for (const [x, y] of path) { advance(16); fire(input, 'touchmove', [touch(1, x, y)], [touch(1, x, y)]); }
    advance(16);
    const f1 = touch(1, 403, 300);
    const f2 = touch(2, 700, 600);
    fire(input, 'touchstart', [f2], [f1, f2]);
    advance(40);
    fire(input, 'touchcancel', [f1], [f2]);
    advance(40);
    fire(input, 'touchend', [f2], []);
    advance(1000);
    check('direct touch: a joined drag whose own finger is canceled near where it began lets the button go',
          clicks(sent).left === 'down,up' && input.buttonMask === 0,
          `left ${clicks(sent).left} right ${clicks(sent).right} mask ${input.buttonMask}`);
}
{
    // The same drag, both fingers canceled in one event with the dragging one listed first
    const { input, sent } = makeInput(false);
    const path: Array<[number, number]> = [...line(400, 300, 100, 0, 10), ...line(500, 300, -97, 0, 10)];
    fire(input, 'touchstart', [touch(1, 400, 300)], [touch(1, 400, 300)]);
    for (const [x, y] of path) { advance(16); fire(input, 'touchmove', [touch(1, x, y)], [touch(1, x, y)]); }
    advance(16);
    const f1 = touch(1, 403, 300);
    const f2 = touch(2, 700, 600);
    fire(input, 'touchstart', [f2], [f1, f2]);
    advance(40);
    fire(input, 'touchcancel', [f1, f2], []);
    advance(1000);
    check('direct touch: a joined drag whose two fingers are canceled together lets the button go',
          clicks(sent).left === 'down,up' && input.buttonMask === 0,
          `left ${clicks(sent).left} right ${clicks(sent).right} mask ${input.buttonMask}`);
}
for (const rest of [1200, 100]) {
    // Two fingers, one lifts, a third lands and is canceled as a palm; the first rests, then lifts
    const { input, sent } = makeInput(false);
    const a = touch(1, 400, 300);
    const b = touch(2, 460, 300);
    const c = touch(3, 700, 600);
    fire(input, 'touchstart', [a], [a]);
    advance(5);
    fire(input, 'touchstart', [b], [a, b]);
    advance(40);
    fire(input, 'touchend', [b], [a]);
    advance(20);
    fire(input, 'touchstart', [c], [a, c]);
    advance(20);
    fire(input, 'touchcancel', [c], [a]);
    advance(rest);
    fire(input, 'touchend', [a], []);
    advance(1000);
    const k = clicks(sent);
    check(`direct touch: a finger left by a two-finger touch clicks nothing beside a canceled palm (lifted after ${rest} ms)`,
          k.left === '' && k.right === '', `left ${k.left} right ${k.right}`);
}
{
    // A long press completes, then a palm lands and is canceled
    const { input, sent } = makeInput(false);
    const a = touch(1, 400, 300);
    fire(input, 'touchstart', [a], [a]);
    advance(1000);
    const x0 = input.x, y0 = input.y;
    const palm = touch(2, 700, 600);
    fire(input, 'touchstart', [palm], [a, palm]);
    advance(40);
    fire(input, 'touchcancel', [palm], [a]);
    advance(40);
    const x1 = input.x, y1 = input.y;
    fire(input, 'touchend', [a], []);
    advance(500);
    check('direct touch: a palm canceled after a long press leaves the pointer on the long-pressed finger',
          x1 === x0 && y1 === y0, `before ${x0},${y0} after ${x1},${y1} right ${clicks(sent).right}`);
}

// --- a session with a touchscreen takes the fingers themselves --------------
/** The messages as sent, without the number each ends with. */
const wire = (sent: Sent): string[] => sent.map(([, m]) => m.slice(0, m.lastIndexOf(',')));
/** An Input in direct touch on a session with a touchscreen, recording what it sends. */
function onTouchscreen(): { input: Input; sent: Sent } {
    const made = makeInput(false);
    made.input.setTouch(true);
    made.sent.length = 0;
    return made;
}
/** Two fingers that land, move, and lift one after the other. */
function twoFingers(input: Input): void {
    const a = touch(1, 400, 300), b = touch(2, 600, 300);
    fire(input, 'touchstart', [a], [a]);
    fire(input, 'touchstart', [b], [a, b]);
    const moved = [touch(1, 390, 300), touch(2, 610, 300)];
    fire(input, 'touchmove', moved, moved);
    fire(input, 'touchend', [moved[0]], [moved[1]]);
    fire(input, 'touchend', [moved[1]], []);
    advance(1000);
}
{
    const { input, sent } = onTouchscreen();
    twoFingers(input);
    const got = wire(sent).join(' ');
    check('touchscreen: every message names every finger that is down, and no button is pressed',
          got === 'tc,0,1,400,300 tc,0,1,400,300,2,600,300 tc,0,1,390,300,2,610,300 tc,0,2,610,300 tc,0', got);
}
{
    const { input, sent } = onTouchscreen();
    const a = touch(5, 100, 100);
    fire(input, 'touchstart', [a], [a]);
    advance(1700);
    const held = wire(sent);
    check('touchscreen: a finger held still is said again often enough for the server to keep it',
          held.length === 4 && held.every((m) => m === 'tc,0,5,100,100'), held);
    sent.length = 0;
    fire(input, 'touchcancel', [a], []);
    advance(2000);
    check('touchscreen: a finger the browser took is canceled, and said no more',
          wire(sent).join(' ') === 'tc,1', wire(sent));
}
for (const [what, leave] of [
    ['a hidden tab', (input: Input): void => {
        Object.assign(document, { visibilityState: 'hidden' });
        input._onVisibilityChange();
        Object.assign(document, { visibilityState: 'visible' });
    }],
    ['a page that lost the focus', (input: Input): void => input.releaseInput()],
    ['a page whose input is detached', (input: Input): void => input.detach_context()],
    ['a session that has no touchscreen any more', (input: Input): void => input.setTouch(false)],
    ['trackpad mode', (input: Input): void => input.setTrackpadMode(true)],
    ['one-finger scrolling', (input: Input): void => input.setTouchScrollMode(true)],
] as const) {
    const { input, sent } = onTouchscreen();
    const a = touch(1, 400, 300);
    fire(input, 'touchstart', [a], [a]);
    sent.length = 0;
    leave(input);
    const moved = touch(1, 420, 300);
    fire(input, 'touchmove', [moved], [moved]);
    advance(2000);
    const got = wire(sent).filter((m) => m.startsWith('tc,'));
    check(`touchscreen: ${what} takes the fingers away, and the one still on the glass sends nothing`,
          got.join(' ') === 'tc,1', got);
}
{
    // A finger whose end went elsewhere is not down when the next one lands
    const { input, sent } = onTouchscreen();
    const a = touch(1, 400, 300), b = touch(2, 600, 300);
    fire(input, 'touchstart', [a], [a]);
    fire(input, 'touchstart', [b], [b]);
    check('touchscreen: a finger whose lift the page never saw goes as the next one lands',
          wire(sent).join(' ') === 'tc,0,1,400,300 tc,1 tc,0,2,600,300', wire(sent));
}
for (const [mode, choose] of [
    ['trackpad mode', (input: Input): void => input.setTrackpadMode(true)],
    ['one-finger scrolling', (input: Input): void => input.setTouchScrollMode(true)],
    ['a session without a touchscreen', (input: Input): void => input.setTouch(false)],
] as const) {
    const { input, sent } = onTouchscreen();
    choose(input);
    twoFingers(input);
    const a = touch(1, 400, 300);
    fire(input, 'touchstart', [a], [a]);
    advance(50);
    fire(input, 'touchend', [a], []);
    advance(1000);
    check(`${mode}: the fingers are the pointer`,
          !wire(sent).some((m) => m.startsWith('tc,')) && leftTransitions(sent).length === 2, wire(sent));
}

process.exit(failed === 0 ? 0 : 1);
