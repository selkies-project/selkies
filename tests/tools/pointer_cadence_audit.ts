/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * When the client puts pointer motion on the wire, on a virtual clock. A sample
 * has to leave as it arrives -- from pointerrawupdate where the engine fires
 * it, since mousemove waits for the next frame -- and never be held longer
 * than the send interval, while a 1000 Hz mouse is still thinned to one
 * message per interval and a transport that is not draining gets one per
 * frame. The frame-aligned mousemove that follows a raw update reports the
 * same motion, so it must not send it again: under pointer lock that would be
 * a doubled delta.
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
    console.log(`${ok ? 'PASS' : 'FAIL'}  [pointer-cadence] ${label}  ${String(detail)}`);
}

// --- a virtual clock, with animation frames every 16 ms ---------------------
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
let frames: FrameRequestCallback[] = [];
const nextFrameAt = (): number => Math.ceil((now + 0.001) / 16) * 16;

/** Runs every timer and animation frame due within `ms`, in order. */
function advance(ms: number): void {
    const end = now + ms;
    for (;;) {
        timers.sort((a, b) => a.at - b.at || a.id - b.id);
        const frameAt = frames.length ? nextFrameAt() : Infinity;
        const next = timers[0];
        const at = Math.min(next ? next.at : Infinity, frameAt);
        if (at > end) break;
        now = at;
        if (next && next.at === at) {
            timers.shift();
            next.fn();
        } else {
            const due = frames;
            frames = [];
            due.forEach((cb) => cb(now));
        }
    }
    now = end;
}

const element: StandIn<HTMLElement> = {
    style: { setProperty() {} },
    classList: { contains: () => false },
    contains: (node) => node === element,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 1280, height: 720 }),
    offsetWidth: 1280,
    offsetHeight: 720,
    focus() {},
};
/** The stand-in window, a top-level page's unless a check gives it a parent. */
const win: StandIn<Window> = {
    devicePixelRatio: 1,
    requestAnimationFrame: (cb: FrameRequestCallback) => { frames.push(cb); return frames.length; },
    addEventListener() {},
    removeEventListener() {},
    location: { origin: 'http://localhost' },
};
Object.assign(globalThis, { window: win });
/** The stand-in document, whose pointer lock a check takes and gives up. */
const page = {
    createElement: () => ({ style: {}, getContext: () => ({}) }) satisfies StandIn<HTMLCanvasElement>,
    body: { appendChild() {} },
    getElementById: () => null,
    pointerLockElement: null as object | null,
    activeElement: null,
};
Object.assign(globalThis, { document: page satisfies StandIn<Document> });

/** What an input sent, with when on the audit's clock. */
type Sent = Array<[at: number, message: string]>;

/** An input recording what it sends, and when. */
function makeInput(): { input: Input; sent: Sent } {
    const sent: Sent = [];
    const input = new Input(standIn<HTMLElement>(element), (msg) => sent.push([now, msg]));
    input.sendMotion = (msg) => sent.push([now, msg]);
    input.inputAttached = false;
    return { input, sent };
}

const motion = (sent: Sent): Sent => sent.filter(([, m]) => /^(m|m2|pn),/.test(m));
/** The x of every motion message, in order. */
const positions = (sent: Sent): string => motion(sent).map(([, m]) => m.split(',')[1]).join(',');
const move = (type: string, x: number, extra: StandIn<PointerEvent> = {}): PointerEvent => standIn<PointerEvent>({
    type, target: element, clientX: x, clientY: 300, screenX: x, screenY: 300,
    buttons: 0, pointerType: 'mouse', pointerId: 1, movementX: 0, movementY: 0, timeStamp: now, ...extra,
});

// --- a sample after a pause goes out as it arrives --------------------------
{
    const { input, sent } = makeInput();
    advance(100);
    input._handleRawPointerUpdate(move('pointerrawupdate', 400));
    const m = motion(sent);
    check('a raw pointer update after a pause is sent at once',
          m.length === 1 && m[0][0] === now && m[0][1].startsWith('m,400,300,'), JSON.stringify(m));
}

