/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Ordering of modifier keys and primary-button pointer events on Windows and
 * when modifier keydown events are lost before reaching the client (#757).
 *
 * On Windows, a physical `ControlLeft` keydown arms a 100 ms timer to
 * disambiguate `AltGr`. A fast Ctrl-click arriving before that timer expires
 * must disarm the timer and send `XK_Control_L` ahead of the pointer packet
 * rather than letting the click land without Control. When `ctrlKey` or
 * `shiftKey` is reported on a trusted primary-button transition whose keydown
 * never arrived, only that pointer packet is wrapped in momentary `kd`/`ku`
 * pairs so modifiers cannot stick after a missing keyup.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { type StandIn, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [pointer-chord] ${label}  ${String(detail)}`);
}

const CONTROL_L = 0xffe3;
const SHIFT_L = 0xffe1;
const CONTROL_DOWN = `kd,${CONTROL_L}`;
const CONTROL_UP = `ku,${CONTROL_L}`;
const SHIFT_DOWN = `kd,${SHIFT_L}`;
const SHIFT_UP = `ku,${SHIFT_L}`;

let now = 1000;
let nextTimerId = 1;
const timers = new Map<number, { fn: () => void; at: number }>();

Object.defineProperty(globalThis, 'performance', { value: { now: () => now }, configurable: true });
Object.assign(globalThis, {
    setTimeout: (fn: () => void, ms = 0): number => {
        const id = nextTimerId++;
        timers.set(id, { fn, at: now + ms });
        return id;
    },
    clearTimeout: (id: number): void => {
        timers.delete(id);
    },
    setInterval: () => 0,
    clearInterval: () => {},
});

/** Advances the fake clock and fires due timers in deadline order. */
function advance(ms: number): void {
    const target = now + ms;
    while (true) {
        let nextId: number | undefined;
        let nextAt = target + 1;
        for (const [id, entry] of timers) {
            if (entry.at <= target && entry.at < nextAt) {
                nextAt = entry.at;
                nextId = id;
            }
        }
        if (nextId === undefined) break;
        const entry = timers.get(nextId)!;
        timers.delete(nextId);
        now = entry.at;
        entry.fn();
    }
    now = target;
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

function makeInput(): { input: Input; sent: string[] } {
    timers.clear();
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
        clientX: 10,
        clientY: 20,
        screenX: 10,
        screenY: 20,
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
        'lost Ctrl+Shift wraps and releases in reverse order and notes momentary chord mods',
        same(bothOut, [CONTROL_DOWN, SHIFT_DOWN, 'm,10,20,1,0', SHIFT_UP, CONTROL_UP]) &&
            input._momentaryChordMods.has(CONTROL_L) && input._momentaryChordMods.has(SHIFT_L),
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

process.exit(failed === 0 ? 0 : 1);
