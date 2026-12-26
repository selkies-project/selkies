/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Which keys the numeric pad sends. To a server that says it presses the pad's
 * own keys (`keypad_keys`, a Windows desktop) they go out as such, with Num Lock
 * on and off, so an Alt code arrives as one and a program tells the pad from
 * the main keys; to every other server, one of before that setting included,
 * they are the main keys with the same character. The exceptions: the keys whose
 * character the layout there would pick, a digit under Shift, and a Windows
 * page's Alt codes, whose character that Windows makes itself.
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
    console.log(`${ok ? 'PASS' : 'FAIL'}  [keypad-keys] ${label}  ${typeof detail === 'string' ? detail : JSON.stringify(detail)}`);
}

let now = 1000;
Object.defineProperty(globalThis, 'performance', { value: { now: () => now }, configurable: true });
Object.assign(globalThis, { setInterval: () => 0, clearInterval: () => {} });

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
    document: {
        createElement: () => ({ style: {}, getContext: () => ({}) }),
        body: { appendChild() {} },
        getElementById: () => null,
        pointerLockElement: null,
        activeElement: null,
    } satisfies StandIn<Document>,
});

/** A key as the browser names it: `key`, `code`, and its location. */
type Key = [key: string, code: string, location: number];

const LINUX = 'Linux x86_64', MAC = 'MacIntel', WINDOWS = 'Win32';
const SHIFT: Key = ['Shift', 'ShiftLeft', 1];
const ALT: Key = ['Alt', 'AltLeft', 1];
const digit = (n: number): Key => [String(n), `Numpad${n}`, 3];
const SHIFT_L = 0xffe1, ALT_L = 0xffe9, KP_0 = 0xffb0;

/** The pad's keys: the browser's key, the pad's keysym, the main key's. */
const NUM_LOCK_ON: Array<[Key, number, number]> = [
    ...Array.from({ length: 10 }, (_, n): [Key, number, number] => [digit(n), KP_0 + n, 0x30 + n]),
    [['*', 'NumpadMultiply', 3], 0xffaa, 0x2a], [['+', 'NumpadAdd', 3], 0xffab, 0x2b],
    [['-', 'NumpadSubtract', 3], 0xffad, 0x2d], [['/', 'NumpadDivide', 3], 0xffaf, 0x2f],
    [['Enter', 'NumpadEnter', 3], 0xff8d, 0xff0d],
];
const NUM_LOCK_OFF: Array<[Key, number, number]> = [
    [['Insert', 'Numpad0', 3], 0xff9e, 0xff63], [['End', 'Numpad1', 3], 0xff9c, 0xff57],
    [['ArrowDown', 'Numpad2', 3], 0xff99, 0xff54], [['PageDown', 'Numpad3', 3], 0xff9b, 0xff56],
    [['ArrowLeft', 'Numpad4', 3], 0xff96, 0xff51], [['Clear', 'Numpad5', 3], 0xff9d, 0xff0b],
    [['ArrowRight', 'Numpad6', 3], 0xff98, 0xff53], [['Home', 'Numpad7', 3], 0xff95, 0xff50],
    [['ArrowUp', 'Numpad8', 3], 0xff97, 0xff52], [['PageUp', 'Numpad9', 3], 0xff9a, 0xff55],
    [['Delete', 'NumpadDecimal', 3], 0xff9f, 0xffff],
];
/** The pad's keys that type what the page's layout has on them, wherever they arrive. */
const CHARACTERS: Array<[Key, number]> = [
    [['.', 'NumpadDecimal', 3], 0x2e], [[',', 'NumpadDecimal', 3], 0x2c], [['=', 'NumpadEqual', 3], 0x3d],
];

