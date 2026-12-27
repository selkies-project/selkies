/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the client puts on the wire for a modifier chord, under every engine that
 * describes the same physical keyboard differently. One physical action is
 * rendered as each engine reports it and driven through the real handler: the wire
 * has to come out identical, and equal to what the action means.
 *
 * The engines genuinely disagree about the Alt-position key. macOS Option is a
 * level-3 shift, and Gecko reports it as AltGraph, Blink only as altKey, WebKit as
 * a Meta key; a PC AltGr reports as AltGraph, or as Ctrl+Alt on an older engine.
 * Reading those flags to tell a level shift from a shortcut therefore gives a
 * different answer per browser, which is the defect this matrix exists to catch.
 *
 * They disagree about macOS Command too: WebKit and Gecko never deliver the keyup
 * of a key let go while Command is down, where Blink does (Safari 26, Firefox 157
 * and Chrome 154, measured from a HID keyboard).
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { type StandIn, bare, standIn } from './stand_in.ts';

/** An `Input` that records what it would send. */
type AuditedInput = Input & { sent: string[] };

/** The modifier flags an engine reports for the keys down. */
interface Flags {
    shift?: boolean;
    ctrl?: boolean;
    alt?: boolean;
    meta?: boolean;
    altGraph?: boolean;
    caps?: boolean;
}

/** What a step forces: a flag, or how the event came about. */
interface Forced extends Flags {
    replay?: boolean;
    physical?: boolean;
    repeat?: boolean;
    native?: boolean;
}

/** One physical step of an action: the key, the character the layout gives it, and what is forced. */
type Step = [action: 'down' | 'up' | 'lost', code: string, char?: string, forced?: Forced];

/** How one engine on one platform describes the keyboard. */
interface Engine {
    platform: string;
    ua: string;
    chrome: boolean;
    /** Whether its events are trusted; true where absent. */
    trusted?: boolean;
    /** The modifier codes it names differently. */
    key?: Record<string, string>;
    /** The modifier flags it reports for the codes physically down. */
    flags: (down: Set<string>) => Flags;
}

/** One physical action, the engines that can perform it, and the wire it means. */
interface Action {
    name: string;
    engines: string[];
    steps: Step[];
    wire: string;
}

/** What a recorded key event carried. */
interface KeyArg {
    key: string;
    code: string;
    keyCode?: number;
    alt?: boolean;
    ctrl?: boolean;
    meta?: boolean;
    composing?: boolean;
    /** An autorepeat of the key down before it. */
    repeat?: boolean;
    /** Shift held on the event, as `shiftKey` and `getModifierState('Shift')` report it. */
    shift?: boolean;
    /** The event's time stamp, where it repeats another's; its place in the steps where absent. */
    at?: number;
}

/** A step's text: a composition and a text input carry text, which a key step names as its key. */
const textOf = (arg: string | KeyArg): string => (typeof arg === 'string' ? arg : arg.key);

/** One recorded event of a composition: a key event, or the text of a composition or text event. */
type ComposeStep = ['keydown' | 'keypress' | 'keyup', KeyArg]
    | ['compositionstart' | 'compositionupdate' | 'compositionend' | 'textInput', string];

