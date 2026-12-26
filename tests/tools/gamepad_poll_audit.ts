/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * How the client reads gamepads. The Gamepad API has no input event, so pads
 * are polled, and every millisecond between polls is latency every press pays:
 * the poller runs at the 4 ms Chromium samples pads at, and the on-screen
 * touch gamepad, which knows when it changes, is read the moment it says so. A
 * stick is one point, so its rest noise is cut by its distance from center:
 * cutting each axis on its own pins the minor axis of a push near a cardinal
 * direction to zero and then jumps it. Rumble the server relays plays on every
 * pad that has a motor to play it with, unless the user turned it off, and
 * stops when the manager goes. A client drives one server slot, so of several
 * local pads the one taken up drives it, and the others' resting or noisy
 * controls never reach it. A pad the browser leaves unmapped goes by its
 * profile from its first press, asked for once in the page's life and waited
 * for so long and no longer.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { RumbleActuator } from '../../web/selkies-web-core/lib/gamepad.ts';
import { type StandIn, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [gamepad-poll] ${label}  ${String(detail)}`);
}

/** A listener as the stand-in window calls it. */
type Listener = (event: StandIn<Event>) => void;

/** A local pad: the members of a `Gamepad` the manager reads, which a check sets. */
interface FakePad {
    index: number;
    id: string;
    mapping: GamepadMappingType;
    connected: boolean;
    axes: number[];
    buttons: Array<{ pressed: boolean; touched: boolean; value: number }>;
    /** Chromium's actuator. */
    vibrationActuator?: Required<RumbleActuator>;
    /** Gecko's actuators. */
    hapticActuators?: Array<{ pulse: (value: number, ms: number) => Promise<boolean> }>;
}

/** What a manager reported, by kind: a button, an axis, or the pad that drives a slot. */
type Report = Array<string | number | boolean | null>;

const listeners: Record<string, Listener[]> = {};
Object.assign(globalThis, {
    window: {
        addEventListener: (type: string, fn: Listener) => { (listeners[type] || (listeners[type] = [])).push(fn); },
        removeEventListener: (type: string, fn: Listener) => {
            listeners[type] = (listeners[type] || []).filter((f) => f !== fn);
        },
    } satisfies StandIn<Window>,
});
const intervals: Array<{ fn: () => void; ms: number }> = [];
Object.assign(globalThis, {
    setInterval: (fn: () => void, ms: number) => { intervals.push({ fn, ms }); return intervals.length; },
    clearInterval: () => {},
});

const pad = (mapping: GamepadMappingType, axes: number[], buttons = 17): FakePad => ({
    index: 0, id: 'Audit Pad (STANDARD GAMEPAD Vendor: 045e Product: 028e)', mapping, connected: true,
    axes, buttons: Array.from({ length: buttons }, () => ({ pressed: false, touched: false, value: 0 })),
});
let pads: Array<FakePad | null> = [null, null, null, null];
navigator.getGamepads = () => pads.map((pad) => pad && standIn<Gamepad>(pad));

// No pad has a profile until a check answers with one.
Object.assign(globalThis, { fetch: () => Promise.resolve({ ok: false, status: 404 } satisfies StandIn<Response>) });

const { GamepadManager } = await import('../../web/selkies-web-core/lib/gamepad.ts');

/** Lets a profile's request be answered. */
const settle = (): Promise<void> => new Promise((resolve) => { setImmediate(resolve); });

/** A manager over the stand-in pads, with what it reports. */
function makeManager(): { manager: InstanceType<typeof GamepadManager>; sent: Report[] } {
    const sent: Report[] = [];
    const manager = new GamepadManager(null,
        (i, b, v) => sent.push(['b', b, v]),
        (i, a, v) => sent.push(['a', a, v]),
        null,
        (gp, switched) => sent.push(['active', gp ? gp.id : null, switched]));
    return { manager, sent };
}

// --- the poll runs at the browser's own sampling ------------------------
{
    intervals.length = 0;
    makeManager();
    check('pads are polled every 4 ms', intervals.length === 1 && intervals[0].ms === 4,
          JSON.stringify(intervals.map((t) => t.ms)));
}

// --- the touch gamepad is read as it changes -----------------------------
{
    pads = [pad('standard', [0, 0, 0, 0]), null, null, null];
    const { manager, sent } = makeManager();
    manager._poll();
    sent.length = 0;
    pads[0]!.buttons[0] = { pressed: true, touched: true, value: 1 };
    for (const fn of listeners.touchgamepadinput || []) fn({ type: 'touchgamepadinput' });
    check('a touch gamepad change is sent as it is announced, before any tick',
          sent.some(([k, b, v]) => k === 'b' && b === 0 && v === 1), JSON.stringify(sent));
    const before = (listeners.touchgamepadinput || []).length;
    manager.destroy();
    const after = (listeners.touchgamepadinput || []).length;
    check('and a destroyed poller stops listening', after === before - 1, `${before} -> ${after} listeners`);
}

// --- a stick's rest is cut by its distance from center -------------------
{
    pads = [pad('standard', [0, 0, 0, 0]), null, null, null];
    const { manager, sent } = makeManager();
    manager._poll();
    const seq = [[0.04, 0.9], [0.049, 0.95], [0.06, 0.95]];
    const xs: Report = [];
    for (const [x, y] of seq) {
        sent.length = 0;
        pads[0]!.axes = [x, y, 0, 0];
        manager._poll();
        const ax = sent.find(([k, a]) => k === 'a' && a === 0);
        xs.push(ax ? ax[2] : 'unchanged');
    }
    check('a push near a cardinal direction keeps its minor axis', xs[0] === 0.04 && xs[1] === 0.049 && xs[2] === 0.06,
          JSON.stringify(xs));
    sent.length = 0;
    pads[0]!.axes = [0.03, 0.03, 0, 0];
    manager._poll();
    const rest = sent.filter(([k]) => k === 'a');
    check('a stick within the deadzone of center reads as centered',
          rest.every(([, , v]) => v === 0) && rest.length === 2, JSON.stringify(rest));
}

// --- axes nobody pairs are cut one by one ------------------------------
{
    pads = [pad('', [0, 0, 0, 0, 0, 0]), null, null, null];
    const { manager, sent } = makeManager();
    manager._poll();
    await settle();
    sent.length = 0;
    pads[0]!.axes = [0.04, 0.9, 0, 0, 0, 0];
    manager._poll();
    check('an unmapped pad keeps the per-axis cut', JSON.stringify(sent) === '[["a",1,0.9]]', JSON.stringify(sent));
}

// --- rumble plays on every pad that can -------------------------------------
{
    const calls: Report[] = [];
    const actuator = (name: string): Required<RumbleActuator> => ({
        playEffect: (type, p) => { calls.push([name, 'play', type, p.strongMagnitude, p.weakMagnitude, p.duration]); return Promise.resolve('complete'); },
        reset: () => { calls.push([name, 'reset']); return Promise.resolve('complete'); },
    });
    const chromePad = pad('standard', [0, 0, 0, 0]);
    chromePad.vibrationActuator = actuator('chrome');
    const geckoPad = pad('standard', [0, 0, 0, 0]);
    geckoPad.hapticActuators = [{ pulse: (v: number, ms: number) => { calls.push(['gecko', 'pulse', v, ms]); return Promise.resolve(true); } }];
    const plainPad = pad('standard', [0, 0, 0, 0]);
    pads = [chromePad, geckoPad, plainPad, null];
    const { manager } = makeManager();
    manager.rumble(0.5, 0.25, 300);
    check('a rumble plays dual-rumble on a pad with a vibration actuator, and a pulse of the stronger level on Gecko\'s',
          JSON.stringify(calls) === JSON.stringify([['chrome', 'play', 'dual-rumble', 0.5, 0.25, 300], ['gecko', 'pulse', 0.5, 300]]),
          JSON.stringify(calls));
    calls.length = 0;
    manager.rumble(0, 0, 0);
    check('and a rumble of nothing stops both', JSON.stringify(calls) === JSON.stringify([['chrome', 'reset'], ['gecko', 'pulse', 0, 0]]),
          JSON.stringify(calls));
    calls.length = 0;
    manager.rumble(0, 0, 0);
    check('a stop with nothing playing is not sent', calls.length === 0, JSON.stringify(calls));
    manager.rumble(1, 1, 60000);
    check('an effect is held at most the 5 s the Gamepad API plays at once',
          calls.length === 2 && calls[0][5] === 5000 && calls[1][3] === 5000, JSON.stringify(calls));
    calls.length = 0;
    manager.setRumbleEnabled(false);
    check('turning rumble off stops what plays', JSON.stringify(calls) === JSON.stringify([['chrome', 'reset'], ['gecko', 'pulse', 0, 0]]),
          JSON.stringify(calls));
    calls.length = 0;
    manager.rumble(0.5, 0.5, 300);
    check('and nothing plays while it is off', calls.length === 0, JSON.stringify(calls));
    manager.setRumbleEnabled(true);
    manager.rumble(0.5, 0.5, 300);
    manager.destroy();
    check('tearing the manager down stops what plays',
          calls.length === 4 && calls[2][1] === 'reset' && calls[3][2] === 0, JSON.stringify(calls));
}

// --- of several local pads, the one taken up drives the slot --------------
{
    const press = (p: FakePad, b: number, v: number): void => { p.buttons[b] = { pressed: v > 0, touched: v > 0, value: v }; };
    // A flight stick the browser cannot map: its pots jitter past the stick
    // deadzone, its throttle is parked at an end and its hat rests at 1.2857.
    const stick = pad('', [0.07, -0.06, 0, 0, 0, 0, -1, 0, 0, 1.2857], 12);
    stick.id = 'Logitech Extreme 3D (Vendor: 046d Product: c215)';
    const xbox = pad('standard', [0, 0, 0, 0]);
    xbox.id = 'Xbox Controller (STANDARD GAMEPAD Vendor: 045e Product: 0b13)';
    pads = [xbox, null, null, null];
    let { manager, sent } = makeManager();
    manager._poll();
    check('a lone pad drives the slot at once', JSON.stringify(sent[0]) === JSON.stringify(['active', xbox.id, false]),
          JSON.stringify(sent));
    manager.destroy();

    pads = [stick, xbox, null, null];
    ({ manager, sent } = makeManager());
    manager._poll();
    await settle();
    for (let t = 0; t < 5; t++) {
        stick.axes[0] = t % 2 ? 0.09 : 0.06;
        manager._poll();
    }
    check('with two pads and neither taken up, nothing reaches the slot', sent.length === 0, JSON.stringify(sent));
    press(xbox, 0, 1);
    manager._poll();
    check('a press takes the pad up and drives the slot, the press with it',
          JSON.stringify(sent) === JSON.stringify([['active', xbox.id, false], ['b', 0, 1]]), JSON.stringify(sent));
    sent.length = 0;
    press(xbox, 0, 0);
    xbox.axes = [-1, 0, 0, 0];
    for (let t = 0; t < 5; t++) {
        stick.axes[0] = t % 2 ? 0.06 : 0.09;
        manager._poll();
    }
    check('the other pad\'s noise, throttle and hat never reach the slot while it drives',
          JSON.stringify(sent) === JSON.stringify([['b', 0, 0], ['a', 0, -1]]), JSON.stringify(sent));
    sent.length = 0;
    press(stick, 0, 1);
    manager._poll();
    check('a press on the other pad hands the slot over, as a switch',
          JSON.stringify(sent[0]) === JSON.stringify(['active', stick.id, true]), JSON.stringify(sent));
    check('and its whole state is sent onto the cleared slot',
          sent.some(([k, b, v]) => k === 'b' && b === 0 && v === 1) && sent.some(([k, a, v]) => k === 'a' && a === 6 && v === -1),
          JSON.stringify(sent));
    sent.length = 0;
    press(xbox, 1, 1);
    press(stick, 0, 0);
    manager._poll();
    check('a new press takes it back, though that pad\'s stick was held all along',
          sent.length > 0 && JSON.stringify(sent[0]) === JSON.stringify(['active', xbox.id, true]), JSON.stringify(sent));
    sent.length = 0;
    manager.padGone(0);
    check('the pad that does not drive going away changes nothing', sent.length === 0, JSON.stringify(sent));
    manager.padGone(1);
    check('the pad that drives going away gives the slot up at once',
          JSON.stringify(sent) === JSON.stringify([['active', null, true]]), JSON.stringify(sent));
    sent.length = 0;
    pads = [stick, null, null, null];
    manager._poll();
    await settle();
    check('and the pad left alone drives it next',
          sent.length > 0 && JSON.stringify(sent[0]) === JSON.stringify(['active', stick.id, false]), JSON.stringify(sent));
    press(stick, 3, 1);
    manager._poll();
    sent.length = 0;
    manager.reannounce();
    manager._poll();
    check('an announcement again resends what the pad holds',
          JSON.stringify(sent[0]) === JSON.stringify(['active', stick.id, false]) && sent.some(([k, b, v]) => k === 'b' && b === 3 && v === 1),
          JSON.stringify(sent));
    manager.destroy();
}

// --- a token holding several slots drives one with each pad -------------------
{
    const press = (p: FakePad, b: number, v: number): void => { p.buttons[b] = { pressed: v > 0, touched: v > 0, value: v }; };
    const named = (name: string, index: number): FakePad => {
        const p = pad('standard', [0, 0, 0, 0]);
        p.id = `${name} (STANDARD GAMEPAD Vendor: 045e Product: 0b13)`;
        p.index = index;
        return p;
    };
    const [a, b, c] = [named('Pad A', 0), named('Pad B', 1), named('Pad C', 2)];
    const sent: Report[] = [];
    const manager = new GamepadManager(null,
        (i, btn, v) => sent.push(['b', i, btn, v]),
        (i, ax, v) => sent.push(['a', i, ax, v]),
        null,
        (gp, switched, position) => sent.push(['active', gp ? gp.id : null, switched, position]));
    manager.setSlotCount(2);
    pads = [a, b, null, null];
    manager._poll();
    check('two pads for two slots drive one each at once, in the browser\'s order',
          JSON.stringify(sent) === JSON.stringify([['active', a.id, false, 0], ['active', b.id, false, 1]]),
          JSON.stringify(sent));
    sent.length = 0;
    press(b, 0, 1);
    manager._poll();
    check('each pad\'s controls go out as its own, the second pad\'s on the second slot',
          JSON.stringify(sent) === JSON.stringify([['b', 1, 0, 1]]) && manager.drivenPosition(1) === 1,
          JSON.stringify(sent));
    sent.length = 0;
    pads = [a, b, c, null];
    manager._poll();
    check('a third pad, not taken up, takes no slot', sent.length === 0, JSON.stringify(sent));
    press(c, 0, 1);
    manager._poll();
    check('taken up, it takes the slot of the pad taken up longest ago, as a switch',
          JSON.stringify(sent[0]) === JSON.stringify(['active', c.id, true, 0]) && manager.drivenPosition(0) === -1,
          JSON.stringify(sent));
    sent.length = 0;
    manager.padGone(1);
    check('a pad going away gives its slot up', JSON.stringify(sent) === JSON.stringify([['active', null, true, 1]]),
          JSON.stringify(sent));
    sent.length = 0;
    pads = [a, null, c, null];
    manager._poll();
    check('and with the pads fitting the slots again, the one without a slot takes the free one at once',
          JSON.stringify(sent[0]) === JSON.stringify(['active', a.id, false, 1]), JSON.stringify(sent));
    sent.length = 0;
    manager.setSlotCount(1);
    check('a token left one slot: the pad on the slot it lost gives it up',
          JSON.stringify(sent) === JSON.stringify([['active', null, true, 1]]) && manager.drivers.length === 1,
          JSON.stringify(sent));
    manager.destroy();

    const calls: Report[] = [];
    const shaker = (p: FakePad, name: string): FakePad => {
        p.vibrationActuator = {
            playEffect: (type, e) => { calls.push([name, 'play', e.strongMagnitude]); return Promise.resolve('complete'); },
            reset: () => { calls.push([name, 'reset']); return Promise.resolve('complete'); },
        };
        return p;
    };
    pads = [shaker(named('Pad A', 0), 'a'), shaker(named('Pad B', 1), 'b'), null, null];
    const rumbler = new GamepadManager(null, () => {}, () => {}, null, () => {});
    rumbler.rumble(0.5, 0.5, 300, 1);
    rumbler.rumble(0.25, 0.25, 300, 0);
    rumbler.rumble(0, 0, 0, 1);
    check('a rumble for one slot plays on the pad driving it alone, and stops there alone',
          JSON.stringify(calls) === JSON.stringify([['b', 'play', 0.5], ['a', 'play', 0.25], ['b', 'reset']]),
          JSON.stringify(calls));
    calls.length = 0;
    rumbler.destroy();
    check('tearing the manager down stops the rumble still playing', JSON.stringify(calls) === JSON.stringify([['a', 'reset']]),
          JSON.stringify(calls));
}

// --- a pad the browser leaves unmapped, by its profile --------------------------
{
    const log = console.log;
    const quiet = (line: string): void => { if (/^(PASS|FAIL) /.test(line)) log(line); };
    console.log = quiet;
    let asked = 0;
    let product = 0x2100;
    let clock = 1000;
    /** What passes from one poll to the next: a step of the replay, unless a check looks into one. */
    let tick = 17;
    performance.now = () => clock;
    /** A lone unmapped pad, its manager, and what answers the request for its profile. */
    const unmapped = (axes: number[]): { gp: FakePad; manager: InstanceType<typeof GamepadManager>; sent: Report[]; answer: (profile: Record<string, unknown> | null, status?: number) => Promise<void> } => {
        let arrive: (response: StandIn<Response>) => void = () => {};
        Object.assign(globalThis, { fetch: () => { asked++; return new Promise((resolve) => { arrive = resolve; }); } });
        const gp = pad('', axes);
        // The page keeps a pad's profile by its id, so each check has a pad of its own.
        gp.id = `Audit Pad (Vendor: 2dc8 Product: ${(++product).toString(16).padStart(4, '0')})`;
        pads = [gp, null, null, null];
        const { manager, sent } = makeManager();
        const poll = manager._poll.bind(manager);
        manager._poll = (): void => { clock += tick; poll(); };
        return { gp, manager, sent, answer: async (profile, status = 404) => {
            arrive({ ok: profile !== null, status: profile ? 200 : status, json: () => Promise.resolve(profile) });
            await settle();
        } };
    };
    const press = (p: FakePad, b: number, v: number): void => { p.buttons[b] = { pressed: v > 0, touched: v > 0, value: v }; };
    const controls = (sent: Report[]): string => JSON.stringify(sent.filter(([kind]) => kind !== 'active'));
    const button = (index: number) => ({ type: 'button', index });
    const axis = (index: number) => ({ type: 'axis', index });
    // An 8BitDo pad's: analog triggers on raw axes 5 and 4, Start on raw button 11.
    const PROFILE = { a: button(0), start: button(11), leftx: axis(0), lefty: axis(1), rightx: axis(2), righty: axis(3), lefttrigger: axis(5), righttrigger: axis(4) };
    const REST = [0, 0, 0, 0, -1, -1];

    {
        const { gp, manager, sent, answer } = unmapped([...REST]);
        press(gp, 11, 1);
        manager._poll();
        manager._poll();
        check('the press that wakes a pad waits for its profile', controls(sent) === '[]', controls(sent));
        await answer(PROFILE);
        manager._poll();
        press(gp, 11, 0);
        manager._poll();
        check('and goes out under it, press and release alike, the triggers at rest holding nothing',
              controls(sent) === '[["b",9,1],["b",9,0]]' && !manager._anyHeld(), controls(sent));
        sent.length = 0;
        gp.axes = [0, 0, 0, 0, -1, 0];
        manager._poll();
        gp.axes = [0, 0, 0, 0, 1, -1];
        manager._poll();
        check('a trigger on an axis goes out as its button, by how far it is pulled',
              controls(sent) === '[["b",6,0.5],["b",7,1],["b",6,0]]', controls(sent));
        manager.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([...REST]);
        press(gp, 11, 1);
        manager._poll();
        press(gp, 11, 0);
        manager._poll();
        await answer(PROFILE);
        manager._poll();
        manager._poll();
        check('a tap over before the profile came is not lost', controls(sent) === '[["b",9,1],["b",9,0]]', controls(sent));
        manager.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([0, 0, 0, 0, 0, 0]);
        manager._poll();
        await answer(PROFILE);
        manager._poll();
        check('a trigger axis the browser has not heard from yet is at rest', controls(sent) === '[]', controls(sent));
        gp.axes = [0, 0, 0, 0, -0.5, 0];
        manager._poll();
        check('and is read once it moves', controls(sent) === '[["b",7,0.25]]', controls(sent));
        manager.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([0, 0, 0, 0, 0, 0]);
        manager._poll();
        await answer({ leftx: axis(0), lefty: axis(1), rightx: axis(5), righty: axis(2) });
        gp.axes = [0, 0, 0, 0, 0, 1];
        manager._poll();
        check('a right stick on raw axis 5 presses no D-pad', controls(sent) === '[["a",2,1]]', controls(sent));
        manager.destroy();
    }
    for (const [name, profile] of [['no profile', null], ['a profile that names neither', { a: button(1) }]] satisfies Array<[string, Record<string, unknown> | null]>) {
        const { gp, manager, sent, answer } = unmapped([0, 0, 0, 0, 0, 0]);
        manager._poll();
        await answer(profile);
        gp.axes = [0, 0, 0, 0, 0, -1];
        press(gp, 1, 1);
        manager._poll();
        check(`raw axes 4 and 5 are the D-pad of a pad with ${name}`,
              controls(sent) === (profile ? '[["b",0,1],["b",12,1]]' : '[["b",1,1],["b",12,1]]'), controls(sent));
        manager.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([0, 0]);
        const tap = (b: number, polls: number): void => {
            for (const v of [1, 0]) {
                press(gp, b, v);
                for (let i = 0; i < polls; i++) manager._poll();
            }
        };
        tick = 4;
        for (let i = 0; i < 4; i++) tap(0, 2);
        await answer(null);
        manager._poll();
        const first = controls(sent);
        for (let i = 0; i < 3; i++) manager._poll();
        check('each step the pad made while it waited lasts a frame', first === '[["b",0,1]]' && controls(sent) === first, controls(sent));
        tap(1, 5);
        for (let i = 0; i < 60; i++) manager._poll();
        const taps = (b: number): number => sent.filter(([kind, index, value]) => kind === 'b' && index === b && value === 1).length;
        check('a tap made while those go out is not lost', taps(0) === 4 && taps(1) === 1 && !manager._anyHeld(), controls(sent));
        tick = 17;
        manager.destroy();
    }
    // --- the page keeps the answer, and the wait for it has a bound ---
    for (const [name, profile, status, again] of [
        ['a profile', PROFILE, 200, 0], ['an answer that there is none', null, 404, 0], ['a failed request', null, 503, 1],
    ] satisfies Array<[string, Record<string, unknown> | null, number, number]>) {
        const { gp, manager, answer } = unmapped([...REST]);
        manager._poll();
        await answer(profile, status);
        manager.destroy();
        asked = 0;
        const { manager: next, sent } = makeManager();
        press(gp, 11, 1);
        next._poll();
        press(gp, 11, 0);
        next._poll();
        const pressed = sent.filter(([kind, b]) => kind === 'b' && (b === 9 || b === 11));
        check(`${name} is ${again ? 'asked for again' : 'kept'} for the manager a reconnect makes`,
              asked === again && JSON.stringify(pressed) === (again ? '[]' : profile ? '[["b",9,1],["b",9,0]]' : '[["b",11,1],["b",11,0]]'),
              `${asked} requests, ${controls(sent)}`);
        next.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([...REST]);
        press(gp, 11, 1);
        manager._poll();
        clock += 2000;
        manager._poll();
        const buttons = (): string => JSON.stringify(sent.filter(([kind, b]) => kind === 'b' && typeof b === 'number' && b < 12));
        check('a pad whose profile stays away goes out raw after two seconds', buttons() === '[["b",11,1]]', controls(sent));
        await answer(PROFILE);
        manager._poll();
        press(gp, 11, 0);
        manager._poll();
        check('and what it holds as the profile comes is let go as it was pressed',
              buttons() === '[["b",11,1],["b",11,0]]', controls(sent));
        const held = new Map<string, unknown>();
        for (const [kind, control, value] of sent) if (kind !== 'active') held.set(`${String(kind)}${String(control)}`, value);
        press(gp, 11, 1);
        sent.length = 0;
        manager._poll();
        for (const [kind, control, value] of sent) if (kind !== 'active') held.set(`${String(kind)}${String(control)}`, value);
        check('at rest it takes the profile, the raw triggers that read as a held D-pad let go',
              JSON.stringify([...held].filter(([, v]) => v !== 0)) === '[["b9",1]]', JSON.stringify([...held]));
        manager.destroy();

        asked = 0;
        const { manager: next, sent: after } = makeManager();
        next._poll();
        check('and the next manager has it', asked === 0 && controls(after) === '[["b",9,1]]', controls(after));
        next.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([0, 0, 0, 0, 0, 0]);
        manager._poll();
        clock += 2000;
        gp.axes = [0, 0, 0.9, 0.3, 0, 0];
        manager._poll();
        await answer({ leftx: axis(0), lefty: axis(3), righty: axis(2) });
        manager._poll();
        check('a stick pushed raw stays raw until it is let go', controls(sent) === '[["a",2,0.9],["a",3,0.3]]', controls(sent));
        sent.length = 0;
        gp.axes = [0, 0, 0, 0.3, 0, 0];
        manager._poll();
        manager._poll();
        check('and an axis that moves to another is centered where it was',
              controls(sent) === '[["a",2,0],["a",3,0],["a",1,0.3]]', controls(sent));
        manager.destroy();
    }
    {
        const { gp, manager } = unmapped([0, 0, 0, 0, 0, 0]);
        manager._poll();
        clock += 5000;
        manager.destroy();
        const { manager: next, sent } = makeManager();
        press(gp, 1, 1);
        next._poll();
        check('a request still out from before the reconnect is not waited for anew', controls(sent) === '[["b",1,1]]', controls(sent));
        next.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([0, 0, 0, 0, 0, 0]);
        for (const b of [8, 0, 9, 0]) {
            press(gp, b, 1);
            manager._poll();
            press(gp, b, 0);
            manager._poll();
        }
        press(gp, 4, 1);
        press(gp, 5, 0.5);
        manager._poll();
        await answer(null);
        for (let t = 0; t < 12; t++) manager._poll();
        check('taps made while the profile loaded go out one after another, buttons held together as one',
              controls(sent) === JSON.stringify([8, 0, 9, 0].flatMap((b) => [['b', b, 1], ['b', b, 0]]).concat([['b', 4, 1], ['b', 5, 0.5]])), controls(sent));
        manager.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([0, 0, 0, 0, 0, 0]);
        press(gp, 7, 1);
        manager._poll();
        await answer(null);
        tick = 4;
        for (let t = 0; t < 20; t++) manager._poll();
        sent.length = 0;
        press(gp, 1, 1);
        manager._poll();
        tick = 17;
        check('with the press that woke the pad still held, another goes out at the next poll',
              controls(sent) === '[["b",1,1]]', controls(sent));
        manager.destroy();
    }
    {
        const { gp, manager, sent, answer } = unmapped([0, 0, 0, 0, 0, 0]);
        const first = pad('standard', [0, 0, 0, 0]);
        gp.index = 1;
        pads = [first, null, null, null];
        manager._poll();
        pads = [first, gp, null, null];
        press(gp, 9, 1);
        manager._poll();
        press(gp, 9, 0);
        manager._poll();
        press(first, 0, 1);
        manager._poll();
        press(first, 0, 0);
        manager._poll();
        await answer(null);
        manager._poll();
        sent.length = 0;
        press(gp, 1, 1);
        manager._poll();
        press(gp, 1, 0);
        manager._poll();
        check('a tap of a pad another took over from while it loaded is forgotten',
              controls(sent) === '[["b",1,1],["b",1,0]]', controls(sent));
        manager.destroy();
    }
    console.log = log;
}

process.exit(failed === 0 ? 0 : 1);
