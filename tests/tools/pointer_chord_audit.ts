/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a click or drag under Control, Alt, or Shift puts on the wire when the
 * modifier's keydown has not gone out. On Windows a physical left Control waits
 * 100 ms for the right Alt that would make it AltGr, and a click inside that
 * wait sends the Control first, once. Control and Shift on a trusted primary
 * press or release wrap around that transition alone, so nothing stays held.
 * Alt (when not AltGr, a non-Alt level shift, or an unmapped Apple Option) on
 * a trusted primary, middle, or secondary press or entered drag is held across
 * motion until release, blur, physical Alt keyup, or motion with altKey false,
 * and wraps around a standalone release when not already held. AltGr's Control,
 * a pen, a back or forward button, a secondary button with Control alone, and
 * an untrusted click carry nothing.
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
    console.log(`${ok ? 'PASS' : 'FAIL'}  [pointer-chord] ${label}  ${String(detail)}`);
}

const CONTROL_L = 0xffe3;
const ALT_L = 0xffe9;
const SHIFT_L = 0xffe1;
const ISO_LEVEL3_SHIFT = 0xfe03;
const MODE_SWITCH = 0xff7e;
const CONTROL_DOWN = `kd,${CONTROL_L}`;
const CONTROL_UP = `ku,${CONTROL_L}`;
const ALT_DOWN = `kd,${ALT_L}`;
const ALT_UP = `ku,${ALT_L}`;
const SHIFT_DOWN = `kd,${SHIFT_L}`;
const SHIFT_UP = `ku,${SHIFT_L}`;

let now = 1000;
let timers: VirtualTimer[] = [];
let timerSeq = 0;
Object.defineProperty(globalThis, 'performance', { value: { now: () => now }, configurable: true });
Object.assign(globalThis, {
    setTimeout: (fn: () => void, ms = 0): number => {
        const id = ++timerSeq;
        timers.push({ id, at: now + ms, fn });
        return id;
    },
    clearTimeout: (id: number): void => { timers = timers.filter((t) => t.id !== id); },
    setInterval: () => 0,
    clearInterval: () => {},
});

/** Runs every timer due within `ms`, in order. */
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

const element: StandIn<HTMLElement> = {
    style: { setProperty() {} },
    classList: { contains: () => false },
    contains: (node) => node === element,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 1280, height: 720 }),
    offsetWidth: 1280,
    offsetHeight: 720,
    focus() {},
};

let lockedElement: Element | null = null;

Object.assign(globalThis, {
    window: {
        devicePixelRatio: 1,
        requestAnimationFrame: () => 0,
        addEventListener() {},
        removeEventListener() {},
        location: { origin: 'http://localhost' },
    } satisfies StandIn<Window>,
    document: {
        createElement: () => ({ style: {}, getContext: () => ({}) }),
        body: { appendChild() {} },
        getElementById: () => null,
        get pointerLockElement(): Element | null {
            return lockedElement;
        },
        activeElement: null,
    } satisfies StandIn<Document>,
});

function setWindowsPlatform(): void {
    Object.defineProperty(globalThis, 'navigator', {
        value: {
            platform: 'Win32',
            userAgent: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/130.0.0.0',
            maxTouchPoints: 0,
        } satisfies StandIn<Navigator>,
        configurable: true,
        writable: true,
    });
}

function setMacPlatform(): void {
    Object.defineProperty(globalThis, 'navigator', {
        value: {
            platform: 'MacIntel',
            userAgent: 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/130.0.0.0',
            maxTouchPoints: 0,
        } satisfies StandIn<Navigator>,
        configurable: true,
        writable: true,
    });
}

function makeInput(): { input: Input; sent: string[] } {
    timers = [];
    lockedElement = null;
    setWindowsPlatform();
    const sent: string[] = [];
    const input = new Input(standIn<HTMLElement>(element), (msg) => sent.push(msg));
    input.inputAttached = false;
    return { input, sent };
}

function keyEvent(type: string, code: string, key: string, opts: { ctrl?: boolean; alt?: boolean; altGraph?: boolean } = {}): KeyboardEvent {
    const held: Record<string, boolean> = {
        Control: !!opts.ctrl,
        Alt: !!opts.alt,
        AltGraph: !!opts.altGraph,
    };
    return standIn<KeyboardEvent>({
        type,
        code,
        key,
        location: code === 'ControlLeft' ? 1 : code === 'AltRight' ? 2 : 0,
        keyCode: code === 'ControlLeft' ? 17 : code === 'AltRight' ? 18 : 0,
        timeStamp: now,
        isTrusted: true,
        isComposing: false,
        repeat: false,
        ctrlKey: !!opts.ctrl,
        altKey: !!opts.alt,
        shiftKey: false,
        metaKey: false,
        getModifierState: (name: string) => held[name] === true,
        preventDefault() {},
        stopPropagation() {},
    });
}