// A page with no body yet, which no interface of the DOM describes.
Object.assign(globalThis, {
    window: globalThis,
    document: { body: null, activeElement: null, fullscreenElement: null },
});

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [keyboard-chords] ${label}  ${String(detail)}`);
}

const MOD_CODES: Record<string, string> = {
    ShiftLeft: 'Shift', ShiftRight: 'Shift', ControlLeft: 'Control',
    ControlRight: 'Control', AltLeft: 'Alt', AltRight: 'Alt',
    MetaLeft: 'Meta', MetaRight: 'Meta',
};
const LOCATION: Record<string, number> = { ShiftLeft: 1, ShiftRight: 2, ControlLeft: 1, ControlRight: 2,
                   AltLeft: 1, AltRight: 2, MetaLeft: 1, MetaRight: 2 };
const held = (down: Set<string>, side: string): boolean => down.has(side + 'Left') || down.has(side + 'Right');

/**
 * How one engine on one platform describes the keyboard. `key` names the
 * modifier codes it reports differently, and `flags` turns the set of codes
 * physically down into the modifier flags it would report for them.
 */
const ENGINES: Record<string, Engine> = {
    'blink-mac': {
        platform: 'MacIntel', ua: 'Mozilla/5.0 (Macintosh) Chrome/151', chrome: true,
        // Option reaches Blink as optionKey, which it maps to kAltKey alone.
        flags: () => ({ altGraph: false }),
    },
    'gecko-mac': {
        platform: 'MacIntel', ua: 'Mozilla/5.0 (Macintosh) Gecko Firefox/140', chrome: false,
        flags: (down) => ({ altGraph: held(down, 'Alt') }),
    },
    'webkit-mac': {
        platform: 'MacIntel', ua: 'Mozilla/5.0 (Macintosh) Version/18 Safari/605', chrome: false,
        key: { AltLeft: 'Meta', AltRight: 'Meta' },
        flags: () => ({ altGraph: false }),
    },
    'blink-pc': {
        platform: 'Linux x86_64', ua: 'Mozilla/5.0 (X11; Linux) Chrome/151', chrome: true,
        key: { AltRight: 'AltGraph' },
        flags: (down) => ({ altGraph: down.has('AltRight'), alt: down.has('AltLeft') }),
    },
    'gecko-pc': {
        platform: 'Linux x86_64', ua: 'Mozilla/5.0 (X11; Linux) Gecko Firefox/140', chrome: false,
        key: { AltRight: 'AltGraph' },
        flags: (down) => ({ altGraph: down.has('AltRight'), alt: down.has('AltLeft') }),
    },
    'gecko-win': {
        platform: 'Win32', ua: 'Mozilla/5.0 (Windows NT 10.0; Win64; x64; rv:157.0) Gecko/20100101 Firefox/157.0', chrome: false,
        flags: (down) => ({ altGraph: down.has('AltRight') }),
    },
    'legacy-pc': {
        // Engines before the AltGraph flag reported AltGr as its Ctrl+Alt pair.
        platform: 'Win32', ua: 'Mozilla/5.0 (Windows NT) Chrome/60', chrome: true,
        key: { AltRight: 'AltGraph' },
        flags: (down) => ({ altGraph: down.has('AltRight'),
                            ctrl: down.has('ControlLeft') || down.has('AltRight'),
                            alt: down.has('AltLeft') || down.has('AltRight') }),
    },
    'soft-keyboard': {
        // The dashboards' on-screen modifiers: a constructed KeyboardEvent
        // naming the modifier it wants held, with no platform behind it.
        platform: 'MacIntel', ua: 'Mozilla/5.0 (Macintosh) Chrome/151', chrome: true,
        trusted: false, flags: () => ({ altGraph: false }),
    },
};

/** Stands the page on an engine's platform. */
function setPlatform(engine: Engine): void {
    Object.defineProperty(globalThis, 'navigator', {
        value: { platform: engine.platform, userAgent: engine.ua,
                 userAgentData: engine.chrome ? { brands: [{ brand: 'Google Chrome' }] } : undefined } satisfies StandIn<Navigator>,
        configurable: true, writable: true });
    Object.assign(globalThis, { chrome: (engine.chrome ? { runtime: {} } : undefined) satisfies Window['chrome'] });
}

/** An Input with only what the key handlers touch, capturing what it would send. */
function makeInput(): AuditedInput {
    const input = bare<AuditedInput>(Input);
    input.sent = [];
    input.send = (msg: string) => input.sent.push(msg);
    input._keyDownList = {};
    input._momentaryChordMods = new Set();
    input._momentaryChordModsTimer = null;
    input._altKeysymByCode = new Map();
    input._newestKey = null;
    input._keyRepeat = { writing: false, other: false, delay: null, interval: null };
    input._altGrArmed = false;
    input._altGrTimeout = null;
    input.isComposing = false;
    input.gamingMode = false;
    input._isSynth = false;
    input._EVENT_MARKER = '_GUAC_KEYBOARD_HANDLED_BY_0';
    input._startKeyHeartbeat = () => {};
    input._stopKeyHeartbeat = () => {};
    return input;
}

/**
 * Run one action under one engine and return the wire it produced.
 *
 * An action is physical: `['down'|'up'|'lost', code, character?, forced?]` steps,
 * with the character the layout produces for that key under the modifiers then
 * down; a `lost` key comes up with no event reaching the page. The engine
 * supplies everything else the browser would say about it; `forced` overrides a
 * flag, for a modifier whose own keydown never reached the page, or carries
 * `replay` for a step clipboard-sync re-dispatched, `physical` for a real
 * keypress among page-built ones, `repeat` for an autorepeat, and `native` for
 * an event on a control the dashboards keep native. `opts.synth` raises
 * synthetic mode, as the dashboards do while a soft modifier is held.
 */
function wire(engineName: string, steps: Step[], opts: { synth?: boolean } = {}): string {
    const engine = ENGINES[engineName];
    setPlatform(engine);
    const input = makeInput();
    input._isSynth = !!opts.synth;
    const down = new Set<string>();
    for (const [action, code, char, forced] of steps) {
        if (action === 'down') down.add(code); else down.delete(code);
        if (action === 'lost') continue;
        const { replay, physical, repeat, native, ...override } = forced || {};
        const flags: Flags = {
            shift: held(down, 'Shift'), ctrl: held(down, 'Control'),
            alt: held(down, 'Alt'), meta: held(down, 'Meta'),
            ...engine.flags(down), ...override,
        };
        const key = char !== undefined ? char
            : ((engine.key && engine.key[code]) || MOD_CODES[code] || code);
        const state: Record<string, boolean | undefined> = { Alt: flags.alt, Control: flags.ctrl, Meta: flags.meta,
                        Shift: flags.shift, AltGraph: flags.altGraph, CapsLock: flags.caps };
        const event: StandIn<KeyboardEvent> = {
            key, code, location: LOCATION[code] || 0, keyCode: 0, isComposing: false,
            timeStamp: 0, repeat: !!repeat,
            isTrusted: physical === true || (!replay && engine.trusted !== false),
            altKey: flags.alt, ctrlKey: flags.ctrl, metaKey: flags.meta, shiftKey: flags.shift,
            target: standIn<Element>({ classList: { contains: (name: string) => !!native && name === 'allow-native-input' },
                      parentElement: null }),
            getModifierState: (name: string) => !!state[name],
            preventDefault() {}, stopPropagation() {},
        };
        if (replay) event.__selkiesClipReplay = true;
        if (action === 'down') input._handleKeyDown(standIn<KeyboardEvent>(event));
        else input._handleKeyUp(standIn<KeyboardEvent>(event));
    }
    clearTimeout(input._momentaryChordModsTimer);
    return input.sent.join(' ');
}

const XK = { Alt_L: 65513, Mode_switch: 65406, ISO_Level3_Shift: 65027, Control_L: 65507,
             Control_R: 65508, Super_L: 65515, Meta_L: 65511, Omega: 0x7d9, lstroke: 435,
             Tab: 65289, Left: 65361, BackSpace: 65288, Escape: 65307, Return: 65293 };

/**
 * One physical action, the engines that can perform it, and the wire it means.
 * Every engine listed has to produce that same wire, whatever it calls Option.
 */
const ACTIONS: Action[] = [
    // -- macOS: Option is the layout's level-3 shift, and the client sends it
    // -- as one, so a chord that produced a character carries the character.
    { name: 'Option+Z types the omega it produced',
      engines: ['blink-mac', 'gecko-mac', 'webkit-mac'],
      steps: [['down', 'AltLeft'], ['down', 'KeyZ', 'Ω'], ['up', 'KeyZ', 'Ω'], ['up', 'AltLeft']],
      wire: `kd,LEVEL3 kd,${XK.Omega} ku,${XK.Omega} ku,LEVEL3` },
    { name: 'right Option+Z types it too, past the momentary shift',
      engines: ['blink-mac', 'gecko-mac'],
      steps: [['down', 'AltRight'], ['down', 'KeyZ', 'Ω'], ['up', 'KeyZ', 'Ω'], ['up', 'AltRight']],
      wire: `kd,${XK.ISO_Level3_Shift} ku,${XK.ISO_Level3_Shift} kd,${XK.Omega} ku,${XK.Omega}` },
    { name: 'Option+L types the @ a German layout puts there',
      engines: ['blink-mac', 'gecko-mac', 'webkit-mac'],
      steps: [['down', 'AltLeft'], ['down', 'KeyL', '@'], ['up', 'KeyL', '@'], ['up', 'AltLeft']],
      wire: 'kd,LEVEL3 kd,64 ku,64 ku,LEVEL3' },
    { name: 'Shift+Option+Z types its own character, with no Shift on the wire',
      engines: ['blink-mac', 'gecko-mac'],
      steps: [['down', 'ShiftLeft'], ['down', 'AltLeft'], ['down', 'KeyZ', '¸']],
      wire: 'kd,65505 kd,LEVEL3 kd,184' },
    // -- macOS: Option over a key that produced no character is a shortcut, and
    // -- Command or Control makes one of any chord.
    { name: 'Option+Tab stays Alt+Tab',
      engines: ['blink-mac', 'gecko-mac', 'webkit-mac'],
      steps: [['down', 'AltLeft'], ['down', 'Tab']],
      wire: `kd,LEVEL3 kd,${XK.Alt_L} kd,${XK.Tab} ku,${XK.Alt_L}` },
    { name: 'Option+ArrowLeft stays Alt+Left',
      engines: ['blink-mac', 'gecko-mac'],
      steps: [['down', 'AltLeft'], ['down', 'ArrowLeft']],
      wire: `kd,LEVEL3 kd,${XK.Alt_L} kd,${XK.Left} ku,${XK.Alt_L}` },
    { name: 'Cmd+Option+Z is a shortcut on the physical key, and a tap since Command can lose the keyup',
      engines: ['blink-mac', 'gecko-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'AltLeft'], ['down', 'KeyZ', 'Ω']],
      wire: `kd,${XK.Alt_L} kd,LEVEL3 kd,${XK.Super_L} kd,122 ku,122 ku,${XK.Super_L}` },
    { name: 'Ctrl+Option+X is a shortcut on the physical key',
      engines: ['blink-mac', 'gecko-mac'],
      steps: [['down', 'ControlLeft'], ['down', 'AltLeft'], ['down', 'KeyX', '≈']],
      wire: `kd,${XK.Control_L} kd,LEVEL3 kd,${XK.Alt_L} kd,120 ku,${XK.Alt_L}` },
    { name: 'Cmd+C reaches the server as a tap of its Ctrl chord',
      engines: ['blink-mac', 'gecko-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'KeyC', 'c']],
      wire: `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,99 ku,99` },
    // -- macOS Command: under WebKit and Gecko a key let go while it is down is
    // -- lost, so a key pressed under it goes out as a tap on every engine, and
    // -- Spotlight can take Command's own keyup as it opens.
    { name: 'Cmd+A then Cmd+C keeps the Control Command stands for',
      engines: ['blink-mac', 'webkit-mac', 'gecko-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'KeyA', 'a'], ['lost', 'KeyA'],
              ['down', 'KeyC', 'c'], ['lost', 'KeyC'], ['up', 'MetaLeft']],
      wire: `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,97 ku,97 kd,99 ku,99 ku,${XK.Control_L}` },
    { name: 'Cmd+A then Cmd+C keeps it where the keyups arrive',
      engines: ['blink-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'KeyA', 'a'], ['up', 'KeyA', 'a'],
              ['down', 'KeyC', 'c'], ['up', 'KeyC', 'c'], ['up', 'MetaLeft']],
      wire: `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,97 ku,97 kd,99 ku,99 ku,${XK.Control_L}` },
    { name: 'a held Cmd+Backspace keeps its Control and taps once per autorepeat',
      engines: ['blink-mac', 'webkit-mac', 'gecko-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'Backspace'],
              ['down', 'Backspace', undefined, { repeat: true }]],
      wire: `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,${XK.BackSpace} ku,${XK.BackSpace} `
          + `kd,${XK.BackSpace} ku,${XK.BackSpace}` },
    { name: 'a space rolled into Cmd+Space lets go at the next key once Spotlight took Command',
      engines: ['blink-mac', 'webkit-mac', 'gecko-mac'],
      steps: [['down', 'Space', ' '], ['down', 'MetaLeft'], ['lost', 'Space'], ['lost', 'MetaLeft'],
              ['down', 'Escape']],
      wire: `kd,32 kd,${XK.Alt_L} ku,${XK.Alt_L} ku,32 kd,${XK.Escape}` },
    { name: 'so does the Control of a Cmd+Return before it, whose Return was a tap',
      engines: ['blink-mac', 'webkit-mac', 'gecko-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'Enter'], ['lost', 'Enter'], ['lost', 'MetaLeft'],
              ['down', 'Escape']],
      wire: `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,${XK.Return} ku,${XK.Return} `
          + `ku,${XK.Control_L} kd,${XK.Escape}` },
    { name: 'and the next Command press lets go of it as well',
      engines: ['blink-mac', 'webkit-mac', 'gecko-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'Enter'], ['lost', 'Enter'], ['lost', 'MetaLeft'],
              ['down', 'MetaLeft']],
      wire: `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,${XK.Return} ku,${XK.Return} `
          + `ku,${XK.Control_L} kd,${XK.Alt_L}` },
    { name: 'Cmd+C with Command held from before the page had the keyboard is still the Ctrl chord',
      engines: ['gecko-mac'],
      steps: [['down', 'KeyC', 'c', { meta: true }], ['up', 'KeyC', 'c', { meta: true }], ['up', 'MetaLeft']],
      wire: `kd,${XK.Control_L} kd,99 ku,99 ku,${XK.Control_L}` },
    { name: 'and with its keyup lost, Command\'s own keyup lets go of both',
      engines: ['blink-mac', 'webkit-mac', 'gecko-mac'],
      steps: [['down', 'KeyC', 'c', { meta: true }], ['lost', 'KeyC'], ['up', 'MetaLeft']],
      wire: `kd,${XK.Control_L} kd,99 ku,99 ku,${XK.Control_L}` },
    { name: 'Cmd+Backspace pressed twice deletes twice',
      engines: ['blink-mac', 'webkit-mac', 'gecko-mac'],
      steps: [['down', 'MetaLeft'], ['down', 'Backspace'], ['lost', 'Backspace'],
              ['down', 'Backspace'], ['lost', 'Backspace'], ['up', 'MetaLeft']],
      wire: `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,${XK.BackSpace} ku,${XK.BackSpace} `
          + `kd,${XK.BackSpace} ku,${XK.BackSpace} ku,${XK.Control_L}` },
    // -- Anywhere: a key pressed again with no keyup between them was let go,
    // -- and its autorepeat is not a press.
    { name: 'a key pressed again with no keyup between goes down again',
      engines: ['blink-mac', 'gecko-mac', 'webkit-mac', 'blink-pc', 'gecko-pc'],
      steps: [['down', 'Space', ' '], ['lost', 'Space'], ['down', 'Space', ' '], ['up', 'Space', ' ']],
      wire: 'kd,32 ku,32 kd,32 ku,32' },
    { name: 'the Play/Pause media key goes out as XF86AudioPlay',
      engines: ['blink-mac', 'gecko-mac', 'webkit-mac', 'blink-pc', 'gecko-pc'],
      steps: [['down', 'MediaPlayPause'], ['up', 'MediaPlayPause']],
      wire: 'kd,269025044 ku,269025044' },
    { name: 'a held key\'s autorepeat stays one press',
      engines: ['blink-mac', 'gecko-mac', 'webkit-mac', 'blink-pc', 'gecko-pc'],
      steps: [['down', 'Space', ' '], ['down', 'Space', ' ', { repeat: true }], ['up', 'Space', ' ']],
      wire: 'kd,32 ku,32' },
    // -- A key the stream holds is let go wherever focus has moved meanwhile.
    { name: 'a key let go in a dashboard field is released, and typing there is not sent',
      engines: ['blink-mac', 'gecko-mac', 'webkit-mac', 'blink-pc', 'gecko-pc'],
      steps: [['down', 'KeyW', 'w'], ['up', 'KeyW', 'w', { native: true }],
              ['down', 'KeyQ', 'q', { native: true }], ['up', 'KeyQ', 'q', { native: true }]],
      wire: 'kd,119 ku,119' },
    // -- PC: AltGr is the level-3 shift and Alt is the action modifier, whether
    // -- or not the engine has an AltGraph flag to say so.
    { name: 'AltGr+L types the Polish l-stroke',
      engines: ['blink-pc', 'gecko-pc', 'legacy-pc'],
      steps: [['down', 'AltRight'], ['down', 'KeyL', 'ł'], ['up', 'KeyL', 'ł'], ['up', 'AltRight']],
      wire: `kd,${XK.ISO_Level3_Shift} kd,${XK.lstroke} ku,${XK.lstroke} ku,${XK.ISO_Level3_Shift}` },
    { name: 'Alt over a Russian layout still names the positional shortcut',
      engines: ['blink-pc', 'gecko-pc'],
      steps: [['down', 'AltLeft'], ['down', 'KeyZ', 'я']],
      wire: `kd,${XK.Alt_L} kd,122` },
    { name: 'Ctrl over a Russian layout still names the positional shortcut',
      engines: ['blink-pc', 'gecko-pc', 'legacy-pc'],
      steps: [['down', 'ControlLeft'], ['down', 'KeyZ', 'я']],
      wire: `kd,${XK.Control_L} kd,122` },
    { name: 'Alt+F stays Alt+F',
      engines: ['blink-pc', 'gecko-pc', 'legacy-pc'],
      steps: [['down', 'AltLeft'], ['down', 'KeyF', 'f']],
      wire: `kd,${XK.Alt_L} kd,102` },
    { name: 'a right Option reported as a Meta key still types its character',
      engines: ['webkit-mac'],
      steps: [['down', 'AltRight'], ['down', 'KeyZ', 'Ω'], ['up', 'KeyZ', 'Ω'], ['up', 'AltRight']],
      wire: `kd,65512 kd,${XK.Omega} ku,${XK.Omega} ku,65512` },
    { name: 'a right Alt with no AltGr on it names the shortcut',
      engines: ['blink-pc', 'gecko-pc'],
      steps: [['down', 'AltRight', 'Alt', { altGraph: false, alt: true }],
              ['down', 'KeyF', 'f', { altGraph: false, alt: true }]],
      wire: 'kd,65514 kd,102' },
    { name: 'the right Shift and Meta hold their own side',
      engines: ['blink-pc', 'gecko-pc'],
      steps: [['down', 'ShiftRight'], ['down', 'MetaRight'], ['down', 'KeyA', 'A']],
      wire: 'kd,65506 kd,65516 kd,65' },
    { name: 'the right Control names the shortcut its own side does',
      engines: ['blink-pc', 'gecko-pc'],
      steps: [['down', 'ControlRight'], ['down', 'KeyZ', 'я']],
      wire: `kd,${XK.Control_R} kd,122` },
    // -- A page-built event names the modifier it wants held, with no platform
    // -- remap over it: the on-screen Alt is Alt even on a macOS client.
    { name: 'the on-screen Alt holds Alt, not the platform level-3 shift',
      engines: ['soft-keyboard'],
      steps: [['down', 'AltLeft'], ['down', 'KeyA', 'a']],
      wire: `kd,${XK.Alt_L} kd,97` },
    { name: 'the on-screen Meta holds Super',
      engines: ['soft-keyboard'],
      steps: [['down', 'MetaLeft'], ['down', 'KeyA', 'a']],
      wire: `kd,${XK.Super_L} kd,97` },
];

// The left Option is Mode_switch and a PC AltGr is ISO_Level3_Shift; both are
// the level-3 shift, and which one an action gets is the platform's business.
const LEVEL3: Record<string, number | undefined> = { 'blink-mac': XK.Mode_switch, 'gecko-mac': XK.Mode_switch,
                 'webkit-mac': XK.Meta_L };

for (const action of ACTIONS) {
    const seen = new Map<string, string>();
    for (const engine of action.engines) {
        seen.set(engine, wire(engine, action.steps));
    }
    const want = action.engines.map((e): [string, string] =>
        [e, action.wire.replaceAll('LEVEL3', String(LEVEL3[e] ?? XK.ISO_Level3_Shift))]);
    const wrong = want.filter(([e, w]) => seen.get(e) !== w);
    check(action.name, wrong.length === 0,
          wrong.map(([e, w]) => `${e}: ${seen.get(e)} != ${w}`).join(' | '));
}

// The same physical action reaches the server the same way whatever the browser
// calls the Alt-position key, which is the invariant the flags cannot hold up.
for (const action of ACTIONS) {
    const platforms = new Map<string, Array<[string, string]>>();
    for (const engine of action.engines) {
        const family = engine.split('-')[1];
        if (!platforms.has(family)) platforms.set(family, []);
        platforms.get(family)!.push([engine, wire(engine, action.steps)]);
    }
    for (const [family, runs] of platforms) {
        if (runs.length < 2) continue;
        // The macOS engines differ only in which keysym they name Option with.
        const normal = runs.map(([e, w]): [string, string] =>
            [e, w.replaceAll(String(LEVEL3[e] ?? XK.ISO_Level3_Shift), 'LEVEL3')]);
        const agreed = normal.every(([, w]) => w === normal[0][1]);
        check(`${family} engines agree on '${action.name}'`, agreed,
              agreed ? '' : normal.map(([e, w]) => `${e}: ${w}`).join(' | '));
    }
}

// A modifier whose keydown never reached the page (an IME or an OS grab took
// it) leaves nothing resolved for the Alt-position key, so only the engine's
// own AltGraph can still say the chord picked its character.
const swallowedAltGr = wire('blink-pc', [['down', 'KeyL', 'ł', { altGraph: true }]]);
check('an AltGr whose keydown was swallowed still types its character',
      swallowedAltGr === `kd,${XK.lstroke}`, swallowedAltGr);

const swallowedAlt = wire('blink-mac', [['down', 'KeyZ', 'Ω', { alt: true }]]);
check('an Alt whose keydown was swallowed still names the shortcut',
      swallowedAlt === `kd,${XK.Alt_L} kd,122 ku,${XK.Alt_L}`, swallowedAlt);

// A Control the page never saw go down is held by nothing, so only its flag
// says the chord is a shortcut rather than the character Option composed.
const swallowedCtrl = wire('blink-mac',
    [['down', 'AltLeft'], ['down', 'KeyX', '≈', { ctrl: true }]]);
check('a Control whose keydown was swallowed still names the shortcut',
      swallowedCtrl === `kd,${XK.Mode_switch} kd,${XK.Control_L} kd,${XK.Alt_L} kd,120 `
                     + `ku,${XK.Alt_L} ku,${XK.Control_L}`, swallowedCtrl);

// clipboard-sync holds a paste chord while a transfer is in flight and
// re-dispatches it after, so the replay is the physical key, deferred.
const paste: Step[] = [['down', 'MetaLeft'], ['down', 'KeyV', 'v'], ['up', 'KeyV', 'v']];
const replayed: Step[] = [['down', 'MetaLeft'], ['down', 'KeyV', 'v', { replay: true }],
                  ['up', 'KeyV', 'v', { replay: true }]];
const replayedPaste = wire('blink-mac', replayed);
const physicalPaste = wire('blink-mac', paste);
check('a held paste replays as the physical key it was', replayedPaste === physicalPaste,
      replayedPaste === physicalPaste ? physicalPaste : `${replayedPaste} != ${physicalPaste}`);

// A soft modifier button raises synthetic mode, and a physical key pressed
// under it reports no modifier of its own: healing on that would release the
// modifier the user is holding on screen, breaking the chord.
const softHeld = wire('soft-keyboard',
    [['down', 'ControlLeft'], ['down', 'KeyC', 'c', { physical: true, ctrl: false }]],
    { synth: true });
check('a soft modifier survives a physical key pressed under it',
      softHeld === `kd,${XK.Control_L} kd,99`, softHeld);

// macOS Command: remapped to Control by default, and sent as the Super it is
// when the session's window manager wants that modifier for itself.
const cmdChord: Step[] = [['down', 'MetaLeft'], ['down', 'KeyC', 'c']];
const asCtrl = wire('blink-mac', cmdChord);
check('Cmd+C reaches the server as its Ctrl chord while the setting is on',
      asCtrl === `kd,${XK.Alt_L} ku,${XK.Alt_L} kd,${XK.Control_L} kd,99 ku,99`, asCtrl);
Input.macCmdAsCtrl = false;
try {
    const asSuper = wire('blink-mac', cmdChord);
    check('Cmd+C reaches it as Super with the setting off',
          asSuper === `kd,${XK.Super_L} kd,99 ku,99`, asSuper);
    const cmdReturn = wire('blink-mac', [['down', 'MetaLeft'], ['down', 'Enter']]);
    check('Cmd+Return keeps Super too, which is what a Super-modifier session binds',
          cmdReturn === `kd,${XK.Super_L} kd,65293 ku,65293`, cmdReturn);
} finally {
    Input.macCmdAsCtrl = true;
}
const restored = wire('blink-mac', cmdChord);
check('the setting back on restores the Ctrl chord',
      restored === asCtrl, restored);

// Caps Lock is not sent; the case comes from the key. With Caps Lock on,
// Chrome on Linux (159, X11) reports the French e-acute key as é on keydown
// and É on keypress, and types É. The same goes for ù, è, ç, and à, and for
// q and AltGr+o (ø) under the xkb option caps:internal_nocancel. Firefox
// reports É. Chrome reports µ as µ and types µ.
const CAPS = { caps: true };
ENGINES['blink-cros'] = { ...ENGINES['blink-pc'], ua: 'Mozilla/5.0 (X11; CrOS x86_64) Chrome/151' };
const tap = (engine: string, code: string, char: string, forced?: Forced): string =>
    wire(engine, [['down', code, char, forced], ['up', code, char, forced]]);
let caps = tap('blink-pc', 'Digit2', 'é', CAPS);
check('Caps Lock and the e-acute key in Chrome on Linux type the capital and let it go',
      caps === 'kd,201 ku,201', caps);
caps = tap('blink-pc', 'Quote', 'ù', CAPS);
check('so do Caps Lock and the u-grave key', caps === 'kd,217 ku,217', caps);
caps = tap('blink-pc', 'KeyA', 'q', CAPS);
check('and Caps Lock and q where Chrome reports q, as under caps:internal_nocancel', caps === 'kd,81 ku,81', caps);
caps = wire('blink-pc', [['down', 'Digit2', 'é', CAPS], ['down', 'Digit2', 'é', { ...CAPS, repeat: true }],
                         ['up', 'Digit2', 'é', CAPS]]);
check('a held e-acute key sends its capital once and lets it go', caps === 'kd,201 ku,201', caps);
caps = tap('gecko-pc', 'Digit2', 'É', CAPS);
check('Firefox, which reports the capital, types the same', caps === 'kd,201 ku,201', caps);
caps = tap('blink-pc', 'Digit2', 'é');
check('without Caps Lock the e-acute key types e-acute', caps === 'kd,233 ku,233', caps);
caps = wire('blink-pc', [['down', 'ShiftLeft', undefined, CAPS], ['down', 'KeyA', 'q', CAPS],
                         ['up', 'KeyA', 'q', CAPS], ['up', 'ShiftLeft', undefined, CAPS]]);
check('Shift with Caps Lock types the lower case Chrome reports, as Linux does',
      caps === 'kd,65505 kd,113 ku,113 ku,65505', caps);
caps = wire('blink-pc', [['down', 'AltRight', undefined, CAPS], ['down', 'KeyM', 'µ', CAPS],
                         ['up', 'KeyM', 'µ', CAPS], ['up', 'AltRight', undefined, CAPS]]);
check('AltGr+M types µ, not the Greek capital Mu', caps.includes('kd,181 ku,181'), caps);
caps = tap('blink-mac', 'Digit2', 'é', CAPS);
check('Chrome on macOS types the key as reported', caps === 'kd,233 ku,233', caps);
caps = tap('blink-cros', 'Digit2', 'É', CAPS);
check('so does ChromeOS, whose keydown reports the capital itself', caps === 'kd,201 ku,201', caps);
const ctrlE: Step[] = [['down', 'ControlLeft'], ['down', 'Digit2', 'é'], ['up', 'Digit2', 'é'], ['up', 'ControlLeft']];
const ctrlEOff = wire('blink-pc', ctrlE);
const ctrlEOn = wire('blink-pc', ctrlE.map(([a, c, k, f]): Step => [a, c, k, { ...f, ...CAPS }]));
check('a Ctrl chord is sent the same with Caps Lock on', ctrlEOn === ctrlEOff, `${ctrlEOn} / ${ctrlEOff}`);
for (const mod of ['ControlLeft', 'AltLeft', 'MetaLeft']) {
    const chord: Step[] = [['down', mod], ['down', 'KeyA', 'q'], ['up', 'KeyA', 'q'], ['up', mod]];
    const off = wire('blink-pc', chord);
    const on = wire('blink-pc', chord.map(([a, c, k, f]): Step => [a, c, k, { ...f, ...CAPS }]));
    check(`${mod}+q is sent the same with Caps Lock on where Chrome reports q`, on === off, `${on} / ${off}`);
}
caps = wire('blink-pc', [['down', 'AltRight', undefined, CAPS], ['down', 'KeyO', 'ø', CAPS],
                         ['up', 'KeyO', 'ø', CAPS], ['up', 'AltRight', undefined, CAPS]]);
check('AltGr+o types the capital where Chrome reports ø, as under caps:internal_nocancel',
      caps.includes('kd,216 ku,216'), caps);

// macOS dead keys: Option+E then E types an e-acute. The steps are the events
// Chrome 154 and Safari 26 were recorded delivering for it from a HID keyboard,
// in their order: Blink's dead keydown comes before the composition it starts,
// and WebKit commits the letter with no update before it and then reports the
// keydown.
const DEAD_KEY: Record<string, ComposeStep[]> = {
    'blink-mac': [
        ['keydown', { key: 'Alt', code: 'AltLeft', alt: true }],
        ['keydown', { key: 'Dead', code: 'KeyE', alt: true, keyCode: 229 }],
        ['compositionstart', ''], ['compositionupdate', '´'],
        ['keyup', { key: 'Dead', code: 'KeyE', alt: true, composing: true }],
        ['keyup', { key: 'Alt', code: 'AltLeft', composing: true }],
        ['keydown', { key: 'é', code: 'KeyE', keyCode: 229, composing: true }],
        ['compositionupdate', 'é'], ['textInput', 'é'], ['compositionend', 'é'],
        ['keyup', { key: 'e', code: 'KeyE' }],
    ],
    'webkit-mac': [
        ['keydown', { key: 'Alt', code: 'AltLeft', alt: true }],
        ['compositionstart', ''], ['compositionupdate', '´'],
        ['keydown', { key: 'Dead', code: 'KeyE', alt: true, keyCode: 229, composing: true }],
        ['keyup', { key: '´', code: 'KeyE', alt: true, composing: true }],
        ['keyup', { key: 'Alt', code: 'AltLeft', composing: true }],
        ['textInput', 'é'], ['compositionend', 'é'],
        ['keydown', { key: 'é', code: 'KeyE', keyCode: 229 }],
        ['keyup', { key: 'e', code: 'KeyE' }],
    ],
};

/** Runs recorded key and composition events through the handlers and returns the wire. */
async function compose(engineName: string, steps: ComposeStep[]): Promise<string[]> {
    setPlatform(ENGINES[engineName]);
    const input = makeInput();
    input.compositionString = '';
    input._lastTextInputCommit = null;
    input._pendingChord = null;
    input._chordKeySent = false;
    input._clearCompositionHostSoon = () => {};
    input._afterDeadKey = false;
    const target = standIn<Element>({ classList: { contains: () => false }, parentElement: null });
    let canceled = false;
    for (const [i, [type, arg]] of steps.entries()) {
        const base = { type, target, isTrusted: true, timeStamp: i, preventDefault() { if (type === 'keydown') canceled = true; }, stopPropagation() {} };
        if (type === 'keydown') canceled = false;
        // No keypress follows a canceled keydown.
        if (type === 'keypress' && canceled) continue;
        if (type === 'keydown' || type === 'keypress' || type === 'keyup') {
            const event = standIn<KeyboardEvent>({ ...base, key: arg.key, code: arg.code, location: LOCATION[arg.code] || 0,
                            keyCode: arg.keyCode || 0, isComposing: !!arg.composing, repeat: !!arg.repeat,
                            timeStamp: arg.at ?? i,
                            altKey: !!arg.alt, ctrlKey: !!arg.ctrl, metaKey: !!arg.meta, shiftKey: !!arg.shift,
                            getModifierState: (name: string) => (name === 'Alt' && !!arg.alt) || (name === 'Control' && !!arg.ctrl) || (name === 'Meta' && !!arg.meta) || (name === 'Shift' && !!arg.shift) });
            if (type === 'keydown') input._handleKeyDown(event);
            else if (type === 'keypress') input._handleKeyPress(event);
            else input._handleKeyUp(event);
        } else if (type === 'compositionstart') input._compositionStart(standIn<CompositionEvent>({ ...base, data: textOf(arg) }));
        else if (type === 'compositionupdate') input._compositionUpdate(standIn<CompositionEvent>({ ...base, data: textOf(arg) }));
        else if (type === 'compositionend') input._compositionEnd(standIn<CompositionEvent>({ ...base, data: textOf(arg) }));
        else input._handleTextInput(standIn<InputEvent>({ ...base, data: textOf(arg) }));
    }
    // The chord a composition held back goes out on a timer once it ends.
    await new Promise((resolve) => { setTimeout(resolve, 10); });
    clearTimeout(input._momentaryChordModsTimer);
    return input.sent;
}

/** What a wire of presses leaves typed, a BackSpace erasing the character before it. */
function typed(sent: string[]): string {
    const text: string[] = [];
    for (const msg of sent) {
        const [verb, keysym] = msg.split(',');
        if (verb !== 'kd') continue;
        const k = Number(keysym);
        if (k === XK.BackSpace) text.pop();
        else if (k < 0x100) text.push(String.fromCodePoint(k));
    }
    return text.join('');
}

for (const [engineName, steps] of Object.entries(DEAD_KEY)) {
    const sent = await compose(engineName, steps);
    check(`${engineName}: Option+E then E leaves the e-acute typed`, typed(sent) === 'é',
          `${JSON.stringify(typed(sent))} from ${sent.join(' ')}`);
    check(`${engineName}: and its dead key is no Alt+E`, !sent.includes(`kd,${XK.Alt_L}`), sent.join(' '));
}

// A Command chord over an open Hangul syllable: every engine reports it as the
// input method's key (keyCode 229), which commits the syllable, Blink and Gecko
// before the commit and WebKit after it where the method took the key. Where
// the key also edits text, Blink then reports it once more as itself, from the
// same native event (render_widget_host_view_cocoa.mm).
const SYLLABLE: ComposeStep[] = [['compositionstart', ''], ['compositionupdate', '한'], ['keydown', { key: 'Meta', code: 'MetaLeft', meta: true, composing: true }]];
const COMMIT: ComposeStep[] = [['textInput', '한'], ['compositionend', '한']];
const COMMAND_UP: ComposeStep = ['keyup', { key: 'Meta', code: 'MetaLeft' }];
const imeKey = (key: string, code: string, more: Partial<KeyArg> = {}): ComposeStep => ['keydown', { key, code, keyCode: 229, meta: true, ...more }];
const IME_CHORDS: [name: string, engine: string, steps: ComposeStep[], wire: string][] = [
    ['blink-mac: Cmd+A', 'blink-mac', [...SYLLABLE, imeKey('a', 'KeyA', { composing: true }), ...COMMIT, COMMAND_UP], `kd,${XK.Control_L} kd,97 ku,97 ku,${XK.Control_L}`],
    ['gecko-mac: Cmd+A', 'gecko-mac', [...SYLLABLE, imeKey('Process', 'KeyA', { composing: true }), ...COMMIT, COMMAND_UP], `kd,${XK.Control_L} kd,97 ku,97 ku,${XK.Control_L}`],
    ['webkit-mac: Cmd+A', 'webkit-mac', [...SYLLABLE, ...COMMIT, imeKey('a', 'KeyA'), COMMAND_UP], `kd,${XK.Control_L} kd,97 ku,97 ku,${XK.Control_L}`],
    ['blink-mac: Cmd+Backspace, reported twice,', 'blink-mac', [...SYLLABLE, imeKey('Backspace', 'Backspace', { composing: true, at: 90 }), ...COMMIT,
        ['keydown', { key: 'Backspace', code: 'Backspace', keyCode: 8, meta: true, at: 90 }], COMMAND_UP], `kd,${XK.Control_L} kd,${XK.BackSpace} ku,${XK.BackSpace} ku,${XK.Control_L}`],
    ['blink-mac: Ctrl+K, reported twice,', 'blink-mac', [...SYLLABLE.slice(0, 2), ['keydown', { key: 'k', code: 'KeyK', keyCode: 229, ctrl: true, composing: true, at: 90 }], ...COMMIT,
        ['keydown', { key: 'k', code: 'KeyK', keyCode: 75, ctrl: true, at: 90 }]], `kd,${XK.Control_L} kd,107 ku,107 ku,${XK.Control_L}`],
];
/** The part of a wire after the syllable's own presses. */
const afterSyllable = (sent: string[]): string => sent.slice(sent.findLastIndex((m) => m.endsWith(`,${0x0100d55c}`)) + 1).join(' ');
for (const [name, engineName, steps, expected] of IME_CHORDS) {
    const got = afterSyllable(await compose(engineName, steps));
    check(`${name} over an open syllable is the Control chord, once, after it`, got === expected, got === expected ? got : `${got} != ${expected}`);
}

// The Command key itself went down over the syllable, so the page never held it
// and cannot tell its side; whichever it is, its keyup leaves nothing held.
const stillHeld = (sent: string[]): string[] => sent.filter((m, i) => m.startsWith('kd,') && !sent.slice(i).includes(m.replace('kd', 'ku')));
const command = (action: 'keydown' | 'keyup', side: string, more: Partial<KeyArg> = {}): ComposeStep => [action, { key: 'Meta', code: `Meta${side}`, ...more }];
const cmdC: ComposeStep = ['keydown', { key: 'c', code: 'KeyC', keyCode: 67, meta: true }];
const NEXT_SYLLABLE: ComposeStep[] = [['compositionstart', ''], ['compositionupdate', 'ㄱ'], ['keydown', { key: 'r', code: 'KeyR', keyCode: 229, composing: true }]];
for (const engineName of ['blink-mac', 'gecko-mac', 'webkit-mac']) {
    // WebKit commits the syllable before it reports the key, the others after.
    const cmdA: ComposeStep[] = engineName === 'webkit-mac' ? [...COMMIT, imeKey('a', 'KeyA')]
        : [imeKey(engineName === 'gecko-mac' ? 'Process' : 'a', 'KeyA', { composing: true }), ...COMMIT];
    const open = (side: string): ComposeStep[] => [...SYLLABLE.slice(0, 2), command('keydown', side, { meta: true, composing: true })];
    for (const [name, steps] of [
        ['left Command', [...open('Left'), ...cmdA, cmdC, command('keyup', 'Left')]],
        ['right Command', [...open('Right'), ...cmdA, cmdC, command('keyup', 'Right')]],
        ['both Commands, the left let go first,', [...open('Left'), command('keydown', 'Right', { meta: true, composing: true }), ...cmdA, cmdC,
            command('keyup', 'Left', { meta: true }), cmdC, command('keyup', 'Right')]],
        ['both Commands, the right let go first,', [...open('Right'), command('keydown', 'Left', { meta: true, composing: true }), ...cmdA, cmdC,
            command('keyup', 'Right', { meta: true }), cmdC, command('keyup', 'Left')]],
    ] satisfies [string, ComposeStep[]][]) {
        const sent = await compose(engineName, [...steps, ...NEXT_SYLLABLE]);
        const chords = sent.filter((m) => m === 'kd,99').length;
        const syllable = sent.slice(0, sent.findLastIndex((m) => m.startsWith('kd,') && m.endsWith(`,${0x01003131}`)));
        check(`${engineName}: ${name} pressed over a syllable leaves nothing held for the next one`,
              chords === steps.filter((step) => step === cmdC).length && stillHeld(syllable).length === 0, sent.join(' '));
    }
    const sent = await compose(engineName, [command('keydown', 'Left', { meta: true }), command('keydown', 'Right', { meta: true }), cmdC,
        command('keyup', 'Right', { meta: true }), cmdC, command('keyup', 'Left')]);
    check(`${engineName}: Control stays held while one of two Commands is down`,
          sent.filter((m) => m === `kd,${XK.Control_L}`).length === 1 && sent.at(-1) === `ku,${XK.Control_L}`, sent.join(' '));
}
Input.macCmdAsCtrl = false;
try {
    const got = afterSyllable(await compose('blink-mac', IME_CHORDS[0][2]));
    check('and the Super chord with the setting off', got === `kd,${XK.Super_L} kd,97 ku,97 ku,${XK.Super_L}`, got);
} finally {
    Input.macCmdAsCtrl = true;
}

// Windows dead keys in Gecko, whose key after one names both characters where
// the two do not combine, and which gives each its keypress (KeyboardLayout.cpp).
const quote: ComposeStep[] = [['keydown', { key: 'Dead', code: 'Quote' }], ['keyup', { key: 'Dead', code: 'Quote' }]];
const press = (code: string, text: string): ComposeStep[] => [
    ['keydown', { key: text, code }], ...[...text].map((key): ComposeStep => ['keypress', { key, code }]), ['keyup', { key: text, code }]];
for (const [text, steps] of [
    ["it's", [...press('KeyI', 'i'), ...press('KeyT', 't'), ...quote, ...press('KeyS', "'s")]],
    ["''", [...quote, ...press('Quote', "''")]],
    ['é', [...quote, ...press('KeyE', 'é')]],
    ["'x", [...quote, ...press('Space', "'"), ...press('KeyX', 'x')]],
] satisfies [string, ComposeStep[]][]) {
    const sent = await compose('gecko-win', steps);
    check(`gecko-win: dead keys write ${text}`, typed(sent) === text, `${JSON.stringify(typed(sent))} from ${sent.join(' ')}`);
}

// Dead keys in Blink on Linux, as Chrome 159 delivered a German keyboard's on X11.
// The letter's keydown names the letter and its keypress what the two make. A
// letter that does not combine arrives with the accent as a text input, and Enter
// is taken for the accent alone, which is then its keypress.
const circumflex: ComposeStep[] = [['keydown', { key: 'Dead', code: 'Backquote' }], ['keyup', { key: 'Dead', code: 'Backquote' }]];
const after = (key: string, code: string, ...writes: ComposeStep[]): ComposeStep[] => [
    ...circumflex, ['keydown', { key, code, keyCode: key === 'Process' ? 229 : 0 }], ...writes, ['keyup', { key, code }]];
for (const [text, name, steps] of [
    ['ê', 'E', after('e', 'KeyE', ['keypress', { key: 'ê', code: 'KeyE' }])],
    ['^', 'the space bar', after(' ', 'Space', ['keypress', { key: '^', code: 'Space' }])],
    ['^', 'itself', after('Dead', 'Backquote', ['keypress', { key: '^', code: 'Backquote' }])],
    ['^x', 'X', after('Process', 'KeyX', ['textInput', '^x'])],
    ['^', 'Enter', after('Process', 'Enter', ['keypress', { key: '^', code: 'Enter' }])],
] satisfies [string, string, ComposeStep[]][]) {
    const sent = await compose('blink-pc', steps);
    check(`blink-pc: a dead key, then ${name} writes ${text}`, typed(sent) === text, `${JSON.stringify(typed(sent))} from ${sent.join(' ')}`);
}

// Dead keys on ChromeOS, as Chrome 158 delivered ChromeOS's US International layout
// to a plain field: Linux Blink's events, a keydown `Dead` with no keypress, then the
// next key's keydown naming its own character and a keypress with what the two make.
// A BackSpace, an Enter, an arrow, or a key the dead key does not combine with after
// one is a keydown `Process` the field wrote nothing for and moved nothing at, and
// Enter's keyup never came. A shortcut after
// a dead key is the shortcut, and the plain US layout has no dead key to wait on.
/** The keysyms a wire leaves down. */
const leftDown = (sent: string[]): string[] => {
    const down = new Set<string>();
    for (const msg of sent) {
        const [verb, keysym] = msg.split(',');
        if (verb === 'kd') down.add(keysym); else if (verb === 'ku') down.delete(keysym);
    }
    return [...down];
};
const quoteDead: ComposeStep[] = [['keydown', { key: 'Dead', code: 'Quote' }], ['keyup', { key: 'Dead', code: 'Quote' }]];
const quoteDeadShifted: ComposeStep[] = [['keydown', { key: 'Dead', code: 'Quote', shift: true }],
                                         ['keyup', { key: 'Dead', code: 'Quote', shift: true }]];
const shiftDown: ComposeStep = ['keydown', { key: 'Shift', code: 'ShiftRight', shift: true }];
const shiftUp: ComposeStep = ['keyup', { key: 'Shift', code: 'ShiftRight' }];
for (const [name, text, steps] of [
    ["' then E", 'é', [...quoteDead, ['keydown', { key: 'e', code: 'KeyE' }], ['keypress', { key: 'é', code: '' }],
                       ['keyup', { key: 'e', code: 'KeyE' }]]],
    ["' then the space bar", "'", [...quoteDead, ['keydown', { key: ' ', code: 'Space' }], ['keypress', { key: "'", code: '' }],
                                   ['keyup', { key: ' ', code: 'Space' }]]],
    ["' twice", '´', [...quoteDead, ['keydown', { key: 'Dead', code: 'Quote' }], ['keypress', { key: '´', code: '' }],
                      ['keyup', { key: 'Dead', code: 'Quote' }]]],
    ["Shift+' then A", 'ä', [shiftDown, ...quoteDeadShifted, shiftUp, ['keydown', { key: 'a', code: 'KeyA' }],
                             ['keypress', { key: 'ä', code: '' }], ['keyup', { key: 'a', code: 'KeyA' }]]],
    ["Shift+' twice", '¨', [shiftDown, ...quoteDeadShifted, shiftUp, shiftDown,
                            ['keydown', { key: 'Shift', code: 'ShiftRight', repeat: true, shift: true }],
                            ['keydown', { key: 'Shift', code: 'ShiftRight', repeat: true, shift: true }],
                            ['keydown', { key: 'Dead', code: 'Quote', shift: true }],
                            ['keypress', { key: '¨', code: '', shift: true }],
                            ['keyup', { key: 'Dead', code: 'Quote', shift: true }], shiftUp]],
    ["' then E, held", 'ée', [...quoteDead, ['keydown', { key: 'e', code: 'KeyE' }], ['keypress', { key: 'é', code: '' }],
                              ['keydown', { key: 'e', code: 'KeyE', repeat: true }],
                              ['keypress', { key: 'e', code: 'KeyE', repeat: true }], ['keyup', { key: 'e', code: 'KeyE' }]]],
] satisfies [string, string, ComposeStep[]][]) {
    const sent = await compose('blink-cros', steps);
    check(`blink-cros: ${name} writes ${text} and leaves no key down`, typed(sent) === text && leftDown(sent).length === 0,
          `${JSON.stringify(typed(sent))} from ${sent.join(' ')}`);
}
for (const [name, steps] of [
    ["' then BackSpace", [...quoteDead, ['keydown', { key: 'Process', code: 'Backspace', keyCode: 229 }],
                          ['keyup', { key: 'Backspace', code: 'Backspace' }]]],
    ["' then Enter, whose keyup never comes", [...quoteDead, ['keydown', { key: 'Process', code: 'Enter', keyCode: 229 }]]],
    ["' then the left arrow", [...quoteDead, ['keydown', { key: 'Process', code: 'ArrowLeft', keyCode: 229 }],
                               ['keyup', { key: 'ArrowLeft', code: 'ArrowLeft' }]]],
    ["' then Q, which it does not combine with", [...quoteDead, ['keydown', { key: 'Process', code: 'KeyQ', keyCode: 229 }],
        ['keyup', { key: 'q', code: 'KeyQ' }]]],
    ["' then T, which it does not combine with", [...quoteDead, ['keydown', { key: 'Process', code: 'KeyT', keyCode: 229 }],
        ['keyup', { key: 't', code: 'KeyT' }]]],
    ["' then 1, which it does not combine with", [...quoteDead, ['keydown', { key: 'Process', code: 'Digit1', keyCode: 229 }],
        ['keyup', { key: '1', code: 'Digit1' }]]],
] satisfies [string, ComposeStep[]][]) {
    const sent = await compose('blink-cros', steps);
    check(`blink-cros: ${name} sends nothing`, sent.length === 0, sent.join(' '));
}
{
    const sent = await compose('blink-cros', [...quoteDead, ['keydown', { key: 'Control', code: 'ControlLeft', ctrl: true }],
        ['keydown', { key: 'c', code: 'KeyC', ctrl: true }], ['keyup', { key: 'c', code: 'KeyC', ctrl: true }],
        ['keyup', { key: 'Control', code: 'ControlLeft' }]]);
    check("blink-cros: ' then Ctrl+C is Ctrl+C alone", sent.join(' ') === `kd,${XK.Control_L} kd,99 ku,99 ku,${XK.Control_L}`,
          sent.join(' '));
    const plainKey = (key: string, code: string, shift = false): ComposeStep[] =>
        [['keydown', { key, code, shift }], ['keypress', { key, code, shift }], ['keyup', { key, code, shift }]];
    const plainUs: ComposeStep[] = [...plainKey("'", 'Quote'), ...plainKey('e', 'KeyE'), shiftDown, ...plainKey('"', 'Quote', true), shiftUp,
        ...plainKey('a', 'KeyA'), ...plainKey("'", 'Quote'), ['keydown', { key: 'Control', code: 'ControlLeft', ctrl: true }],
        ['keydown', { key: 'c', code: 'KeyC', ctrl: true }], ['keyup', { key: 'c', code: 'KeyC', ctrl: true }],
        ['keyup', { key: 'Control', code: 'ControlLeft' }]];
    const cros = await compose('blink-cros', plainUs);
    const linux = await compose('blink-pc', plainUs);
    const text = typed(cros.slice(0, cros.indexOf(`kd,${XK.Control_L}`)));
    check('blink-cros: the plain US layout types \'e"a\' and Ctrl+C as Chrome on Linux does',
          text === '\'e"a\'' && cros.join(' ') === linux.join(' ') && leftDown(cros).length === 0,
          `${JSON.stringify(text)} from ${cros.join(' ')} / ${linux.join(' ')}`);
}

// The key after a dead one is still a key: held, it is held in the session too,
// which a game asks for, and what it writes before its own character is typed.
const named = (key: string): ComposeStep[] => [['keydown', { key, code: key }], ['keyup', { key, code: key }]];
for (const [name, engineName, key, before, writes] of [
    ['Enter, then W,', 'legacy-pc', 'w', named('Enter'), 'w'],
    ['ArrowRight, then W,', 'legacy-pc', 'w', named('ArrowRight'), "'w"],
    ['ArrowRight, then W,', 'gecko-win', "'w", named('ArrowRight'), "'w"],
    ["' again", 'gecko-win', "''", [], "''"],
    ['E', 'legacy-pc', 'é', [], 'é'],
    ['ArrowRight, then W,', 'blink-pc', 'w', named('ArrowRight'), 'w'],
] satisfies [string, string, string, ComposeStep[], string][]) {
    const code = { w: 'KeyW', "'": 'Quote', 'é': 'KeyE' }[writes.at(-1)!]!;
    const down: ComposeStep[] = [...quote, ...before, ['keydown', { key, code }], ...[...writes].map((char): ComposeStep => ['keypress', { key: char, code }])];
    const keysym = writes.codePointAt(writes.length - 1)!;
    const held = await compose(engineName, down);
    const sent = await compose(engineName, [...down, ['keyup', { key, code }]]);
    check(`${engineName}: a dead key, ${name} writes ${writes} and holds the last until its keyup`,
          typed(sent.filter((m) => !/,(65293|65363)$/.test(m))) === writes && held.at(-1) === `kd,${keysym}` &&
          sent.slice(held.length).join(' ') === `ku,${keysym}`, sent.join(' '));
}

// A shortcut's key whose keyup the OS swallowed has to be let go once its
// modifier is up, and a key held across a modifier tap (crouch on Control,
// walk on W) has to stay held: the autorepeat a held key keeps giving tells
// them apart, timed here as an OS with a 120 ms delay and a 30 ms interval.
// Before the session has shown any, an Alt chord's key goes at once, where
// held letters autorepeat.

/** One timed step: a press, an autorepeat or a release of a key typing `char`, then a wait in ms. */
type Timed = [action: 'down' | 'repeat' | 'up', code: string, char: string, ms: number];

const REPEAT_DELAY_MS = 120;
const REPEAT_INTERVAL_MS = 30;
const wait = (ms: number): Promise<void> => new Promise((resolve) => { setTimeout(resolve, ms); });

/** A key held past its first autorepeat, which shows the session's autorepeat. */
const heldKey = (code: string, char: string): Timed[] => [
    ['down', code, char, REPEAT_DELAY_MS], ['repeat', code, char, REPEAT_INTERVAL_MS],
    ['repeat', code, char, REPEAT_INTERVAL_MS], ['repeat', code, char, 0], ['up', code, char, 0]];
const WARM = heldKey('KeyX', 'x');
/** `n` autorepeats of a key already down, one interval apart. */
const repeats = (code: string, char: string, n: number): Timed[] =>
    Array.from({ length: n }, (): Timed => ['repeat', code, char, REPEAT_INTERVAL_MS]);

/**
 * Drives timed steps through the real handlers on a Linux Chrome, or
 * `opts.engine`, and returns the wire 400 ms after the last, well past any
 * key's autorepeat. The keys `opts.constructed` names are pressed by events
 * the page constructed, as the dashboards' soft keys are.
 */
async function timedWire(steps: Timed[], opts: { gaming?: boolean; constructed?: string[]; engine?: string } = {}): Promise<string[]> {
    setPlatform(ENGINES[opts.engine ?? 'blink-pc']);
    const input = makeInput();
    input.gamingMode = !!opts.gaming;
    const down = new Set<string>();
    const target = standIn<Element>({ classList: { contains: () => false }, parentElement: null });
    for (const [action, code, char, ms] of steps) {
        if (action === 'down') down.add(code); else if (action === 'up') down.delete(code);
        const state: Record<string, boolean> = { Alt: held(down, 'Alt'), Control: held(down, 'Control'),
                                                  Meta: held(down, 'Meta'), Shift: held(down, 'Shift') };
        const event = standIn<KeyboardEvent>({
            key: char, code, location: LOCATION[code] || 0, keyCode: 0, isComposing: false,
            timeStamp: performance.now(), repeat: action === 'repeat', isTrusted: !opts.constructed?.includes(code),
            altKey: state.Alt, ctrlKey: state.Control, metaKey: state.Meta, shiftKey: state.Shift,
            target, getModifierState: (name: string) => !!state[name], preventDefault() {}, stopPropagation() {},
        });
        if (action === 'up') input._handleKeyUp(event); else input._handleKeyDown(event);
        await wait(ms);
    }
    await wait(400);
    const sent = [...input.sent];
    input.resetKeyboard();
    return sent;
}

{
    // A dashboard hotkey held down is one press of it, and none of its autorepeats reaches the session.
    setPlatform(ENGINES['blink-pc']);
    const input = makeInput();
    const calls: Record<string, number> = {};
    const hotkey = (name: string) => () => { calls[name] = (calls[name] ?? 0) + 1; };
    Object.assign(input, { shortcutsEnabled: true, onmenuhotkey: hotkey('KeyM'), onfullscreenhotkey: hotkey('KeyF'),
                           ongaminghotkey: hotkey('KeyX'), ongamepadhotkey: hotkey('KeyG') });
    let stopped = 0;
    for (const code of ['KeyM', 'KeyF', 'KeyX', 'KeyG']) {
        for (let i = 0; i < 5; i++) {
            input._handleKeyDown(standIn<KeyboardEvent>({
                code, key: code.slice(3), location: 0, keyCode: 0, isComposing: false, timeStamp: 0, repeat: i > 0, isTrusted: true,
                altKey: false, ctrlKey: true, metaKey: false, shiftKey: true,
                target: standIn<Element>({ classList: { contains: () => false }, parentElement: null }),
                getModifierState: (name: string) => name === 'Control' || name === 'Shift',
                preventDefault() { stopped++; }, stopPropagation() {},
            }));
        }
    }
    check('a dashboard hotkey held through four autorepeats runs once, and none goes to the session',
          ['KeyM', 'KeyF', 'KeyX', 'KeyG'].every((code) => calls[code] === 1) && stopped === 20 && input.sent.length === 0,
          `${JSON.stringify(calls)} stopped=${stopped} sent=${input.sent.join(' ')}`);
}

for (const [name, leads] of [['blink-mac', true], ['gecko-mac', true], ['webkit-mac', true], ['blink-pc', false]] as const) {
    // VoiceOver takes Ctrl+Option+Shift+M for itself, so on a Mac Command leads the keyboard to the dashboard too.
    setPlatform(ENGINES[name]);
    const input = makeInput();
    const calls: string[] = [];
    Object.assign(input, { shortcutsEnabled: true, onmenuhotkey: (keyboard: boolean) => { calls.push(keyboard ? 'M in' : 'M'); },
        onfullscreenhotkey: () => { calls.push('F'); }, ongaminghotkey: () => { calls.push('X'); }, ongamepadhotkey: () => { calls.push('G'); } });
    for (const modifier of ['', 'AltLeft', 'MetaLeft']) {
        const { alt = modifier === 'AltLeft', altGraph = false } = ENGINES[name].flags(new Set(modifier ? [modifier] : []));
        for (const letter of ['M', 'F', 'X', 'G']) {
            input._handleKeyDown(standIn<KeyboardEvent>({
                code: `Key${letter}`, key: letter, location: 0, keyCode: 0, isComposing: false, timeStamp: 0, repeat: false, isTrusted: true,
                altKey: alt, ctrlKey: true, metaKey: modifier === 'MetaLeft', shiftKey: true,
                target: standIn<Element>({ classList: { contains: () => false }, parentElement: null }),
                getModifierState: (state: string) => state === 'AltGraph' && altGraph,
                preventDefault() {}, stopPropagation() {},
            }));
        }
    }
    const [plain, withAlt] = ['M F X G', 'M in F X G'];
    check(`${name}: Ctrl+Shift+M leads the keyboard in with Alt${leads ? ', and with Command' : ' alone'}, and the other hotkeys are the same with either`,
          calls.join(' ') === `${plain} ${withAlt} ${leads ? withAlt : plain}` && input.sent.length === 0, `${calls.join(' ')} sent=${input.sent.join(' ')}`);
    clearTimeout(input._momentaryChordModsTimer);
}

{
    // The first press of the fullscreen hotkey enters fullscreen, where the chord is the session's.
    setPlatform(ENGINES['blink-pc']);
    const input = makeInput();
    let entered = 0;
    Object.assign(input, { shortcutsEnabled: true, onfullscreenhotkey: () => { entered++; Object.assign(document, { fullscreenElement: {} }); } });
    const hold = (repeat: boolean): void => {
        input._handleKeyDown(standIn<KeyboardEvent>({
            code: 'KeyF', key: 'F', location: 0, keyCode: 0, isComposing: false, timeStamp: 0, repeat, isTrusted: true,
            altKey: false, ctrlKey: true, metaKey: false, shiftKey: true,
            target: standIn<Element>({ classList: { contains: () => false }, parentElement: null }),
            getModifierState: (name: string) => name === 'Control' || name === 'Shift',
            preventDefault() {}, stopPropagation() {},
        }));
    };
    hold(false);
    hold(true);
    hold(true);
    check('the fullscreen hotkey held on into fullscreen sends the session nothing', entered === 1 && input.sent.length === 0,
          `entered=${entered} sent=${input.sent.join(' ')}`);
    hold(false);
    check('and pressed again there is the session\'s', input.sent.includes('kd,70'), input.sent.join(' '));
    Object.assign(document, { fullscreenElement: null });
    clearTimeout(input._momentaryChordModsTimer);
}

const KS = { a: 0x61, s: 0x73, w: 0x77 };
const count = (sent: string[], msg: string): number => sent.filter((m) => m === msg).length;

let sent = await timedWire([...WARM, ['down', 'AltLeft', 'Alt', 0], ['down', 'KeyS', 's', 20], ['up', 'AltLeft', 'Alt', 0]]);
check('Alt+S with its S keyup lost lets S go once its autorepeat is overdue',
      count(sent, `kd,${KS.s}`) === 1 && count(sent, `ku,${KS.s}`) === 1, sent.join(' '));
sent = await timedWire([...WARM, ['down', 'AltLeft', 'Alt', 0], ['down', 'KeyS', 's', 20], ['up', 'AltLeft', 'Alt', 0]],
                       { gaming: true });
check('in gaming mode S stays held', !sent.includes(`ku,${KS.s}`), sent.join(' '));
const COLD_ALT_S: Timed[] = [['down', 'AltLeft', 'Alt', 0], ['down', 'KeyS', 's', 20], ['up', 'AltLeft', 'Alt', 0]];
sent = await timedWire(COLD_ALT_S);
check('with no autorepeat seen, Alt+S with its S keyup lost lets S go at once',
      count(sent, `kd,${KS.s}`) === 1 && count(sent, `ku,${KS.s}`) === 1, sent.join(' '));
// Safari names Option `Meta`, which goes out as Meta_L, a chord modifier held on the Alt code.
sent = await timedWire([['down', 'AltLeft', 'Meta', 0], ['down', 'KeyS', 's', 20], ['up', 'AltLeft', 'Meta', 0]],
                       { engine: 'webkit-mac' });
check('with no autorepeat seen on macOS, whose held letters do not autorepeat, S stays held',
      !sent.includes(`ku,${KS.s}`), sent.join(' '));
// mac_option_as_alt sends Option as Alt_L from every engine.
Input.macOptionAsAlt = true;
sent = await timedWire(COLD_ALT_S, { engine: 'blink-mac' });
Input.macOptionAsAlt = false;
check('with Option as Alt and no autorepeat seen on macOS, S stays held',
      sent.includes(`kd,${KS.s}`) && !sent.includes(`ku,${KS.s}`), sent.join(' '));
sent = await timedWire([['down', 'AltLeft', 'Alt', 0], ['down', 'KeyS', 's', REPEAT_DELAY_MS], ...repeats('KeyS', 's', 3),
                        ['up', 'AltLeft', 'Alt', 0]]);
check('with no autorepeat seen, S repeating under Alt as Alt goes up stays held', !sent.includes(`ku,${KS.s}`), sent.join(' '));
sent = await timedWire([['down', 'ControlLeft', 'Control', 0], ['down', 'KeyW', 'w', 20], ['up', 'ControlLeft', 'Control', 0]]);
check('with no autorepeat seen, W held across Control stays held', !sent.includes(`ku,${KS.w}`), sent.join(' '));
sent = await timedWire([...WARM, ['down', 'ControlLeft', 'Control', 0], ['down', 'KeyW', 'w', 20], ['up', 'ControlLeft', 'Control', 0]],
                       { constructed: ['KeyW'] });
check('a W the page pressed, which never autorepeats, held across Control stays held', !sent.includes(`ku,${KS.w}`), sent.join(' '));
// macOS's press-and-hold: arrows repeat, letters do not.
sent = await timedWire([...heldKey('ArrowLeft', 'ArrowLeft'),
                        ['down', 'ControlLeft', 'Control', 0], ['down', 'KeyW', 'w', 20], ['up', 'ControlLeft', 'Control', 0]]);
check('with only a non-letter seen autorepeating, W held across Control stays held',
      !sent.includes(`ku,${KS.w}`), sent.join(' '));
sent = await timedWire([...WARM, ['down', 'ControlLeft', 'Control', 0], ['down', 'KeyW', 'w', REPEAT_DELAY_MS],
                        ...repeats('KeyW', 'w', 3), ['up', 'ControlLeft', 'Control', 0], ...repeats('KeyW', 'w', 10)]);
check('W repeating as Control goes up stays held', !sent.includes(`ku,${KS.w}`), sent.join(' '));
sent = await timedWire([...WARM, ['down', 'ControlLeft', 'Control', 0], ['down', 'KeyW', 'w', 20],
                        ['up', 'ControlLeft', 'Control', REPEAT_DELAY_MS - 20], ...repeats('KeyW', 'w', 10)]);
check('W with Control up before its first autorepeat stays held', !sent.includes(`ku,${KS.w}`), sent.join(' '));
sent = await timedWire([...WARM, ['down', 'ControlLeft', 'Control', 0], ['down', 'KeyW', 'w', 20],
                        ['down', 'KeyA', 'a', REPEAT_DELAY_MS], ...repeats('KeyA', 'a', 3),
                        ['up', 'ControlLeft', 'Control', 0], ...repeats('KeyA', 'a', 10)]);
check('W and A held across Control both stay held, only A repeating',
      !sent.includes(`ku,${KS.w}`) && !sent.includes(`ku,${KS.a}`), sent.join(' '));
sent = await timedWire([...WARM, ['down', 'ControlLeft', 'Control', 0], ['down', 'KeyW', 'w', REPEAT_DELAY_MS],
                        ...repeats('KeyW', 'w', 3), ['up', 'ControlLeft', 'Control', 0], ...repeats('KeyW', 'w', 3),
                        ['down', 'ControlLeft', 'Control', REPEAT_DELAY_MS], ...repeats('ControlLeft', 'Control', 3),
                        ['up', 'ControlLeft', 'Control', 0]]);
check('W stays held across a second Control tap, which took its autorepeat', !sent.includes(`ku,${KS.w}`), sent.join(' '));

process.exit(failed === 0 ? 0 : 1);
