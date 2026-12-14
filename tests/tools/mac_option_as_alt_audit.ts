/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What macOS Option keys and Option chords put on the wire under
 * `mac_option_as_alt`. By default (off), Option stays a level-3 shift so
 * Option+key composes accented and special characters from the Mac layout.
 * Under `mac_option_as_alt` (on), left and right Option emit `Alt_L` and
 * `Alt_R` on Blink, Gecko, and WebKit alike, Option+letter chords (including
 * Unicode Hex Input, US Option glyphs, international ASCII Option symbols,
 * and Option dead keys such as Option+E) reach the session as Alt chords,
 * Command+Option stays distinct on `Super_L` + `Alt_L`, toggling the setting
 * live releases any held Option key, and non-Apple clients are unchanged.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { MAC_OPTION_AS_ALT_SPEC, resolveSpec } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import type { ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import { type StandIn, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [mac-option-as-alt] ${label}  ${String(detail)}`);
}

const ALT_L = 0xffe9;
const ALT_R = 0xffea;
const SUPER_L = 0xffeb;
const CONTROL_L = 0xffe3;
const MODE_SWITCH = 0xff7e;
const KEY_E = 'e'.codePointAt(0)!;
const KEY_F = 'f'.codePointAt(0)!;
const KEY_L = 'l'.codePointAt(0)!;
const KEY_Z = 'z'.codePointAt(0)!;
const KEY_5 = '5'.codePointAt(0)!;
const OMEGA = 0x07d9;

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

/** Stands the page on a platform and user agent. */
function setPlatform(platform: string, userAgent: string = 'Mozilla/5.0'): void {
    Object.defineProperty(globalThis, 'navigator', {
        value: { platform, userAgent, maxTouchPoints: 0 } satisfies StandIn<Navigator>,
        configurable: true, writable: true,
    });
}

/** Fields describing a synthetic keyboard event. */
interface KeyDesc {
    key: string;
    code: string;
    location?: number;
    keyCode?: number;
    alt?: boolean;
    altGraph?: boolean;
    ctrl?: boolean;
    meta?: boolean;
    shift?: boolean;
    composing?: boolean;
    trusted?: boolean;
}

/** Constructs a synthetic `KeyboardEvent` stand-in. */
function keyEvent(type: 'keydown' | 'keyup', d: KeyDesc): KeyboardEvent {
    const held: Record<string, boolean> = {
        Alt: !!d.alt,
        AltGraph: !!d.altGraph,
        Control: !!d.ctrl,
        Meta: !!d.meta,
        Shift: !!d.shift,
    };
    return standIn<KeyboardEvent>({
        type,
        key: d.key,
        code: d.code,
        location: d.location ?? 0,
        keyCode: d.keyCode ?? 0,
        altKey: !!d.alt,
        ctrlKey: !!d.ctrl,
        metaKey: !!d.meta,
        shiftKey: !!d.shift,
        isComposing: !!d.composing,
        isTrusted: d.trusted ?? true,
        repeat: false,
        timeStamp: now,
        target: element,
        getModifierState: (name: string) => held[name] === true,
        preventDefault() {},
        stopPropagation() {},
    });
}

/** Constructs a synthetic `CompositionEvent` stand-in. */
function compEvent(type: string, data: string): CompositionEvent {
    return standIn<CompositionEvent>({ type, data, target: element, preventDefault() {} });
}

/** Constructs a synthetic `InputEvent` stand-in for `textInput`. */
function textEvent(data: string): InputEvent {
    return standIn<InputEvent>({ type: 'textInput', data, target: element, preventDefault() {} });
}

/** Creates an `Input` instance with recording wire callback on a given platform and toggle state. */
function makeInput(platform: string, on: boolean, userAgent?: string): { input: Input; sent: string[] } {
    setPlatform(platform, userAgent);
    Input.macOptionAsAlt = on;
    Input.macCmdAsCtrl = true;
    const sent: string[] = [];
    const input = new Input(standIn<HTMLElement>(element), (msg: string) => sent.push(msg));
    return { input, sent };
}

// 1. Default off preserves macOS Option as level-3 composition (Option+Z -> Omega).
{
    const { input, sent } = makeInput('MacIntel', false);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Ω', code: 'KeyZ', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Ω', code: 'KeyZ', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1 }));
    check('default off keeps left Option as Mode_switch and composes Omega',
        sent[0] === `kd,${MODE_SWITCH}` && sent.includes(`kd,${OMEGA}`) && !sent.includes(`kd,${ALT_L}`),
        JSON.stringify(sent));
}

// 2. Blink macOS with Option as Alt: left/right Option press alone emit Alt_L / Alt_R.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1 }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltRight', location: 2, alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltRight', location: 2 }));
    check('Blink macOS left and right Option emit held Alt_L and Alt_R',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `ku,${ALT_L}`, `kd,${ALT_R}`, `ku,${ALT_R}`]),
        JSON.stringify(sent));
}

// 3. Gecko macOS with Option as Alt: AltGraph Option presses emit Alt_L / Alt_R, and Unicode Hex Input Option+f sends Alt_L + f.
{
    const { input, sent } = makeInput('MacIntel', true, 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10.15; rv:140.0) Gecko/20100101 Firefox/140.0');
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'AltGraph', code: 'AltLeft', location: 1, altGraph: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'f', code: 'KeyF', alt: true, altGraph: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'f', code: 'KeyF', alt: true, altGraph: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'AltGraph', code: 'AltLeft', location: 1 }));
    check('Gecko macOS Option+f sends Alt_L + f instead of AltGraph',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_F}`, `ku,${KEY_F}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 4. WebKit/Safari macOS reports Option as key:'Meta' + code:'AltLeft'/'AltRight'.
{
    const { input, sent } = makeInput('MacIntel', true, 'Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Safari/605.1.15');
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Meta', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'ƒ', code: 'KeyF', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'ƒ', code: 'KeyF', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Meta', code: 'AltLeft', location: 1 }));
    check('WebKit macOS Option (key Meta) remaps to Alt_L and US Option+f sends Alt_L + f',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_F}`, `ku,${KEY_F}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 5. Swallowed Option keydown on Gecko (AltGraph held before focus) still wraps Alt_L around f.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'f', code: 'KeyF', altGraph: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'f', code: 'KeyF', altGraph: true }));
    check('swallowed Gecko Option keydown still wraps Alt_L around Option+f',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_F}`, `ku,${ALT_L}`, `ku,${KEY_F}`]),
        JSON.stringify(sent));
}