interface PointerOpts {
    button?: number;
    buttons?: number;
    ctrl?: boolean;
    shift?: boolean;
    alt?: boolean;
    meta?: boolean;
    altGraph?: boolean;
    trusted?: boolean;
    pen?: boolean;
    omitGetModifierState?: boolean;
    movementX?: number;
    movementY?: number;
    clientX?: number;
    clientY?: number;
}

function pointerEvent(type: string, o: PointerOpts = {}): PointerEvent {
    const held: Record<string, boolean> = {
        Control: !!o.ctrl,
        Shift: !!o.shift,
        Alt: !!o.alt,
        Meta: !!o.meta,
        AltGraph: !!o.altGraph,
    };
    return standIn<PointerEvent>({
        type,
        target: element,
        clientX: o.clientX ?? 10,
        clientY: o.clientY ?? 20,
        screenX: o.clientX ?? 10,
        screenY: o.clientY ?? 20,
        button: o.button ?? 0,
        buttons: o.buttons ?? (type.endsWith('down') ? 1 : 0),
        movementX: o.movementX ?? 0,
        movementY: o.movementY ?? 0,
        timeStamp: now,
        isTrusted: o.trusted ?? true,
        ctrlKey: !!o.ctrl,
        shiftKey: !!o.shift,
        altKey: !!o.alt,
        metaKey: !!o.meta,
        preventDefault() {},
        ...(o.pen ? { pointerType: 'pen', pressure: 0.5, tiltX: 0, tiltY: 0, twist: 0 } : {}),
        ...(o.omitGetModifierState ? {} : { getModifierState: (name: string) => held[name] === true }),
    });
}

function wire(sent: string[]): string[] {
    return sent.map((m) =>
        m.startsWith('m,') || m.startsWith('m2,') ? m.split(',').slice(0, 5).join(',') : m,
    );
}

const same = (a: string[], b: string[]): boolean => JSON.stringify(a) === JSON.stringify(b);

// 1. Fast Windows Ctrl-click while ControlLeft is still deferred by the AltGr timer.
{
    const { input, sent } = makeInput();
    input._handleKeyDown(keyEvent('keydown', 'ControlLeft', 'Control', { ctrl: true }));
    check('Windows ControlLeft arms the AltGr timer before sending kd', input._altGrArmed && sent.length === 0, sent.join(' '));

    now += 15;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, ctrl: true }));

    // Advancing past the 100 ms AltGr timer must not emit a duplicate ControlLeft keydown.
    advance(150);
    input._handleKeyUp(keyEvent('keyup', 'ControlLeft', 'Control', { ctrl: false }));

    const out = wire(sent);
    check(
        'fast Windows Ctrl-click disarms AltGr timer and sends Control before button-down with no duplicate',
        same(out, [CONTROL_DOWN, 'm,10,20,1,0', 'm,10,20,0,0', CONTROL_UP]) && !input._altGrArmed,
        out.join(' '),
    );
}

// 2. Physical AltGraph click must not disarm into ControlLeft or wrap Control.
{
    const { input, sent } = makeInput();
    input._handleKeyDown(keyEvent('keydown', 'ControlLeft', 'Control', { ctrl: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true, alt: true, altGraph: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, ctrl: true, alt: true, altGraph: true }));
    const out = wire(sent);
    check(
        'AltGraph click does not emit ControlLeft before or around pointer packets',
        same(out, ['m,10,20,1,0', 'm,10,20,0,0']) && input._altGrArmed,
        out.join(' '),
    );
}

// 2b. AltGr from an engine without the AltGraph flag: ISO_Level3_Shift held, a click reporting Ctrl+Alt.
{
    const { input, sent } = makeInput();
    input._handleKeyDown(keyEvent('keydown', 'ControlLeft', 'Control', { ctrl: true }));
    now += 1;
    input._handleKeyDown(keyEvent('keydown', 'AltRight', 'Alt', { ctrl: true, alt: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true, alt: true }));
    const out = wire(sent);
    check(
        "AltGr's Ctrl+Alt without the AltGraph flag wraps no Control around the click",
        same(out, [`kd,${ISO_LEVEL3_SHIFT}`, 'm,10,20,1,0']),
        out.join(' '),
    );
}