// --- a 1000 Hz mouse is thinned, never held past the interval ----------------
{
    const { input, sent } = makeInput();
    advance(100);
    const arrivals = [];
    for (let i = 0; i < 200; i++) {
        input._handleRawPointerUpdate(move('pointerrawupdate', 100 + i));
        arrivals.push([now, 100 + i]);
        advance(1);
    }
    advance(50);
    const m = motion(sent);
    const holds = arrivals.map(([t, x]) => {
        const out = m.find(([ts, msg]) => ts >= t && Number(msg.split(',')[1]) >= x);
        return out ? out[0] - t : Infinity;
    });
    const worst = Math.max(...holds);
    check('1000 Hz motion goes out as one message per 2 ms', m.length >= 95 && m.length <= 105,
          `${m.length} messages for 200 samples`);
    check('and no sample is held longer than 2 ms', worst <= 2, `worst ${worst} ms`);
    check('and the last position is the last sent', m[m.length - 1][1].startsWith('m,299,'),
          m[m.length - 1][1]);
}

// --- a 125 Hz device's every sample goes out at once ------------------------
{
    const { input, sent } = makeInput();
    advance(100);
    let immediate = 0;
    for (let i = 0; i < 50; i++) {
        const before = motion(sent).length;
        input._handleRawPointerUpdate(move('pointerrawupdate', 100 + 8 * i));
        if (motion(sent).length === before + 1) immediate++;
        advance(8);
    }
    check('a 125 Hz device sends every sample as it arrives', immediate === 50, `${immediate}/50`);
}

// --- the frame-aligned mousemove after a raw update sends nothing more ------
{
    const { input, sent } = makeInput();
    page.pointerLockElement = element;
    advance(100);
    let total = 0;
    for (let frame = 0; frame < 30; frame++) {
        let frameSum = 0;
        for (let i = 0; i < 8; i++) {
            input._handleRawPointerUpdate(move('pointerrawupdate', 0, { movementX: 3 }));
            frameSum += 3;
            advance(2);
        }
        total += frameSum;
        input._mouseButtonMovement(move('mousemove', 0, { movementX: frameSum }));
    }
    advance(50);
    page.pointerLockElement = null;
    const travel = motion(sent).reduce((sum, [, m]) => sum + Number(m.split(',')[1]), 0);
    check('under pointer lock a delta counts once, not again on its mousemove',
          travel === total, `${travel} of ${total}`);
}

// --- a page whose engine fires no raw updates sends from mousemove ----------
{
    const { input, sent } = makeInput();
    advance(100);
    input._mouseButtonMovement(move('mousemove', 321));
    const m = motion(sent);
    check('without raw updates a mousemove is sent at once', m.length === 1 && m[0][1].startsWith('m,321,'),
          JSON.stringify(m));
}

// --- a transport that is not draining gets one message per frame -----------
{
    const { input, sent } = makeInput();
    input.motionBacklog = () => 64 * 1024;
    advance(100);
    for (let i = 0; i < 64; i++) {
        input._handleRawPointerUpdate(move('pointerrawupdate', 100 + i));
        advance(1);
    }
    advance(50);
    const m = motion(sent);
    check('a backed-up transport gets one motion message per frame', m.length >= 4 && m.length <= 6,
          `${m.length} messages in 64 ms`);
}

// --- a stroke keeps the samples the engine coalesced -------------------------
{
    const { input, sent } = makeInput();
    input.buttonMask = 1;
    advance(100);
    const t0 = now;
    const samples: PointerEvent[] = [];
    for (let i = 0; i < 20; i++) {
        samples.push(move('pointerrawupdate', 100 + 5 * i, { buttons: 1, timeStamp: t0 + i }));
    }
    const last = samples[samples.length - 1];
    last.getCoalescedEvents = () => samples;
    advance(20);
    input._handleRawPointerUpdate(last);
    advance(50);
    const xs = motion(sent).map(([, m]) => Number(m.split(',')[1]));
    check('a drag sends what one event coalesced, one sample per 2 ms of it',
          xs.length >= 10 && xs.length <= 11 && xs[xs.length - 1] === 195, xs.join(','));
    check('in the order they were drawn', xs.every((x, i) => i === 0 || x > xs[i - 1]), xs.join(','));
}

