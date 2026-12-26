/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What a page sends of the device's motion for the on-screen touch gamepad's
 * pad: nothing until the session takes motion and the device reports some;
 * then the pad announced again with motion (`js,c`'s `m`) and each sample as
 * `js,m` on its slot, in the screen's axes as it is rotated. A physical pad
 * gets no motion, a sample with no readings is no sample, and on iOS the
 * first touch asks for the permission. An input detached, as at every
 * reconnect, leaves no motion listener and no cursor canvas behind.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { readFileSync } from 'node:fs';

import { type StandIn, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [gamepad-motion] ${label}  ${String(detail)}`);
}

type Listener = (event: unknown) => void;
const listeners = new Map<string, Set<Listener>>();
const on = (type: string): Set<Listener> => {
    if (!listeners.has(type)) listeners.set(type, new Set());
    return listeners.get(type)!;
};
const fire = (type: string, event: unknown): void => { for (const l of [...on(type)]) l(event); };

Object.assign(globalThis, { setInterval: () => 0, clearInterval: () => {}, setTimeout: () => 0, clearTimeout: () => {} });
const element: StandIn<HTMLElement> = {
    style: { setProperty() {} },
    classList: { contains: () => false },
    contains: (node) => node === element,
    getBoundingClientRect: () => ({ left: 0, top: 0, width: 1280, height: 720 }),
    offsetWidth: 1280,
    offsetHeight: 720,
    focus() {},
};
let angle = 0;
let asked = 0;
const posted: unknown[] = [];
/** The cursor canvases in the page's body. */
const canvases = new Set<unknown>();
Object.assign(globalThis, {
    window: {
        devicePixelRatio: 1,
        requestAnimationFrame: () => 0,
        addEventListener: (type: string, l: Listener) => { on(type).add(l); },
        removeEventListener: (type: string, l: Listener) => { on(type).delete(l); },
        postMessage: (message: unknown) => { posted.push(message); },
        location: { origin: 'http://localhost' },
    },
    document: {
        createElement: () => ({ style: {}, getContext: () => ({}), remove() { canvases.delete(this); } }) satisfies StandIn<HTMLCanvasElement>,
        body: { appendChild: (node) => { canvases.add(node); return node; } },
        getElementById: () => null,
        pointerLockElement: null,
        activeElement: null,
    } satisfies StandIn<Document>,
    screen: { get orientation() { return { angle }; } },
    DeviceMotionEvent: class {},
});

interface FakePad {
    index: number;
    id: string;
    mapping: GamepadMappingType;
    connected: boolean;
    axes: number[];
    buttons: Array<{ pressed: boolean; touched: boolean; value: number }>;
}
let pads: Array<FakePad | null> = [null, null, null, null];
Object.defineProperty(globalThis, 'navigator', {
    value: { platform: 'Linux armv8l', userAgent: 'Mozilla/5.0 (Linux; Android 16) Chrome/154 Mobile', maxTouchPoints: 5,
             getGamepads: () => pads } satisfies StandIn<Navigator>,
    configurable: true, writable: true });

const { Input, TOUCH_GAMEPAD_ID } = await import('../../web/selkies-web-core/lib/input.ts');

const touchModule = readFileSync(new URL('../../web/universal-touch-gamepad/universalTouchGamepad.ts', import.meta.url), 'utf8');
check('the core names the touch gamepad\'s pad as the touch gamepad does',
      touchModule.includes(`export const TOUCH_GAMEPAD_ID = "${TOUCH_GAMEPAD_ID}";`), TOUCH_GAMEPAD_ID);

const pad = (id: string): FakePad => ({
    index: 0, id, mapping: 'standard', connected: true, axes: [0, 0, 0, 0],
    buttons: Array.from({ length: 17 }, () => ({ pressed: false, touched: false, value: 0 })),
});
const motion = (a: [number | null, number, number], r: [number, number, number], timeStamp = 1000.25): unknown => ({
    accelerationIncludingGravity: { x: a[0], y: a[1], z: a[2] },
    rotationRate: { alpha: r[0], beta: r[1], gamma: r[2] },
    timeStamp,
});
const page = (id: string): { input: InstanceType<typeof Input>; sent: string[] } => {
    pads = [pad(id), null, null, null];
    const sent: string[] = [];
    const input = new Input(standIn<HTMLElement>(element), (msg) => sent.push(msg));
    input._gamepadConnected(standIn<GamepadEvent>({ gamepad: pads[0]! }));
    input.gamepadManager!._poll();
    return { input, sent };
};
const announces = (sent: string[]): string[] => sent.filter((m) => m.startsWith('js,c,')).map((m) => m.split(',').slice(4).join(','));

// --- the touch gamepad on a session that takes motion ------------------------
{
    const { input, sent } = page(TOUCH_GAMEPAD_ID);
    check('the pad is announced without motion before the session says it takes any',
          JSON.stringify(announces(sent)) === JSON.stringify(['4,17']), JSON.stringify(sent));
    sent.length = 0;
    input.setGamepadMotion(true);
    fire('devicemotion', motion([null, 0, 0], [0, 0, 0]));
    check('a sample without readings, a device without sensors, sends nothing', sent.length === 0, JSON.stringify(sent));
    fire('devicemotion', motion([0.5, 9.81, -0.25], [30, 10, 20]));
    check('the first sample announces the pad again, with motion, then goes out on its slot',
          JSON.stringify(sent) === JSON.stringify(['js,c,0,VW5pdmVyc2FsIFRvdWNoIEdhbWVwYWQ=,4,17,m',
                                                   'js,m,0,0.5,9.81,-0.25,10,20,30,1000250']), JSON.stringify(sent));
    sent.length = 0;
    angle = 90;
    fire('devicemotion', motion([1, 2, 3], [30, 10, 20], 4294967.2961));
    check('a screen turned a quarter takes the device\'s y as its -x and its x as its y, for both readings',
          JSON.stringify(sent) === JSON.stringify(['js,m,0,-2,1,3,-20,10,30,0']), JSON.stringify(sent));
    angle = 0;
    sent.length = 0;
    input.setGamepadMotion(false);
    fire('devicemotion', motion([1, 2, 3], [0, 0, 0]));
    check('a session that stops taking motion hears no more of it', sent.length === 0 && on('devicemotion').size === 0,
          JSON.stringify(sent));
}

// --- a light bar --------------------------------------------------------------
{
    const { input } = page(TOUCH_GAMEPAD_ID);
    posted.length = 0;
    input.gamepadLight(1, [1, 2, 3]);
    check('the light of another slot is not this pad\'s', posted.length === 0, JSON.stringify(posted));
    input.gamepadLight(0, [0, 128, 255]);
    check('a game\'s light goes to the touch gamepad that drives its slot',
          JSON.stringify(posted) === JSON.stringify([{ type: 'TOUCH_GAMEPAD_LIGHT', payload: { color: [0, 128, 255] } }]),
          JSON.stringify(posted));
}

// --- a physical pad ---------------------------------------------------------
{
    const { input, sent } = page('Xbox Controller (STANDARD GAMEPAD Vendor: 045e Product: 0b13)');
    input.setGamepadMotion(true);
    sent.length = 0;
    fire('devicemotion', motion([1, 2, 3], [4, 5, 6]));
    check('a physical pad is announced again without motion, and the device\'s motion is not its',
          JSON.stringify(announces(sent)) === JSON.stringify(['4,17']) && !sent.some((m) => m.startsWith('js,m')),
          JSON.stringify(sent));
    input.setGamepadMotion(false);
}

// --- iOS asks on a gesture ----------------------------------------------------
{
    Object.assign(globalThis.DeviceMotionEvent, { requestPermission: () => { asked++; return Promise.resolve('granted'); } });
    const { input } = page(TOUCH_GAMEPAD_ID);
    input.setGamepadMotion(true);
    check('where the platform asks first, nothing is asked before a touch', asked === 0);
    fire('touchend', {});
    fire('touchend', {});
    check('the first touch asks once', asked === 1, asked);
    input.setGamepadMotion(false);

    asked = 0;
    const { input: plain } = page('Xbox Controller (STANDARD GAMEPAD Vendor: 045e Product: 0b13)');
    plain.setGamepadMotion(true);
    fire('touchend', {});
    check('a touch without the touch gamepad on the screen asks nothing', asked === 0, asked);
    plain.setGamepadMotion(false);

    const { input: off } = page(TOUCH_GAMEPAD_ID);
    off.setGamepadMotion(true);
    off.setGamepadMotion(false);
    fire('touchend', {});
    check('a touch after gamepads went off asks nothing', asked === 0 && on('touchend').size === 0, asked);
}

// --- a reconnect ------------------------------------------------------------
{
    canvases.clear();
    for (let i = 0; i < 3; i++) {
        const { input } = page(TOUCH_GAMEPAD_ID);
        input.setGamepadMotion(true);
        input.detach_context = () => {};
        input.detach();
    }
    check('three inputs detached leave nothing behind',
          canvases.size === 0 && on('devicemotion').size === 0 && on('touchend').size === 0,
          `canvases=${canvases.size} devicemotion=${on('devicemotion').size} touchend=${on('touchend').size}`);
}

process.exit(failed === 0 ? 0 : 1);