// 3. Synthetic event without getModifierState must not throw.
{
    const { input, sent } = makeInput();
    input._handleKeyDown(keyEvent('keydown', 'ControlLeft', 'Control', { ctrl: true }));
    now += 10;
    let threw = false;
    try {
        input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true, omitGetModifierState: true }));
        input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, ctrl: true, omitGetModifierState: true }));
    } catch {
        threw = true;
    }
    const out = wire(sent);
    check(
        'event without getModifierState disarms deferred Control without throwing',
        !threw && same(out, [CONTROL_DOWN, 'm,10,20,1,0', 'm,10,20,0,0']),
        out.join(' '),
    );
}

// 4. Lost Control keydown: trusted primary click wraps Control momentarily and leaves plain click clean.
{
    const { input, sent } = makeInput();
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true, trusted: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, ctrl: true, trusted: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, trusted: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, trusted: true }));
    const out = wire(sent);
    check(
        'lost Control keydown wraps trusted primary click momentarily and leaves following plain click clean',
        same(out, [
            CONTROL_DOWN, 'm,10,20,1,0', CONTROL_UP,
            CONTROL_DOWN, 'm,10,20,0,0', CONTROL_UP,
            'm,10,20,1,0', 'm,10,20,0,0',
        ]) && Object.keys(input._keyDownList).length === 0,
        out.join(' '),
    );
}

// 5. Lost Shift keydown and lost Ctrl+Shift keydown (with shortcuts disabled).
{
    const { input, sent } = makeInput();
    input.setShortcutsEnabled(false);
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, shift: true, trusted: true }));
    now += 10;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, shift: true, trusted: true }));
    const shiftOut = wire(sent);
    check(
        'lost Shift keydown wraps trusted primary click momentarily',
        same(shiftOut, [SHIFT_DOWN, 'm,10,20,1,0', SHIFT_UP, SHIFT_DOWN, 'm,10,20,0,0', SHIFT_UP]),
        shiftOut.join(' '),
    );

    sent.length = 0;
    now += 10;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true, shift: true, trusted: true }));
    const bothOut = wire(sent);
    check(
        'lost Ctrl+Shift wraps and releases in reverse order',
        same(bothOut, [CONTROL_DOWN, SHIFT_DOWN, 'm,10,20,1,0', SHIFT_UP, CONTROL_UP]),
        bothOut.join(' '),
    );
}

// 6. Untrusted click, secondary click, and pen tap do not synthesize momentary modifiers.
{
    const { input, sent } = makeInput();
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true, trusted: false }));
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, ctrl: true, trusted: false }));
    const untrustedOut = wire(sent);
    check(
        'untrusted click does not wrap missing modifiers',
        same(untrustedOut, ['m,10,20,1,0', 'm,10,20,0,0']),
        untrustedOut.join(' '),
    );

    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 2, buttons: 2, ctrl: true, trusted: true }));
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 2, buttons: 0, ctrl: true, trusted: true }));
    const rightOut = wire(sent);
    check(
        'secondary button click does not wrap missing modifiers',
        same(rightOut, ['m,10,20,4,0', 'm,10,20,0,0']),
        rightOut.join(' '),
    );

    sent.length = 0;
    input.pen = true;
    input._handlePointerDown(pointerEvent('pointerdown', { button: 0, buttons: 1, ctrl: true, trusted: true, pen: true }));
    input._handlePointerUp(pointerEvent('pointerup', { button: 0, buttons: 0, ctrl: true, trusted: true, pen: true }));
    const penOnly = sent.every((m) => m.startsWith('pn,'));
    check(
        'pen pointer path stays on pn without momentary kd/ku wrapping',
        penOnly && sent.length === 2,
        sent.join(' '),
    );
}

// 7. Pointer-lock relative mode (m2) also wraps missing modifiers on trusted primary click.
{
    const { input, sent } = makeInput();
    lockedElement = standIn<Element>(element);
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, ctrl: true, trusted: true, movementX: 4, movementY: -2 }));
    const out = wire(sent);
    check(
        'pointer-lock m2 primary click wraps missing Control momentarily',
        same(out, [CONTROL_DOWN, 'm2,4,-2,1,0', CONTROL_UP]),
        out.join(' '),
    );
}