// 6. International macOS ASCII Option glyphs (DE Option+L -> '@', Option+5 -> '[') recover base keysym.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: '@', code: 'KeyL', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: '@', code: 'KeyL', alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: '[', code: 'Digit5', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: '[', code: 'Digit5', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1 }));
    check('international macOS ASCII Option symbols recover base l and 5 keysyms',
        JSON.stringify(sent) === JSON.stringify([
            `kd,${ALT_L}`, `kd,${KEY_L}`, `ku,${KEY_L}`, `kd,${KEY_5}`, `ku,${KEY_5}`, `ku,${ALT_L}`,
        ]),
        JSON.stringify(sent));
}

// 7. Blink macOS Option dead key (Option+E): sends Alt_L + e and suppresses any following dead-key composition.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Dead', code: 'KeyE', keyCode: 229, alt: true }));
    now += 5;
    input._compositionStart(compEvent('compositionstart', ''));
    input._compositionUpdate(compEvent('compositionupdate', '´'));
    input._handleTextInput(textEvent('´'));
    input._compositionEnd(compEvent('compositionend', '´'));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1 }));
    check('Blink macOS Option+E dead key sends Alt_L + e with no accent leaked',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_E}`, `ku,${KEY_E}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 8. WebKit macOS Option dead key (composition starts before keydown): erases preedit and sends Alt_L + e.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Meta', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._compositionStart(compEvent('compositionstart', ''));
    input._compositionUpdate(compEvent('compositionupdate', '´'));
    input._handleKeyDown(keyEvent('keydown', { key: 'Dead', code: 'KeyE', keyCode: 229, alt: true, composing: true }));
    input._compositionEnd(compEvent('compositionend', '´'));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Meta', code: 'AltLeft', location: 1 }));
    check('WebKit macOS Option+E streams no pre-keydown accent and sends Alt_L + e',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_E}`, `ku,${KEY_E}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 8b. Blink, quick repeats: the next Option key arrives inside the open dead-key composition, which macOS commits and