/** An input context of a page on `platform`, told `keypad` by its server, or nothing. */
function page(platform: string, keypad?: boolean): { tap: (key: Key, ...held: Key[]) => string[]; during: (key: Key, held: Key) => string[] } {
    Object.defineProperty(globalThis, 'navigator', {
        value: { platform, userAgent: 'Mozilla/5.0', maxTouchPoints: 0 } satisfies StandIn<Navigator>,
        configurable: true, writable: true,
    });
    const sent: string[] = [];
    const input = new Input(standIn<HTMLElement>(element), (msg: string) => sent.push(msg));
    if (keypad !== undefined) input.setKeypadKeys(keypad);
    const event = (type: 'keydown' | 'keyup', [key, code, location]: Key, held: Key[]): KeyboardEvent => {
        const has = (name: string): boolean => held.some(([k]) => k === name);
        now += 10;
        return standIn<KeyboardEvent>({
            type, key, code, location, keyCode: 0, isComposing: false, isTrusted: true, repeat: false, timeStamp: now, target: element,
            altKey: has('Alt'), ctrlKey: has('Control'), metaKey: has('Meta'), shiftKey: has('Shift'),
            getModifierState: has, preventDefault() {}, stopPropagation() {},
        });
    };
    return {
        /** Taps `key` with `held` down around it, and says what went out. */
        tap(key: Key, ...held: Key[]): string[] {
            sent.length = 0;
            held.forEach((k, at) => input._handleKeyDown(event('keydown', k, held.slice(0, at + 1))));
            input._handleKeyDown(event('keydown', key, held));
            input._handleKeyUp(event('keyup', key, held));
            held.forEach((k, at) => input._handleKeyUp(event('keyup', k, held.slice(at + 1))));
            return [...sent];
        },
        /** Holds `key` while `held` goes down and up, the key repeating under it and after it, and says what went out. */
        during(key: Key, held: Key): string[] {
            sent.length = 0;
            input._handleKeyDown(event('keydown', key, []));
            input._handleKeyDown(event('keydown', held, [held]));
            input._handleKeyDown(event('keydown', key, [held]));
            input._handleKeyUp(event('keyup', held, []));
            input._handleKeyDown(event('keydown', key, []));
            input._handleKeyUp(event('keyup', key, []));
            return [...sent];
        },
    };
}

const tapped = (keysym: number): string => `kd,${keysym} ku,${keysym}`;

for (const platform of [LINUX, MAC, WINDOWS]) {
    const own = page(platform, true), main = page(platform, false), before = page(platform);
    for (const [keys, state] of [[NUM_LOCK_ON, 'on'], [NUM_LOCK_OFF, 'off']] as const) {
        // A Mac's pad has no Num Lock, so no arrows on it.
        if (platform === MAC && state === 'off') continue;
        const wrong = keys.filter(([key, pad, plain]) => own.tap(key).join(' ') !== tapped(pad)
            || main.tap(key).join(' ') !== tapped(plain) || before.tap(key).join(' ') !== tapped(plain));
        check(`${platform}, Num Lock ${state}: the pad's own keys to a server that presses them, the main keys to any other`,
            wrong.length === 0, wrong.map(([key]) => [key[1], own.tap(key), main.tap(key)]));
    }
    const typed = CHARACTERS.filter(([key, plain]) => own.tap(key).join(' ') !== tapped(plain));
    check(`${platform}: the decimal key and = keep the character the page typed`, typed.length === 0, typed);
    const shifted = own.tap(digit(1), SHIFT);
    check(`${platform}: a digit under Shift is the main key`,
        shifted.join(' ') === `kd,${SHIFT_L} ${tapped(0x31)} ku,${SHIFT_L}`, shifted);
}

{
    const code = page(LINUX, true).tap(digit(8), ALT);
    check('Alt and a digit arrive as an Alt code', code.join(' ') === `kd,${ALT_L} ${tapped(KP_0 + 8)} ku,${ALT_L}`, code);
    Input.macOptionAsAlt = true;
    const mac = page(MAC, true).tap(digit(8), ALT);
    check("so do a Mac's Option sent as Alt and a digit", mac.join(' ') === `kd,${ALT_L} ${tapped(KP_0 + 8)} ku,${ALT_L}`, mac);
    const windows = page(WINDOWS, true).tap(digit(8), ALT);
    check('a Windows page leaves the Alt code to its own Windows', windows.includes('kd,56') && !windows.includes(`kd,${KP_0 + 8}`), windows);
}

for (const held of [SHIFT, ALT]) {
    const sent = page(held === ALT ? WINDOWS : LINUX, true).during(digit(4), held);
    const down = new Set(sent.filter((m) => m.startsWith('kd,')).map((m) => m.slice(3)));
    const left = [...down].filter((k) => sent.lastIndexOf(`ku,${k}`) < sent.lastIndexOf(`kd,${k}`));
    check(`a digit held while ${held[0]} goes down and up leaves no key down`,
        left.length === 0 && sent[0] === `kd,${KP_0 + 4}`, sent);
}

console.log(failed ? `\n[keypad-keys] ${failed} check(s) failed` : '\n[keypad-keys] OK');
process.exit(failed ? 1 : 0);