// 8. Lost Alt keydown holds Alt_L across press, drag motion, and release for primary, middle, and secondary buttons.
{
    const { input, sent } = makeInput();
    for (const [label, button, domButtons, mask] of [
        ['primary', 0, 1, 1],
        ['middle', 1, 4, 2],
        ['secondary', 2, 2, 4],
    ] as const) {
        sent.length = 0;
        input._mouseButtonMovement(pointerEvent('mousedown', { button, buttons: domButtons, alt: true, trusted: true }));
        now += 20;
        input._mouseButtonMovement(pointerEvent('mousemove', { button: 0, buttons: domButtons, alt: true, trusted: true, clientX: 30, clientY: 40 }));
        const heldDuringDrag = Object.values(input._keyDownList).includes(ALT_L);
        now += 20;
        input._mouseButtonMovement(pointerEvent('mouseup', { button, buttons: 0, alt: true, trusted: true, clientX: 30, clientY: 40 }));
        const out = wire(sent);
        check(
            `lost Alt keydown holds Alt_L across ${label} press, drag motion, and release`,
            heldDuringDrag &&
                same(out, [
                    ALT_DOWN, `m,10,20,${mask},0`,
                    `m,30,40,${mask},0`,
                    'm,30,40,0,0', ALT_UP,
                ]) && Object.keys(input._keyDownList).length === 0,
            out.join(' '),
        );
    }

    // Secondary button with Ctrl+Alt wraps only Alt_L (Control stays excluded on non-primary buttons).
    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 2, buttons: 2, ctrl: true, alt: true, trusted: true }));
    now += 20;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 2, buttons: 0, ctrl: true, alt: true, trusted: true }));
    const rightCtrlAlt = wire(sent);
    check(
        'lost Ctrl+Alt on secondary button wraps only Alt_L and not Control_L',
        same(rightCtrlAlt, [ALT_DOWN, 'm,10,20,4,0', 'm,10,20,0,0', ALT_UP]),
        rightCtrlAlt.join(' '),
    );

    // Mid-drag blur (releaseInput), physical Alt keyup, and Alt-up motion each release synthesized Alt_L cleanly.
    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, alt: true, trusted: true }));
    now += 20;
    input._mouseButtonMovement(pointerEvent('mousemove', { button: 0, buttons: 1, alt: true, trusted: true, clientX: 25, clientY: 35 }));
    input.releaseInput();
    const blurOut = wire(sent);
    check(
        'blur/releaseInput mid-drag releases synthesized Alt_L and pointer state',
        same(blurOut, [ALT_DOWN, 'm,10,20,1,0', 'm,25,35,1,0', ALT_UP, 'm,25,35,0,0']) &&
            Object.keys(input._keyDownList).length === 0 && input.buttonMask === 0,
        blurOut.join(' '),
    );

    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, alt: true, trusted: true }));
    now += 20;
    input._handleKeyUp(keyEvent('keyup', 'AltLeft', 'Alt', { alt: false }));
    now += 20;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, alt: false, trusted: true }));
    const keyupOut = wire(sent);
    check(
        'physical Alt keyup mid-drag releases synthesized Alt_L before mouseup',
        same(keyupOut, [ALT_DOWN, 'm,10,20,1,0', ALT_UP, 'm,10,20,0,0']) &&
            Object.keys(input._keyDownList).length === 0,
        keyupOut.join(' '),
    );

    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, alt: true, trusted: true }));
    now += 20;
    input._mouseButtonMovement(pointerEvent('mousemove', { button: 0, buttons: 1, alt: false, trusted: true, clientX: 30, clientY: 40 }));
    now += 20;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, alt: false, trusted: true, clientX: 30, clientY: 40 }));
    const altUpMoveOut = wire(sent);
    check(
        'motion reporting altKey=false mid-drag releases synthesized Alt_L',
        same(altUpMoveOut, [ALT_DOWN, 'm,10,20,1,0', ALT_UP, 'm,30,40,1,0', 'm,30,40,0,0']) &&
            Object.keys(input._keyDownList).length === 0,
        altUpMoveOut.join(' '),
    );

    // Drag crossing from another display (no mousedown seen) holds Alt_L while dragging and releases on mouseup.
    sent.length = 0;
    now += 20;
    input._mouseButtonMovement(pointerEvent('mousemove', { button: 0, buttons: 1, alt: true, trusted: true, clientX: 30, clientY: 40 }));
    now += 20;
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, alt: true, trusted: true, clientX: 30, clientY: 40 }));
    const crossDisplayDragOut = wire(sent);
    check(
        'drag entering display with altKey=true holds Alt_L until release',
        same(crossDisplayDragOut, [ALT_DOWN, 'm,30,40,1,0', 'm,30,40,0,0', ALT_UP]) &&
            Object.keys(input._keyDownList).length === 0,
        crossDisplayDragOut.join(' '),
    );

    // Back/forward button (button 3, mask 8), untrusted Alt click, and AltGraph do not wrap Alt_L.
    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 3, buttons: 8, alt: true, trusted: true }));
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 3, buttons: 0, alt: true, trusted: true }));
    const backOut = wire(sent);
    check(
        'back mouse button (mask 8) does not wrap Alt_L',
        same(backOut, ['m,10,20,8,0', 'm,10,20,0,0']),
        backOut.join(' '),
    );

    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 2, buttons: 2, alt: true, trusted: false }));
    const untrustedAlt = wire(sent);
    check(
        'untrusted secondary Alt click does not wrap Alt_L',
        same(untrustedAlt, ['m,10,20,4,0']),
        untrustedAlt.join(' '),
    );

    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 2, buttons: 2, alt: true, altGraph: true, trusted: true }));
    const altGrRight = wire(sent);
    check(
        'AltGraph secondary click does not wrap Alt_L',
        same(altGrRight, ['m,10,20,4,0']),
        altGrRight.join(' '),
    );
}

