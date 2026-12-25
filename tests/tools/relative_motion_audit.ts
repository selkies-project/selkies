/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the client does with relative motion, which pointer lock and the
 * trackpad both produce. Engines report movementX/Y in whole CSS pixels,
 * carrying their own sub-pixel remainder, so a client whose scale is not a
 * whole number sees a stream of deltas that only add up over several events --
 * rounding each one on its own loses or invents a fraction of a pixel every
 * time. The size and the sign of that error depend on how fast the pointer is
 * moving, which is indistinguishable from an acceleration curve, and motion
 * that should cancel out drifts instead.
 *
 * `engineCss` is the measured behavior of Chrome and Firefox: at a device
 * pixel ratio of 1.25 a stream of one-device-pixel motions arrives as
 * 1,1,0,1,1, and at 1.5 as 1,0,1 -- exactly a carried division by the ratio.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { type StandIn, bare, standIn } from './stand_in.ts';

/** An `Input` that records what it would send. */
type AuditedInput = Input & { sent: string[] };

/** A canvas presenting the stream: the members the stream box reads. */
interface Sink {
    tagName: string;
    width: number;
    height: number;
    getBoundingClientRect: () => { left: number; top: number; width: number; height: number };
}

/** The stand-in document of the last input made, whose pointer lock a check takes and gives up. */
let page: { pointerLockElement: object | null; getElementById: (id: string) => Sink | null } = {
    pointerLockElement: null, getElementById: () => null,
};

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [relative-motion] ${label}  ${String(detail)}`);
}

/** The CSS-pixel deltas an engine reports for a device-pixel motion. */
function engineCss(devicePx: number[], dpr: number): number[] {
    let carry = 0;
    return devicePx.map((d) => {
        carry += d / dpr;
        const out = Math.round(carry);
        carry -= out;
        return out;
    });
}

const steps = (n: number, delta: number): number[] => new Array<number>(n).fill(delta);

/**
 * An Input with only what the relative-motion path touches. `sink` gives the
 * stream box a manual-resolution or shared session maps through.
 */
function makeInput({ dpr = 1, sink = null }: { dpr?: number; sink?: Sink | null } = {}): AuditedInput {
    page = {
        pointerLockElement: null,
        getElementById: (id) => (sink && id === 'videoCanvas' ? sink : null),
    };
    Object.assign(globalThis, {
        window: {
            devicePixelRatio: dpr,
            manual_resolution: !!sink,
            manualResolution: !!sink,
            requestAnimationFrame: (cb: FrameRequestCallback) => frames.push(cb),
        } satisfies StandIn<Window>,
        document: page satisfies StandIn<Document>,
    });
    const input = bare<AuditedInput>(Input);
    input.element = standIn<HTMLElement>({});
    input.isSharedMode = false;
    input.useCssScaling = false;
    input.buttonMask = 0;
    input.x = 0;
    input.y = 0;
    input._relCarryX = 0;
    input._relCarryY = 0;
    input._pendingMove = null;
    input._moveFlushScheduled = false;
    input._pointerSeq = 0;
    input.m = { mouseMultiX: 1, mouseMultiY: 1, mouseOffsetX: 0, mouseOffsetY: 0,
                elementClientX: 0, elementClientY: 0, frameW: 1920, frameH: 1080 };
    input.sent = [];
    input.send = (msg: string) => input.sent.push(msg);
    return input;
}

let frames: FrameRequestCallback[] = [];

/** A canvas presenting `w`x`h` stream pixels in a `boxW`-wide CSS box. */
function makeSink(w: number, h: number, boxW: number, boxH: number): Sink {
    return {
        tagName: 'CANVAS', width: w, height: h,
        getBoundingClientRect: () => ({ left: 0, top: 0, width: boxW, height: boxH }),
    };
}

/** Push CSS deltas through the coalescer, flushing every `perFrame` events. */
function drive(input: AuditedInput, deltas: number[], perFrame = 4): void {
    frames = [];
    deltas.forEach((d, i) => {
        input._queueCoalescedMouseMove('m2', d, 0, input.buttonMask);
        if ((i + 1) % perFrame === 0) {
            input._moveFlushScheduled = false;
            input._flushCoalescedMouseMove();
        }
    });
    input._moveFlushScheduled = false;
    input._flushCoalescedMouseMove();
}

/** Net server-pixel travel the client put on the wire. */
function travel(input: AuditedInput): number {
    return input.sent.reduce((sum, msg) => {
        const parts = msg.split(',');
        return parts[0] === 'm2' ? sum + Number(parts[1]) : sum;
    }, 0);
}

// --- what a fractional scale does to a stream of small deltas -------------
for (const dpr of [1, 1.25, 1.5, 2]) {
    const motions: Array<[name: string, devicePx: number[]]> = [['1px steps', steps(40, 1)],
                                                                 ['2px steps', steps(40, 2)],
                                                                 ['8px flick', steps(20, 8)]];
    for (const [name, devicePx] of motions) {
        const input = makeInput({ dpr });
        const want = devicePx.reduce((a, b) => a + b, 0);
        drive(input, engineCss(devicePx, dpr));
        const got = travel(input);
        check(`dpr ${dpr}: ${name} travels ${want} server px`,
              Math.abs(got - want) <= 1, `${got}`);
    }
}

// Every delta lands on a half pixel, where rounding each event on its own
// inflates the travel by a fifth. One event per frame, so each half pixel
// reaches the quantizer on its own rather than being summed away first.
{
    const input = makeInput({ dpr: 1.25 });
    drive(input, steps(40, 2), 1);
    check('dpr 1.25: half-pixel deltas do not inflate the travel',
          Math.abs(travel(input) - 100) <= 1, `${travel(input)}`);
}

// --- motion that cancels out ----------------------------------------------
{
    const input = makeInput({ dpr: 1.5 });
    const there = engineCss(steps(60, 1), 1.5);
    drive(input, there.concat(there.map((d) => -d)));
    check('dpr 1.5: there and back leaves the pointer where it started',
          travel(input) === 0, `${travel(input)}`);
}

// --- sub-pixel motion is not silently dropped -----------------------------
{
    // A 0.4 server px per event stream: every event on its own rounds to zero.
    const input = makeInput({ dpr: 0.4 });
    drive(input, steps(50, 1), 1);
    check('a stream of sub-pixel deltas still moves the pointer',
          Math.abs(travel(input) - 20) <= 1, `${travel(input)}`);
}

// --- the scale absolute coordinates use -----------------------------------
{
    // Manual resolution: a 1920-wide stream presented in a 960 CSS px box, so a
    // CSS pixel of motion covers two stream pixels.
    const input = makeInput({ dpr: 1, sink: makeSink(1920, 1080, 960, 540) });
    drive(input, steps(30, 4));
    check('a stream box scales relative motion like it scales clicks',
          travel(input) === 240, `${travel(input)}`);
}
{
    const input = makeInput({ dpr: 1, sink: makeSink(960, 540, 1920, 1080) });
    drive(input, steps(30, 4));
    check('an upscaled stream box scales motion down the same way',
          travel(input) === 60, `${travel(input)}`);
}

// --- absolute and relative read the same box ------------------------------
{
    const sink = makeSink(1920, 1080, 960, 540);
    const input = makeInput({ dpr: 1, sink });
    input._applySinkCoordinates(100, 50, standIn<HTMLCanvasElement>(sink), null);
    check('a click maps through the stream box', input.x === 200 && input.y === 100,
          `${input.x},${input.y}`);
    const [dx, dy] = input._relativeToServer(100, 50);
    check('a delta of the same size covers the same ground',
          dx === 200 && dy === 100, `${dx},${dy}`);
    input._applySinkCoordinates(5000, -20, standIn<HTMLCanvasElement>(sink), null);
    check('a click outside the box is clamped to the stream',
          input.x === 1920 && input.y === 0, `${input.x},${input.y}`);
}

// --- a second display beside this one -------------------------------------
for (const ratio of [1, 2]) {
    /** Where the wire has the pointer at each device pixel, a button held at those marked. */
    const at = (input: AuditedInput, points: Array<[number, number, boolean]>): string => points.map(([x, y, held]) => {
        input._calculateTouchCoordinates({ clientX: x / ratio, clientY: y / ratio });
        input.buttonMask = held ? 1 : 0;
        return `${input.x},${input.y}`;
    }).join(' ');
    /** An Input whose 1280x720 display has another to its right. */
    const extended = (o: Parameters<typeof makeInput>[0]): AuditedInput => {
        const input = makeInput(o);
        input.cursorDiv = standIn<HTMLCanvasElement>({ style: { display: 'none' } });
        input._watchScreenGeometry = (): void => {};
        input.setDisplayLayouts({ primary: { x: 0, y: 0, w: 1280, h: 720, scale: ratio }, display2: { x: 1280, y: 0, w: 800, h: 600, scale: 1 } }, 'primary');
        return input;
    };
    // A 1280x720 stream 7 device pixels into a window of 1295, which the box measures.
    const sink = { tagName: 'CANVAS', width: 1280, height: 720,
        getBoundingClientRect: () => ({ left: 7 / ratio, top: 0, width: 1280 / ratio, height: 720 / ratio }) };
    let input = extended({ dpr: ratio, sink });
    const click = at(input, [[1294, 100, false], [1294, 100, true], [1294, 100, false]]);
    check(`a click in the margin at a ratio of ${ratio} stays on the last column`, click === '1279,100 1279,100 1279,100', click);
    const drag = at(input, [[1287, 100, false], [1287, 100, true], [1000, 100, true], [1290, 100, true], [1290, 100, false], [1290, 100, false]]);
    check(`a drag at a ratio of ${ratio} crosses from the picture on`,
        drag.startsWith('1279,100 1279,100 993,100 128') && drag.endsWith(' 1279,100'), drag);
    // A stream that fills its window goes by the window's own measures.
    input = extended({ dpr: ratio });
    const edge = at(input, [[1279.7, 719.7, false], [1279.7, 719.7, true], [1279.7, 719.7, false]]);
    check(`a position within the last pixel at a ratio of ${ratio} is that pixel`, edge === '1279,719 1279,719 1279,719', edge);
}

// --- the remainder does not outlive the lock ------------------------------
{
    const input = makeInput({ dpr: 1.5 });
    input.cursorDiv = standIn<HTMLCanvasElement>({ style: {} });
    input.resetKeyboard = () => {};
    drive(input, [1], 1);
    check('a partial pixel is left over to carry', input._relCarryX !== 0,
          `${input._relCarryX}`);
    input._pointerLock();
    check('the remainder is dropped when the lock changes',
          input._relCarryX === 0 && input._relCarryY === 0,
          `${input._relCarryX},${input._relCarryY}`);
}

// --- a button event carries its own motion --------------------------------
{
    const input = makeInput({ dpr: 1.25 });
    const [x, y] = input._relativeToServer(4, 0);
    check('a delta sent outside the coalescer is scaled the same way',
          x === 5 && y === 0, `${x},${y}`);
}

// --- a button change is not a motion --------------------------------------
{
    // Under lock this.x/this.y hold movement deltas, so a button-state send
    // must not replay them as a payload. Every pointer message ends in its
    // send number.
    const input = makeInput({ dpr: 1 });
    input.x = 999; input.y = 777;
    input.buttonMask = 1;
    page.pointerLockElement = input.element;
    input._sendMouseState();
    check('a locked button change sends no motion',
          input.sent[input.sent.length - 1] === 'm2,0,0,1,0,1',
          `${input.sent[input.sent.length - 1]}`);
    page.pointerLockElement = null;
    input.buttonMask = 0;
    input._sendMouseState();
    check('an unlocked button change sends the position',
          input.sent[input.sent.length - 1] === 'm,999,777,0,0,2',
          `${input.sent[input.sent.length - 1]}`);
}
{
    const sink = makeSink(1920, 1080, 1920, 1080);
    const input = makeInput({ dpr: 1, sink });
    page.pointerLockElement = sink;
    input.x = 400; input.y = 300;
    input._sendMouseState();
    check('a lock held on the canvas counts as a stream lock',
          input.sent[input.sent.length - 1] === 'm2,0,0,0,0,1',
          `${input.sent[input.sent.length - 1]}`);
}

// --- absolute motion is rounded once too ----------------------------------
{
    // Rounding the frame-space coordinate before the device scale would make
    // odd server pixels unreachable at a device pixel ratio of 2.
    const input = makeInput({ dpr: 2 });
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mousemove', target: input.element,
                                 clientX: 100.3, clientY: 0 }));
    input._flushCoalescedMouseMove();
    const last = input.sent[input.sent.length - 1];
    check('absolute motion reaches every server pixel at dpr 2',
          typeof last === 'string' && last.startsWith('m,201,'), `${last}`);
}

// --- a button event maps its own position ---------------------------------
{
    // The lock leaves movement deltas behind, so a release that arrives after
    // it ends has no position of its own unless it maps one.
    const input = makeInput({ dpr: 1 });
    page.pointerLockElement = input.element;
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mousemove', target: input.element,
                                 movementX: 37, movementY: -21 }));
    page.pointerLockElement = null;
    input.buttonMask = 1;
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mouseup', target: input.element,
                                 button: 0, clientX: 640, clientY: 360 }));
    check('a button event after the lock ends carries its own position',
          input.sent[input.sent.length - 1] === 'm,640,360,0,0,2',
          `${input.sent[input.sent.length - 1]}`);
    check('the locked motion before it went out as a delta',
          input.sent.includes('m2,37,-21,0,0,1'), `${String(input.sent)}`);
}

// --- a Control-click is the primary button on every engine ----------------
{
    // Gecko on macOS reports a Control-click as the secondary button while
    // `buttons` holds the primary alone, after a move stating that primary.
    const input = makeInput({ dpr: 1 });
    const at = { target: input.element, clientX: 10, clientY: 10, ctrlKey: true };
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mousemove', buttons: 1, ...at }));
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mousedown', button: 2, buttons: 1, ...at }));
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mouseup', button: 2, buttons: 0, ...at }));
    const masks = input.sent.filter((m) => m.startsWith('m,')).map((m) => Number(m.split(',')[3]));
    check('a Control-click reported as the secondary button presses the primary alone',
          masks.every((m) => (m & ~1) === 0) && masks.includes(1), `${String(input.sent)}`);
    check('and its release leaves no button held', input.buttonMask === 0, `${input.buttonMask}`);
}
{
    const input = makeInput({ dpr: 1 });
    const at = { target: input.element, clientX: 10, clientY: 10, ctrlKey: true };
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mousedown', button: 2, buttons: 2, ...at }));
    const held = input.buttonMask;
    input._mouseButtonMovement(standIn<MouseEvent>({ type: 'mouseup', button: 2, buttons: 0, ...at }));
    check('a secondary button pressed under Control stays the secondary',
          held === 4 && input.buttonMask === 0, `${held} ${input.buttonMask}`);
}

// --- a non-finite delta cannot latch the accumulator ----------------------
{
    const input = makeInput({ dpr: 1 });
    input._quantizeRelative(NaN, 0);
    const [x, y] = input._relativeToServer(10, 4);
    check('motion after a non-finite delta still lands', x === 10 && y === 4,
          `${x},${y}`);
}

process.exit(failed === 0 ? 0 : 1);
