/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * What the client releases when its page stops getting input. A press whose
 * release goes to another tab or app (a tab switched mid-press, a touch the
 * system took for a gesture) leaves the remote button down: every motion after
 * it drags, and the next press goes to a button already down and does nothing.
 * Hidden, blurred or leaving, the page lets go of every key, button and touch it
 * holds, and a touch whose end went elsewhere is forgotten when the next lands.
 * A pointer lock that ends is none of those: the page keeps the keyboard and
 * hears every keyup, so a key held across it (W through a camera drag) stays
 * held.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { type StandIn, bare, standIn } from './stand_in.ts';

/** An `Input` that records what it would send and how many keys it released. */
type AuditedInput = Input & { sent: string[]; keysReleased: number };
/** A touch the input tracks on the surface. */
type ActiveTouch = Parameters<Input['_activeTouches']['set']>[1];
/** A touch the input tracks on the trackpad. */
type TrackpadTouch = Parameters<Input['_trackpadTouches']['set']>[1];

/** The stand-in document of the last input made, whose visibility a check turns. */
let page: { pointerLockElement: object | null; visibilityState: DocumentVisibilityState } = {
    pointerLockElement: null, visibilityState: 'visible',
};

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [held-input] ${label}  ${String(detail)}`);
}

/** An `Input` with only what the release paths touch, over a fresh window and document. */
function makeInput({ locked = false } = {}): AuditedInput {
    const element = {};
    page = { pointerLockElement: locked ? element : null, visibilityState: 'visible' };
    Object.assign(globalThis, {
        window: { devicePixelRatio: 1, requestAnimationFrame: () => {} } satisfies StandIn<Window>,
        document: page satisfies StandIn<Document>,
    });
    const input = bare<AuditedInput>(Input);
    input.element = standIn<HTMLElement>(element);
    input.buttonMask = 0;
    input.x = 0;
    input.y = 0;
    input._pendingMove = null;
    input._moveFlushScheduled = false;
    input._pointerSeq = 0;
    input._trackpadReleaseTimer = null;
    input._fingerScrollTimer = null;
    input._fingers = new Map();
    input._fingersTimer = null;
    input._activeTouches = new Map();
    input._trackpadTouches = new Map();
    input._activeTouchIdentifier = null;
    input._isTwoFingerGesture = false;
    input._twoFinger = null;
    input._longPressTimer = null;
    input._trackpadGestureMode = null;
    input._keyDownList = {};
    input._altKeysymByCode = new Map();
    input._altGrTimeout = null;
    input.keysReleased = 0;
    input._stopKeyHeartbeat = () => {};
    input._sendKeyEvent = () => { input.keysReleased += 1; };
    input.sent = [];
    input.send = (msg: string) => input.sent.push(msg);
    return input;
}

{
    const input = makeInput();
    input.x = 640; input.y = 360; input.buttonMask = 1;
    input._keyDownList = { KeyA: 0x61 };
    page.visibilityState = 'hidden';
    input._onVisibilityChange();
    check('a page hidden mid-press releases the button where the pointer is',
          input.buttonMask === 0 && input.sent.length === 1 && input.sent[0].startsWith('m,640,360,0,0,'),
          JSON.stringify(input.sent));
    check('and the keys it holds, as before', input.keysReleased === 1, input.keysReleased);
}

{
    const input = makeInput();
    input.use_browser_cursors = true;
    input._fingers.set(3, [100, 50]);
    page.visibilityState = 'hidden';
    input._onVisibilityChange();
    check('and takes the fingers of a touchscreen away, canceled rather than lifted',
          input._fingers.size === 0 && input._fingersTimer === null && input.sent.some((sent) => sent.startsWith('tc,1,')),
          JSON.stringify(input.sent));
}

{
    const input = makeInput();
    input.x = 10; input.y = 20; input.buttonMask = 0;
    page.visibilityState = 'hidden';
    input._onVisibilityChange();
    check('one holding no button sends no pointer message', input.sent.length === 0, JSON.stringify(input.sent));
}

{
    const input = makeInput();
    input.buttonMask = 1;
    page.visibilityState = 'visible';
    input._onVisibilityChange();
    check('a page shown again releases nothing', input.buttonMask === 1 && input.sent.length === 0,
          JSON.stringify(input.sent));
}

{
    const input = makeInput();
    input.cursorDiv = standIn<HTMLCanvasElement>({ style: standIn<CSSStyleDeclaration>({}) });
    input._keyDownList = { KeyW: 0x77 };
    input._pointerLock();
    check('a pointer lock that ends releases no key', input.keysReleased === 0 && input._keyDownList.KeyW === 0x77,
          `released=${input.keysReleased} sent=${JSON.stringify(input.sent)}`);
}

{
    const input = makeInput({ locked: true });
    input.x = 7; input.y = -3; input.buttonMask = 5;
    input.releaseInput();
    check('under pointer lock the release is a zero delta, not the motion the coordinates hold',
          input.buttonMask === 0 && input.sent.length === 1 && input.sent[0].startsWith('m2,0,0,0,0,'),
          JSON.stringify(input.sent));
}

// Trackpad mode sends motion alone, so `x` and `y` never follow the remote pointer there.
for (const [name, end, trackpad] of [
    ['a page blurred', (input) => { input.releaseInput(); }, true],
    ['trackpad mode switched off', (input) => { input.setTrackpadMode(false); }, true],
    ['trackpad mode switched on', (input) => { input.setTrackpadMode(true); }, false],
    ['a page detached', (input) => { input.detach_context(); }, true],
] satisfies Array<[string, (input: AuditedInput) => void, boolean]>) {
    const input = makeInput();
    const style = standIn<CSSStyleDeclaration>({ setProperty: () => {} });
    Object.assign(input, { element: { style }, cursorDiv: { style }, listeners_context: [], _touchActionBefore: null, _echoDeltas: [],
                           _showCompositionBox: () => {}, _placeEchoCursor: () => {}, _endFingerScroll: () => {} });
    input._trackpadMode = trackpad;
    input.x = trackpad ? 0 : 640; input.y = trackpad ? 0 : 360; input.buttonMask = 1;
    end(input);
    const released = input.sent.filter((m) => m.startsWith('m'));
    check(`${name} mid-drag lets go where the pointer is`,
          input.buttonMask === 0 && released.length === 1 && released[0].startsWith(trackpad ? 'm2,0,0,0,0,' : 'm,640,360,0,0,'),
          JSON.stringify(input.sent));
}

{
    const input = makeInput();
    input.buttonMask = 1;
    let fired = false;
    input._trackpadReleaseTimer = setTimeout(() => { fired = true; }, 10);
    input.releaseInput();
    await new Promise((resolve) => setTimeout(resolve, 30));
    check("a trackpad tap's pending release is cancelled with it", !fired && input._trackpadReleaseTimer === null
          && input.sent.length === 1, JSON.stringify(input.sent));
}

{
    const input = makeInput();
    input._activeTouches.set(7, standIn<ActiveTouch>({ identifier: 7 }));
    input._isTwoFingerGesture = true;
    input._trackpadTouches.set(3, standIn<TrackpadTouch>({ id: 3 }));
    page.visibilityState = 'hidden';
    input._onVisibilityChange();
    check('a page hidden mid-touch forgets the touches and the gesture in progress',
          input._activeTouches.size === 0 && input._trackpadTouches.size === 0 && !input._isTwoFingerGesture);
}

// A touch whose end went elsewhere stays tracked: Edge numbers each touch anew, so the next tap is a second
// finger, a two-finger gesture that scrolls and never clicks.
const touchstart = (ids: number[], changed: number[]): TouchEvent => standIn<TouchEvent>({
    touches: ids.map((identifier) => ({ identifier })),
    changedTouches: changed.map((identifier) => ({ identifier })),
});
{
    const input = makeInput();
    input._activeTouches.set(11, standIn<ActiveTouch>({ identifier: 11 }));
    input._activeTouchIdentifier = 11;
    input.buttonMask = 1;
    input.x = 300; input.y = 200;
    input._forgetLiftedTouches(input._activeTouches, touchstart([12], [12]));
    check('a touch no longer on the surface is forgotten when the next lands, with the button it held',
          input._activeTouches.size === 0 && input._activeTouchIdentifier === null && input.buttonMask === 0
          && input.sent.length === 1 && input.sent[0].startsWith('m,300,200,0,0,'), JSON.stringify(input.sent));
}
{
    const input = makeInput();
    input._activeTouches.set(21, standIn<ActiveTouch>({ identifier: 21 }));
    input._isTwoFingerGesture = false;
    input._forgetLiftedTouches(input._activeTouches, touchstart([21, 22], [22]));
    check('a finger still down is kept: the second makes the two-finger gesture it should',
          input._activeTouches.size === 1 && input._activeTouches.has(21) && input.sent.length === 0);
}
{
    const input = makeInput();
    input._trackpadTouches.set(5, standIn<TrackpadTouch>({ id: 5 }));
    input._trackpadGestureMode = 'scroll';
    input._forgetLiftedTouches(input._trackpadTouches, touchstart([6], [6]));
    check("the trackpad's touches heal the same way", input._trackpadTouches.size === 0
          && input._trackpadGestureMode === null);
}

{
    const input = makeInput();
    let told = 0;
    input.onkeysreleased = () => { told += 1; };
    input.releaseInput();
    check('a release with no key held tells the dashboard nothing', told === 0, told);
    input._keyDownList = { ControlLeft: 0xffe3, KeyA: 0x61 };
    input.releaseInput();
    check('one that let go of held keys tells it once, for the soft keys it shows held', told === 1 && input.keysReleased === 2, told);
}

process.exit(failed ? 1 : 0);