// chains a new one after; neither the committed accent nor the chained one reaches the session, nor does Option+O's o
// slash typed into the open composition.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Dead', code: 'KeyE', keyCode: 229, alt: true }));
    input._compositionStart(compEvent('compositionstart', ''));
    input._compositionUpdate(compEvent('compositionupdate', '´'));
    input._handleKeyUp(keyEvent('keyup', { key: 'Dead', code: 'KeyE', keyCode: 229, alt: true }));
    now += 400;
    input._handleKeyDown(keyEvent('keydown', { key: 'Dead', code: 'KeyE', keyCode: 229, alt: true, composing: true }));
    input._compositionEnd(compEvent('compositionend', '´'));
    input._handleTextInput(textEvent('´'));
    now += 400;
    input._compositionStart(compEvent('compositionstart', ''));
    input._compositionUpdate(compEvent('compositionupdate', '´'));
    input._handleKeyUp(keyEvent('keyup', { key: 'Dead', code: 'KeyE', keyCode: 229, alt: true }));
    now += 400;
    input._handleKeyDown(keyEvent('keydown', { key: 'ø', code: 'KeyO', keyCode: 229, alt: true, composing: true }));
    input._compositionEnd(compEvent('compositionend', '´ø'));
    input._handleTextInput(textEvent('´ø'));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1 }));
    const KEY_O = 'o'.codePointAt(0)!;
    check('quick Option+E, Option+E, Option+O send three Alt chords and no accent or o slash',
        JSON.stringify(sent) === JSON.stringify([
            `kd,${ALT_L}`, `kd,${KEY_E}`, `ku,${KEY_E}`, `kd,${KEY_E}`, `ku,${KEY_E}`, `kd,${KEY_O}`, `ku,${KEY_O}`,
            `ku,${ALT_L}`,
        ]),
        JSON.stringify(sent));
}

// 8c. Unicode Hex Input gives Option+G no character: Blink reports it as an IME key or as an unidentified one, and
// either is Alt+g by position.
for (const keyCode of [229, 0]) {
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Unidentified', code: 'KeyG', keyCode, alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Unidentified', code: 'KeyG', keyCode, alt: true }));
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1 }));
    const KEY_G = 'g'.codePointAt(0)!;
    const want = [`kd,${ALT_L}`, `kd,${KEY_G}`, `ku,${KEY_G}`, `ku,${ALT_L}`];
    check(`Unicode Hex Input Option+G with no character (keyCode ${keyCode}) sends Alt_L + g`,
        JSON.stringify(sent) === JSON.stringify(want), JSON.stringify(sent));
}

// 9. Gecko macOS Option dead key (keyCode 0, not composing): sends Alt_L + e.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'AltGraph', code: 'AltLeft', location: 1, altGraph: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Dead', code: 'KeyE', keyCode: 0, alt: true, altGraph: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Dead', code: 'KeyE', keyCode: 0, alt: true, altGraph: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'AltGraph', code: 'AltLeft', location: 1 }));
    check('Gecko macOS Option+E dead key sends Alt_L + e',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_E}`, `ku,${KEY_E}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 9b. An IME composition starting just after an Option dead key's keyup is the user's own, not the dead key's.
{
    const { input } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'AltGraph', code: 'AltLeft', location: 1, altGraph: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Dead', code: 'KeyE', keyCode: 0, alt: true, altGraph: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Dead', code: 'KeyE', keyCode: 0, alt: true, altGraph: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'AltGraph', code: 'AltLeft', location: 1 }));
    now += 20;
    input._compositionStart(compEvent('compositionstart', ''));
    check('an IME composition right after an Option dead key is not suppressed',
        input._suppressDeadComposition === false, String(input._suppressDeadComposition));
}

// 10. Cmd+Option+Z with both macCmdAsCtrl and macOptionAsAlt keeps Command on Super_L without Alt_L collision.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Meta', code: 'MetaLeft', location: 1, meta: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, meta: true, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Ω', code: 'KeyZ', meta: true, alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1, meta: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Meta', code: 'MetaLeft', location: 1 }));
    check('Cmd+Option+Z sends Super_L + Alt_L + z without colliding on Alt_L',
        JSON.stringify(sent) === JSON.stringify([
            `kd,${SUPER_L}`, `kd,${ALT_L}`, `kd,${KEY_Z}`, `ku,${KEY_Z}`, `ku,${ALT_L}`, `ku,${SUPER_L}`,
        ]),
        JSON.stringify(sent));
}