// --- a pen stroke where no pointerrawupdate carries it ----------------------
// Safari has no pointerrawupdate: an Apple Pencil reports at 240 Hz and the
// page gets one pointermove per 60 Hz frame, with the three positions before
// its own coalesced into it. Half a second of handwriting, loops of 15 px at
// 1 px/ms: how many of the pen's positions reach the wire, how far the
// polyline they draw strays from the one the pen drew, and whether each
// event's own position, the newest, leaves as the event is handled rather
// than behind the ones it coalesced.
function penStroke(input: Input, sent: Sent): { perSecond: number; err: number; newestAtOnce: number } {
    const t0 = now;
    const pen = (i: number): PointerEvent => {
        const a = (i * 4.1667) / 15;
        const x = 640 + i * 0.4 + 15 * Math.cos(a);
        const y = 360 + 15 * Math.sin(a);
        return move('pointermove', x, { clientY: y, screenY: y, pointerType: 'pen', buttons: 1,
                                        timeStamp: t0 + i * 4.1667, pressure: 0.25 + i / 256, tiltX: 20,
                                        tiltY: -10, twist: 90 });
    };
    input.buttonMask = 1;
    const truth = [];
    let newestAtOnce = 0;
    for (let frame = 0; frame < 30; frame++) {
        const samples = [0, 1, 2, 3].map((k) => pen(frame * 4 + k));
        truth.push(...samples);
        advance(16.6667);
        const ev = samples[3];
        ev.getCoalescedEvents = () => samples;
        input._handlePointerMove(ev);
        const last = motion(sent).at(-1)?.[1].split(',');
        if (last && last[1] === String(Math.round(ev.clientX)) && last[2] === String(Math.round(ev.clientY))) newestAtOnce++;
    }
    advance(50);
    const pts = motion(sent).map(([, m]) => m.split(',').slice(1, 3).map(Number));
    const seg = (p: number[], a: number[], b: number[]): number => {
        const [dx, dy] = [b[0] - a[0], b[1] - a[1]];
        const len = dx * dx + dy * dy;
        const t = len ? Math.max(0, Math.min(1, ((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / len)) : 0;
        return Math.hypot(p[0] - a[0] - t * dx, p[1] - a[1] - t * dy);
    };
    let err = 0;
    for (const s of truth.slice(4)) {
        const p = [s.clientX, s.clientY];
        let best = Infinity;
        for (let i = 1; i < pts.length; i++) best = Math.min(best, seg(p, pts[i - 1], pts[i]));
        err = Math.max(err, best);
    }
    return { perSecond: Math.round(pts.length / 0.5), err, newestAtOnce };
}
{
    const { input, sent } = makeInput();
    advance(100);
    const got = penStroke(input, sent);
    check('a pen stroke without pointerrawupdate sends every position the pen reported',
          got.perSecond >= 230, `${got.perSecond} positions/s of 240`);
    check('and draws the line the pen drew, within a pixel', got.err < 1, `strays ${got.err.toFixed(2)} px`);
    check('and each event\'s own position leaves as the event is handled', got.newestAtOnce === 30,
          `${got.newestAtOnce} of 30 events`);
    check('a session without pens gets the stroke as the mouse', motion(sent).every(([, m]) => m.startsWith('m,')),
          motion(sent).slice(0, 2));
}

// --- a pen on a session that takes pens -------------------------------------
{
    const { input, sent } = makeInput();
    input.setPen(true);
    advance(100);
    const got = penStroke(input, sent);
    const pens = motion(sent).map(([, m]) => m.split(','));
    check('the same stroke goes out as pen samples, as many and as close',
          pens.every((f) => f[0] === 'pn') && got.perSecond >= 230 && got.err < 1 && got.newestAtOnce === 30,
          `${got.perSecond}/s, strays ${got.err.toFixed(2)} px, ${got.newestAtOnce} of 30 at once`);
    const pressures = pens.map((f) => Number(f[3]));
    check('each sample carries its own pressure, and the tilt and twist, in contact',
          pressures.every((p, i) => i === 0 || p > pressures[i - 1]) &&
          pens.every((f) => f.slice(4, 9).join() === '20,-10,90,1,0'),
          pens.slice(0, 2).map((f) => f.join()));

    sent.length = 0;
    const at = (type: string, extra: StandIn<PointerEvent>): void => {
        advance(20);
        const event = move(type, 500, { pointerType: 'pen', pressure: 0, preventDefault() {}, ...extra });
        if (type === 'pointerleave') input._handlePointerLeave(event);
        else if (type === 'pointerdown') input._handlePointerDown(event);
        else if (type === 'pointerup') input._handlePointerUp(event);
        else input._handlePointerMove(event);
    };
    at('pointerup', { button: 0, buttons: 0 });
    at('pointermove', { buttons: 0 });
    at('pointerdown', { button: 5, buttons: 32, pressure: 0.5 });
    at('pointermove', { buttons: 32, pressure: 0.5 });
    at('pointerup', { button: 5, buttons: 0 });
    at('pointerdown', { button: 0, buttons: 3, pressure: 0.5 });
    at('pointerup', { button: 0, buttons: 0 });
    at('pointerleave', { buttons: 0 });
    advance(50);
    const flags = motion(sent).map(([, m]) => m.split(',').slice(7, 9).join('/'));
    check('the tip lifts, hovers, the eraser touches and lifts, the barrel rides a touch, the pen leaves',
          flags.join(' ') === '0/0 0/0 3/0 3/0 2/0 1/1 0/0 4/0', flags.join(' '));
}

// --- a drag in a frame follows the frame's own coordinates ------------------
/** An input whose page is in a frame. */
function makeFrameInput(): { input: Input; sent: Sent } {
    Object.defineProperty(win, 'top', { value: {}, configurable: true });
    const made = makeInput();
    Reflect.deleteProperty(win, 'top');
    advance(100);
    return made;
}

/**
 * Moves a mouse across a frame. Chromium gives `pointerrawupdate` in a frame
 * the top-level page's client coordinates and the right screen ones, while
 * `pointermove` has the frame's own. Each frame of motion is a raw update,
 * then the `pointermove` and the `mousemove` of the same position.
 * @param offset How far the raw updates are misplaced, or that by position.
 * @param farbled Whether an event's screen coordinates are derived from its client ones, as Brave does.
 * @param buttons The buttons held, 0 to hover.
 * @returns The positions sent, and how many of them a raw update sent.
 */
function frameDrag(offset: number | ((x: number) => number), farbled = false, buttons = 1): { xs: number[]; atOnce: number } {
    const shift = typeof offset === 'number' ? (): number => offset : offset;
    const { input, sent } = makeFrameInput();
    input.buttonMask = buttons;
    let atOnce = 0;
    for (let x = 100; x < 400; x += 10) {
        advance(16);
        const before = motion(sent).length;
        const screen = (clientX: number): number => (farbled ? clientX + 5 : x + 410);
        input._handleRawPointerUpdate(move('pointerrawupdate', x + shift(x),
            { screenX: screen(x + shift(x)), buttons }));
        if (motion(sent).length > before) atOnce++;
        input._checkRawPositions(move('pointermove', x, { screenX: screen(x), buttons }));
        input._mouseButtonMovement(move('mousemove', x, { screenX: screen(x), buttons }));
    }
    advance(50);
    return { xs: motion(sent).map(([, m]) => Number(m.split(',')[1])), atOnce };
}
{
    const shifted = frameDrag(400);
    check('a drag in a frame whose raw updates misplace it stays where the frame shows it',
          shifted.xs.length === 30 && shifted.xs.every((x, i) => x === 100 + 10 * i),
          shifted.xs.join(','));
    check('and goes out from the frame-aligned events', shifted.atOnce === 0, `${shifted.atOnce} raw sends`);
    for (const buttons of [0, 1]) {
        const farbled = frameDrag(400, true, buttons);
        check(`${buttons ? 'a drag' : 'hovering'} stays there where screen coordinates follow the client ones`,
              farbled.atOnce === 0 && farbled.xs.length === 30 && farbled.xs.every((x, i) => x === 100 + 10 * i),
              farbled.xs.join(','));
    }
    const { input, sent } = makeFrameInput();
    page.pointerLockElement = element;
    let locked = 0;
    for (let i = 0; i < 10; i++) {
        advance(16);
        const before = motion(sent).length;
        input._handleRawPointerUpdate(move('pointerrawupdate', 100, { screenX: 510, movementX: 4 }));
        if (motion(sent).length > before) locked++;
        input._checkRawPositions(move('pointermove', 100, { screenX: 510, movementX: 4 }));
        input._mouseButtonMovement(move('mousemove', 100, { screenX: 510, movementX: 4 }));
    }
    advance(50);
    page.pointerLockElement = null;
    const travel = motion(sent).reduce((sum, [, m]) => sum + Number(m.split(',')[1]), 0);
    check('under pointer lock a frame takes raw movement at once, each delta once',
          locked === 10 && travel === 40, `${locked} of 10 raw sends, ${travel} of 40 px`);
    sent.length = 0;
    input._handleRawPointerUpdate(move('pointerrawupdate', 510));
    advance(10);
    input._checkRawPositions(move('pointermove', 115));
    input._mouseButtonMovement(move('mousemove', 115));
    advance(50);
    check('and once it ends, its frozen positions have not vouched for the raw ones',
          positions(sent) === '115', positions(sent));
    const moved = frameDrag((x) => (x < 250 ? 0 : 400));
    const last = moved.xs.at(-1);
    check('a frame that moves mid-drag corrects the one misplaced raw update in the same frame',
          moved.xs.filter((x) => x > 400).length === 1 && last === 390, moved.xs.join(','));
    {
        const { input, sent } = makeFrameInput();
        input.buttonMask = 1;
        for (let frame = 0; frame < 10; frame++) {
            const t0 = now;
            const samples = [0, 1, 2, 3].map((k) => move('pointermove', 100 + frame * 40 + k * 10,
                { screenX: 510 + frame * 40 + k * 10, buttons: 1, timeStamp: t0 + k * 4 }));
            const last = samples[3];
            last.getCoalescedEvents = () => samples;
            advance(16);
            input._handleRawPointerUpdate(move('pointerrawupdate', last.clientX + 400,
                { screenX: last.screenX, buttons: 1, timeStamp: last.timeStamp }));
            input._checkRawPositions(last);
            input._mouseButtonMovement(move('mousemove', last.clientX, { screenX: last.screenX, buttons: 1 }));
        }
        advance(50);
        const xs = motion(sent).map(([, m]) => Number(m.split(',')[1]));
        check('a drag in a frame whose raw updates are misplaced keeps the positions its moves coalesced',
              xs.length >= 38 && xs.filter((x) => x > 500).length <= 1, xs.join(','));
    }
    const placed = frameDrag(0);
    check('a frame whose raw updates agree with it takes them after the first move',
          placed.atOnce === 29 && placed.xs.every((x, i) => i === 0 || x > placed.xs[i - 1]),
          `${placed.atOnce} of 29 raw sends, ${placed.xs.join(',')}`);
}

// --- raw updates and moves in a frame that report different samples ---------
{
    type Sample = [x: number, at: number];
    /** A mouse event of the last of `samples`, which coalesced the others. */
    const merged = (type: string, samples: Sample[], extra: StandIn<PointerEvent> = {}): PointerEvent => {
        const events = samples.map(([x, timeStamp]) => move(type, x, { buttons: 1, timeStamp, ...extra }));
        const last = samples[samples.length - 1];
        return move(type, last[0], { buttons: 1, timeStamp: last[1], getCoalescedEvents: () => events, ...extra });
    };
    const raw = (input: Input, samples: Sample[], extra?: StandIn<PointerEvent>): void => {
        input._handleRawPointerUpdate(merged('pointerrawupdate', samples, extra));
        advance(5);
    };
    const moved = (input: Input, samples: Sample[]): void => {
        const event = merged('pointermove', samples);
        input._checkRawPositions(event);
        input._mouseButtonMovement(move('mousemove', event.clientX, { buttons: 1, timeStamp: event.timeStamp }));
        advance(5);
    };
    /** A frame's input in a drag, its raw updates trusted unless `trusted` is false. */
    const dragging = (trusted = true): { input: Input; sent: Sent; t: number } => {
        const { input, sent } = makeFrameInput();
        input.buttonMask = 1;
        if (trusted) {
            raw(input, [[100, now]]);
            moved(input, [[100, now - 5]]);
        }
        advance(50);
        sent.length = 0;
        return { input, sent, t: now };
    };
    {
        const { input, sent, t } = dragging();
        raw(input, [[600, t]]);
        moved(input, [[200, t], [210, t + 4], [220, t + 8]]);
        raw(input, [[610, t + 4], [620, t + 8]]);
        raw(input, [[630, t + 12]]);
        check('a raw update is held to its own sample among those a later move coalesced',
              positions(sent) === '600,200,210,220' && input._rawPositions === false, positions(sent));
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[200, t]]);
        moved(input, [[200, t], [210, t + 4]]);
        raw(input, [[610, t + 4]]);
        check('and one misplaced after its move gives way to the move\'s position',
              positions(sent) === '200,210' && input._rawPositions === false, positions(sent));
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[600, t]]);
        raw(input, [[610, t + 4]]);
        moved(input, [[200, t], [210, t + 4]]);
        check('a move that finds several misplaced sends all it coalesced',
              positions(sent) === '600,610,200,210', positions(sent));
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[600, t]]);
        raw(input, [[610, t + 4]]);
        moved(input, [[200, t]]);
        check('a move older than the last raw update is held to the one of its own time',
              positions(sent) === '600,610,200' && input._rawPositions === false, positions(sent));
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[110, t]]);
        moved(input, [[110, t], [120, t + 4]]);
        raw(input, [[520, t + 4]], { buttons: 0 });
        check('unless the buttons have changed since', positions(sent) === '110' && input.buttonMask === 1,
              `${positions(sent)}, mask ${input.buttonMask}`);
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[600, t]]);
        moved(input, [[190, t - 5]]);
        moved(input, [[200, t]]);
        check('a raw update newer than one move is kept for the next',
              positions(sent) === '600,200' && input._rawPositions === false, positions(sent));
    }
    for (const other of [false, true]) {
        const { input, sent, t } = dragging();
        moved(input, [[110, t]]);
        moved(input, [[120, t + 16]]);
        if (other) raw(input, [[300, t]], { pointerId: 2, pointerType: 'touch' });
        raw(input, [[510, t]]);
        check(`raw updates a whole move behind are held to their own${other ? ', whatever another pointer does' : ''}`,
              positions(sent) === '110,120,120' && input._rawPositions === false, positions(sent));
    }
    {
        const { input, t } = dragging(false);
        page.pointerLockElement = element;
        raw(input, [[110, t]]);
        page.pointerLockElement = null;
        moved(input, [[110, t]]);
        check('a raw update under pointer lock is never compared', input._rawPositions === null,
              `${input._rawPositions}`);
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[110, t]]);
        moved(input, [[110, t], [120, t + 4]]);
        moved(input, [[130, t + 8], [140, t + 12]]);
        check('where they agree, the moves leave their motion to the raw updates', input._rawPositions === true,
              `${input._rawPositions}`);
        raw(input, [[120, t + 4], [130, t + 8], [140, t + 12]]);
        check('whose late arrival loses none of it', positions(sent).startsWith('110,') &&
              ['120', '130', '140'].every((x) => positions(sent).split(',').includes(x)), positions(sent));
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[110, t]]);
        moved(input, [[110, t], [120, t + 4], [130, t + 4]]);
        raw(input, [[120, t + 4]]);
        raw(input, [[130, t + 4]]);
        check('a late raw update is held to every sample of its rounded time',
              positions(sent) === '110,120,130' && input._rawPositions === true, positions(sent));
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[110, t]]);
        raw(input, [[120, t]]);
        moved(input, [[110, t]]);
        check('and so is a move, which never steps back',
              positions(sent) === '110,120' && input._rawPositions === true, positions(sent));
    }
    {
        const { input, sent, t } = dragging();
        for (const x of [110, 120, 130]) raw(input, [[x, t]]);
        moved(input, [[110, t], [120, t], [130, t], [140, t]]);
        raw(input, [[140, t]]);
        check('samples that share a rounded time neither refuse raw positions nor go out twice',
              positions(sent) === '110,120,130,140' && input._rawPositions === true, positions(sent));
    }
    {
        const { input, t } = dragging(false);
        raw(input, [[510, t]]);
        moved(input, [[110, t], [510, t]]);
        check('nor do they vouch for them', input._rawPositions === null, `${input._rawPositions}`);
    }
    {
        const { input, sent, t } = dragging(false);
        raw(input, [[110, t], [120, t + 4], [130, t + 8], [140, t + 12]]);
        moved(input, [[110, t], [120, t + 4], [130, t + 8], [140, t + 12]]);
        check('the move that first vouches for raw positions keeps the ones it coalesced',
              positions(sent) === '110,120,130,140' && input._rawPositions === true, positions(sent));
    }
    {
        const { input, sent, t } = dragging(false);
        raw(input, [[110, t]]);
        moved(input, [[110, t], [120, t + 4], [130, t + 8]]);
        raw(input, [[120, t + 4]]);
        raw(input, [[120, t + 4], [130, t + 8], [140, t + 12]]);
        check('and late raw updates send none of them again',
              positions(sent) === '110,120,130,140' && input._rawPositions === true, positions(sent));
    }
    for (const [what, other] of [['another time', { timeStamp: -1 }], ['another pointer', { pointerId: 2 }]] as const) {
        const { input } = dragging();
        raw(input, [[600, now]], other);
        input._checkRawPositions(move('pointermove', 200, { timeStamp: now - 5 }));
        check(`a raw update of ${what} decides nothing`, input._rawPositions === true, `${input._rawPositions}`);
    }
    {
        const { input, sent, t } = dragging();
        raw(input, [[600, t]], { pointerType: 'pen' });
        const event = move('pointermove', 200, { pointerType: 'pen', buttons: 1, timeStamp: t });
        input._checkRawPositions(event);
        input._handlePointerMove(event);
        advance(50);
        check("a pen's misplaced raw update is corrected by the move of its sample",
              positions(sent) === '600,200', positions(sent));
    }
}