// 9. Already-held Alt or non-Alt level shift in _altKeysymByCode does not synthesize duplicate or spurious Alt_L.
{
    const { input, sent } = makeInput();
    input._handleKeyDown(keyEvent('keydown', 'AltLeft', 'Alt', { alt: true }));
    sent.length = 0;
    input._mouseButtonMovement(pointerEvent('mousedown', { button: 2, buttons: 2, alt: true, trusted: true }));
    input._mouseButtonMovement(pointerEvent('mouseup', { button: 2, buttons: 0, alt: true, trusted: true }));
    const heldOut = wire(sent);
    check(
        'held AltLeft click sends pointer packets without duplicate Alt_L wrapping',
        same(heldOut, ['m,10,20,4,0', 'm,10,20,0,0']),
        heldOut.join(' '),
    );

    // A non-Alt level shift (e.g., Mode_switch) held in _altKeysymByCode without AltGraph flag must not wrap Alt_L.
    const levelShift = makeInput();
    levelShift.input._altKeysymByCode.set('AltRight', MODE_SWITCH);
    levelShift.input._keyDownList['AltRight'] = MODE_SWITCH;
    levelShift.input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, alt: true, trusted: true }));
    const levelOut = wire(levelShift.sent);
    check(
        'non-Alt level shift in _altKeysymByCode does not wrap Alt_L',
        same(levelOut, ['m,10,20,1,0']),
        levelOut.join(' '),
    );
}

// 10. macOS Option is only wrapped as Alt_L when Input.macOptionAsAlt is enabled.
{
    try {
        const { input, sent } = makeInput();
        setMacPlatform();

        Input.macOptionAsAlt = false;
        input._mouseButtonMovement(pointerEvent('mousedown', { button: 0, buttons: 1, alt: true, trusted: true }));
        input._mouseButtonMovement(pointerEvent('mouseup', { button: 0, buttons: 0, alt: true, trusted: true }));
        const unmappedMac = wire(sent);
        check(
            'macOS Option click with macOptionAsAlt=false does not wrap Alt_L',
            same(unmappedMac, ['m,10,20,1,0', 'm,10,20,0,0']),
            unmappedMac.join(' '),
        );

        sent.length = 0;
        Input.macOptionAsAlt = true;
        input._mouseButtonMovement(pointerEvent('mousedown', { button: 2, buttons: 2, alt: true, trusted: true }));
        input._mouseButtonMovement(pointerEvent('mouseup', { button: 2, buttons: 0, alt: true, trusted: true }));
        const mappedMac = wire(sent);
        check(
            'macOS Option click with macOptionAsAlt=true holds Alt_L across press and release',
            same(mappedMac, [ALT_DOWN, 'm,10,20,4,0', 'm,10,20,0,0', ALT_UP]) &&
                Object.keys(input._keyDownList).length === 0,
            mappedMac.join(' '),
        );
    } finally {
        Input.macOptionAsAlt = false;
        setWindowsPlatform();
    }
}

process.exit(failed === 0 ? 0 : 1);