// 11. Cmd+C with macCmdAsCtrl and macOptionAsAlt still swaps Command to Control_L.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Meta', code: 'MetaLeft', location: 1, meta: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'c', code: 'KeyC', meta: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Meta', code: 'MetaLeft', location: 1 }));
    const keyC = 'c'.codePointAt(0)!;
    check('Cmd+C still swaps Command to Control_L when Option sends Alt',
        JSON.stringify(sent) === JSON.stringify([
            `kd,${SUPER_L}`, `ku,${SUPER_L}`, `kd,${CONTROL_L}`, `kd,${keyC}`, `ku,${keyC}`, `ku,${CONTROL_L}`,
        ]),
        JSON.stringify(sent));
}

// 12. Live toggle releases any held Option key cleanly.
{
    const { input, sent } = makeInput('MacIntel', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    input.setMacOptionAsAlt(false);
    check('toggling setMacOptionAsAlt off releases held Alt_L',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 13. iPadOS hardware keyboard respects macOptionAsAlt too.
{
    const { input, sent } = makeInput('iPad', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Meta', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'ƒ', code: 'KeyF', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'ƒ', code: 'KeyF', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Meta', code: 'AltLeft', location: 1 }));
    check('iPadOS hardware keyboard honors macOptionAsAlt',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_F}`, `ku,${KEY_F}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 14. Non-Apple client (Linux) is unaffected.
{
    const { input, sent } = makeInput('Linux x86_64', true);
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'Alt', code: 'AltLeft', location: 1, alt: true }));
    now += 10;
    input._handleKeyDown(keyEvent('keydown', { key: 'f', code: 'KeyF', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'f', code: 'KeyF', alt: true }));
    now += 10;
    input._handleKeyUp(keyEvent('keyup', { key: 'Alt', code: 'AltLeft', location: 1 }));
    check('non-Apple client is unchanged',
        JSON.stringify(sent) === JSON.stringify([`kd,${ALT_L}`, `kd,${KEY_F}`, `ku,${KEY_F}`, `ku,${ALT_L}`]),
        JSON.stringify(sent));
}

// 15. A key at keyCode 229 under a Command that already stands for Control goes out with
// Control alone, as any other Command chord does.
{
    const { input, sent } = makeInput('MacIntel', false);
    const steps: [boolean, KeyDesc][] = [
        [true, { key: 'Meta', code: 'MetaLeft', location: 1, meta: true }],
        [true, { key: 'x', code: 'KeyX', meta: true }], [false, { key: 'x', code: 'KeyX', meta: true }],
        [true, { key: 'c', code: 'KeyC', keyCode: 229, meta: true }], [false, { key: 'c', code: 'KeyC', meta: true }],
        [false, { key: 'Meta', code: 'MetaLeft', location: 1 }]];
    for (const [down, d] of steps) {
        now += 10;
        if (down) input._handleKeyDown(keyEvent('keydown', d)); else input._handleKeyUp(keyEvent('keyup', d));
    }
    const keys = sent.filter((m) => /^k[du],/.test(m));
    check('a keyCode 229 key under Command as Control carries no Super',
        !keys.includes(`kd,${SUPER_L}`) && keys.includes(`kd,${CONTROL_L}`) && keys.includes('kd,99'), keys.join(' '));
}

// 16. Conditional settings spec ladder and propagation.
{
    const resolve = (stored: string | null, server: ServerSettingEntry): unknown => resolveSpec(
        MAC_OPTION_AS_ALT_SPEC, { mac_option_as_alt: server }, { macDesktop: true }, () => stored);

    check('default spec resolves to false when unset',
        resolve(null, { value: false }) === false);
    check("operator's value turns it on",
        resolve(null, { value: true, overridden: true }) === true);
    check('stored user choice overrides unlocked operator value',
        resolve('false', { value: true, overridden: true }) === false);
    check('locked server value wins over stored pick',
        resolve('true', { value: false, locked: true }) === false);

    const posted: unknown[] = [];
    MAC_OPTION_AS_ALT_SPEC.propagate!(true, {}, {
        postToCore: (msg: unknown) => posted.push(msg),
        postSetting: () => {},
    });
    check('a change propagates to the core as setMacOptionAsAlt',
        JSON.stringify(posted) === '[{"type":"setMacOptionAsAlt","value":true}]',
        JSON.stringify(posted));
}

if (failed > 0) {
    console.error(`FAIL  [mac-option-as-alt] ${failed} check(s) failed`);
    process.exit(1);
}
console.log('ALL CHECKS PASSED  [mac-option-as-alt]');