// --- a trackpad scroll's notch goes out with the event that completes it --
{
    const { input, sent } = makeInput();
    advance(2000);
    const deltas = [7, 9, 12, 10, 8, 11, 9, 13, 10, 8, 12, 9, 11, 10, 7, 12, 9, 10, 11, 8,
                    9, 12, 10, 8, 11, 9, 13, 10, 8, 12];
    let total = 0;
    const due = [];
    for (const d of deltas) {
        advance(16);
        const before = Math.floor(total / 100);
        total += d;
        if (Math.floor(total / 100) > before) due.push(now);
        input._mouseWheelWrapper(standIn<WheelEvent>({ type: 'wheel', deltaY: d, deltaX: 0, deltaMode: 0, ctrlKey: false,
                                   target: element, preventDefault() {} }));
    }
    advance(500);
    const rises: number[] = [];
    let prev = 0;
    for (const [t, m] of sent) {
        const p = m.split(',');
        const mask = Number(p[3]);
        if ((mask & 8) && !(prev & 8)) rises.push(t);
        prev = mask;
    }
    const lags = due.map((t, i) => (rises[i] === undefined ? Infinity : rises[i] - t));
    check('a trackpad scroll notch goes out with the event that completes it',
          rises.length === due.length && lags.every((l) => l === 0), `lags ${lags.join(',')} ms`);
}

process.exit(failed === 0 ? 0 : 1);
